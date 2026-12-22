"""Lazy-loaded inference runtimes for KWS, OWW, VAD, ASR, and TTS.

CRITICAL INVARIANT: This module MUST NOT import `sherpa_onnx`, `onnxruntime`, or
`numpy` at module import time. Heavy libraries are imported lazily inside runtime
constructors only when an actual model is loaded, keeping empty xa-voice RSS minimal.
"""

from __future__ import annotations

import ctypes
import gc
import hashlib
import logging
import math
import re
import struct
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Iterator, Sequence

logger = logging.getLogger("xa_voice.runtime")

_SENTENCE_SPLIT_RE = re.compile(r"(?<=[。！？；!?;.\n])")
_ASCII_WORD_RE = re.compile(r"[A-Za-z]+(?:'[A-Za-z]+)?")


def trim_process_memory() -> bool:
    """Runs GC and glibc `malloc_trim(0)` (when available) to return freed heap pages."""
    gc.collect()
    try:
        libc = ctypes.CDLL("libc.so.6")
        if hasattr(libc, "malloc_trim"):
            libc.malloc_trim(0)
            return True
    except OSError:
        # Expected on macOS or musl/Alpine where libc.so.6/malloc_trim is absent.
        pass
    return False


def make_text_wake_id(phrase: str) -> str:
    """Deterministic stable ID for custom text wake words: `text:<sha256[:12]>`."""
    normalized = " ".join(phrase.strip().split()).lower()
    if not normalized:
        raise ValueError("wake phrase must not be empty")
    digest = hashlib.sha256(normalized.encode("utf-8")).hexdigest()[:12]
    return f"text:{digest}"


def normalize_tts_speed(raw_speed: Any) -> float:
    """Clamps TTS speed to [0.5, 2.0]; invalid/NaN/non-positive -> 1.0."""
    if raw_speed is None or isinstance(raw_speed, bool):
        return 1.0
    try:
        val = float(raw_speed)
    except (TypeError, ValueError):
        return 1.0
    if not math.isfinite(val) or val <= 0.0:
        return 1.0
    return max(0.5, min(2.0, val))


def split_tts_sentences(text: str, max_chars: int = 60) -> list[str]:
    """Splits text on Chinese/English sentence punctuation with max_chars safety cap."""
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


def pcm16_bytes_to_float32(pcm: bytes) -> Any:
    """Converts 16kHz mono S16_LE bytes into float32 numpy array in [-1.0, 1.0]."""
    import numpy as np  # type: ignore

    usable = len(pcm) - (len(pcm) % 2)
    if usable <= 0:
        return np.empty(0, dtype=np.float32)
    return np.frombuffer(pcm[:usable], dtype="<i2").astype(np.float32) / np.float32(32768.0)


def float32_to_pcm16_bytes(samples: Sequence[float], src_rate: int, dst_rate: int) -> bytes:
    """Resamples mono float32 samples from `src_rate` to `dst_rate` and encodes S16_LE PCM."""
    if not samples:
        return b""
    try:
        import numpy as np  # type: ignore

        arr = np.asarray(samples, dtype=np.float32)
        if src_rate != dst_rate and len(arr) > 1:
            target_len = max(1, int(round(len(arr) * float(dst_rate) / float(src_rate))))
            x_old = np.linspace(0.0, 1.0, num=len(arr), dtype=np.float32)
            x_new = np.linspace(0.0, 1.0, num=target_len, dtype=np.float32)
            arr = np.interp(x_new, x_old, arr).astype(np.float32)
        clipped = np.clip(arr, -1.0, 1.0)
        return (clipped * 32767.0).astype("<i2").tobytes()
    except ImportError:
        # Pure-stdlib fallback
        vals = [float(x) for x in samples]
        if src_rate != dst_rate and len(vals) > 1:
            target_len = max(1, int(round(len(vals) * float(dst_rate) / float(src_rate))))
            scale = (len(vals) - 1) / max(1, target_len - 1)
            resampled: list[float] = []
            for i in range(target_len):
                pos = i * scale
                lo = int(pos)
                hi = min(len(vals) - 1, lo + 1)
                frac = pos - lo
                resampled.append(vals[lo] * (1.0 - frac) + vals[hi] * frac)
            vals = resampled
        return struct.pack(
            f"<{len(vals)}h",
            *[max(-32768, min(32767, int(max(-1.0, min(1.0, v)) * 32767.0))) for v in vals],
        )


def _find_first(model_dir: Path, patterns: Sequence[str]) -> Path | None:
    for pat in patterns:
        matches = sorted(p for p in model_dir.glob(pat) if p.is_file())
        if matches:
            return matches[0]
    for pat in patterns:
        matches = sorted(p for p in model_dir.rglob(pat) if p.is_file())
        if matches:
            return matches[0]
    return None


def _load_en_phone_dict(path: Path) -> dict[str, list[str]]:
    """Loads Sherpa-ONNX zh-en `en.phone` pronunciation dictionary."""
    out: dict[str, list[str]] = {}
    if not path.is_file():
        return out
    for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        parts = line.strip().split()
        if len(parts) >= 2:
            word = parts[0].upper()
            if word not in out:
                out[word] = parts[1:]
    return out


def compile_kws_entry_tokens(
    phrase: str,
    valid_tokens: set[str],
    en_phone: dict[str, list[str]] | None = None,
) -> list[str]:
    """Compiles a Chinese or bilingual (zh+en) wake phrase into model phone tokens."""
    from .keywords import word_to_sherpa_tokens

    cleaned = phrase.strip()
    if not cleaned:
        return []
    if en_phone and _ASCII_WORD_RE.search(cleaned):
        tokens: list[str] = []
        # Split into contiguous ASCII words vs non-ASCII segments
        pos = 0
        for m in _ASCII_WORD_RE.finditer(cleaned):
            if m.start() > pos:
                zh_part = cleaned[pos : m.start()].strip()
                if zh_part:
                    tokens.extend(word_to_sherpa_tokens(zh_part, valid_tokens))
            en_word = m.group(0).upper()
            phones = en_phone.get(en_word)
            if phones:
                tokens.extend(p for p in phones if not valid_tokens or p in valid_tokens)
            pos = m.end()
        if pos < len(cleaned):
            tail = cleaned[pos:].strip()
            if tail:
                tokens.extend(word_to_sherpa_tokens(tail, valid_tokens))
        return tokens
    return word_to_sherpa_tokens(cleaned, valid_tokens)


@dataclass(frozen=True)
class TextWakeEntry:
    id: str
    phrase: str
    boosting_score: float = 1.5
    trigger_threshold: float = 0.25


class KwsRuntime:
    """Shared Sherpa-ONNX KeywordSpotter runtime supporting per-stream keyword sets."""

    def __init__(self, model_id: str, model_dir: Path, num_threads: int = 2) -> None:
        import sherpa_onnx  # type: ignore

        self.model_id = model_id
        self.model_dir = model_dir
        self.num_threads = max(1, int(num_threads))
        self.tokens_path = _find_first(model_dir, ("tokens.txt",)) or (model_dir / "tokens.txt")
        self.encoder_path = _find_first(model_dir, ("encoder*int8*.onnx", "encoder*.onnx"))
        self.decoder_path = _find_first(model_dir, ("decoder*int8*.onnx", "decoder*.onnx"))
        self.joiner_path = _find_first(model_dir, ("joiner*int8*.onnx", "joiner*.onnx"))
        if not (self.tokens_path.is_file() and self.encoder_path and self.decoder_path and self.joiner_path):
            raise FileNotFoundError(f"incomplete KWS model files in {model_dir}")

        from .keywords import load_token_set

        self.valid_tokens = load_token_set(self.tokens_path)
        self.en_phone = _load_en_phone_dict(_find_first(model_dir, ("en.phone",)) or (model_dir / "en.phone"))
        self._tmp_kw_file = Path(tempfile.gettempdir()) / f"xa_voice_kws_base_{model_id}.txt"
        self._tmp_kw_file.write_text("", encoding="utf-8")

        self._spotter = sherpa_onnx.KeywordSpotter(
            tokens=str(self.tokens_path),
            encoder=str(self.encoder_path),
            decoder=str(self.decoder_path),
            joiner=str(self.joiner_path),
            keywords_file=str(self._tmp_kw_file),
            num_threads=self.num_threads,
            provider="cpu",
            keywords_score=1.5,
            keywords_threshold=0.25,
        )

    def format_keywords_string(self, entries: Sequence[TextWakeEntry]) -> str:
        lines: list[str] = []
        for entry in entries:
            toks = compile_kws_entry_tokens(entry.phrase, self.valid_tokens, self.en_phone)
            if not toks:
                logger.warning("skipping wake phrase with no valid tokens: %s", entry.phrase)
                continue
            boost = max(0.1, min(5.0, float(entry.boosting_score)))
            thresh = max(0.05, min(0.95, float(entry.trigger_threshold)))
            lines.append(f"{' '.join(toks)} :{boost:.2f} #{thresh:.2f} @{entry.id}")
        return "/".join(lines)

    def create_stream(self, entries: Sequence[TextWakeEntry]) -> Any:
        kw_spec = self.format_keywords_string(entries)
        if kw_spec:
            return self._spotter.create_stream(kw_spec)
        return self._spotter.create_stream()

    def accept_pcm16(self, stream: Any, pcm: bytes, sample_rate: int = 16000) -> list[str]:
        samples = pcm16_bytes_to_float32(pcm)
        if len(samples) == 0:
            return []
        stream.accept_waveform(sample_rate, samples)
        hits: list[str] = []
        while self._spotter.is_ready(stream):
            self._spotter.decode_stream(stream)
            res = self._spotter.get_result(stream)
            if res:
                hits.append(res.strip())
                self._spotter.reset_stream(stream)
        return hits

    def finish_stream(self, stream: Any) -> list[str]:
        stream.input_finished()
        hits: list[str] = []
        while self._spotter.is_ready(stream):
            self._spotter.decode_stream(stream)
            res = self._spotter.get_result(stream)
            if res:
                hits.append(res.strip())
                self._spotter.reset_stream(stream)
        return hits

    def close(self) -> None:
        self._spotter = None


class OwwRuntime:
    """Lazy openWakeWord runtime using managed feature models + uploaded custom `.onnx` files."""

    def __init__(
        self,
        feature_dir: Path,
        custom_oww_dir: Path,
        num_threads: int = 2,
        threshold: float = 0.50,
    ) -> None:
        import onnxruntime as ort  # type: ignore

        self.feature_dir = feature_dir
        self.custom_oww_dir = custom_oww_dir
        self.threshold = max(0.05, min(0.95, float(threshold)))
        mel_path = feature_dir / "melspectrogram.onnx"
        emb_path = feature_dir / "embedding_model.onnx"
        if not (mel_path.is_file() and emb_path.is_file()):
            raise FileNotFoundError(f"missing openWakeWord feature models in {feature_dir}")

        opts = ort.SessionOptions()
        opts.intra_op_num_threads = max(1, int(num_threads))
        opts.inter_op_num_threads = 1
        self._ort = ort
        self._opts = opts
        self._mel_sess = ort.InferenceSession(str(mel_path), sess_options=opts, providers=["CPUExecutionProvider"])
        self._emb_sess = ort.InferenceSession(str(emb_path), sess_options=opts, providers=["CPUExecutionProvider"])
        self._classifiers: dict[str, Any] = {}

    def ensure_classifier(self, oww_id: str, onnx_path: Path) -> Any:
        if oww_id not in self._classifiers:
            self._classifiers[oww_id] = self._ort.InferenceSession(
                str(onnx_path), sess_options=self._opts, providers=["CPUExecutionProvider"]
            )
        return self._classifiers[oww_id]

    def remove_classifier(self, oww_id: str) -> None:
        self._classifiers.pop(oww_id, None)

    def create_stream(self, active_models: dict[str, Path], threshold: float | None = None) -> _OwwPerConnStream:
        sessions = {mid: self.ensure_classifier(mid, p) for mid, p in active_models.items() if p.is_file()}
        return _OwwPerConnStream(
            mel_sess=self._mel_sess,
            emb_sess=self._emb_sess,
            classifiers=sessions,
            threshold=threshold if threshold is not None else self.threshold,
        )

    def close(self) -> None:
        self._classifiers.clear()
        self._mel_sess = None
        self._emb_sess = None


class _OwwPerConnStream:
    """Isolated per-connection openWakeWord mel/embedding ring state."""

    FRAME_SAMPLES = 1280
    MEL_WINDOW = 76
    MEL_BINS = 32
    EMBED_WINDOW = 16
    EMBED_DIM = 96

    def __init__(self, mel_sess: Any, emb_sess: Any, classifiers: dict[str, Any], threshold: float) -> None:
        import numpy as np  # type: ignore

        self._np = np
        self._mel_sess = mel_sess
        self._emb_sess = emb_sess
        self._classifiers = classifiers
        self._threshold = threshold
        self._pcm_buf = np.empty(0, dtype=np.float32)
        self._mel_buf = np.zeros((self.MEL_WINDOW, self.MEL_BINS), dtype=np.float32)
        self._emb_buf = np.zeros((self.EMBED_WINDOW, self.EMBED_DIM), dtype=np.float32)
        self._mel_seen = 0
        self._emb_seen = 0

    def accept_pcm16(self, pcm: bytes) -> list[tuple[str, float]]:
        if not self._classifiers or not pcm:
            return []
        np = self._np
        samples = pcm16_bytes_to_float32(pcm) * np.float32(32768.0)
        self._pcm_buf = np.concatenate((self._pcm_buf, samples))
        hits: list[tuple[str, float]] = []
        mel_in = self._mel_sess.get_inputs()[0].name
        emb_in = self._emb_sess.get_inputs()[0].name

        while len(self._pcm_buf) >= self.FRAME_SAMPLES:
            chunk = self._pcm_buf[: self.FRAME_SAMPLES]
            self._pcm_buf = self._pcm_buf[self.FRAME_SAMPLES :]
            mel_out = self._mel_sess.run(None, {mel_in: chunk[np.newaxis, :]})[0]
            mel_frames = np.squeeze(mel_out).astype(np.float32) / np.float32(10.0) + np.float32(2.0)
            if mel_frames.ndim == 1:
                mel_frames = mel_frames[np.newaxis, :]
            n_new = mel_frames.shape[0]
            if n_new >= self.MEL_WINDOW:
                self._mel_buf[:] = mel_frames[-self.MEL_WINDOW :]
            else:
                self._mel_buf[:-n_new] = self._mel_buf[n_new:]
                self._mel_buf[-n_new:] = mel_frames
            self._mel_seen += n_new
            if self._mel_seen < self.MEL_WINDOW:
                continue

            emb_out = self._emb_sess.run(
                None, {emb_in: self._mel_buf[np.newaxis, :, :, np.newaxis]}
            )[0]
            emb_vec = np.squeeze(emb_out).astype(np.float32)
            self._emb_buf[:-1] = self._emb_buf[1:]
            self._emb_buf[-1] = emb_vec
            self._emb_seen += 1
            if self._emb_seen < self.EMBED_WINDOW:
                continue

            feat = self._emb_buf[np.newaxis, :, :]
            for model_id, cls_sess in self._classifiers.items():
                c_in = cls_sess.get_inputs()[0].name
                score = float(np.squeeze(cls_sess.run(None, {c_in: feat})[0]))
                if score >= self._threshold:
                    hits.append((model_id, score))
        return hits


class VadRuntime:
    """Silero VAD factory creating isolated per-connection detector instances."""

    def __init__(
        self,
        model_id: str,
        model_dir: Path,
        threshold: float = 0.5,
        min_silence_duration: float = 0.8,
        min_speech_duration: float = 0.25,
    ) -> None:
        import sherpa_onnx  # type: ignore

        self.model_id = model_id
        self.model_path = model_dir / "silero_vad.onnx"
        if not self.model_path.is_file():
            raise FileNotFoundError(f"missing silero_vad.onnx in {model_dir}")
        self._sherpa = sherpa_onnx
        self.threshold = threshold
        self.min_silence_duration = min_silence_duration
        self.min_speech_duration = min_speech_duration

    def create_detector(self) -> Any:
        cfg = self._sherpa.VadModelConfig()
        cfg.silero_vad.model = str(self.model_path)
        cfg.silero_vad.threshold = self.threshold
        cfg.silero_vad.min_silence_duration = self.min_silence_duration
        cfg.silero_vad.min_speech_duration = self.min_speech_duration
        cfg.sample_rate = 16000
        cfg.num_threads = 1
        return self._sherpa.VoiceActivityDetector(cfg, buffer_size_in_seconds=60)

    def close(self) -> None:
        self._sherpa = None


class AsrRuntime:
    """Lazy Sherpa-ONNX OfflineRecognizer (SenseVoice Small or Zipformer-zh with hotwords)."""

    def __init__(self, model_id: str, model_dir: Path, num_threads: int = 2) -> None:
        import sherpa_onnx  # type: ignore

        self.model_id = model_id
        self.model_dir = model_dir
        self.num_threads = max(1, int(num_threads))
        self._sherpa = sherpa_onnx
        self._supports_hotwords = model_id == "asr-zipformer-zh"
        self._hotwords_sig: tuple[str, ...] = ()
        self._recognizer: Any = None
        self._init_recognizer(hotwords=())

    @property
    def supports_hotwords(self) -> bool:
        return self._supports_hotwords

    def _init_recognizer(self, hotwords: Sequence[str]) -> None:
        tokens = _find_first(self.model_dir, ("tokens.txt",))
        if not tokens:
            raise FileNotFoundError(f"missing tokens.txt in {self.model_dir}")

        if self.model_id == "asr-sensevoice-small":
            model_file = _find_first(self.model_dir, ("model.int8.onnx", "model.onnx"))
            if not model_file:
                raise FileNotFoundError(f"missing SenseVoice onnx in {self.model_dir}")
            self._recognizer = self._sherpa.OfflineRecognizer.from_sense_voice(
                model=str(model_file),
                tokens=str(tokens),
                num_threads=self.num_threads,
                use_itn=True,
                language="auto",
                provider="cpu",
            )
        elif self.model_id == "asr-zipformer-zh":
            enc = _find_first(self.model_dir, ("encoder*int8*.onnx", "encoder*.onnx"))
            dec = _find_first(self.model_dir, ("decoder*int8*.onnx", "decoder*.onnx"))
            joi = _find_first(self.model_dir, ("joiner*int8*.onnx", "joiner*.onnx"))
            if not (enc and dec and joi):
                raise FileNotFoundError(f"missing Zipformer-zh onnx files in {self.model_dir}")
            hw_file = ""
            cleaned_hw = tuple(dict.fromkeys(w.strip() for w in hotwords if w.strip()))
            if cleaned_hw:
                tmp_hw = Path(tempfile.gettempdir()) / "xa_voice_asr_hotwords.txt"
                tmp_hw.write_text("\n".join(cleaned_hw) + "\n", encoding="utf-8")
                hw_file = str(tmp_hw)
            self._hotwords_sig = cleaned_hw
            kwargs: dict[str, Any] = dict(
                encoder=str(enc),
                decoder=str(dec),
                joiner=str(joi),
                tokens=str(tokens),
                num_threads=self.num_threads,
                decoding_method="modified_beam_search",
                provider="cpu",
            )
            if hw_file:
                kwargs["hotwords_file"] = hw_file
                kwargs["hotwords_score"] = 2.0
            self._recognizer = self._sherpa.OfflineRecognizer.from_transducer(**kwargs)
        else:
            raise ValueError(f"unsupported ASR model: {self.model_id}")

    def transcribe_pcm16(
        self,
        pcm: bytes,
        *,
        sample_rate: int = 16000,
        hotwords: Sequence[str] = (),
    ) -> str:
        samples = pcm16_bytes_to_float32(pcm)
        if len(samples) == 0:
            return ""
        if self._supports_hotwords:
            sig = tuple(dict.fromkeys(w.strip() for w in hotwords if w.strip()))
            if sig != self._hotwords_sig:
                self._init_recognizer(sig)
        stream = self._recognizer.create_stream()
        stream.accept_waveform(sample_rate, samples)
        self._recognizer.decode_stream(stream)
        return str(stream.result.text).strip()

    def close(self) -> None:
        self._recognizer = None


class TtsRuntime:
    """Lazy Sherpa-ONNX OfflineTts supporting VITS, Matcha, and Kokoro models."""

    def __init__(
        self,
        model_id: str,
        model_dir: Path,
        output_sample_rate: int = 16000,
        num_threads: int = 2,
    ) -> None:
        import sherpa_onnx  # type: ignore

        self.model_id = model_id
        self.model_dir = model_dir
        self.output_sample_rate = output_sample_rate if output_sample_rate in (16000, 24000) else 16000
        self.num_threads = max(1, int(num_threads))

        if model_id in ("tts-vits-zh-aishell3", "tts-vits-zh-hf-fanchen-c", "tts-vits-zh-ll"):
            model_onnx = _find_first(model_dir, ("model.onnx", "*.onnx"))
            lexicon = _find_first(model_dir, ("lexicon.txt",))
            tokens = _find_first(model_dir, ("tokens.txt",))
            if not (model_onnx and lexicon and tokens):
                raise FileNotFoundError(f"incomplete VITS TTS model files in {model_dir}")
            dict_dir = model_dir / "dict"
            fsts = [
                str(model_dir / name)
                for name in ("phone.fst", "date.fst", "number.fst", "new_heteronym.fst")
                if (model_dir / name).is_file()
            ]
            vits_kwargs: dict[str, Any] = {
                "model": str(model_onnx),
                "lexicon": str(lexicon),
                "tokens": str(tokens),
            }
            if dict_dir.is_dir():
                vits_kwargs["dict_dir"] = str(dict_dir)
            cfg = sherpa_onnx.OfflineTtsConfig(
                model=sherpa_onnx.OfflineTtsModelConfig(
                    vits=sherpa_onnx.OfflineTtsVitsModelConfig(**vits_kwargs),
                    num_threads=self.num_threads,
                    provider="cpu",
                ),
                rule_fsts=",".join(fsts),
                max_num_sentences=1,
            )
        elif model_id == "tts-kokoro-multi-lang-v1_1":
            model_onnx = _find_first(model_dir, ("model.int8.onnx", "model.onnx", "*.onnx"))
            voices = _find_first(model_dir, ("voices.bin",))
            tokens = _find_first(model_dir, ("tokens.txt",))
            if not (model_onnx and voices and tokens):
                raise FileNotFoundError(f"incomplete Kokoro TTS model files in {model_dir}")
            data_dir = model_dir / "espeak-ng-data"
            dict_dir = model_dir / "dict"
            lexicons = [
                str(model_dir / name)
                for name in ("lexicon-us-en.txt", "lexicon-zh.txt")
                if (model_dir / name).is_file()
            ]
            fsts = [
                str(model_dir / name)
                for name in ("phone-zh.fst", "date-zh.fst", "number-zh.fst")
                if (model_dir / name).is_file()
            ]
            kokoro_kwargs: dict[str, Any] = {
                "model": str(model_onnx),
                "voices": str(voices),
                "tokens": str(tokens),
                "lexicon": ",".join(lexicons),
            }
            if data_dir.is_dir():
                kokoro_kwargs["data_dir"] = str(data_dir)
            if dict_dir.is_dir():
                kokoro_kwargs["dict_dir"] = str(dict_dir)
            cfg = sherpa_onnx.OfflineTtsConfig(
                model=sherpa_onnx.OfflineTtsModelConfig(
                    kokoro=sherpa_onnx.OfflineTtsKokoroModelConfig(**kokoro_kwargs),
                    num_threads=self.num_threads,
                    provider="cpu",
                ),
                rule_fsts=",".join(fsts),
                max_num_sentences=1,
            )
        elif model_id == "tts-matcha-zh-baker":
            fsts = [
                str(model_dir / name)
                for name in ("phone.fst", "date.fst", "number.fst")
                if (model_dir / name).is_file()
            ]
            cfg = sherpa_onnx.OfflineTtsConfig(
                model=sherpa_onnx.OfflineTtsModelConfig(
                    matcha=sherpa_onnx.OfflineTtsMatchaModelConfig(
                        acoustic_model=str(model_dir / "model-steps-3.onnx"),
                        vocoder=str(model_dir / "vocos-22khz-univ.onnx"),
                        lexicon=str(model_dir / "lexicon.txt"),
                        tokens=str(model_dir / "tokens.txt"),
                        dict_dir=str(model_dir / "dict"),
                    ),
                    num_threads=self.num_threads,
                    provider="cpu",
                ),
                rule_fsts=",".join(fsts),
                max_num_sentences=1,
            )
        else:
            raise ValueError(f"unsupported TTS model: {model_id}")

        self._tts = sherpa_onnx.OfflineTts(cfg)
        self.num_speakers = int(getattr(self._tts, "num_speakers", 1))

    def synthesize_sentence_pcm16(
        self,
        sentence: str,
        *,
        speaker_id: int = 0,
        speed: float = 1.0,
    ) -> bytes:
        if speaker_id < 0 or speaker_id >= self.num_speakers:
            raise ValueError(f"speaker {speaker_id} out of range 0..{self.num_speakers - 1}")
        clamped_speed = normalize_tts_speed(speed)
        audio = self._tts.generate(sentence, sid=speaker_id, speed=clamped_speed)
        return float32_to_pcm16_bytes(audio.samples, int(audio.sample_rate), self.output_sample_rate)

    def synthesize_sentences(
        self,
        text: str,
        *,
        speaker_id: int = 0,
        speed: float = 1.0,
    ) -> Iterator[bytes]:
        for sent in split_tts_sentences(text):
            pcm = self.synthesize_sentence_pcm16(sent, speaker_id=speaker_id, speed=speed)
            if pcm:
                yield pcm

    def close(self) -> None:
        self._tts = None
