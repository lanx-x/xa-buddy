"""Unit tests for xa-voice protocol, wake-word table, and KWS->VAD->ASR state machine."""

from __future__ import annotations

import struct
import unittest
from types import SimpleNamespace

from typing import Any

from xa_voice.keywords import build_keywords_table, match_wake_word_in_text
from xa_voice.pipeline import DeviceVoiceSession
from xa_voice.protocol import UplinkFormat, decode_uplink_frame, pcm_to_mono_float32


class MockVad:
    def __init__(self) -> None:
        self._segments: list[np.ndarray] = []
        self._speech = False
        self._buf: list[np.ndarray] = []

    def reset(self) -> None:
        self._segments.clear()
        self._buf.clear()
        self._speech = False

    def accept_waveform(self, samples: Any) -> None:
        energy = (sum(abs(x) for x in samples) / len(samples)) if len(samples) else 0.0
        if energy > 0.1:
            self._speech = True
            self._buf.append(list(samples))
        elif self._speech and self._buf:
            # Silence after speech completes the segment
            merged: list[float] = []
            for chunk in self._buf:
                merged.extend(chunk)
            self._segments.append(merged)
            self._buf.clear()
            self._speech = False

    def is_speech_detected(self) -> bool:
        return self._speech

    def empty(self) -> bool:
        return len(self._segments) == 0

    @property
    def front(self) -> SimpleNamespace:
        return SimpleNamespace(samples=self._segments[0])

    def pop(self) -> None:
        self._segments.pop(0)


class MockBackend:
    def __init__(self) -> None:
        self.next_wake: tuple[str, str | None] | None = None
        self.next_text: str = "打开台式机"

    def create_kws_stream(self) -> object:
        return object()

    def accept_kws(self, _stream: object, _samples: np.ndarray) -> tuple[str, str | None] | None:
        hit = self.next_wake
        self.next_wake = None
        return hit

    def create_vad(self) -> MockVad:
        return MockVad()

    def match_wake_text(self, text: str) -> tuple[str, str | None, str] | None:
        return match_wake_word_in_text(text, {"豆包豆包": None, "豆包同学": "llm"})

    def transcribe(self, _samples: np.ndarray) -> str:
        return self.next_text


class XaVoiceTests(unittest.TestCase):
    def test_decode_uplink_frame_matches_rust_encoder(self) -> None:
        device_id = "lx06-a9zh56770"
        stream_id = 1005
        pcm = b"\x01\x02\x03\x04"
        raw = (
            struct.pack(">H", len(device_id))
            + device_id.encode("utf-8")
            + struct.pack(">I", stream_id)
            + pcm
        )
        frame = decode_uplink_frame(raw)
        self.assertEqual(frame.device_id, device_id)
        self.assertEqual(frame.stream_id, stream_id)
        self.assertEqual(frame.payload, pcm)

    def test_lx06_s32_le_shift_and_downmix(self) -> None:
        # 2 frames of 4ch S32_LE where ch0=16384<<16, ch1=16384<<16, ch2=0, ch3=0
        val = 16384 << 16
        raw = struct.pack("<8i", val, val, 0, 0, -val, -val, 0, 0)
        fmt = UplinkFormat(sample_rate=16000, channels=4, fmt="S32_LE", s32_shift=16)
        mono = pcm_to_mono_float32(raw, fmt)
        self.assertEqual(len(mono), 2)
        self.assertAlmostEqual(float(mono[0]), 0.5, places=3)
        self.assertAlmostEqual(float(mono[1]), -0.5, places=3)

    def test_build_keywords_table_skill_precedence(self) -> None:
        txt, routes = build_keywords_table(
            global_words=["贾维斯", "豆包同学"],
            skill_routes=[("llm", ["豆包同学"]), ("music", ["点歌助手"])],
        )
        self.assertEqual(routes["豆包同学"], "llm")
        self.assertEqual(routes["点歌助手"], "music")
        self.assertIsNone(routes["贾维斯"])
        self.assertIn("@豆包同学", txt)
        self.assertIn("@贾维斯", txt)

    def test_device_session_kws_vad_asr_lifecycle(self) -> None:
        backend = MockBackend()
        sess = DeviceVoiceSession(
            device_id="lx06-1",
            fmt=UplinkFormat(sample_rate=16000, channels=1, fmt="S16_LE"),
            backend=backend,
        )
        t = [100.0]
        now = lambda: t[0]

        # 1. Idle frame with no wake word
        self.assertEqual(sess.feed_samples([0.0] * 320, now_fn=now), [])
        self.assertEqual(sess.state, "idle")

        # 2. Wake word hits -> emits wake_detected and transitions to listening
        backend.next_wake = ("豆包同学", "llm")
        evts = sess.feed_samples([0.0] * 320, now_fn=now)
        self.assertEqual(len(evts), 1)
        self.assertEqual(evts[0].kind, "wake_detected")
        self.assertEqual(evts[0].target_skill, "llm")
        self.assertEqual(sess.state, "listening")

        # 3. Speech frames (>=512 samples) followed by silence (>=512 samples) -> VAD completes -> ASR transcribes
        t[0] += 0.5
        self.assertEqual(sess.feed_samples([0.5] * 512, now_fn=now), [])
        t[0] += 0.7
        evts2 = sess.feed_samples([0.0] * 512, now_fn=now)
        self.assertEqual(len(evts2), 2)
        self.assertEqual(evts2[0].kind, "listen_ended")
        self.assertEqual(evts2[0].text, "captured")
        self.assertEqual(evts2[1].kind, "transcript")
        self.assertEqual(evts2[1].text, "打开台式机")
        self.assertEqual(evts2[1].wake_word, "豆包同学")
        self.assertEqual(evts2[1].target_skill, "llm")
        self.assertEqual(sess.state, "idle")

    def test_match_wake_word_in_text_exact_and_one_shot(self) -> None:
        routes = {"豆包豆包": None, "豆包同学": "llm"}
        self.assertEqual(match_wake_word_in_text("豆包豆包。", routes), ("豆包豆包", None, ""))
        self.assertEqual(
            match_wake_word_in_text("豆包豆包，打开电脑。", routes),
            ("豆包豆包", None, "打开电脑"),
        )
        self.assertEqual(
            match_wake_word_in_text("豆包同学帮我查一下", routes),
            ("豆包同学", "llm", "帮我查一下"),
        )
        self.assertIsNone(match_wake_word_in_text("今天天气真好", routes))

    def test_idle_vad_asr_fallback_wakes_and_handles_one_shot(self) -> None:
        backend = MockBackend()
        backend.next_text = "豆包豆包，打开电脑。"
        sess = DeviceVoiceSession(
            device_id="lx06-1",
            fmt=UplinkFormat(sample_rate=16000, channels=1, fmt="S16_LE"),
            backend=backend,
        )
        t = [100.0]
        now = lambda: t[0]

        # Feed >=0.3s (5120 samples) of speech without KWS hit, then silence to trigger VAD
        for _ in range(10):
            self.assertEqual(sess.feed_samples([0.5] * 512, now_fn=now), [])
        evts = sess.feed_samples([0.0] * 512, now_fn=now)
        self.assertEqual(len(evts), 2)
        self.assertEqual(evts[0].kind, "wake_detected")
        self.assertEqual(evts[0].wake_word, "豆包豆包")
        self.assertEqual(evts[1].kind, "transcript")
        self.assertEqual(evts[1].text, "打开电脑")
        self.assertEqual(sess.state, "idle")

    def test_find_first_locates_nested_zipformer_files(self) -> None:
        import tempfile
        from pathlib import Path
        from xa_voice.runtime import _find_first

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "data" / "lang_char").mkdir(parents=True)
            (root / "exp").mkdir(parents=True)
            tokens = root / "data" / "lang_char" / "tokens.txt"
            enc = root / "exp" / "encoder-epoch-12-avg-4.int8.onnx"
            tokens.write_text("<blk> 0\n", encoding="utf-8")
            enc.write_bytes(b"onnx")

            self.assertEqual(_find_first(root, ("tokens.txt",)), tokens)
            self.assertEqual(_find_first(root, ("encoder*int8*.onnx", "encoder*.onnx")), enc)


if __name__ == "__main__":
    unittest.main()
