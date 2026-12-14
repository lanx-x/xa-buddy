"""Binary uplink frame decoding & PCM format conversion matching xa-server VoiceEngineBridge."""

from __future__ import annotations

import array
import struct
from dataclasses import dataclass
from typing import Any, Sequence

try:
    import numpy as np  # type: ignore
except ImportError:  # pragma: no cover - stdlib fallback when numpy is absent
    np = None  # type: ignore


@dataclass(frozen=True)
class UplinkFrame:
    device_id: str
    stream_id: int
    payload: bytes


@dataclass(frozen=True)
class UplinkFormat:
    sample_rate: int = 16000
    channels: int = 1
    fmt: str = "S16_LE"
    s32_shift: int = 0
    mic_channels: tuple[int, ...] = ()


def decode_uplink_frame(raw: bytes) -> UplinkFrame:
    """Decodes `[u16 BE device_id_len][device_id UTF-8][u32 BE stream_id][PCM payload]`."""
    if len(raw) < 6:
        raise ValueError(f"uplink frame too short: {len(raw)} bytes")
    (id_len,) = struct.unpack_from(">H", raw, 0)
    header_end = 2 + id_len + 4
    if len(raw) < header_end:
        raise ValueError(f"truncated uplink frame: need >= {header_end}, got {len(raw)}")
    device_id = raw[2 : 2 + id_len].decode("utf-8", errors="replace")
    (stream_id,) = struct.unpack_from(">I", raw, 2 + id_len)
    return UplinkFrame(device_id=device_id, stream_id=stream_id, payload=raw[header_end:])


def pcm_to_mono_float32(
    payload: bytes,
    fmt: UplinkFormat,
    mic_channels: Sequence[int] | None = None,
    gain_linear: float = 1.0,
) -> Any:
    """Converts interleaved S16_LE or S32_LE PCM bytes into mono float32 in [-1.0, 1.0]."""
    if np is None:
        return _pcm_to_mono_float32_stdlib(payload, fmt, mic_channels, gain_linear)

    if not payload:
        return np.empty(0, dtype=np.float32)

    channels = max(1, int(fmt.channels))
    upper_fmt = fmt.fmt.upper()

    if upper_fmt == "S32_LE":
        usable = len(payload) - (len(payload) % (4 * channels))
        if usable <= 0:
            return np.empty(0, dtype=np.float32)
        arr = np.frombuffer(payload[:usable], dtype="<i4").reshape(-1, channels)
        shift = max(0, min(24, int(fmt.s32_shift)))
        if shift > 0:
            # Float division preserves lower bits (full 24-bit PDM precision) instead of integer truncation
            scale = np.float32(1.0 / float(1 << (shift + 15)))
            samples = np.clip(arr.astype(np.float32) * scale, -1.0, 1.0)
        else:
            samples = arr.astype(np.float32) / np.float32(2147483648.0)
    else:
        # Default S16_LE
        usable = len(payload) - (len(payload) % (2 * channels))
        if usable <= 0:
            return np.empty(0, dtype=np.float32)
        arr = np.frombuffer(payload[:usable], dtype="<i2").reshape(-1, channels)
        samples = arr.astype(np.float32) / np.float32(32768.0)

    selected = tuple(mic_channels) if mic_channels is not None else fmt.mic_channels
    if selected:
        valid = [c for c in selected if 0 <= c < channels]
        if valid:
            mono = _beamform_channels(samples, valid)
        else:
            mono = samples[:, 0].copy()
    elif channels == 4:
        # LX06 4-ch layout: ch0-ch2 are microphones, ch3 is playback reference.
        # Delay-and-sum beamforming across ch0-ch2 boosts SNR without phase cancellation.
        mono = _beamform_channels(samples, (0, 1, 2))
    elif channels == 1:
        mono = samples[:, 0].copy()
    else:
        mono = samples[:, 0].copy()

    # Remove DC offset (common on raw PDM microphone arrays)
    if len(mono) > 0:
        mono = mono - np.mean(mono, dtype=np.float32)

    if fmt.sample_rate != 16000 and len(mono) > 1:
        target_len = max(1, int(round(len(mono) * 16000.0 / fmt.sample_rate)))
        x_old = np.linspace(0.0, 1.0, num=len(mono), dtype=np.float32)
        x_new = np.linspace(0.0, 1.0, num=target_len, dtype=np.float32)
        mono = np.interp(x_new, x_old, mono).astype(np.float32)

    if gain_linear != 1.0 and len(mono) > 0:
        mono = np.clip(mono * np.float32(gain_linear), -1.0, 1.0)

    return np.ascontiguousarray(mono, dtype=np.float32)


def _beamform_channels(samples: Any, channel_indices: Sequence[int], max_lag: int = 3) -> Any:
    """Delay-and-sum beamforming aligning secondary mics to the first mic via cross-correlation."""
    ref = samples[:, channel_indices[0]].astype(np.float32, copy=True)
    if len(channel_indices) <= 1 or len(ref) <= max_lag * 2 + 1:
        return ref

    acc = ref.copy()
    n = len(ref)
    for ch in channel_indices[1:]:
        sig = samples[:, ch]
        best_lag = 0
        best_corr = -1e30
        for lag in range(-max_lag, max_lag + 1):
            if lag >= 0:
                c = float(np.dot(ref[: n - lag], sig[lag:]))
            else:
                c = float(np.dot(ref[-lag:], sig[: n + lag]))
            if c > best_corr:
                best_corr = c
                best_lag = lag
        if best_lag == 0:
            acc += sig
        elif best_lag > 0:
            acc[: n - best_lag] += sig[best_lag:]
            acc[n - best_lag :] += sig[-1]
        else:
            k = -best_lag
            acc[k:] += sig[: n - k]
            acc[:k] += sig[0]

    acc /= np.float32(len(channel_indices))
    return acc


def _pcm_to_mono_float32_stdlib(
    payload: bytes,
    fmt: UplinkFormat,
    mic_channels: Sequence[int] | None = None,
    gain_linear: float = 1.0,
) -> list[float]:
    if not payload:
        return []
    channels = max(1, int(fmt.channels))
    upper_fmt = fmt.fmt.upper()
    if upper_fmt == "S32_LE":
        usable = len(payload) - (len(payload) % (4 * channels))
        if usable <= 0:
            return []
        raw_vals = array.array("i")
        raw_vals.frombytes(payload[:usable])
        shift = max(0, min(24, int(fmt.s32_shift)))
        if shift > 0:
            floats = [max(-32768, min(32767, v >> shift)) / 32768.0 for v in raw_vals]
        else:
            floats = [v / 2147483648.0 for v in raw_vals]
    else:
        usable = len(payload) - (len(payload) % (2 * channels))
        if usable <= 0:
            return []
        raw_vals = array.array("h")
        raw_vals.frombytes(payload[:usable])
        floats = [v / 32768.0 for v in raw_vals]

    selected = tuple(mic_channels) if mic_channels is not None else fmt.mic_channels
    if selected:
        valid = [c for c in selected if 0 <= c < channels] or [0]
    elif channels == 1:
        valid = [0]
    else:
        valid = [0]

    frames = len(floats) // channels
    out: list[float] = []
    for i in range(frames):
        base = i * channels
        v = (sum(floats[base + c] for c in valid) / len(valid)) * gain_linear
        out.append(max(-1.0, min(1.0, v)))
    return out
