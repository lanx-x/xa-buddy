"""xa-voice main entrypoint: 4 dedicated Wyoming TCP servers + HTTP Management API.

Starts with ZERO models loaded and ZERO heavy ML libraries imported.
Ports:
- XA_VOICE_HTTP_PORT (default 37900): HTTP/1.1 Management API
- XA_VOICE_KWS_PORT  (default 10400): Wyoming Wake Word (KWS)
- XA_VOICE_VAD_PORT  (default 10700): Wyoming VAD (Silero)
- XA_VOICE_ASR_PORT  (default 10300): Wyoming ASR
- XA_VOICE_TTS_PORT  (default 10200): Wyoming TTS
"""

from __future__ import annotations

import asyncio
import logging
import os
import signal
from dataclasses import dataclass
from pathlib import Path

from .http_api import HttpManagementServer
from .model_manager import ModelManager
from .wyoming_server import (
    AsrWyomingServer,
    KwsWyomingServer,
    TtsWyomingServer,
    VadWyomingServer,
)

logging.basicConfig(
    level=os.getenv("XA_VOICE_LOG_LEVEL", "INFO"),
    format="%(asctime)s %(levelname)s %(name)s: %(message)s",
)
logger = logging.getLogger("xa_voice.server")


@dataclass
class XaVoiceConfig:
    host: str = "0.0.0.0"
    http_port: int = 37900
    kws_port: int = 10400
    vad_port: int = 10700
    asr_port: int = 10300
    tts_port: int = 10200
    models_dir: Path = Path("./models")
    builtin_dir: Path = Path("/opt/xa-voice/builtin")
    threads: int = 2
    token: str | None = None
    build_flavor: str = "oss"
    preload_models: tuple[str, ...] = ()

    @classmethod
    def from_env(cls) -> XaVoiceConfig:
        raw_preload = os.getenv("XA_VOICE_PRELOAD_MODELS", "kws-wenetspeech-3.3m,vad-silero")
        preload_models = tuple(m.strip() for m in raw_preload.split(",") if m.strip())
        return cls(
            host=os.getenv("XA_VOICE_HOST", "0.0.0.0"),
            http_port=int(os.getenv("XA_VOICE_HTTP_PORT", os.getenv("XA_VOICE_PORT", "37900"))),
            kws_port=int(os.getenv("XA_VOICE_KWS_PORT", "10400")),
            vad_port=int(os.getenv("XA_VOICE_VAD_PORT", "10700")),
            asr_port=int(os.getenv("XA_VOICE_ASR_PORT", "10300")),
            tts_port=int(os.getenv("XA_VOICE_TTS_PORT", "10200")),
            models_dir=Path(os.getenv("XA_VOICE_MODELS_DIR", "./models")),
            builtin_dir=Path(os.getenv("XA_VOICE_BUILTIN_DIR", "/opt/xa-voice/builtin")),
            threads=max(1, int(os.getenv("XA_VOICE_THREADS", "2"))),
            token=(os.getenv("XA_VOICE_TOKEN") or "").strip() or None,
            build_flavor=os.getenv("XA_VOICE_BUILD_FLAVOR", "oss").strip() or "oss",
            preload_models=preload_models,
        )


class XaVoiceApp:
    """Supervises all 4 Wyoming capability servers and the HTTP Management API."""

    def __init__(
        self,
        config: XaVoiceConfig | None = None,
        *,
        manager: ModelManager | None = None,
    ) -> None:
        self.config = config or XaVoiceConfig.from_env()
        self.manager = manager or ModelManager(
            models_root=self.config.models_dir,
            builtin_root=self.config.builtin_dir,
            num_threads=self.config.threads,
            build_flavor=self.config.build_flavor,
        )
        self.kws = KwsWyomingServer(self.manager, host=self.config.host, port=self.config.kws_port)
        self.vad = VadWyomingServer(self.manager, host=self.config.host, port=self.config.vad_port)
        self.asr = AsrWyomingServer(self.manager, host=self.config.host, port=self.config.asr_port)
        self.tts = TtsWyomingServer(self.manager, host=self.config.host, port=self.config.tts_port)
        self.http: HttpManagementServer | None = None

    @property
    def ports(self) -> dict[str, int]:
        return {
            "http": self.http.port if self.http else self.config.http_port,
            "kws": self.kws.port,
            "vad": self.vad.port,
            "asr": self.asr.port,
            "tts": self.tts.port,
        }

    async def start(self) -> dict[str, int]:
        await self.kws.start()
        await self.vad.start()
        await self.asr.start()
        await self.tts.start()
        wyoming_ports = {
            "kws": self.kws.port,
            "vad": self.vad.port,
            "asr": self.asr.port,
            "tts": self.tts.port,
        }
        self.http = HttpManagementServer(
            self.manager,
            host=self.config.host,
            port=self.config.http_port,
            token=self.config.token,
            wyoming_ports=wyoming_ports,
        )
        await self.http.start()
        for mid in self.config.preload_models:
            if not self.manager.resolve_active_version(mid):
                logger.info("skip preload %s (not installed)", mid)
                continue
            try:
                await self.manager.load_model(mid)
                logger.info("preloaded model: %s", mid)
            except Exception as exc:
                logger.warning("failed to preload model %s: %s", mid, exc)
        loaded = self.manager.loaded_model_ids()
        logger.info(
            "xa-voice ready (%d models loaded: %s): http=%d kws=%d vad=%d asr=%d tts=%d",
            len(loaded),
            ",".join(loaded) or "none",
            self.http.port,
            self.kws.port,
            self.vad.port,
            self.asr.port,
            self.tts.port,
        )
        return self.ports

    async def stop(self) -> None:
        if self.http is not None:
            await self.http.stop()
        await asyncio.gather(
            self.kws.stop(),
            self.vad.stop(),
            self.asr.stop(),
            self.tts.stop(),
        )
        # Release any loaded models cleanly on shutdown
        for mid in list(self.manager.loaded_model_ids()):
            try:
                await self.manager.unload_model(mid, wait_timeout=2.0)
            except Exception:
                pass


async def _run_forever() -> None:
    app = XaVoiceApp()
    await app.start()
    stop_evt = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        try:
            loop.add_signal_handler(sig, stop_evt.set)
        except NotImplementedError:
            pass
    try:
        await stop_evt.wait()
    finally:
        logger.info("shutting down xa-voice...")
        await app.stop()


def main() -> None:
    asyncio.run(_run_forever())


if __name__ == "__main__":
    main()
