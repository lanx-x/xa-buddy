"""P1 unit tests for xa-voice lightweight ModelManager, storage layout, and lifecycle."""

from __future__ import annotations

import asyncio
import hashlib
import io
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from typing import Any

from xa_voice.catalog import CatalogModel, ModelCatalog
from xa_voice.model_manager import (
    ModelBusyError,
    ModelManager,
    ModelManagerError,
    ModelNotInstalledError,
)


def _make_fake_tar_bz2(files: dict[str, bytes], top_dir: str = "pkg") -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:bz2") as tar:
        for rel, content in files.items():
            info = tarfile.TarInfo(name=f"{top_dir}/{rel}")
            info.size = len(content)
            tar.addfile(info, io.BytesIO(content))
    return buf.getvalue()


class _FakeRuntime:
    def __init__(self, model_id: str, model_dir: Path, fail: bool = False) -> None:
        if fail:
            raise RuntimeError("simulated onnx load failure")
        self.model_id = model_id
        self.model_dir = model_dir
        self.closed = False

    def close(self) -> None:
        self.closed = True


class P1ModelManagerTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.models_dir = self.root / "models"
        self.builtin_dir = self.root / "builtin"
        # Populate read-only builtin Chinese KWS model
        kws_builtin = self.builtin_dir / "kws" / "kws-wenetspeech-3.3m" / "2024-01-01"
        kws_builtin.mkdir(parents=True, exist_ok=True)
        (kws_builtin / "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx").write_bytes(b"ONNX_ENC_V1")
        (kws_builtin / "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx").write_bytes(b"ONNX_DEC_V1")
        (kws_builtin / "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx").write_bytes(b"ONNX_JOI_V1")
        (kws_builtin / "tokens.txt").write_text("<blk> 0\nj 1\n", encoding="utf-8")

        self.load_calls: list[tuple[str, Path]] = []
        self.fail_versions: set[str] = set()

        def factory(cat: CatalogModel, model_dir: Path, _threads: int) -> _FakeRuntime:
            self.load_calls.append((cat.id, model_dir))
            should_fail = model_dir.name in self.fail_versions
            return _FakeRuntime(cat.id, model_dir, fail=should_fail)

        self.mgr = ModelManager(
            models_root=self.models_dir,
            builtin_root=self.builtin_dir,
            runtime_factory=factory,
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    async def test_offline_empty_volume_boot_has_zero_loads_and_lazy_imports(self) -> None:
        # Heavy ML libs must NOT be imported at startup
        self.assertNotIn("sherpa_onnx", sys.modules)
        self.assertNotIn("onnxruntime", sys.modules)

        snap = self.mgr.status_snapshot()
        self.assertEqual(snap["loaded_models_count"], 0)
        self.assertEqual(snap["loaded_models"], [])

        # Repeated metadata queries must never trigger model loading
        for _ in range(10):
            models = self.mgr.list_models()
            self.assertGreaterEqual(len(models), 8)
            _ = self.mgr.status_snapshot()
        self.assertEqual(self.load_calls, [])

        # Builtin KWS is installed (source=builtin) while VAD/ASR/TTS are not_installed
        kws_info = self.mgr.get_model_info("kws-wenetspeech-3.3m")
        self.assertTrue(kws_info["installed"])
        self.assertEqual(kws_info["active_source"], "builtin")
        self.assertEqual(kws_info["runtime_state"], "unloaded")
        self.assertEqual(self.mgr.get_model_info("vad-silero")["disk_state"], "not_installed")
        self.assertEqual(self.mgr.get_model_info("asr-sensevoice-small")["disk_state"], "not_installed")
        self.assertEqual(self.mgr.get_model_info("tts-vits-zh-aishell3")["disk_state"], "not_installed")

    async def test_shared_load_lock_ref_counting_and_same_category_switch(self) -> None:
        # Install second KWS model (zh-en) via offline archive
        zh_en_tar = _make_fake_tar_bz2(
            {
                "encoder-epoch-13-avg-2-chunk-16-left-64.int8.onnx": b"ENC",
                "decoder-epoch-13-avg-2-chunk-16-left-64.onnx": b"DEC",
                "joiner-epoch-13-avg-2-chunk-16-left-64.int8.onnx": b"JOI",
                "tokens.txt": b"<blk> 0\n",
                "en.phone": b"HELLO HH AH0 L OW1\n",
            }
        )
        await self.mgr.install_from_archive("kws-zh-en-3m", zh_en_tar, filename="zh_en.tar.bz2")

        # Concurrent first loads coalesce into a single factory call
        r1, r2 = await asyncio.gather(
            self.mgr.load_model("kws-wenetspeech-3.3m"),
            self.mgr.load_model("kws-wenetspeech-3.3m"),
        )
        self.assertIs(r1, r2)
        self.assertEqual(len(self.load_calls), 1)
        self.assertEqual(self.mgr.loaded_model_ids(), ["kws-wenetspeech-3.3m"])

        # Active occupant blocks manual unload with ModelBusyError
        async with self.mgr.acquire_runtime("kws-wenetspeech-3.3m", occupant="device:living_room"):
            info_busy = self.mgr.get_model_info("kws-wenetspeech-3.3m")
            self.assertEqual(info_busy["ref_count"], 1)
            self.assertEqual(info_busy["occupants"], ["device:living_room"])
            with self.assertRaises(ModelBusyError):
                await self.mgr.unload_model("kws-wenetspeech-3.3m", wait_timeout=0.0)

        # Switching to another KWS model automatically unloads the previous KWS model
        r_new = await self.mgr.load_model("kws-zh-en-3m")
        self.assertTrue(r1.closed)
        self.assertEqual(self.mgr.loaded_model_ids(), ["kws-zh-en-3m"])
        self.assertEqual(self.mgr.get_model_info("kws-wenetspeech-3.3m")["runtime_state"], "unloaded")
        self.assertEqual(self.mgr.get_model_info("kws-zh-en-3m")["runtime_state"], "ready")
        self.assertIsNotNone(r_new)

        # Manual unload releases memory cleanly
        unloaded = await self.mgr.unload_model("kws-zh-en-3m")
        self.assertTrue(unloaded)
        self.assertTrue(r_new.closed)
        self.assertEqual(self.mgr.loaded_model_ids(), [])

    async def test_install_update_rollback_restore_builtin_and_auto_rollback_on_load_fail(self) -> None:
        v2_tar = _make_fake_tar_bz2(
            {
                "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx": b"ONNX_ENC_V2",
                "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx": b"ONNX_DEC_V2",
                "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx": b"ONNX_JOI_V2",
                "tokens.txt": b"<blk> 0\n",
            }
        )
        # Checksum mismatch must reject without mutating builtin
        with self.assertRaises(ModelManagerError) as ctx:
            await self.mgr.install_from_archive(
                "kws-wenetspeech-3.3m", v2_tar, version="2025-03-01", expected_sha256="0" * 64
            )
        self.assertEqual(ctx.exception.code, "checksum_mismatch")
        self.assertEqual(self.mgr.get_model_info("kws-wenetspeech-3.3m")["active_version"], "2024-01-01")

        # Valid update while UNLOADED keeps model unloaded
        sha = hashlib.sha256(v2_tar).hexdigest()
        info_v2 = await self.mgr.install_from_archive(
            "kws-wenetspeech-3.3m", v2_tar, version="2025-03-01", expected_sha256=sha
        )
        self.assertEqual(info_v2["active_version"], "2025-03-01")
        self.assertEqual(info_v2["previous_version"], "2024-01-01")
        self.assertEqual(info_v2["active_source"], "uploaded")
        self.assertEqual(info_v2["runtime_state"], "unloaded")

        # Rollback returns to 2024-01-01
        info_rb = await self.mgr.rollback_model("kws-wenetspeech-3.3m")
        self.assertEqual(info_rb["active_version"], "2024-01-01")

        # Restore builtin resets to builtin version cleanly
        await self.mgr.rollback_model("kws-wenetspeech-3.3m")  # back to 2025-03-01
        info_bi = await self.mgr.restore_builtin("kws-wenetspeech-3.3m")
        self.assertEqual(info_bi["active_version"], "2024-01-01")
        self.assertEqual(info_bi["active_source"], "builtin")

        # Active model update whose new version fails to load auto-rolls back to previous version
        await self.mgr.load_model("kws-wenetspeech-3.3m")
        self.fail_versions.add("2026-bad")
        with self.assertRaises(ModelManagerError):
            await self.mgr.install_from_archive("kws-wenetspeech-3.3m", v2_tar, version="2026-bad")
        # Must have rolled back and reloaded working 2024-01-01
        after_fail = self.mgr.get_model_info("kws-wenetspeech-3.3m")
        self.assertEqual(after_fail["active_version"], "2024-01-01")
        self.assertEqual(after_fail["runtime_state"], "ready")

    async def test_wake_words_oww_upload_validation_and_hotwords(self) -> None:
        # Built-in default wake words exist on fresh boot and cannot be deleted
        defaults = self.mgr.list_wake_words()
        self.assertEqual([w["phrase"] for w in defaults], ["小爱搭子", "你好小智"])
        self.assertTrue(all(w.get("builtin") for w in defaults))
        with self.assertRaises(ModelManagerError):
            self.mgr.delete_wake_word(defaults[0]["id"])

        # Custom text wake word CRUD & 2-char higher default threshold
        w1 = self.mgr.add_wake_word("你好豆包")
        self.assertTrue(w1["id"].startswith("text:"))
        self.assertEqual(w1["trigger_threshold"], 0.25)
        w2 = self.mgr.add_wake_word("小智")
        self.assertEqual(w2["trigger_threshold"], 0.35)
        with self.assertRaises(ModelManagerError):
            self.mgr.add_wake_word("  你好豆包  ")  # duplicate

        updated = self.mgr.update_wake_word(w1["id"], boosting_score=2.2, trigger_threshold=0.4)
        self.assertEqual(updated["boosting_score"], 2.2)
        self.assertEqual(updated["trigger_threshold"], 0.4)
        self.mgr.delete_wake_word(w2["id"])
        self.assertEqual(len(self.mgr.list_wake_words()), 3)

        # OWW upload validation
        with self.assertRaises(ModelManagerError):
            self.mgr.upload_oww_model("bad.txt", b"\x08\x07\x12\x04onnx")
        with self.assertRaises(ModelManagerError):
            self.mgr.upload_oww_model("fake.onnx", b"<html>not onnx</html>")
        oww = self.mgr.upload_oww_model("my_wake_v0.1.onnx", b"\x08\x07\x12\x04onnx_binary_data", display_name="我的唤醒词")
        self.assertEqual(oww["id"], "oww:my_wake")
        self.assertTrue((self.models_dir / "custom" / "oww" / "my_wake.onnx").is_file())
        self.mgr.delete_oww_model(oww["id"])
        self.assertEqual(self.mgr.list_oww_models(), [])

        # ASR hotwords user + skill dedup & compatibility indicator
        hw = self.mgr.set_asr_hotwords(user_hotwords=["米家", "筒灯"], skill_hotwords=["筒灯", "玄关灯"])
        self.assertEqual(hw["effective_hotwords"], ["米家", "筒灯", "玄关灯"])
        self.assertFalse(hw["supported_by_active_asr"])  # default is SenseVoice
        self.mgr.update_settings({"active_models": {"asr": "asr-zipformer-zh"}})
        self.assertTrue(self.mgr.get_asr_hotwords()["supported_by_active_asr"])

        # Uninstalled model raises ModelNotInstalledError
        with self.assertRaises(ModelNotInstalledError):
            await self.mgr.load_model("vad-silero")


if __name__ == "__main__":
    unittest.main()
