"""Pure ONNXRuntime openWakeWord inference engine (melspectrogram -> embedding -> wake classifiers).

Compatible with all official dscripka/openWakeWord `.onnx` models (hey_jarvis, alexa, hey_mycroft,
hey_rhasspy) and community `.onnx` wake words dropped into `/models/oww/`.
"""

from __future__ import annotations

import logging
import os
from pathlib import Path
from typing import Any

try:
    import numpy as np  # type: ignore
except ImportError:  # pragma: no cover
    np = None  # type: ignore

logger = logging.getLogger("xa_voice.oww")

FRAME_SAMPLES = 1280  # 80ms @ 16kHz (standard openWakeWord step)
MEL_WINDOW = 76
MEL_BINS = 32
EMBED_WINDOW = 16
EMBED_DIM = 96

_FEATURE_FILES = {"melspectrogram.onnx", "embedding_model.onnx"}


def normalize_oww_name(filename: str) -> str:
    """Normalizes e.g. `hey_jarvis_v0.1.onnx` -> `hey_jarvis`."""
    stem = Path(filename).stem
    for suffix in ("_v0.1", "_v0.2", "_v1.0", "_v1"):
        if stem.endswith(suffix):
            stem = stem[: -len(suffix)]
            break
    return stem


class OpenWakeWordEngine:
    """Shared ONNXRuntime sessions for openWakeWord feature extraction + wake classifiers."""

    def __init__(
        self,
        oww_dir: Path,
        num_threads: int = 2,
        threshold: float | None = None,
        models_spec: str | None = None,
    ) -> None:
        self.oww_dir = oww_dir
        self.threshold = (
            threshold
            if threshold is not None
            else float(os.getenv("XA_VOICE_OWW_THRESHOLD", "0.50"))
        )
        self.enabled = False
        self._mel_sess: Any = None
        self._emb_sess: Any = None
        self._all_classifiers: dict[str, Any] = {}
        self._classifiers: dict[str, Any] = {}
        self._ort: Any = None
        self._sess_opts: Any = None

        spec = (
            models_spec
            if models_spec is not None
            else os.getenv("XA_VOICE_OWW_MODELS", "all")
        ).strip()

        if np is None:
            logger.warning("numpy not installed; openWakeWord disabled")
            return

        try:
            import onnxruntime as ort  # type: ignore
        except ImportError:
            logger.warning("onnxruntime not installed; openWakeWord disabled")
            return

        mel_path = oww_dir / "melspectrogram.onnx"
        emb_path = oww_dir / "embedding_model.onnx"
        if not mel_path.is_file() or not emb_path.is_file():
            logger.warning("openWakeWord feature models missing in %s; disabled", oww_dir)
            return

        opts = ort.SessionOptions()
        opts.intra_op_num_threads = max(1, num_threads)
        opts.inter_op_num_threads = 1
        self._ort = ort
        self._sess_opts = opts

        self._mel_sess = ort.InferenceSession(
            str(mel_path), sess_options=opts, providers=["CPUExecutionProvider"]
        )
        self._emb_sess = ort.InferenceSession(
            str(emb_path), sess_options=opts, providers=["CPUExecutionProvider"]
        )

        self._scan_disk_models()

        if not spec or spec.lower() in ("off", "none", "false", "0"):
            self.configure([], self.threshold)
        elif spec.lower() == "all":
            self.configure(list(self._all_classifiers.keys()), self.threshold)
        else:
            wanted = [s.strip() for s in spec.split(",") if s.strip()]
            self.configure(wanted, self.threshold)

    def _scan_disk_models(self) -> None:
        if self._ort is None or not self.oww_dir.is_dir():
            return
        for path in sorted(self.oww_dir.glob("*.onnx")):
            if path.name in _FEATURE_FILES:
                continue
            name = normalize_oww_name(path.name)
            if name in self._all_classifiers:
                continue
            try:
                sess = self._ort.InferenceSession(
                    str(path), sess_options=self._sess_opts, providers=["CPUExecutionProvider"]
                )
                self._all_classifiers[name] = sess
            except Exception as err:
                logger.warning("failed to load openWakeWord model %s: %s", path.name, err)

    def configure(self, enabled_models: list[str], threshold: float | None = None) -> list[str]:
        """Hot-updates active openWakeWord models and threshold without restarting."""
        self._scan_disk_models()
        if threshold is not None:
            self.threshold = max(0.05, min(0.95, float(threshold)))
        wanted = {m.strip().lower() for m in enabled_models if m.strip()}
        self._classifiers = {
            name: sess
            for name, sess in self._all_classifiers.items()
            if name.lower() in wanted
        }
        self.enabled = bool(self._classifiers) and self._mel_sess is not None and self._emb_sess is not None
        logger.info(
            "configured openWakeWord active=%s available=%s (threshold=%.2f)",
            list(self._classifiers.keys()),
            list(self._all_classifiers.keys()),
            self.threshold,
        )
        return list(self._classifiers.keys())

    @property
    def available_model_names(self) -> list[str]:
        self._scan_disk_models()
        return sorted(self._all_classifiers.keys())

    @property
    def model_names(self) -> list[str]:
        return list(self._classifiers.keys())

    def create_stream(self) -> OpenWakeWordStream | None:
        if self._mel_sess is None or self._emb_sess is None:
            return None
        return OpenWakeWordStream(self)


class OpenWakeWordStream:
    """Per-device stateful streaming buffer for openWakeWord."""

    def __init__(self, engine: OpenWakeWordEngine) -> None:
        self._engine = engine
        self._pcm_buf = np.empty(0, dtype=np.float32)
        self._mel_buf = np.zeros((MEL_WINDOW, MEL_BINS), dtype=np.float32)
        self._emb_buf = np.zeros((EMBED_WINDOW, EMBED_DIM), dtype=np.float32)
        self._mel_frames_seen = 0
        self._emb_frames_seen = 0

    def reset(self) -> None:
        self._pcm_buf = np.empty(0, dtype=np.float32)
        self._mel_buf.fill(0.0)
        self._emb_buf.fill(0.0)
        self._mel_frames_seen = 0
        self._emb_frames_seen = 0

    def accept_waveform(self, samples_f32_unit: Any) -> tuple[str, float] | None:
        """Feeds 16kHz mono float32 audio in [-1.0, 1.0]. Returns `(wake_name, score)` on hit."""
        if not self._engine.enabled or len(samples_f32_unit) == 0:
            return None

        # openWakeWord melspectrogram.onnx expects S16-scaled float32 in [-32768, 32767]
        scaled = np.asarray(samples_f32_unit, dtype=np.float32) * np.float32(32768.0)
        self._pcm_buf = np.concatenate((self._pcm_buf, scaled))

        hit: tuple[str, float] | None = None
        while len(self._pcm_buf) >= FRAME_SAMPLES:
            chunk = self._pcm_buf[:FRAME_SAMPLES]
            self._pcm_buf = self._pcm_buf[FRAME_SAMPLES:]

            mel_in_name = self._engine._mel_sess.get_inputs()[0].name
            mel_out = self._engine._mel_sess.run(None, {mel_in_name: chunk[np.newaxis, :]})[0]
            # Normalize mel spectrogram per openWakeWord reference: x / 10.0 + 2.0
            mel_frames = np.squeeze(mel_out).astype(np.float32) / np.float32(10.0) + np.float32(2.0)
            if mel_frames.ndim == 1:
                mel_frames = mel_frames[np.newaxis, :]

            n_new = mel_frames.shape[0]
            if n_new >= MEL_WINDOW:
                self._mel_buf[:] = mel_frames[-MEL_WINDOW:]
            else:
                self._mel_buf = np.roll(self._mel_buf, -n_new, axis=0)
                self._mel_buf[-n_new:] = mel_frames
            self._mel_frames_seen += n_new

            if self._mel_frames_seen < MEL_WINDOW:
                continue

            emb_in_name = self._engine._emb_sess.get_inputs()[0].name
            emb_in = self._mel_buf[np.newaxis, :, :, np.newaxis]
            emb_out = self._engine._emb_sess.run(None, {emb_in_name: emb_in})[0]
            emb_vec = np.squeeze(emb_out).astype(np.float32)

            self._emb_buf = np.roll(self._emb_buf, -1, axis=0)
            self._emb_buf[-1] = emb_vec
            self._emb_frames_seen += 1

            if self._emb_frames_seen < EMBED_WINDOW:
                continue

            best_name = ""
            best_score = 0.0
            cls_in = self._emb_buf[np.newaxis, :, :]
            for name, sess in self._engine._classifiers.items():
                in_name = sess.get_inputs()[0].name
                out = sess.run(None, {in_name: cls_in})[0]
                score = float(np.squeeze(out))
                if score > best_score:
                    best_score = score
                    best_name = name

            if best_score >= self._engine.threshold:
                self.reset()
                hit = (best_name, best_score)
                break

        return hit
