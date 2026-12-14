"""Async WebSocket server for xa-voice matching xa-server VoiceEngineBridge."""

from __future__ import annotations

import asyncio
import json
import logging
import os
import uuid
from pathlib import Path
from typing import Any

import websockets
from websockets.asyncio.server import ServerConnection

from .pipeline import DeviceVoiceSession, ModelPaths, PipelineEvent, SherpaBackend
from .protocol import UplinkFormat, decode_uplink_frame

logging.basicConfig(
    level=os.getenv("XA_VOICE_LOG_LEVEL", "INFO"),
    format="%(asctime)s %(levelname)s %(name)s: %(message)s",
)
logger = logging.getLogger("xa_voice.server")


class XaVoiceServer:
    def __init__(
        self,
        backend: SherpaBackend,
        token: str | None = None,
    ) -> None:
        self.backend = backend
        self.token = (token or "").strip() or None
        self.sessions: dict[str, DeviceVoiceSession] = {}

    def _check_auth(self, conn: ServerConnection) -> bool:
        if not self.token:
            return True
        auth = conn.request.headers.get("Authorization", "") if conn.request else ""
        return auth == f"Bearer {self.token}"

    async def handle_connection(self, conn: ServerConnection) -> None:
        if not self._check_auth(conn):
            logger.warning("rejecting unauthorized xa-server connection")
            await conn.close(code=4001, reason="unauthorized")
            return

        peer = conn.remote_address
        logger.info("xa-server connected from %s", peer)
        try:
            await conn.send(
                json.dumps(
                    {
                        "type": "engine_info",
                        "available_oww_models": self.backend.available_oww_models(),
                    },
                    ensure_ascii=False,
                )
            )
            async for message in conn:
                if isinstance(message, str):
                    await self._handle_text(conn, message)
                elif isinstance(message, bytes):
                    await self._handle_binary(conn, message)
        except websockets.exceptions.ConnectionClosed:
            pass
        finally:
            logger.info("xa-server disconnected from %s", peer)
            self.sessions.clear()

    async def _handle_text(self, conn: ServerConnection, raw: str) -> None:
        try:
            msg = json.loads(raw)
        except json.JSONDecodeError:
            logger.warning("ignoring malformed JSON from xa-server")
            return

        msg_type = msg.get("type")
        if msg_type == "sync_wake_words":
            global_words = [str(w) for w in msg.get("global", [])]
            skill_routes: list[tuple[str, list[str]]] = []
            for item in msg.get("skills", []):
                sid = str(item.get("skill_id", "")).strip()
                words = [str(w) for w in item.get("wake_words", [])]
                if sid and words:
                    skill_routes.append((sid, words))
            if "wake_mode" in msg and msg.get("wake_mode"):
                self.backend.set_wake_mode(str(msg["wake_mode"]))
            if any(
                k in msg
                for k in (
                    "asr_mode",
                    "asr_hotwords",
                    "asr_remote_url",
                    "asr_remote_api_key",
                    "asr_remote_model",
                )
            ):
                await asyncio.to_thread(
                    self.backend.configure_asr,
                    msg.get("asr_mode"),
                    msg.get("asr_hotwords"),
                    msg.get("asr_remote_url"),
                    msg.get("asr_remote_api_key"),
                    msg.get("asr_remote_model"),
                )
            count = await asyncio.to_thread(
                self.backend.reload_keywords, global_words, skill_routes
            )
            if "oww_models" in msg or "oww_threshold" in msg:
                oww_models = msg.get("oww_models")
                if oww_models is not None:
                    oww_models = [str(m) for m in oww_models]
                oww_threshold = msg.get("oww_threshold")
                if oww_threshold is not None:
                    oww_threshold = float(oww_threshold)
                await asyncio.to_thread(self.backend.configure_oww, oww_models, oww_threshold)
                await conn.send(
                    json.dumps(
                        {
                            "type": "engine_info",
                            "available_oww_models": self.backend.available_oww_models(),
                        },
                        ensure_ascii=False,
                    )
                )
            for sess in self.sessions.values():
                sess.reset_kws()
            logger.info("synced %d wake word(s) across %d active session(s)", count, len(self.sessions))

        elif msg_type == "uplink_start":
            device_id = str(msg.get("device_id", "")).strip()
            if not device_id:
                return
            fmt = UplinkFormat(
                sample_rate=int(msg.get("sample_rate", 16000)),
                channels=int(msg.get("channels", 1)),
                fmt=str(msg.get("format", "S16_LE")),
                s32_shift=int(msg.get("s32_shift", 0)),
            )
            self.sessions[device_id] = DeviceVoiceSession(
                device_id=device_id,
                fmt=fmt,
                backend=self.backend,
            )
            logger.info(
                "started voice pipeline for device=%s (%dHz %dch %s shift=%d)",
                device_id,
                fmt.sample_rate,
                fmt.channels,
                fmt.fmt,
                fmt.s32_shift,
            )

        elif msg_type == "uplink_stop":
            device_id = str(msg.get("device_id", "")).strip()
            if device_id in self.sessions:
                del self.sessions[device_id]
                logger.info("stopped voice pipeline for device=%s", device_id)

    async def _handle_binary(self, conn: ServerConnection, raw: bytes) -> None:
        try:
            frame = decode_uplink_frame(raw)
        except ValueError as err:
            logger.debug("dropping invalid uplink binary frame: %s", err)
            return

        sess = self.sessions.get(frame.device_id)
        if sess is None:
            return

        events = await asyncio.to_thread(sess.feed_pcm_bytes, frame.payload)
        for evt in events:
            await self._send_event(conn, evt)

    async def _send_event(self, conn: ServerConnection, evt: PipelineEvent) -> None:
        if evt.kind == "wake_detected":
            payload: dict[str, Any] = {
                "type": "wake_detected",
                "device_id": evt.device_id,
                "wake_word": evt.wake_word,
                "target_skill": evt.target_skill,
            }
            logger.info(
                "wake_detected device=%s wake_word=%s target_skill=%s",
                evt.device_id,
                evt.wake_word,
                evt.target_skill,
            )
            await conn.send(json.dumps(payload, ensure_ascii=False))
        elif evt.kind == "listen_ended":
            payload = {
                "type": "listen_ended",
                "device_id": evt.device_id,
                "reason": evt.text or "timeout",
                "wake_word": evt.wake_word,
            }
            logger.info(
                "listen_ended device=%s reason=%s wake_word=%s",
                evt.device_id,
                payload["reason"],
                evt.wake_word,
            )
            await conn.send(json.dumps(payload, ensure_ascii=False))
        elif evt.kind == "transcript":
            payload = {
                "type": "transcript",
                "device_id": evt.device_id,
                "dialog_id": f"xv-{uuid.uuid4()}",
                "text": evt.text,
                "wake_word": evt.wake_word,
                "target_skill": evt.target_skill,
            }
            logger.info(
                "transcript device=%s wake_word=%s target_skill=%s text=%s",
                evt.device_id,
                evt.wake_word,
                evt.target_skill,
                evt.text,
            )
            await conn.send(json.dumps(payload, ensure_ascii=False))


async def run_server() -> None:
    host = os.getenv("XA_VOICE_HOST", "0.0.0.0")
    port = int(os.getenv("XA_VOICE_PORT", "37900"))
    models_root = Path(os.getenv("XA_VOICE_MODELS_DIR", "./models"))
    threads = int(os.getenv("XA_VOICE_THREADS", "2"))
    token = os.getenv("XA_VOICE_TOKEN", "")

    backend = SherpaBackend(ModelPaths.from_root(models_root), num_threads=threads)
    server = XaVoiceServer(backend=backend, token=token)

    logger.info("xa-voice WebSocket server listening on ws://%s:%d/ws", host, port)
    async with websockets.serve(server.handle_connection, host, port, max_size=2 * 1024 * 1024):
        await asyncio.Future()


def main() -> None:
    asyncio.run(run_server())


if __name__ == "__main__":
    main()
