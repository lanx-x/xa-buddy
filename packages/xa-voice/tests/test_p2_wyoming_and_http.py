"""P2 end-to-end TCP tests for production xa-voice Wyoming servers (4 ports) & HTTP Management API."""

from __future__ import annotations

import asyncio
import io
import json
import struct
import tarfile
import tempfile
import unittest
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

from wyoming.asr import Transcribe, Transcript
from wyoming.audio import AudioChunk, AudioStart, AudioStop
from wyoming.client import AsyncTcpClient
from wyoming.error import Error
from wyoming.event import Event
from wyoming.info import Describe, Info, SelectProgram
from wyoming.tts import Synthesize, SynthesizeVoice
from wyoming.vad import VoiceStarted, VoiceStopped
from wyoming.wake import Detect, Detection, NotDetected

from xa_voice.catalog import CatalogModel
from xa_voice.model_manager import ModelManager
from xa_voice.server import XaVoiceApp, XaVoiceConfig

IO_TIMEOUT = 3.0


def _make_tar_bz2(files: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:bz2") as tar:
        for rel, content in files.items():
            info = tarfile.TarInfo(name=f"pkg/{rel}")
            info.size = len(content)
            tar.addfile(info, io.BytesIO(content))
    return buf.getvalue()


def _pcm_rms(pcm: bytes) -> float:
    n = len(pcm) // 2
    if n <= 0:
        return 0.0
    vals = struct.unpack(f"<{n}h", pcm[: n * 2])
    return (sum(v * v for v in vals) / n) ** 0.5


class _StubKwsRuntime:
    def __init__(self) -> None:
        self.closed = False

    def create_stream(self, entries: Any) -> dict[str, Any]:
        return {"entries": list(entries)}

    def accept_pcm16(self, stream: dict[str, Any], pcm: bytes, sample_rate: int = 16000) -> list[str]:
        if _pcm_rms(pcm) > 2000.0 and stream["entries"]:
            return [stream["entries"][0].id]
        return []

    def finish_stream(self, stream: dict[str, Any]) -> list[str]:
        return []

    def close(self) -> None:
        self.closed = True


class _StubOwwStream:
    def __init__(self, active_models: dict[str, Path]) -> None:
        self.ids = list(active_models.keys())

    def accept_pcm16(self, pcm: bytes) -> list[tuple[str, float]]:
        if _pcm_rms(pcm) > 2000.0 and self.ids:
            return [(self.ids[0], 0.91)]
        return []


class _StubOwwRuntime:
    def create_stream(self, active_models: dict[str, Path], threshold: float = 0.5) -> _StubOwwStream:
        return _StubOwwStream(active_models)

    def remove_classifier(self, oww_id: str) -> None:
        pass

    def close(self) -> None:
        pass


class _StubVadDetector:
    def __init__(self) -> None:
        self._speech = False

    def accept_waveform(self, samples: Any) -> None:
        peak = max((abs(float(x)) for x in samples), default=0.0)
        self._speech = peak > 0.1

    def empty(self) -> bool:
        return True

    def pop(self) -> None:
        pass

    def is_speech_detected(self) -> bool:
        return self._speech


class _StubVadRuntime:
    def create_detector(self) -> _StubVadDetector:
        return _StubVadDetector()

    def close(self) -> None:
        pass


class _StubAsrRuntime:
    def __init__(self, model_id: str) -> None:
        self.model_id = model_id
        self.last_hotwords: list[str] = []

    def transcribe_pcm16(self, pcm: bytes, sample_rate: int = 16000, hotwords: Any = ()) -> str:
        self.last_hotwords = list(hotwords)
        if _pcm_rms(pcm) < 50.0:
            return ""
        if self.last_hotwords:
            return f"打开{self.last_hotwords[0]}"
        return "打开客厅灯"

    def close(self) -> None:
        pass


class _StubTtsRuntime:
    def __init__(self, output_sample_rate: int = 16000, delay_sec: float = 0.0) -> None:
        self.output_sample_rate = output_sample_rate
        self.delay_sec = delay_sec
        self.generated_sentences: list[tuple[str, int, float]] = []

    def synthesize_sentence_pcm16(self, sentence: str, *, speaker_id: int = 0, speed: float = 1.0) -> bytes:
        if self.delay_sec > 0 and self.generated_sentences:
            import time

            time.sleep(self.delay_sec)
        self.generated_sentences.append((sentence, speaker_id, speed))
        return struct.pack("<320h", *([700] * 320))

    def close(self) -> None:
        pass


def _http_call(
    port: int,
    method: str,
    path: str,
    *,
    token: str | None = None,
    json_body: dict[str, Any] | None = None,
    raw_body: bytes | None = None,
    extra_headers: dict[str, str] | None = None,
) -> tuple[int, dict[str, Any]]:
    url = f"http://127.0.0.1:{port}{path}"
    data = raw_body
    headers = dict(extra_headers or {})
    if json_body is not None:
        data = json.dumps(json_body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as err:
        return err.code, json.loads(err.read().decode("utf-8"))


async def _read_t(client: AsyncTcpClient) -> Event | None:
    return await asyncio.wait_for(client.read_event(), timeout=IO_TIMEOUT)


class P2WyomingAndHttpTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        root = Path(self._tmp.name)
        self.models_dir = root / "models"
        self.builtin_dir = root / "builtin"

        # Prebundle ONLY Chinese KWS builtin
        kws_dir = self.builtin_dir / "kws" / "kws-wenetspeech-3.3m" / "2024-01-01"
        kws_dir.mkdir(parents=True, exist_ok=True)
        (kws_dir / "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx").write_bytes(b"ENC")
        (kws_dir / "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx").write_bytes(b"DEC")
        (kws_dir / "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx").write_bytes(b"JOI")
        (kws_dir / "tokens.txt").write_text("<blk> 0\n", encoding="utf-8")

        self.load_events: list[str] = []
        self.tts_delay = 0.0
        self.last_tts_rt: _StubTtsRuntime | None = None
        self.last_asr_rt: _StubAsrRuntime | None = None

        def factory(cat: CatalogModel, _dir: Path, _threads: int) -> Any:
            self.load_events.append(cat.id)
            if cat.id == "oww-base":
                return _StubOwwRuntime()
            if cat.kind == "kws":
                return _StubKwsRuntime()
            if cat.kind == "vad":
                return _StubVadRuntime()
            if cat.kind == "asr":
                self.last_asr_rt = _StubAsrRuntime(cat.id)
                return self.last_asr_rt
            if cat.kind == "tts":
                self.last_tts_rt = _StubTtsRuntime(cat.output_sample_rate or 16000, delay_sec=self.tts_delay)
                return self.last_tts_rt
            raise RuntimeError(cat.id)

        self.mgr = ModelManager(
            models_root=self.models_dir,
            builtin_root=self.builtin_dir,
            runtime_factory=factory,
        )
        cfg = XaVoiceConfig(
            host="127.0.0.1",
            http_port=0,
            kws_port=0,
            vad_port=0,
            asr_port=0,
            tts_port=0,
            models_dir=self.models_dir,
            builtin_dir=self.builtin_dir,
            token="secret-admin-token",
        )
        self.app = XaVoiceApp(cfg, manager=self.mgr)
        self.ports = await self.app.start()

    async def asyncTearDown(self) -> None:
        await self.app.stop()
        self._tmp.cleanup()

    async def test_zero_model_loads_across_10_describes_and_http_status(self) -> None:
        for _ in range(10):
            for key in ("kws", "asr", "tts"):
                async with AsyncTcpClient("127.0.0.1", self.ports[key]) as c:
                    await c.write_event(Describe().event())
                    ev = await _read_t(c)
                    assert ev is not None and Info.is_type(ev.type)
            code, st = await asyncio.to_thread(
                _http_call, self.ports["http"], "GET", "/api/status", token="secret-admin-token"
            )
            self.assertEqual(code, 200)
            self.assertEqual(st["loaded_models_count"], 0)
        self.assertEqual(self.load_events, [])

    async def test_http_auth_crud_and_wyoming_info_sync(self) -> None:
        # Health is unauthenticated; status requires bearer token
        c_h, _ = await asyncio.to_thread(_http_call, self.ports["http"], "GET", "/api/health")
        self.assertEqual(c_h, 200)
        c_401, _ = await asyncio.to_thread(_http_call, self.ports["http"], "GET", "/api/status")
        self.assertEqual(c_401, 401)

        # Default builtin wake words are seeded and cannot be added twice
        c_dup, _ = await asyncio.to_thread(
            _http_call,
            self.ports["http"],
            "POST",
            "/api/wake-words",
            token="secret-admin-token",
            json_body={"phrase": "你好小智"},
        )
        self.assertEqual(c_dup, 409)

        # Add text wake word via HTTP -> immediately appears in Wyoming KWS Info
        c_add, word = await asyncio.to_thread(
            _http_call,
            self.ports["http"],
            "POST",
            "/api/wake-words",
            token="secret-admin-token",
            json_body={"phrase": "你好小伴"},
        )
        self.assertEqual(c_add, 201)
        wid = word["id"]

        async with AsyncTcpClient("127.0.0.1", self.ports["kws"]) as c:
            await c.write_event(Describe().event())
            ev = await _read_t(c)
            assert ev is not None
            info = Info.from_event(ev)
            models = {m.name: m for m in info.wake[0].models}
            self.assertEqual(
                sorted(m.phrase for m in info.wake[0].models),
                sorted(["小爱搭子", "你好小智", "你好小伴"]),
            )
            self.assertEqual(models[wid].phrase, "你好小伴")

        # Streaming KWS detection loads ONLY kws-wenetspeech-3.3m (NOT vad/asr/tts)
        speech_pcm = struct.pack("<1600h", *([8000] * 1600))
        async with AsyncTcpClient("127.0.0.1", self.ports["kws"]) as c:
            await c.write_event(SelectProgram(name="xa-voice-kws").event())
            await c.write_event(Detect(names=[wid]).event())
            await c.write_event(AudioStart(rate=16000, width=2, channels=1, timestamp=100).event())
            await c.write_event(AudioChunk(rate=16000, width=2, channels=1, audio=speech_pcm).event())
            ev = await _read_t(c)
            assert ev is not None and Detection.is_type(ev.type)
            det = Detection.from_event(ev)
            self.assertEqual(det.name, wid)
            self.assertEqual(det.timestamp, 200)
            await c.write_event(AudioStop().event())

        self.assertEqual(self.mgr.loaded_model_ids(), ["kws-wenetspeech-3.3m"])

        # Manual unload via HTTP releases model
        c_ul, ul_info = await asyncio.to_thread(
            _http_call,
            self.ports["http"],
            "POST",
            "/api/models/kws-wenetspeech-3.3m/unload",
            token="secret-admin-token",
            json_body={},
        )
        self.assertEqual(c_ul, 200)
        self.assertEqual(ul_info["runtime_state"], "unloaded")
        self.assertEqual(self.mgr.loaded_model_ids(), [])

    async def test_vad_asr_tts_full_wyoming_flows_and_tts_cancel(self) -> None:
        # Install VAD, ASR (Zipformer), and TTS (VITS) via HTTP offline upload
        c_vad, _ = await asyncio.to_thread(
            _http_call,
            self.ports["http"],
            "POST",
            "/api/models/vad-silero/install",
            token="secret-admin-token",
            raw_body=b"\x08\x07silero_onnx",
            extra_headers={"X-Filename": "silero_vad.onnx"},
        )
        self.assertEqual(c_vad, 200)

        asr_arc = _make_tar_bz2(
            {
                "encoder-epoch-12-avg-4.int8.onnx": b"E",
                "decoder-epoch-12-avg-4.int8.onnx": b"D",
                "joiner-epoch-12-avg-4.int8.onnx": b"J",
                "tokens.txt": b"<blk> 0\n",
                "lexicon.txt": b"a a\n",
                "words.txt": b"a 0\n",
            }
        )
        c_asr, _ = await asyncio.to_thread(
            _http_call,
            self.ports["http"],
            "POST",
            "/api/models/asr-zipformer-zh/install",
            token="secret-admin-token",
            raw_body=asr_arc,
            extra_headers={"X-Filename": "zipformer.tar.bz2"},
        )
        self.assertEqual(c_asr, 200)

        tts_arc = _make_tar_bz2(
            {
                "model.onnx": b"M",
                "lexicon.txt": b"a a\n",
                "tokens.txt": b"a 0\n",
                "speakers.txt": b"0\n",
                "phone.fst": b"P",
            }
        )
        c_tts, _ = await asyncio.to_thread(
            _http_call,
            self.ports["http"],
            "POST",
            "/api/models/tts-vits-zh-aishell3/install",
            token="secret-admin-token",
            raw_body=tts_arc,
            extra_headers={"X-Filename": "vits.tar.bz2"},
        )
        self.assertEqual(c_tts, 200)

        # 1. VAD dedicated port: VoiceStarted + VoiceStopped in exact ms
        sil_32ms = b"\x00" * 1024
        sp_32ms = struct.pack("<512h", *([9000] * 512))
        async with AsyncTcpClient("127.0.0.1", self.ports["vad"]) as c:
            await c.write_event(AudioStart(rate=16000, width=2, channels=1, timestamp=1000).event())
            await c.write_event(AudioChunk(rate=16000, width=2, channels=1, audio=sil_32ms).event())
            await c.write_event(AudioChunk(rate=16000, width=2, channels=1, audio=sp_32ms).event())
            await c.write_event(AudioChunk(rate=16000, width=2, channels=1, audio=sil_32ms).event())
            await c.write_event(AudioStop().event())
            e1 = await _read_t(c)
            e2 = await _read_t(c)
            assert e1 is not None and VoiceStarted.is_type(e1.type)
            assert e2 is not None and VoiceStopped.is_type(e2.type)
            self.assertEqual(VoiceStarted.from_event(e1).timestamp, 1032)
            self.assertEqual(VoiceStopped.from_event(e2).timestamp, 1064)

        # 2. ASR port with user hotwords + transcript_names precedence
        await asyncio.to_thread(
            _http_call,
            self.ports["http"],
            "PUT",
            "/api/asr-hotwords",
            token="secret-admin-token",
            json_body={"user_hotwords": ["台灯"], "skill_hotwords": ["空调"]},
        )
        async with AsyncTcpClient("127.0.0.1", self.ports["asr"]) as c:
            await c.write_event(
                Transcribe(
                    name="asr-zipformer-zh",
                    language="zh",
                    transcript_names=["米家"],
                    transcript_terms=["玄关灯"],
                ).event()
            )
            await c.write_event(AudioStart(rate=16000, width=2, channels=1).event())
            await c.write_event(AudioChunk(rate=16000, width=2, channels=1, audio=sp_32ms).event())
            await c.write_event(AudioStop().event())
            ev = await _read_t(c)
            assert ev is not None and Transcript.is_type(ev.type)
            self.assertEqual(Transcript.from_event(ev).text, "打开米家")
            assert self.last_asr_rt is not None
            self.assertEqual(self.last_asr_rt.last_hotwords, ["米家", "玄关灯", "台灯", "空调"])

        # 3. TTS port: sentence streaming, speaker validation, speed clamp, and cancel on disconnect
        async with AsyncTcpClient("127.0.0.1", self.ports["tts"]) as c:
            await c.write_event(
                Synthesize(
                    text="第一句。第二句？",
                    voice=SynthesizeVoice(name="tts-vits-zh-aishell3", speaker="5"),
                    context={"speed": 1.3},
                ).event()
            )
            e_start = await _read_t(c)
            assert e_start is not None and AudioStart.is_type(e_start.type)
            self.assertEqual(AudioStart.from_event(e_start).rate, 16000)
            chunks = 0
            while True:
                ev = await _read_t(c)
                assert ev is not None
                if AudioChunk.is_type(ev.type):
                    chunks += 1
                elif AudioStop.is_type(ev.type):
                    break
            self.assertEqual(chunks, 2)
            assert self.last_tts_rt is not None
            self.assertEqual(self.last_tts_rt.generated_sentences[0], ("第一句。", 5, 1.3))

            # Out-of-range speaker returns canonical error
            await c.write_event(
                Synthesize(
                    text="测试",
                    voice=SynthesizeVoice(name="tts-vits-zh-aishell3", speaker="999"),
                ).event()
            )
            e_err = await _read_t(c)
            assert e_err is not None and Error.is_type(e_err.type)
            self.assertEqual(Error.from_event(e_err).code, "unknown_speaker")

        # Cancel mid-synthesis on disconnect stops remaining sentences and releases ref_count to 0
        assert self.last_tts_rt is not None
        self.last_tts_rt.delay_sec = 0.15
        self.last_tts_rt.generated_sentences.clear()
        c_drop = AsyncTcpClient("127.0.0.1", self.ports["tts"])
        await c_drop.connect()
        await c_drop.write_event(
            Synthesize(
                text="一句。二句。三句。四句。五句。",
                voice=SynthesizeVoice(name="tts-vits-zh-aishell3", speaker="0"),
            ).event()
        )
        _ = await _read_t(c_drop)  # AudioStart
        _ = await _read_t(c_drop)  # First chunk
        await c_drop.disconnect()
        await asyncio.wait_for(self.app.tts.idle_event.wait(), timeout=IO_TIMEOUT)
        self.assertLessEqual(len(self.last_tts_rt.generated_sentences), 2)
        self.assertEqual(self.mgr.get_model_info("tts-vits-zh-aishell3")["ref_count"], 0)


if __name__ == "__main__":
    unittest.main()
