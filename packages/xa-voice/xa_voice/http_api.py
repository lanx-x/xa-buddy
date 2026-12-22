"""Lightweight asyncio HTTP/1.1 Management API for xa-voice (port 37900).

Zero external web framework dependencies — keeps empty startup RSS minimal.
Protected by optional `Authorization: Bearer <XA_VOICE_TOKEN>` header.
"""

from __future__ import annotations

import asyncio
import json
import logging
import urllib.parse
from typing import Any

from .model_manager import MAX_OWW_UPLOAD_BYTES, ModelBusyError, ModelManager, ModelManagerError

logger = logging.getLogger("xa_voice.http_api")

MAX_HTTP_HEADER_BYTES = 32 * 1024
MAX_JSON_BODY_BYTES = 2 * 1024 * 1024
MAX_UPLOAD_BODY_BYTES = 512 * 1024 * 1024  # 512 MiB for offline archive uploads

_STATUS_TEXT = {
    200: "OK",
    201: "Created",
    204: "No Content",
    400: "Bad Request",
    401: "Unauthorized",
    404: "Not Found",
    405: "Method Not Allowed",
    409: "Conflict",
    413: "Payload Too Large",
    500: "Internal Server Error",
}


class HttpManagementServer:
    """Async HTTP JSON + binary-upload management server backed by `ModelManager`."""

    def __init__(
        self,
        manager: ModelManager,
        *,
        host: str = "0.0.0.0",
        port: int = 37900,
        token: str | None = None,
        wyoming_ports: dict[str, int] | None = None,
    ) -> None:
        self.manager = manager
        self.host = host
        self.bind_port = port
        self.port = port
        self.token = (token or "").strip() or None
        self.wyoming_ports = wyoming_ports or {}
        self._server: asyncio.AbstractServer | None = None

    async def start(self) -> int:
        self._server = await asyncio.start_server(self._handle_conn, self.host, self.bind_port)
        self.port = int(self._server.sockets[0].getsockname()[1])
        logger.info("started xa-voice HTTP management API on %s:%d", self.host, self.port)
        return self.port

    async def stop(self) -> None:
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()
            self._server = None

    async def _handle_conn(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        try:
            raw_head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=15.0)
        except Exception:
            writer.close()
            try:
                await writer.wait_closed()
            except Exception:
                pass
            return

        if len(raw_head) > MAX_HTTP_HEADER_BYTES:
            await self._send_json(writer, 400, {"error": "headers too large", "code": "bad_request"})
            return

        try:
            head_text = raw_head.decode("iso-8859-1")
            lines = head_text.split("\r\n")
            req_parts = lines[0].split(" ")
            if len(req_parts) < 2:
                await self._send_json(writer, 400, {"error": "malformed request line", "code": "bad_request"})
                return
            method = req_parts[0].upper()
            parsed_url = urllib.parse.urlsplit(req_parts[1])
            path = urllib.parse.unquote(parsed_url.path)
            query = urllib.parse.parse_qs(parsed_url.query)
            headers: dict[str, str] = {}
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()

            content_len = int(headers.get("content-length", "0") or "0")
            is_upload = (
                path == "/api/wake-models"
                or (path.startswith("/api/models/") and path.endswith("/install"))
            )
            max_body = MAX_UPLOAD_BODY_BYTES if is_upload else MAX_JSON_BODY_BYTES
            if content_len < 0 or content_len > max_body:
                await self._send_json(writer, 413, {"error": "payload too large", "code": "payload_too_large"})
                return

            body = await asyncio.wait_for(reader.readexactly(content_len), timeout=120.0) if content_len > 0 else b""
            status, payload = await self._dispatch(method, path, query, headers, body)
            await self._send_json(writer, status, payload)
        except ModelBusyError as err:
            await self._send_json(
                writer,
                err.status,
                {"error": err.message, "code": err.code, "occupants": err.occupants},
            )
        except ModelManagerError as err:
            await self._send_json(writer, err.status, {"error": err.message, "code": err.code})
        except Exception as err:
            logger.exception("unhandled HTTP management error: %s", err)
            await self._send_json(writer, 500, {"error": str(err), "code": "internal_error"})

    async def _send_json(
        self, writer: asyncio.StreamWriter, status: int, payload: Any
    ) -> None:
        raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        reason = _STATUS_TEXT.get(status, "OK")
        resp = (
            f"HTTP/1.1 {status} {reason}\r\n"
            f"Content-Type: application/json; charset=utf-8\r\n"
            f"Content-Length: {len(raw)}\r\n"
            f"Connection: close\r\n\r\n"
        ).encode("ascii") + raw
        try:
            writer.write(resp)
            await writer.drain()
        except Exception:
            pass
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            except Exception:
                pass

    def _check_auth(self, headers: dict[str, str]) -> bool:
        if not self.token:
            return True
        return headers.get("authorization", "") == f"Bearer {self.token}"

    def _parse_json(self, body: bytes) -> dict[str, Any]:
        if not body:
            return {}
        try:
            obj = json.loads(body.decode("utf-8"))
        except Exception as err:
            raise ModelManagerError(f"无效的 JSON 请求体: {err}", code="invalid_json") from err
        if not isinstance(obj, dict):
            raise ModelManagerError("JSON 请求体必须为对象", code="invalid_json")
        return obj

    async def _dispatch(
        self,
        method: str,
        path: str,
        query: dict[str, list[str]],
        headers: dict[str, str],
        body: bytes,
    ) -> tuple[int, Any]:
        if method == "GET" and path == "/api/health":
            return 200, {"ok": True}

        if not self._check_auth(headers):
            return 401, {"error": "unauthorized", "code": "unauthorized"}

        # Status & settings
        if method == "GET" and path == "/api/status":
            return 200, self.manager.status_snapshot(wyoming_ports=self.wyoming_ports)

        if path == "/api/settings":
            if method == "GET":
                return 200, self.manager.get_settings()
            if method == "PUT":
                return 200, self.manager.update_settings(self._parse_json(body))
            return 405, {"error": "method not allowed", "code": "method_not_allowed"}

        # Models collection & actions
        if path == "/api/models" and method == "GET":
            return 200, {"models": self.manager.list_models()}

        if path == "/api/models/check-updates" and method == "POST":
            data = self._parse_json(body)
            remote_url = data.get("manifest_url")
            models = await self.manager.check_updates(remote_url)
            return 200, {"models": models}

        if path.startswith("/api/models/"):
            rest = path[len("/api/models/") :].strip("/")
            parts = rest.split("/")
            model_id = parts[0]
            action = parts[1] if len(parts) > 1 else ""

            if len(parts) == 1 and method == "GET":
                return 200, self.manager.get_model_info(model_id)
            if len(parts) == 1 and method == "DELETE":
                return 200, await self.manager.delete_model(model_id)
            if len(parts) == 2 and method == "POST":
                if action == "install":
                    ctype = headers.get("content-type", "").lower()
                    if "application/json" in ctype or not body:
                        data = self._parse_json(body)
                        info = await self.manager.install_model(
                            model_id, version_override=data.get("version")
                        )
                        return 200, info
                    filename = headers.get("x-filename") or (query.get("filename") or ["upload.tar.bz2"])[0]
                    version = headers.get("x-version") or (query.get("version") or [None])[0]
                    sha256 = headers.get("x-sha256") or (query.get("sha256") or [None])[0]
                    info = await self.manager.install_from_archive(
                        model_id,
                        body,
                        filename=filename,
                        version=version,
                        expected_sha256=sha256,
                    )
                    return 200, info
                if action == "update":
                    data = self._parse_json(body)
                    return 200, await self.manager.install_model(
                        model_id, version_override=data.get("version")
                    )
                if action == "load":
                    await self.manager.load_model(model_id)
                    return 200, self.manager.get_model_info(model_id)
                if action == "unload":
                    data = self._parse_json(body)
                    wait_sec = float(data.get("wait_timeout", 0.0))
                    await self.manager.unload_model(model_id, wait_timeout=max(0.0, min(30.0, wait_sec)))
                    return 200, self.manager.get_model_info(model_id)
                if action == "rollback":
                    return 200, await self.manager.rollback_model(model_id)
                if action == "restore-builtin":
                    return 200, await self.manager.restore_builtin(model_id)

        # Custom text wake words
        if path == "/api/wake-words":
            if method == "GET":
                return 200, {"wake_words": self.manager.list_wake_words()}
            if method == "POST":
                data = self._parse_json(body)
                item = self.manager.add_wake_word(
                    str(data.get("phrase", "")),
                    boosting_score=float(data.get("boosting_score", 1.5)),
                    trigger_threshold=(
                        float(data["trigger_threshold"])
                        if data.get("trigger_threshold") is not None
                        else None
                    ),
                )
                return 201, item
            return 405, {"error": "method not allowed", "code": "method_not_allowed"}

        if path.startswith("/api/wake-words/"):
            wake_id = path[len("/api/wake-words/") :].strip("/")
            if method == "PUT":
                data = self._parse_json(body)
                item = self.manager.update_wake_word(
                    wake_id,
                    boosting_score=(
                        float(data["boosting_score"])
                        if data.get("boosting_score") is not None
                        else None
                    ),
                    trigger_threshold=(
                        float(data["trigger_threshold"])
                        if data.get("trigger_threshold") is not None
                        else None
                    ),
                )
                return 200, item
            if method == "DELETE":
                self.manager.delete_wake_word(wake_id)
                return 200, {"deleted": wake_id}

        # Uploaded / online openWakeWord `.onnx` models
        if path == "/api/wake-models/online":
            if method == "GET":
                refresh = (query.get("refresh") or ["0"])[0] in ("1", "true", "yes")
                return 200, await self.manager.list_online_oww_models(refresh=refresh)
            return 405, {"error": "method not allowed", "code": "method_not_allowed"}

        if path == "/api/wake-models/install":
            if method == "POST":
                data = self._parse_json(body)
                item = await self.manager.install_online_oww_model(
                    slug=data.get("slug"),
                    filename=data.get("filename"),
                    download_url=data.get("download_url"),
                    display_name=data.get("display_name"),
                )
                return 201, item
            return 405, {"error": "method not allowed", "code": "method_not_allowed"}

        if path == "/api/wake-models":
            if method == "GET":
                return 200, {"wake_models": self.manager.list_oww_models()}
            if method == "POST":
                if len(body) > MAX_OWW_UPLOAD_BYTES:
                    return 413, {"error": "file too large", "code": "file_too_large"}
                filename = headers.get("x-filename") or (query.get("filename") or [""])[0]
                display_name = headers.get("x-display-name") or (query.get("display_name") or [None])[0]
                item = self.manager.upload_oww_model(filename, body, display_name=display_name)
                return 201, item
            return 405, {"error": "method not allowed", "code": "method_not_allowed"}

        if path.startswith("/api/wake-models/"):
            oww_id = path[len("/api/wake-models/") :].strip("/")
            if method == "DELETE":
                self.manager.delete_oww_model(oww_id)
                return 200, {"deleted": oww_id}

        # ASR hotwords
        if path == "/api/asr-hotwords":
            if method == "GET":
                return 200, self.manager.get_asr_hotwords()
            if method == "PUT":
                data = self._parse_json(body)
                return 200, self.manager.set_asr_hotwords(
                    user_hotwords=data.get("user_hotwords"),
                    skill_hotwords=data.get("skill_hotwords"),
                )
            return 405, {"error": "method not allowed", "code": "method_not_allowed"}

        return 404, {"error": f"not found: {method} {path}", "code": "not_found"}
