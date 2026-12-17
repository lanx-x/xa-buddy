#!/usr/bin/env python3
"""xa-buddy 真机语音端到端测试脚本（macOS）

使用 macOS 自带 `say -v "Tingting" "<唤醒词>"` 唤醒真实小米音箱，并依次验证：
  1.  简单技能回复（固定回复 / Echo）
  2.  文字播报（HTTP TTS）
  3.  出站 Webhook（含本机 mock 接收端）
  4.  语音播放媒体（模拟用户说出“本地播放天黑黑”/“打开电台”，不使用技能 HTTP 播放接口）
  5.  媒体持续播放（默认 15 秒）后被技能回复打断 → 从暂停位置自动续播，并继续播放一段时间供人工确认
  6.  媒体播放中语音暂停（music 技能说出“本地暂停”），再被其他技能（Webhook）回复打断 → 保持暂停，不自动续播
  7.  媒体播放中说出全局停止指令（“安静”）→ 终止播放且不续播
  8.  长文本播报中被语音指令打断 → 旧播报立即终止（旧播报请求被中止而非播完），只保留新回复
  9.  勿扰模式（DND）：主动播报被跳过，force 强制播报可通过
  10. 勿扰模式（DND）：语音技能回复仍可通过
  11. 勿扰策略关闭“中断后自动续播” → 打断后不自动恢复音乐
  12. 打断原厂播报：原厂回答较长问题时，语音执行技能指令，原厂播报立即停止
  13. 被原厂播报打断：音乐播放中询问原厂问题，原厂回答结束后音乐从原位置续播并继续播放一段时间
  14. 自定义唤醒词（通过 xa-voice 独立语音引擎 + xiaomi_aec_uplink）

运行前请确保：
  - Mac 音频输出到音箱附近可清晰听见的扬声器，音量足够让音箱拾音；
  - xa-server 正在运行（默认 http://127.0.0.1:37890），且目标音箱在线；
  - 内置 echo / webhook 技能处于 running 状态；
  - 如要测试音乐/中断场景，需安装并启用 music（或 radio）技能并配置至少一首可播放曲目；
  - 原厂交互测试（12、13）支持 cloud 模式，或 agent 模式且语音输入为 xiaomi_aivs_hook；
  - 每条本地技能回复都会校验本地播报请求/发送文本，并在 cloud 模式下轮询音箱播放状态，
    确认本地播报真实开始并完成，避免 cloud 模式下原厂抢答或尚未播完就误判通过；
  - 如要测试自定义唤醒词，需可用的 xa-voice 服务（默认 ws://xa-voice:37900/ws，可在 Web UI 中预先配置）。

脚本运行期间会临时修改 echo/webhook 技能配置、DND 策略、语音引擎与语音输入方案，
结束时（包括 Ctrl-C / 失败退出）会恢复原配置，并停止所有播放。

常用环境变量：
  E2E_WAKE_DELAY           唤醒词说完后到说指令的间隔秒数（默认 1.8）
  E2E_REPLY_TIMEOUT        单次语音指令等待响应的超时秒数（默认 20）
  E2E_VOICE_RETRIES        语音指令未识别/不符时的重试次数（默认 1）
  E2E_ANNOUNCE_PAUSE       播报测试说明后的停顿秒数（默认 0.6）
  E2E_CUSTOM_CMD_DELAY     自定义唤醒词检测后到说指令的间隔秒数（默认 1.0）
  E2E_MEDIA_PLAYBACK_TIMEOUT 等待音箱报告 playing 的超时秒数（默认 20）
  E2E_MEDIA_MIN_PLAY_SECONDS 媒体测试必须持续播放的秒数（默认 15），用于验证续播位置
  E2E_MEDIA_RESUME_PLAY_SECONDS 续播后继续播放并持续校验 playing 的秒数（默认 10），供人工确认续播
  E2E_MEDIA_NO_RESUME_HOLD_SECONDS 预期不续播时保持非 playing 状态的校验秒数（默认 5）
  E2E_LONG_TTS_START_DELAY 启动长文本播报后到发出打断指令的延迟秒数（默认 1.5）
  E2E_INTERRUPT_REPLY_TIMEOUT 打断后等待新回复的超时秒数（默认 20）
  E2E_FACTORY_SPEECH_DELAY 原厂对话开始后到发出打断指令的延迟秒数（默认 2）
  E2E_FACTORY_REPLY_TIMEOUT 等待原厂对话结束的超时秒数（默认 30）
  E2E_FACTORY_RESUME_TIMEOUT 原厂对话结束后等待媒体续播的超时秒数（默认 30）
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import re
import shutil
import signal
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

E2E_ECHO_KEYWORD = "固定回复测试"
E2E_ECHO_REPLY = "固定回复测试成功"
E2E_ECHO_RULE_ID = "e2e-echo-rule"
E2E_WEBHOOK_KEYWORD = "网络消息测试"
E2E_WEBHOOK_REPLY = "网络消息测试成功"
E2E_WEBHOOK_RULE_ID = "e2e-webhook-rule"
LONG_TTS_TEXT = (
    "这是一段用于验证长文本播报被语音指令打断的测试内容，音箱会持续朗读这些文字较长时间。"
    "如果在朗读过程中出现新的唤醒指令，旧的长文本播报应当立即终止，而不应该继续播放，"
    "也不应该在之后自动恢复。为了确认测试验证的是真正的打断，而不是等待整段文字播放结束，"
    "这段文字需要持续朗读几十秒以上，感谢您的收听。"
)


class E2EError(RuntimeError):
    pass


class WaitError(E2EError):
    pass


class ApiError(E2EError):
    pass


class DieError(E2EError):
    pass


_CLOCK_OFFSET_MS = 0


def now_ms() -> int:
    """Current time aligned to the xa-server clock after calibration."""
    return int(time.time() * 1000) + _CLOCK_OFFSET_MS


def host_now_ms() -> int:
    return int(time.time() * 1000)


def env_float(name: str, default: float) -> float:
    raw = os.environ.get(name)
    if raw is None or raw == "":
        return default
    try:
        return float(raw)
    except ValueError:
        return default


def env_int(name: str, default: int) -> int:
    raw = os.environ.get(name)
    if raw is None or raw == "":
        return default
    try:
        return int(raw)
    except ValueError:
        return default


def dig(data: Any, path: str) -> Any:
    cur = data
    for part in path.split("."):
        if cur is None:
            return None
        if isinstance(cur, list):
            try:
                cur = cur[int(part)]
            except (ValueError, IndexError):
                return None
        elif isinstance(cur, dict):
            cur = cur.get(part)
        else:
            return None
    return cur


def fmt_value(value: Any) -> str:
    if value is None:
        return ""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, str):
        return value
    return json.dumps(value, ensure_ascii=False)


def entry_blob(entry: Dict[str, Any]) -> str:
    # Search the whole structured record so assertions work with both legacy
    # plain-text skill lines and the refactored JSON log schema.
    return json.dumps(entry, ensure_ascii=False)


def resolve_error(error: Any, default: str) -> str:
    if callable(error):
        try:
            return str(error())
        except Exception:
            return default
    return str(error) if error else default


class SseStream:
    """Background subscriber for /api/v1/events with an in-memory event log."""

    def __init__(
        self,
        base_url: str,
        token: str,
        event_file: Optional[Path] = None,
        err_file: Optional[Path] = None,
    ) -> None:
        self.url = base_url.rstrip("/") + "/api/v1/events"
        self.token = token
        self.event_file = event_file
        self.err_file = err_file
        self.events: List[Tuple[str, Dict[str, Any]]] = []
        self._cond = threading.Condition()
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None
        self._resp: Any = None
        self.error: Optional[str] = None

    def start(self) -> None:
        self._thread = threading.Thread(target=self._run, name="xa-e2e-sse", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        headers = {"Accept": "text/event-stream", "Cache-Control": "no-cache"}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        req = urllib.request.Request(self.url, headers=headers)
        f = None
        try:
            if self.event_file is not None:
                f = open(self.event_file, "a", encoding="utf-8")
            resp = urllib.request.urlopen(req, timeout=60)
            self._resp = resp
            event_name: Optional[str] = None
            data_lines: List[str] = []
            for raw in resp:
                if self._stop.is_set():
                    break
                line = raw.decode("utf-8", "replace").rstrip("\r\n")
                if f is not None:
                    f.write(line + "\n")
                    f.flush()
                if line.startswith("event:"):
                    event_name = line[6:].strip()
                elif line.startswith("data:"):
                    data_lines.append(line[5:].strip())
                elif line == "":
                    if event_name and data_lines:
                        try:
                            data = json.loads("\n".join(data_lines))
                        except Exception:
                            data = None
                        if isinstance(data, dict):
                            with self._cond:
                                self.events.append((event_name, data))
                                self._cond.notify_all()
                    event_name = None
                    data_lines = []
        except Exception as exc:
            if not self._stop.is_set():
                self.error = str(exc)
                if self.err_file is not None:
                    try:
                        self.err_file.write_text(self.error + "\n", encoding="utf-8")
                    except Exception:
                        pass
        finally:
            if f is not None:
                try:
                    f.close()
                except Exception:
                    pass
            resp = self._resp
            self._resp = None
            if resp is not None:
                try:
                    resp.close()
                except Exception:
                    pass

    def alive(self) -> bool:
        return self._thread is not None and self._thread.is_alive()

    def mark(self) -> int:
        with self._cond:
            return len(self.events)

    def wait(
        self,
        mark: int,
        timeout: float,
        event_name: str,
        predicate: Callable[[Dict[str, Any]], bool],
    ) -> Dict[str, Any]:
        deadline = time.time() + timeout
        last_err: Optional[str] = None
        with self._cond:
            while True:
                for ev, data in self.events[mark:]:
                    if ev != event_name:
                        continue
                    try:
                        if predicate(data):
                            return data
                    except Exception as exc:
                        last_err = str(exc)
                remaining = deadline - time.time()
                if remaining <= 0:
                    raise WaitError(
                        f"[sse-wait] 超时 {timeout:g}s event={event_name} err={last_err}"
                    )
                self._cond.wait(min(remaining, 0.2))

    def stop(self) -> None:
        self._stop.set()
        with self._cond:
            self._cond.notify_all()
        resp = self._resp
        if resp is not None:
            try:
                resp.close()
            except Exception:
                pass
        if self._thread is not None:
            self._thread.join(timeout=1.0)


class _MockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args: Any) -> None:
        pass

    def _handle(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8", "replace") if length else ""
        rec = {
            "method": self.command,
            "path": self.path,
            "body": body,
            "ts_ms": now_ms(),
        }
        self.server.mock_app.record(rec)  # type: ignore[attr-defined]
        data = self.server.mock_app.reply.encode("utf-8")  # type: ignore[attr-defined]
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_POST = _handle
    do_GET = _handle


class _MockServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True

    def server_bind(self) -> None:
        # Skip HTTPServer's socket.getfqdn() DNS lookups which may block.
        socketserver.TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = str(host)
        self.server_port = port


class MockWebhook:
    def __init__(self, reply: str) -> None:
        self.reply = reply
        self.records: List[Dict[str, Any]] = []
        self._lock = threading.Lock()
        self.server: Optional[_MockServer] = None
        self.thread: Optional[threading.Thread] = None
        self.port: Optional[int] = None

    def record(self, rec: Dict[str, Any]) -> None:
        with self._lock:
            self.records.append(rec)

    def clear(self) -> None:
        with self._lock:
            self.records.clear()

    def snapshot(self) -> List[Dict[str, Any]]:
        with self._lock:
            return list(self.records)

    def start(self) -> int:
        self.server = _MockServer(("0.0.0.0", 0), _MockHandler)
        self.server.mock_app = self  # type: ignore[attr-defined]
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(
            target=self.server.serve_forever, name="xa-e2e-mock", daemon=True
        )
        self.thread.start()
        return self.port

    def stop(self) -> None:
        server = self.server
        self.server = None
        if server is not None:
            try:
                server.shutdown()
            except Exception:
                pass
            try:
                server.server_close()
            except Exception:
                pass
        if self.thread is not None:
            self.thread.join(timeout=1.0)
            self.thread = None


class PlaybackWatcher:
    """Poll speaker playback status from the test side (cloud mode has no push
    telemetry for factory audio, but GetStatus polling reflects actual playback)."""

    def __init__(self, app: "VoiceE2E", interval: float = 0.1) -> None:
        self.app = app
        self.interval = interval
        self.samples: List[Tuple[int, str]] = []
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None

    def start(self) -> None:
        self._thread = threading.Thread(
            target=self._run, name="xa-e2e-playback-watch", daemon=True
        )
        self._thread.start()

    def _run(self) -> None:
        while not self._stop.is_set():
            try:
                status = self.app.refresh_playback_status()
            except Exception:
                status = ""
            observed = now_ms()
            with self._lock:
                self.samples.append((observed, status))
            self._stop.wait(self.interval)

    def snapshot(self) -> List[Tuple[int, str]]:
        with self._lock:
            return list(self.samples)

    def stop(self) -> List[Tuple[int, str]]:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=1.0)
            self._thread = None
        return self.snapshot()


class VoiceE2E:
    def __init__(self, args: argparse.Namespace) -> None:
        self.base_url = args.server.rstrip("/")
        self.admin_token = args.token or ""
        self.requested_device = args.device or ""
        self.wake_word = args.wake_word
        self.say_voice = args.voice
        self.say_rate = args.rate or ""
        self.custom_wake_word = args.custom_wake_word
        self.music_query = args.music_query
        self.factory_query = args.factory_query
        self.factory_long_query = args.factory_long_query
        self.mock_host = args.mock_host or ""
        self.skip_custom_wake = bool(args.skip_custom_wake)
        self.skip_music = bool(args.skip_music)
        self.skip_factory = bool(args.skip_factory)
        self.dry_run = bool(args.dry_run)
        self.keep_artifacts = bool(args.keep_artifacts)

        self.wake_delay = env_float("E2E_WAKE_DELAY", 1.8)
        self.reply_timeout = env_float("E2E_REPLY_TIMEOUT", 20.0)
        self.voice_retries = env_int("E2E_VOICE_RETRIES", 1)
        self.announce_pause = env_float("E2E_ANNOUNCE_PAUSE", 0.6)
        self.custom_cmd_delay = env_float("E2E_CUSTOM_CMD_DELAY", 1.0)
        self.media_playback_timeout = env_float("E2E_MEDIA_PLAYBACK_TIMEOUT", 20.0)
        self.media_resume_timeout = env_float("E2E_MEDIA_RESUME_TIMEOUT", 18.0)
        self.media_min_play_seconds = env_float("E2E_MEDIA_MIN_PLAY_SECONDS", 15.0)
        self.media_resume_play_seconds = env_float("E2E_MEDIA_RESUME_PLAY_SECONDS", 10.0)
        self.media_no_resume_hold_seconds = env_float("E2E_MEDIA_NO_RESUME_HOLD_SECONDS", 5.0)
        self.long_tts_start_delay = env_float("E2E_LONG_TTS_START_DELAY", 1.5)
        self.interrupt_reply_timeout = env_float("E2E_INTERRUPT_REPLY_TIMEOUT", 20.0)
        self.factory_speech_delay = env_float("E2E_FACTORY_SPEECH_DELAY", 2.0)
        self.factory_reply_timeout = env_float("E2E_FACTORY_REPLY_TIMEOUT", 30.0)
        self.factory_resume_timeout = env_float("E2E_FACTORY_RESUME_TIMEOUT", 30.0)

        self.passed = 0
        self.failed = 0
        self.skipped = 0
        self.results: List[Tuple[str, str, str]] = []
        self.test_name = ""
        self.last_voice_event: Optional[Dict[str, Any]] = None

        self.health_ok = False
        self.modified_echo = False
        self.modified_webhook = False
        self.modified_dnd = False
        self.modified_voice = False
        self.modified_provider = False
        self.device_id = ""
        self.device_json: Dict[str, Any] = {}
        self.orig_provider = ""
        self.deploy_json: Dict[str, Any] = {}
        self.has_music = False
        self.has_radio = False

        self.media_skill = ""
        self.media_item_path: Optional[Path] = None
        self.media_skip_reason = ""
        self.media_title = ""
        self.media_session_id = ""
        self._playback_watcher: Optional[PlaybackWatcher] = None

        self.echo_backup: Optional[Dict[str, Any]] = None
        self.webhook_backup: Optional[Dict[str, Any]] = None
        self.dnd_backup: Optional[Dict[str, Any]] = None
        self.voice_backup: Optional[Dict[str, Any]] = None

        self.webhook_host = ""
        self.mock: Optional[MockWebhook] = None
        self.mock_port: Optional[int] = None
        self.sse: Optional[SseStream] = None

        self._cleaned = False
        self.tmp_dir = Path(
            tempfile.mkdtemp(prefix="xa-e2e.", dir=os.environ.get("TMPDIR") or None)
        )
        (self.tmp_dir / "backups").mkdir(parents=True, exist_ok=True)
        self.sse_file = self.tmp_dir / "sse.log"
        self.sse_err = self.tmp_dir / "sse.err"
        self.echo_backup_file = self.tmp_dir / "backups" / "echo.json"
        self.webhook_backup_file = self.tmp_dir / "backups" / "webhook.json"
        self.dnd_backup_file = self.tmp_dir / "backups" / "dnd.json"
        self.voice_backup_file = self.tmp_dir / "backups" / "voice_engine.json"

    # ------------------------------------------------------------------
    # HTTP / API helpers
    # ------------------------------------------------------------------
    def _headers(self) -> Dict[str, str]:
        h = {"Content-Type": "application/json"}
        if self.admin_token:
            h["Authorization"] = f"Bearer {self.admin_token}"
        return h

    def raw_request(
        self,
        method: str,
        path: str,
        body: Any = None,
        timeout: float = 180.0,
    ) -> Tuple[int, str]:
        data: Optional[bytes] = None
        if body is not None:
            if isinstance(body, (dict, list)):
                data = json.dumps(body, ensure_ascii=False).encode("utf-8")
            elif isinstance(body, str):
                data = body.encode("utf-8")
            else:
                data = body
        req = urllib.request.Request(
            self.base_url + path, data=data, method=method, headers=self._headers()
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.status, resp.read().decode("utf-8", "replace")
        except urllib.error.HTTPError as err:
            return err.code, err.read().decode("utf-8", "replace")

    def api(
        self,
        method: str,
        path: str,
        body: Any = None,
        timeout: float = 180.0,
    ) -> Any:
        status, raw = self.raw_request(method, path, body, timeout)
        if status >= 400:
            raise ApiError(f"HTTP {status} {method} {path}: {raw[:600]}")
        if not raw.strip():
            return {}
        try:
            return json.loads(raw)
        except Exception as err:
            raise ApiError(f"invalid JSON from {method} {path}: {err}: {raw[:300]}")

    def find_device(self, devices: Any) -> Dict[str, Any]:
        if isinstance(devices, list):
            for item in devices:
                if isinstance(item, dict) and item.get("device_id") == self.device_id:
                    return item
        return {}

    def queue_device(self, snapshot: Dict[str, Any]) -> Dict[str, Any]:
        for item in snapshot.get("devices") or []:
            if isinstance(item, dict) and item.get("device_id") == self.device_id:
                return item
        return {}

    def dev_get(self, path: str) -> Any:
        try:
            devices = self.api("GET", "/api/v1/devices")
        except Exception:
            return None
        return dig(self.find_device(devices), path)

    def dev_fmt(self, path: str) -> str:
        value = self.dev_get(path)
        if value is None:
            return ""
        return fmt_value(value)

    def wait_device(
        self,
        timeout: float,
        predicate: Callable[[Dict[str, Any]], bool],
        error: Any = None,
    ) -> Dict[str, Any]:
        return self.http_wait(
            "/api/v1/devices",
            timeout,
            lambda devices: predicate(self.find_device(devices)),
            error=error,
        )

    def wait_queue(
        self,
        timeout: float,
        predicate: Callable[[Dict[str, Any]], bool],
        error: Any = None,
    ) -> Dict[str, Any]:
        return self.http_wait(
            "/api/v1/system/queue", timeout, predicate, error=error
        )

    def http_wait(
        self,
        path: str,
        timeout: float,
        predicate: Callable[[Any], bool],
        error: Any = None,
    ) -> Any:
        deadline = time.time() + timeout
        last: Any = None
        while True:
            try:
                data = self.api("GET", path)
                last = data
                try:
                    if predicate(data):
                        return data
                except Exception as err:
                    last = f"expr error: {err}"
            except Exception as err:
                last = str(err)
            if time.time() >= deadline:
                detail = resolve_error(error, f"[http-wait] 超时 {timeout:g}s {path}")
                raise WaitError(f"{detail}（last={str(last)[:700]}）")
            time.sleep(0.25)

    def http_hold(
        self,
        path: str,
        duration: float,
        predicate: Callable[[Any], bool],
        error: Any = None,
    ) -> Any:
        deadline = time.time() + duration
        last_data: Any = None
        last_err: Optional[str] = None
        while True:
            try:
                data = self.api("GET", path)
            except Exception as err:
                last_data = None
                last_err = str(err)
            else:
                last_data = data
                try:
                    ok = predicate(data)
                except Exception as err:
                    raise WaitError(f"[http-hold] 表达式执行失败: {err}")
                if not ok:
                    detail = resolve_error(error, f"[http-hold] 条件中断 {path}")
                    raise WaitError(f"{detail}（last={str(data)[:700]}）")
            if time.time() >= deadline:
                if last_data is None:
                    raise WaitError(f"[http-hold] 请求失败 {path}: {last_err}")
                return last_data
            time.sleep(0.25)

    # ------------------------------------------------------------------
    # Log queries
    # ------------------------------------------------------------------
    def server_logs(
        self, params: Optional[Dict[str, str]] = None, since_ms: int = 0
    ) -> List[Dict[str, Any]]:
        path = "/api/v1/logs?tail=2000"
        if params:
            path += "&" + urllib.parse.urlencode(params)
        data = self.api("GET", path)
        logs = data.get("logs") or []
        effective_since = max(0, since_ms - 250) if since_ms else 0
        return [
            entry
            for entry in logs
            if isinstance(entry, dict)
            and int(entry.get("ts_ms") or 0) >= effective_since
        ]

    def server_log_wait(
        self,
        params: Dict[str, str],
        since_ms: int,
        timeout: float,
        predicate: Optional[Callable[[Dict[str, Any]], bool]] = None,
        error: Any = None,
    ) -> List[Dict[str, Any]]:
        deadline = time.time() + timeout
        last_err: Optional[str] = None
        while True:
            try:
                entries = self.server_logs(params, since_ms)
                matches: List[Dict[str, Any]] = []
                for entry in entries:
                    try:
                        if predicate is None or predicate(entry):
                            matches.append(entry)
                    except Exception as err:
                        last_err = str(err)
                if matches:
                    return matches
            except Exception as err:
                last_err = str(err)
            if time.time() >= deadline:
                detail = resolve_error(
                    error,
                    f"[server-log-wait] 超时 {timeout:g}s query="
                    f"{urllib.parse.urlencode(params or {})} since={since_ms}",
                )
                if last_err:
                    detail += f"（{last_err}）"
                raise WaitError(detail)
            time.sleep(0.25)

    def _logs_poll(
        self,
        skill: str,
        since_ms: int,
        timeout: float,
        matcher: Callable[[Dict[str, Any]], bool],
    ) -> List[Dict[str, Any]]:
        safe_skill = urllib.parse.quote(skill, safe="")
        deadline = time.time() + timeout
        while True:
            try:
                data = self.api("GET", f"/api/v1/skills/{safe_skill}/logs?tail=500")
                effective_since = max(0, since_ms - 250) if since_ms else 0
                matches = [
                    entry
                    for entry in (data.get("logs") or [])
                    if isinstance(entry, dict)
                    and int(entry.get("ts_ms") or 0) >= effective_since
                    and matcher(entry)
                ]
                if matches:
                    return matches
            except Exception:
                pass
            if time.time() >= deadline:
                return []
            time.sleep(0.25)

    def logs_has(
        self, skill: str, since_ms: int, needle: str, timeout: float = 0.0
    ) -> List[Dict[str, Any]]:
        return self._logs_poll(
            skill, since_ms, timeout, lambda entry: needle in entry_blob(entry)
        )

    def logs_match(
        self, skill: str, since_ms: int, pattern: str, timeout: float = 0.0
    ) -> List[Dict[str, Any]]:
        rx = re.compile(pattern)
        return self._logs_poll(
            skill, since_ms, timeout, lambda entry: rx.search(entry_blob(entry)) is not None
        )

    # ------------------------------------------------------------------
    # Config snapshots / mutations
    # ------------------------------------------------------------------
    def echo_sanitize(self) -> Dict[str, Any]:
        cfg = self.api("GET", "/api/v1/skills/echo/config")
        items = cfg.get("items") or []
        kept = [i for i in items if not str(i.get("id", "")).startswith("e2e-")]
        if len(kept) != len(items):
            cfg["items"] = kept
            cfg = self.api("PUT", "/api/v1/skills/echo/config", cfg)
        return cfg

    def echo_add_rule(self, keyword: str, reply: str, rule_id: str) -> Dict[str, Any]:
        cfg = self.api("GET", "/api/v1/skills/echo/config")
        items = [i for i in (cfg.get("items") or []) if i.get("id") != rule_id]
        items.append(
            {
                "id": rule_id,
                "name": "E2E 固定回复测试",
                "keywords": [keyword],
                "reply": reply,
                "enabled": True,
            }
        )
        cfg["items"] = items
        return self.api("PUT", "/api/v1/skills/echo/config", cfg)

    def webhook_sanitize(self) -> Dict[str, Any]:
        cfg = self.api("GET", "/api/v1/skills/webhook/config")
        rules = cfg.get("rules") or []
        kept = [r for r in rules if not str(r.get("id", "")).startswith("e2e-")]
        if len(kept) != len(rules):
            cfg["rules"] = kept
            cfg = self.api("PUT", "/api/v1/skills/webhook/config", cfg)
        return cfg

    def webhook_set_rule(self, url: str, keyword: str, rule_id: str) -> Dict[str, Any]:
        cfg = self.api("GET", "/api/v1/skills/webhook/config")
        rules = [r for r in (cfg.get("rules") or []) if r.get("id") != rule_id]
        rules.append(
            {
                "id": rule_id,
                "name": "E2E Webhook 测试",
                "keywords": [keyword],
                "regex": [],
                "method": "POST",
                "url": url,
                "body_template": '{"text":"{{text}}","device_id":"{{device_id}}","dialog_id":"{{dialog_id}}"}',
                "headers": {},
                "timeout_ms": 5000,
                "fallback_reply": "",
                "ignore_response": False,
            }
        )
        cfg["rules"] = rules
        return self.api("PUT", "/api/v1/skills/webhook/config", cfg)

    def dnd_apply(
        self,
        orig: Dict[str, Any],
        enabled: bool,
        all_day: bool,
        resume: bool,
    ) -> Dict[str, Any]:
        if all_day:
            schedule = {
                str(d): {"enabled": True, "start_time": "00:00", "end_time": "00:00"}
                for d in range(1, 8)
            }
            start = end = "00:00"
        else:
            schedule = orig.get("schedule") or {}
            start = orig.get("start_time", "23:00")
            end = orig.get("end_time", "07:30")
        policy = {
            "enabled": enabled,
            "start_time": start,
            "end_time": end,
            "schedule": schedule,
            "resume_music_after_interrupt": resume,
        }
        return self.api("PUT", "/api/v1/system/dnd", policy)

    def voice_engine_merge(
        self, snapshot: Dict[str, Any], wake_word: str
    ) -> Dict[str, Any]:
        settings = snapshot.get("settings", snapshot) if isinstance(snapshot, dict) else {}
        settings = json.loads(json.dumps(settings))
        settings["enabled"] = True
        settings["wake_mode"] = "custom"
        words = list(settings.get("global_wake_words") or [])
        if wake_word not in words:
            words.append(wake_word)
        settings["global_wake_words"] = words
        if not str(settings.get("url") or "").strip():
            settings["url"] = "ws://127.0.0.1:37900/ws"
        return self.api("PUT", "/api/v1/system/voice-engine", settings)

    def voice_engine_restore(self, snapshot: Dict[str, Any]) -> Dict[str, Any]:
        settings = snapshot.get("settings", snapshot) if isinstance(snapshot, dict) else {}
        settings = json.loads(json.dumps(settings))
        return self.api("PUT", "/api/v1/system/voice-engine", settings)

    # ------------------------------------------------------------------
    # Media picking / voice
    # ------------------------------------------------------------------
    def say_text(self, text: str) -> None:
        cmd = ["say", "-v", self.say_voice]
        if self.say_rate:
            cmd += ["-r", str(self.say_rate)]
        cmd.append(text)
        try:
            subprocess.run(cmd, check=False)
        except Exception as exc:
            print(f"  [warn] say 执行失败: {exc}", file=sys.stderr)

    def test_result(self, status: str, detail: str) -> None:
        self.results.append((status, self.test_name, detail))

    def pass_test(self, detail: str) -> None:
        self.passed += 1
        self.test_result("PASS", detail)
        print(f"  [PASS] {self.test_name}: {detail}")

    def fail_test(self, detail: str) -> None:
        self.failed += 1
        self.test_result("FAIL", detail)
        print(f"  [FAIL] {self.test_name}: {detail}", file=sys.stderr)

    def skip_test(self, detail: str) -> None:
        self.skipped += 1
        self.test_result("SKIP", detail)
        print(f"  [SKIP] {self.test_name}: {detail}")

    def announce_test(self, label: str, title: str, expect: str) -> None:
        self.test_name = title
        self.quiet_speaker()
        line = f"{label}，{title}。预期：{expect}。"
        print()
        print(f"=== {label}：{title} ===")
        print(f"    预期：{expect}")
        self.say_text(line)
        time.sleep(self.announce_pause)

    def wait_activity_idle(self, timeout: float = 10.0) -> None:
        try:
            self.wait_device(timeout, lambda dev: dev.get("activity") is None)
        except WaitError:
            pass
        try:
            self.wait_queue(
                timeout,
                lambda q: not self.queue_device(q).get("active")
                and int(self.queue_device(q).get("pending_count") or 0) == 0,
            )
        except WaitError:
            pass

    def calibrate_clock(self) -> None:
        """Align host(script) timestamps with xa-server log timestamps (useful when
        xa-server runs in Docker with slight clock skew)."""
        global _CLOCK_OFFSET_MS
        offsets: List[int] = []
        for _ in range(3):
            before = host_now_ms()
            try:
                resp = self.api(
                    "POST",
                    "/api/v1/voice/inject",
                    {"device_id": self.device_id, "text": "安静"},
                    timeout=30,
                )
            except Exception:
                continue
            after = host_now_ms()
            dialog_id = str((resp or {}).get("dialog_id") or "")
            if not dialog_id:
                continue
            server_ts = 0
            deadline = time.time() + 3.0
            while time.time() < deadline:
                try:
                    entries = self.api(
                        "GET",
                        "/api/v1/logs?"
                        + urllib.parse.urlencode(
                            {"tail": "50", "dialog_id": dialog_id}
                        ),
                    ).get("logs") or []
                except Exception:
                    entries = []
                for entry in entries:
                    if isinstance(entry, dict) and entry.get("event") in (
                        "dialog.started",
                        "dialog.stopped",
                    ):
                        server_ts = int(entry.get("ts_ms") or 0)
                        break
                if server_ts:
                    break
                time.sleep(0.05)
            if server_ts:
                offsets.append(server_ts - ((before + after) // 2))
            time.sleep(0.2)
        if offsets:
            offsets.sort()
            _CLOCK_OFFSET_MS = offsets[len(offsets) // 2]
            print(f"    [info] 服务端时钟偏移校准：{_CLOCK_OFFSET_MS:+d}ms")

    def inject_quiet(self) -> None:
        try:
            self.api(
                "POST",
                "/api/v1/voice/inject",
                {"device_id": self.device_id, "text": "安静"},
                timeout=30,
            )
        except Exception:
            pass

    def quiet_speaker(self) -> None:
        self.inject_quiet()
        time.sleep(0.4)
        try:
            self.wait_device(
                10.0,
                lambda dev: dev.get("activity") is None
                and dev.get("active_media") is None
                and dev.get("playback_status") != "playing",
            )
        except WaitError:
            pass
        try:
            self.wait_queue(
                10.0,
                lambda q: not self.queue_device(q).get("active")
                and int(self.queue_device(q).get("pending_count") or 0) == 0,
            )
        except WaitError:
            pass
        time.sleep(0.3)

    def stop_all_playback(self) -> None:
        self.quiet_speaker()

    def last_event_str(self) -> str:
        if self.last_voice_event is None:
            return "无"
        return json.dumps(self.last_voice_event, ensure_ascii=False)

    def voice_say_expect(
        self,
        cmd: str,
        predicate: Callable[[Dict[str, Any]], bool],
        skip_idle: bool = False,
        timeout: Optional[float] = None,
        attempts: Optional[int] = None,
    ) -> Optional[Dict[str, Any]]:
        if timeout is None:
            timeout = self.reply_timeout
        if attempts is None:
            attempts = self.voice_retries + 1
        self.last_voice_event = None
        for attempt in range(1, attempts + 1):
            if not skip_idle:
                self.wait_activity_idle(10.0)
                time.sleep(0.2)
            assert self.sse is not None
            mark = self.sse.mark()
            self.say_text(self.wake_word)
            time.sleep(self.wake_delay)
            self.say_text(cmd)
            ev: Optional[Dict[str, Any]] = None
            try:
                ev = self.sse.wait(
                    mark,
                    timeout,
                    "voice_activity",
                    lambda e: e.get("device_id") == self.device_id,
                )
            except WaitError:
                ev = None
            if ev is not None:
                self.last_voice_event = ev
                try:
                    if predicate(ev):
                        return ev
                except Exception:
                    pass
                print(
                    f"  [warn] 第 {attempt}/{attempts} 次语音响应不符合预期: "
                    f"{json.dumps(ev, ensure_ascii=False)}",
                    file=sys.stderr,
                )
            else:
                print(
                    f"  [warn] 第 {attempt}/{attempts} 次未检测到语音指令响应（唤醒词或识别未命中）",
                    file=sys.stderr,
                )
            time.sleep(0.5)
        return None

    def media_available(self) -> bool:
        return bool(self.media_skill)

    def media_voice_command(self) -> str:
        if self.media_skill == "music":
            # Avoid the bare "本地播放音乐" command: it may pick arbitrary/unplayable
            # entries from the library. Always include a concrete search query.
            query = self.music_query or "天黑黑"
            return f"本地播放{query}"
        if self.media_skill == "radio":
            return "打开电台"
        return ""

    def media_start(self) -> None:
        if not self.media_available():
            raise WaitError("未检测到可用的媒体技能")
        cmd = self.media_voice_command()
        if self.media_skill == "music":
            def pred(e: Dict[str, Any]) -> bool:
                return (
                    e.get("matched_skill") == "music"
                    and e.get("handled") is True
                    and e.get("failed") is False
                )
        else:
            def pred(e: Dict[str, Any]) -> bool:
                return (
                    e.get("matched_skill") == "radio"
                    and e.get("handled") is True
                    and e.get("failed") is False
                )
        print(f"  语音媒体指令：{cmd}")
        mark = now_ms()
        if self.voice_say_expect(cmd, pred) is None:
            raise WaitError(
                f"语音启动媒体失败（指令：{cmd}，最后事件：{self.last_event_str()}）"
            )
        self.wait_device(
            15.0,
            lambda dev: (dev.get("active_media") or {}).get("state") == "playing"
            and (dev.get("active_media") or {}).get("owner_id") == self.media_skill,
            error=lambda: f"语音启动后媒体未进入 playing（active_media={self.dev_fmt('active_media')}）",
        )
        ack_logs = self.server_log_wait(
            {"event": "media.ack", "skill_id": self.media_skill},
            mark,
            10.0,
            predicate=lambda e: e.get("backend") == self.device_mode()
            and bool(e.get("playback_id"))
            and bool(e.get("media_session_id")),
            error=f"未在日志中确认媒体播放请求（media.ack，skill={self.media_skill}）",
        )
        ack = ack_logs[-1]
        self.media_session_id = str(ack.get("media_session_id") or "")
        playback_id = str(ack.get("playback_id") or "")
        confirm_timeout = self.media_playback_timeout + (12.0 if self.is_cloud() else 5.0)
        self.server_log_wait(
            {"event": "media.started", "playback_id": playback_id},
            mark,
            confirm_timeout,
            predicate=lambda e: e.get("backend") == self.device_mode(),
            error=lambda: (
                f"音箱未确认媒体开始播放（media.started，playback_id={playback_id}，"
                f"active_media={self.dev_fmt('active_media')}）"
            ),
        )
        self.wait_device(
            10.0,
            lambda dev: dev.get("playback_status") == "playing",
            error=lambda: f"媒体已确认开始但设备摘要未报告 playing（playback_status={self.dev_fmt('playback_status')}）",
        )
        self.media_title = self.dev_fmt("active_media.title")

    def ensure_media_playing(self) -> None:
        if not self.media_available():
            raise WaitError("未检测到可用的媒体技能")
        state = self.dev_fmt("active_media.state")
        owner = self.dev_fmt("active_media.owner_id")
        if state == "playing" and owner == self.media_skill:
            if not self.media_session_id:
                try:
                    entries = self.server_logs(
                        {"event": "media.started", "skill_id": self.media_skill}
                    )
                    if entries:
                        self.media_session_id = str(
                            entries[-1].get("media_session_id") or ""
                        )
                except Exception:
                    pass
            return
        self.media_start()

    def media_wait_playing_for(self, seconds: Optional[float] = None) -> None:
        if seconds is None:
            seconds = self.media_min_play_seconds
        self.http_hold(
            "/api/v1/devices",
            seconds,
            lambda devices: (
                (self.find_device(devices).get("active_media") or {}).get("state")
                == "playing"
                and (self.find_device(devices).get("active_media") or {}).get("owner_id")
                == self.media_skill
            ),
            error=f"媒体未能在 {seconds:g} 秒内持续保持播放",
        )

    def wait_resumed_playing(self) -> None:
        self.wait_device(
            self.media_playback_timeout,
            lambda dev: (dev.get("active_media") or {}).get("state") == "playing"
            and (dev.get("active_media") or {}).get("owner_id") == self.media_skill
            and dev.get("playback_status") == "playing",
            error=lambda: (
                f"续播后音箱未恢复 playing（active_media={self.dev_fmt('active_media')}，"
                f"playback_status={self.dev_fmt('playback_status')}）"
            ),
        )

    def no_resume_requested_since(self, mark_ms: int) -> bool:
        try:
            entries = self.server_logs(
                {"event": "media.resume.requested", "skill_id": self.media_skill},
                mark_ms,
            )
            return len(entries) == 0
        except Exception:
            return False

    def log_seek_ms(self, logs: List[Dict[str, Any]]) -> str:
        if not logs:
            return ""
        raw = dig(logs[0], "fields.seek_ms")
        if raw is None:
            return ""
        text = str(raw)
        m = re.search(r"Some\((\d+)\)", text)
        if m:
            return m.group(1)
        if re.fullmatch(r"\d+", text):
            return text
        return ""

    def factory_supported(self) -> bool:
        if self.is_cloud():
            return True
        if self.device_json.get("mode") != "agent":
            return False
        provider = self.dev_fmt("input_provider_active")
        return provider == "xiaomi_aivs_hook"

    def device_mode(self) -> str:
        return str(self.device_json.get("mode") or "")

    def is_cloud(self) -> bool:
        return self.device_mode() == "cloud"

    def refresh_playback_status(self) -> str:
        if self.is_cloud():
            # Cloud MiNA has no push telemetry for externally-started factory audio;
            # force a fresh status poll before reading the device summary.
            try:
                self.api(
                    "POST",
                    f"/api/v1/devices/{self.device_id}/control",
                    {"action": "get_status"},
                    timeout=15,
                )
            except Exception:
                pass
        return self.dev_fmt("playback_status")

    def start_playback_watch(self) -> Optional[PlaybackWatcher]:
        self.stop_playback_watch()
        if not self.is_cloud():
            return None
        watcher = PlaybackWatcher(self)
        watcher.start()
        self._playback_watcher = watcher
        return watcher

    def stop_playback_watch(self) -> None:
        watcher = self._playback_watcher
        self._playback_watcher = None
        if watcher is not None:
            try:
                watcher.stop()
            except Exception:
                pass

    def wait_playback_status(
        self, expected: str, timeout: float, error: Optional[str] = None
    ) -> str:
        deadline = time.time() + timeout
        last = ""
        while True:
            last = self.refresh_playback_status()
            if last == expected:
                return last
            if time.time() >= deadline:
                raise WaitError(
                    f"{error or f'等待音箱播放状态 {expected} 超时'}"
                    f"（当前 playback_status={last or '未知'}）"
                )
            time.sleep(0.3)

    def assert_playback_not_playing_for(self, seconds: float, error: str) -> None:
        deadline = time.time() + seconds
        while True:
            status = self.refresh_playback_status()
            if status == "playing":
                raise WaitError(f"{error}（当前 playback_status=playing）")
            if time.time() >= deadline:
                return
            time.sleep(0.25)

    def assert_local_tts_played(
        self,
        dialog_id: str,
        expected_text: str,
        since_ms: int,
        timeout: float = 15.0,
        watcher: Optional[PlaybackWatcher] = None,
        allow_previous_audio: bool = False,
    ) -> Dict[str, Any]:
        """Confirm the expected local TTS was requested/sent, actually played on
        the speaker, and finished without being replaced by factory audio."""
        mode = self.device_mode()
        chars = len([c for c in expected_text if not c.isspace()])
        min_play_ms = max(400, chars * 80)
        max_play_ms = max(5000, chars * 600 + 3000)
        req_params: Dict[str, str] = {"event": "tts.requested", "device_id": self.device_id}
        if dialog_id:
            req_params["dialog_id"] = dialog_id
        req_entries = self.server_log_wait(
            req_params,
            since_ms,
            timeout,
            predicate=lambda e: e.get("backend") == mode,
            error=(
                f"未检测到本地技能的文字播报请求（来源应为 {mode}，"
                f"dialog_id={dialog_id or '-'}）"
            ),
        )
        req = req_entries[-1]
        req_ts = int(req.get("ts_ms") or 0)
        if mode == "agent":
            # Agent backend only ACKs Speak after waiting for native TTS playback
            # to finish; tie the reply text to the skill response for this dialog.
            if dialog_id:
                self.server_log_wait(
                    {"event": "skill.responded", "dialog_id": dialog_id},
                    since_ms,
                    timeout,
                    predicate=lambda e: e.get("backend") == mode
                    and (e.get("fields") or {}).get("reply") == expected_text,
                    error=(
                        f"技能回复文本与预期不符（dialog_id={dialog_id}，"
                        f"预期文本：{expected_text}）"
                    ),
                )
            ack_entries = self.server_log_wait(
                {**req_params, "event": "tts.ack"},
                req_ts,
                timeout,
                predicate=lambda e: e.get("backend") == "agent",
                error="本地技能文字播报未确认完成（缺少 tts.ack）",
            )
            ack = ack_entries[-1]
            elapsed = max(0, int(ack.get("ts_ms") or 0) - req_ts)
            if elapsed < min_play_ms:
                raise WaitError(
                    f"本地播报耗时过短：{elapsed}ms < {min_play_ms}ms，"
                    "可能未实际播报"
                )
            return {
                "requested": req,
                "ack": ack,
                "elapsed_ms": elapsed,
                "mode": mode,
            }

        # ---- cloud mode ----
        # The local text sent through MiNA identifies the reply source; factory
        # answers are not sent by xa-server.
        cloud_params: Dict[str, str] = {
            "backend": "cloud",
            "device_id": self.device_id,
        }
        if dialog_id:
            cloud_params["dialog_id"] = dialog_id
        send_entries = self.server_log_wait(
            cloud_params,
            since_ms,
            timeout,
            predicate=lambda e: e.get("message")
            == "cloud backend sending speak via MiNA"
            and bool((e.get("fields") or {}).get("text"))
            and (
                (e.get("fields") or {}).get("text") == expected_text
                or expected_text.startswith(str((e.get("fields") or {}).get("text") or ""))
            ),
            error=(
                "未在云端发送日志中确认本地播报内容（预期文本："
                f"{expected_text}，dialog_id={dialog_id or '-'}）"
            ),
        )
        send_rec = send_entries[-1]
        send_ts = int(send_rec.get("ts_ms") or 0)
        if watcher is None:
            raise WaitError("cloud 模式缺少播放状态观察器，无法确认本地播报是否真实播放")

        deadline = time.time() + timeout
        while True:
            samples = watcher.snapshot()
            pre_playing = [
                ts
                for ts, st in samples
                if send_ts - 1000 <= ts <= send_ts and st == "playing"
            ]
            segments: List[Tuple[int, int]] = []
            run_start: Optional[int] = None
            for ts, st in samples:
                if st == "playing":
                    if run_start is None:
                        run_start = ts
                elif run_start is not None:
                    segments.append((run_start, ts))
                    run_start = None
            for seg_start, seg_end in segments:
                if seg_end <= send_ts:
                    continue
                if not allow_previous_audio:
                    # Require a fresh local playback run that started after the
                    # local TTS request; pre-existing factory audio must have ended.
                    if seg_start < send_ts - 100:
                        continue
                    duration = seg_end - seg_start
                else:
                    duration = seg_end - max(seg_start, send_ts)
                if duration < min_play_ms:
                    continue
                if duration > max_play_ms:
                    raise WaitError(
                        f"本地播报持续 {duration}ms 超出预期上限 {max_play_ms}ms，"
                        "可能被原厂或其他音频接管"
                    )
                silence_deadline = seg_end / 1000.0 + 1.0
                now = time.time()
                if now < silence_deadline:
                    time.sleep(min(0.2, silence_deadline - now))
                    continue
                latest = watcher.snapshot()
                later_playing = [
                    ts
                    for ts, st in latest
                    if ts > seg_end and st == "playing"
                ]
                if later_playing:
                    raise WaitError(
                        "本地播报结束后仍有其他音频在播放（可能原厂回复未被阻断）"
                    )
                try:
                    watcher.stop()
                except Exception:
                    pass
                if self._playback_watcher is watcher:
                    self._playback_watcher = None
                return {
                    "requested": req,
                    "send": send_rec,
                    "played_ms": duration,
                    "mode": mode,
                }
            if time.time() >= deadline:
                post = [(ts, st) for ts, st in samples if ts >= send_ts]
                recent = (post or samples)[-6:]
                if pre_playing and not allow_previous_audio:
                    raise WaitError(
                        "本地播报请求发出前/期间音箱仍在播放其他音频（可能原厂抢先回答），"
                        f"未观察到本地播报独立开始并完成（预期文本：{expected_text}，"
                        f"最近播放状态：{recent}）"
                    )
                raise WaitError(
                    f"未在 {timeout:g} 秒内确认本地播报完成"
                    f"（预期文本：{expected_text}，最近播放状态：{recent}）"
                )
            time.sleep(0.15)

    # ------------------------------------------------------------------
    # Webhook mocking
    # ------------------------------------------------------------------
    def start_mock_webhook(self) -> bool:
        if self.mock is not None:
            return True
        try:
            self.mock = MockWebhook(E2E_WEBHOOK_REPLY)
            self.mock_port = self.mock.start()
        except Exception as exc:
            print(f"  mock webhook 启动失败: {exc}", file=sys.stderr)
            self.mock = None
            self.mock_port = None
            return False
        return True

    def local_host_candidates(self) -> List[str]:
        cands: List[str] = []
        if self.mock_host:
            cands.append(self.mock_host)
        base_host = urllib.parse.urlsplit(self.base_url).hostname or ""
        is_local = base_host in ("127.0.0.1", "localhost", "::1")
        lan_ip = ""
        iface = ""
        try:
            proc = subprocess.run(
                ["route", "-n", "get", "default"],
                capture_output=True,
                text=True,
                timeout=3,
            )
            for line in (proc.stdout or "").splitlines():
                if "interface:" in line:
                    parts = line.split()
                    if len(parts) >= 2:
                        iface = parts[1]
                    break
        except Exception:
            iface = ""
        if iface:
            try:
                proc = subprocess.run(
                    ["ipconfig", "getifaddr", iface],
                    capture_output=True,
                    text=True,
                    timeout=3,
                )
                if proc.returncode == 0:
                    lan_ip = (proc.stdout or "").strip()
            except Exception:
                lan_ip = ""
        if not lan_ip:
            try:
                proc = subprocess.run(
                    ["ipconfig", "getifaddr", "en0"],
                    capture_output=True,
                    text=True,
                    timeout=3,
                )
                if proc.returncode == 0:
                    lan_ip = (proc.stdout or "").strip()
            except Exception:
                lan_ip = ""
        in_docker_val = dig(self.deploy_json, "in_docker")
        in_docker = in_docker_val is True or str(in_docker_val).strip().lower() == "true"
        if in_docker and is_local:
            cands.extend(["host.docker.internal", "127.0.0.1"])
        elif is_local:
            cands.append("127.0.0.1")
        if lan_ip:
            cands.append(lan_ip)
        seen = set()
        out: List[str] = []
        for h in cands:
            if h and h not in seen:
                seen.add(h)
                out.append(h)
        return out

    def ensure_webhook_ready(self) -> bool:
        if self.webhook_host and self.mock is not None:
            return True
        if not self.start_mock_webhook():
            return False
        self.modified_webhook = True
        chosen = ""
        for host in self.local_host_candidates():
            url = f"http://{host}:{self.mock_port}/hook"
            try:
                self.webhook_set_rule(url, E2E_WEBHOOK_KEYWORD, E2E_WEBHOOK_RULE_ID)
            except Exception as exc:
                print(f"  [warn] 写入 webhook 规则失败（{url}）: {exc}", file=sys.stderr)
                continue
            assert self.mock is not None
            self.mock.clear()
            payload = {
                "text": E2E_WEBHOOK_KEYWORD,
                "rule_id": E2E_WEBHOOK_RULE_ID,
                "dry_run": False,
            }
            try:
                probe = self.api("POST", "/skills/webhook/api/test", payload)
            except Exception:
                continue
            if (
                isinstance(probe, dict)
                and probe.get("ok") is True
                and probe.get("matched") is True
                and (probe.get("reply") or "") == E2E_WEBHOOK_REPLY
            ):
                chosen = host
                break
        if not chosen:
            print(
                "  [warn] xa-server 无法访问本机 mock webhook（可尝试指定 --mock-host <主机/IP>）",
                file=sys.stderr,
            )
            return False
        self.webhook_host = chosen
        print(f"  mock webhook: http://{self.webhook_host}:{self.mock_port}/hook")
        if self.mock is not None:
            self.mock.clear()
        return True

    def wait_mock_received(
        self, keyword: str, device_id: str, timeout: float
    ) -> Optional[Dict[str, Any]]:
        deadline = time.time() + timeout
        while True:
            records = self.mock.snapshot() if self.mock is not None else []
            for rec in records:
                body = rec.get("body") or ""
                matched = keyword in body and device_id in body
                if not matched:
                    try:
                        parsed = json.loads(body)
                        if isinstance(parsed, dict):
                            matched = (
                                keyword in str(parsed.get("text") or "")
                                and str(parsed.get("device_id") or "") == device_id
                            )
                    except Exception:
                        pass
                if matched:
                    return rec
            if time.time() >= deadline:
                return None
            time.sleep(0.2)

    def pick_music_track(self, query: str) -> Dict[str, Any]:
        def search(q: str) -> List[Dict[str, Any]]:
            path = "/skills/music/api/search?q=" + urllib.parse.quote(q, safe="")
            data = self.api("GET", path, timeout=30)
            return data.get("tracks") or []

        tracks: List[Dict[str, Any]] = []
        if query:
            try:
                tracks = search(query)
            except Exception:
                tracks = []
            if not tracks:
                raise E2EError(f"未在音乐库中找到查询“{query}”的曲目")
        else:
            try:
                tracks = search("")
            except Exception:
                tracks = []
            if not tracks:
                try:
                    pls = self.api("GET", "/skills/music/api/playlists", timeout=30).get(
                        "playlists"
                    ) or []
                    for p in pls[:3]:
                        sid = urllib.parse.quote(str(p.get("server_id", "")), safe="")
                        pid = urllib.parse.quote(str(p.get("playlist_id", "")), safe="")
                        ts = (
                            self.api(
                                "GET",
                                f"/skills/music/api/playlists/{sid}/{pid}/tracks",
                                timeout=30,
                            ).get("tracks")
                            or []
                        )
                        if ts:
                            tracks.extend(ts)
                            break
                except Exception:
                    pass
        if not tracks:
            raise E2EError("未在音乐库中找到可播放曲目")

        def duration(t: Dict[str, Any]) -> float:
            try:
                return float(t.get("duration_sec") or 0)
            except (TypeError, ValueError):
                return 0.0

        long_tracks = [t for t in tracks if duration(t) >= 60]
        return (long_tracks or tracks)[0]

    def pick_radio(self) -> Dict[str, Any]:
        cfg = self.api("GET", "/skills/radio/api/config", timeout=30)
        stations = cfg.get("stations") or []
        if not stations:
            raise E2EError("未配置任何电台频道")
        default_id = cfg.get("default_station_id")
        chosen = None
        for s in stations:
            if str(s.get("content_id")) == str(default_id):
                chosen = s
                break
        chosen = chosen or stations[0]
        return {
            "content_id": str(chosen.get("content_id")),
            "province_code": str(chosen.get("province_code") or "0"),
            "title": str(chosen.get("title") or ""),
        }

    # ------------------------------------------------------------------
    # Environment / preflight
    # ------------------------------------------------------------------
    def check_environment(self) -> None:
        print("==> 检查运行环境...")
        if shutil.which("say") is None:
            raise DieError("未找到 macOS 的 say 命令（本脚本仅支持 macOS）")
        try:
            proc = subprocess.run(
                ["say", "-v", "?"], capture_output=True, text=True, timeout=10
            )
            voices = (proc.stdout or "").splitlines()
        except Exception:
            voices = []
        available = any(
            line.startswith(self.say_voice)
            and len(line) > len(self.say_voice)
            and line[len(self.say_voice)].isspace()
            for line in voices
        )
        if not available:
            raise DieError(f"say 发音人不可用: {self.say_voice}（可用 say -v '?' 查看）")

        try:
            with urllib.request.urlopen(
                self.base_url + "/api/v1/health", timeout=5
            ) as resp:
                resp.read()
        except Exception:
            raise DieError(f"无法连接 xa-server: {self.base_url}")
        try:
            self.api("GET", "/api/v1/health")
        except Exception:
            raise DieError(
                f"xa-server 健康检查失败（如启用了管理员令牌请传入 --token）: {self.base_url}"
            )
        self.health_ok = True

        try:
            devices = self.api("GET", "/api/v1/devices")
        except Exception as exc:
            raise DieError(f"选择目标音箱失败: {exc}")
        if not isinstance(devices, list):
            raise DieError("选择目标音箱失败: 设备列表格式异常")
        chosen: Optional[Dict[str, Any]] = None
        if self.requested_device:
            for d in devices:
                if isinstance(d, dict) and d.get("device_id") == self.requested_device:
                    chosen = d
                    break
            if chosen is None:
                raise DieError(f"未找到设备 {self.requested_device}")
            if not chosen.get("online"):
                raise DieError(f"设备 {self.requested_device} 当前离线")
        else:
            online = [d for d in devices if isinstance(d, dict) and d.get("online")]
            agents = [d for d in online if d.get("mode") == "agent"]
            if len(agents) == 1:
                chosen = agents[0]
            elif len(online) == 1:
                chosen = online[0]
            elif not online:
                raise DieError(
                    "没有在线音箱，请确认 xa-agent 已连接或小米云端在线"
                )
            else:
                ids = ", ".join(str(d.get("device_id", "?")) for d in online)
                raise DieError(
                    f"存在多个在线音箱（{ids}），请使用 --device 指定"
                )
        self.device_json = chosen
        self.device_id = str(chosen.get("device_id") or "")
        device_name = str(chosen.get("name") or "")
        device_mode = str(chosen.get("mode") or "")
        device_model = str(chosen.get("model") or "")
        device_provider = str(chosen.get("input_provider_active") or "")

        print(f"    服务端: {self.base_url}")
        print(
            f"    目标音箱: {self.device_id}（{device_name or '未命名'}, "
            f"{device_model or '未知型号'}, mode={device_mode}, "
            f"input={device_provider or '未知'}）"
        )
        if device_mode not in ("agent", "cloud"):
            print(
                f"    [warn] 未知的目标音箱接入方式：{device_mode or '未上报'}，相关断言可能不适用",
                file=sys.stderr,
            )

        try:
            skills = self.api("GET", "/api/v1/skills")
        except Exception:
            skills = None
        if not isinstance(skills, list):
            raise DieError("获取技能列表失败")

        def running(skill_id: str) -> bool:
            return any(
                isinstance(s, dict)
                and s.get("id") == skill_id
                and s.get("status") == "running"
                for s in skills
            )

        has_echo = running("echo")
        has_webhook = running("webhook")
        self.has_music = running("music")
        self.has_radio = running("radio")
        if not has_echo:
            raise DieError("内置技能 echo 未处于 running 状态，无法执行端到端测试")
        if not has_webhook:
            raise DieError("内置技能 webhook 未处于 running 状态，无法执行端到端测试")

        try:
            dep = self.api("GET", "/api/v1/skills/deploy/info")
            self.deploy_json = dep if isinstance(dep, dict) else {}
        except Exception:
            self.deploy_json = {}

        orig = chosen.get("input_provider_id")
        if not orig:
            orig = chosen.get("input_provider_active")
        if not orig:
            inputs = dig(chosen, "speaker_caps.inputs")
            if isinstance(inputs, list) and inputs:
                first = inputs[0]
                if isinstance(first, dict):
                    orig = first.get("id")
        self.orig_provider = str(orig or "")

    def print_plan(self) -> None:
        mode = str(self.device_json.get("mode") or "")
        print()
        print("== 测试计划（dry-run，不发声、不修改任何配置）==")
        print(f"  唤醒词: {self.wake_word}（say -v {self.say_voice}）")
        print("  [执行] 1. 简单技能回复（Echo）")
        print("  [执行] 2. 文字播报（HTTP TTS）")
        print("  [执行] 3. 出站 Webhook（本机 mock 接收端）")
        if self.skip_music:
            print("  [跳过] 4-7, 11. 语音播放媒体与中断（已指定 --skip-music）")
        elif self.has_music or self.has_radio:
            print(
                "  [执行] 4-7, 11. 语音播放媒体与中断（优先 music，回退 radio；"
                f"续播后播放 {self.media_resume_play_seconds:g} 秒供人工确认）"
            )
        else:
            print("  [跳过] 4-7, 11. 语音播放媒体与中断（music/radio 技能未运行）")
        print(
            "  [执行] 8. 长文本播报被打断（旧请求被中止且新回复在 "
            f"{self.interrupt_reply_timeout:g} 秒内完成）"
        )
        print("  [执行] 9. 勿扰模式：主动播报跳过与 force 强制播报")
        print("  [执行] 10. 勿扰模式：语音技能回复不受限")
        print("  [执行] 11. 勿扰模式：关闭自动续播")
        if self.skip_factory:
            print("  [跳过] 12-13. 原厂响应交互（已指定 --skip-factory）")
        else:
            print(
                "  [执行] 12-13. 原厂响应交互（打断原厂 / 被原厂打断；支持 cloud 与 agent+hook）"
            )
        if self.skip_custom_wake:
            print("  [跳过] 14. 自定义唤醒词（已指定 --skip-custom-wake）")
        else:
            connected = False
            try:
                snap = self.api("GET", "/api/v1/system/voice-engine")
                connected = isinstance(snap, dict) and snap.get("connected") is True
            except Exception:
                pass
            if connected:
                print(
                    f"  [执行] 14. 自定义唤醒词（xa-voice 已连接，唤醒词：{self.custom_wake_word}）"
                )
            else:
                print(
                    f"  [尝试] 14. 自定义唤醒词（将启用 xa-voice 并等待连接，唤醒词：{self.custom_wake_word}）"
                )
        print()
        print("预检查通过。去掉 --dry-run 即可开始真机测试。")

    # ------------------------------------------------------------------
    # Setup / cleanup
    # ------------------------------------------------------------------
    def backup_configs(self) -> None:
        print("==> 备份当前配置...")
        try:
            self.echo_backup = self.echo_sanitize()
        except Exception as exc:
            raise DieError(f"备份 echo 配置失败: {exc}")
        try:
            self.webhook_backup = self.webhook_sanitize()
        except Exception as exc:
            raise DieError(f"备份 webhook 配置失败: {exc}")
        try:
            self.dnd_backup = self.api("GET", "/api/v1/system/dnd")
        except Exception as exc:
            raise DieError(f"备份 DND 配置失败: {exc}")
        try:
            self.voice_backup = self.api("GET", "/api/v1/system/voice-engine")
        except Exception as exc:
            raise DieError(f"备份语音引擎配置失败: {exc}")
        try:
            self.echo_backup_file.write_text(
                json.dumps(self.echo_backup, ensure_ascii=False, indent=2),
                encoding="utf-8",
            )
            self.webhook_backup_file.write_text(
                json.dumps(self.webhook_backup, ensure_ascii=False, indent=2),
                encoding="utf-8",
            )
            self.dnd_backup_file.write_text(
                json.dumps(self.dnd_backup, ensure_ascii=False, indent=2),
                encoding="utf-8",
            )
            self.voice_backup_file.write_text(
                json.dumps(self.voice_backup, ensure_ascii=False, indent=2),
                encoding="utf-8",
            )
        except Exception:
            pass

    def prepare_media(self) -> None:
        print("==> 准备媒体播放源...")
        self.media_item_path = self.tmp_dir / "media_item.json"
        if self.skip_music:
            self.media_skip_reason = "已指定 --skip-music"
        elif self.has_music:
            try:
                item = self.pick_music_track(self.music_query)
                self.media_item_path.write_text(
                    json.dumps(item, ensure_ascii=False), encoding="utf-8"
                )
                self.media_skill = "music"
            except Exception as exc:
                try:
                    (self.tmp_dir / "music_pick.err").write_text(
                        f"{exc}\n", encoding="utf-8"
                    )
                except Exception:
                    pass
                self.media_skip_reason = "music 技能未能找到可播放曲目"
        if not self.media_skill and not self.skip_music and self.has_radio:
            try:
                item = self.pick_radio()
                self.media_item_path.write_text(
                    json.dumps(item, ensure_ascii=False), encoding="utf-8"
                )
                self.media_skill = "radio"
                self.media_skip_reason = ""
            except Exception as exc:
                try:
                    (self.tmp_dir / "radio_pick.err").write_text(
                        f"{exc}\n", encoding="utf-8"
                    )
                except Exception:
                    pass
        if not self.media_skill and not self.media_skip_reason:
            if not self.has_music and not self.has_radio:
                self.media_skip_reason = "music/radio 技能未安装或未运行"
            else:
                self.media_skip_reason = "没有可播放的媒体源"
        if self.media_skill:
            display = ""
            try:
                item_data = json.loads(self.media_item_path.read_text(encoding="utf-8"))
                display = str(item_data.get("title") or "")
            except Exception:
                display = ""
            print(
                f"    媒体测试技能: {self.media_skill}（语音指令：{self.media_voice_command()}；"
                f"候选条目：{display or '未知'}）"
            )
        else:
            print(f"    媒体测试将跳过：{self.media_skip_reason}")

    def setup_baseline(self) -> None:
        print("==> 设置测试基线（关闭 DND 并写入临时固定回复规则）...")
        assert self.dnd_backup is not None
        self.modified_dnd = True
        try:
            self.dnd_apply(self.dnd_backup, False, False, True)
        except Exception as exc:
            raise DieError(f"关闭 DND 失败: {exc}")
        try:
            self.wait_queue(4.0, lambda q: q.get("dnd_active_now") is False)
        except WaitError:
            print("    [warn] DND 当前仍显示生效，继续测试", file=sys.stderr)
        self.stop_all_playback()
        self.calibrate_clock()
        self.modified_echo = True
        try:
            self.echo_add_rule(E2E_ECHO_KEYWORD, E2E_ECHO_REPLY, E2E_ECHO_RULE_ID)
        except Exception as exc:
            raise DieError(f"写入固定回复测试规则失败: {exc}")
        time.sleep(0.6)

    def start_sse(self) -> None:
        print("==> 订阅实时事件流...")
        try:
            self.sse_file.write_text("", encoding="utf-8")
        except Exception:
            pass
        self.sse = SseStream(self.base_url, self.admin_token, self.sse_file, self.sse_err)
        self.sse.start()
        time.sleep(0.6)
        if self.sse is not None and (not self.sse.alive() or self.sse.error):
            msg = self.sse.error
            if not msg:
                try:
                    msg = self.sse_err.read_text(encoding="utf-8").strip()
                except Exception:
                    msg = ""
            print(f"    [warn] 实时事件流连接可能失败: {msg}", file=sys.stderr)

    def cleanup(self) -> None:
        if self._cleaned:
            return
        self._cleaned = True
        print()
        print("==> 清理并恢复环境...")
        if not self.dry_run and self.health_ok and self.device_id:
            self.inject_quiet()
            time.sleep(0.4)
            try:
                self.wait_device(
                    8.0,
                    lambda dev: dev.get("activity") is None
                    and dev.get("active_media") is None,
                )
            except Exception:
                pass
        if not self.dry_run:
            if self.modified_provider and self.orig_provider:
                try:
                    self.api(
                        "PUT",
                        f"/api/v1/devices/{self.device_id}/input-provider",
                        {"provider_id": self.orig_provider},
                    )
                    try:
                        self.wait_device(
                            12.0,
                            lambda dev: dev.get("input_provider_active")
                            == self.orig_provider,
                        )
                    except WaitError:
                        print(
                            f"  [warn] 语音输入方案恢复等待超时（目标：{self.orig_provider}）",
                            file=sys.stderr,
                        )
                except Exception:
                    print(
                        f"  [warn] 恢复语音输入方案失败（目标：{self.orig_provider}）",
                        file=sys.stderr,
                    )
                time.sleep(0.4)
            if self.modified_voice and self.voice_backup is not None:
                try:
                    self.voice_engine_restore(self.voice_backup)
                except Exception:
                    print("  [warn] 恢复独立语音引擎配置失败", file=sys.stderr)
            if self.modified_dnd and self.dnd_backup is not None:
                try:
                    self.api("PUT", "/api/v1/system/dnd", self.dnd_backup)
                except Exception:
                    print("  [warn] 恢复 DND 配置失败", file=sys.stderr)
            if self.modified_echo and self.echo_backup is not None:
                try:
                    self.api("PUT", "/api/v1/skills/echo/config", self.echo_backup)
                except Exception:
                    print("  [warn] 恢复 echo 配置失败", file=sys.stderr)
            if self.modified_webhook and self.webhook_backup is not None:
                try:
                    self.api(
                        "PUT", "/api/v1/skills/webhook/config", self.webhook_backup
                    )
                except Exception:
                    print("  [warn] 恢复 webhook 配置失败", file=sys.stderr)
        if self.sse is not None:
            self.sse.stop()
            self.sse = None
        if self.mock is not None:
            self.mock.stop()
            self.mock = None
        if self.keep_artifacts or self.failed > 0:
            print(f"临时目录已保留: {self.tmp_dir}")
        else:
            shutil.rmtree(self.tmp_dir, ignore_errors=True)

    # ------------------------------------------------------------------
    # Test cases
    # ------------------------------------------------------------------
    def test_echo(self) -> None:
        self.test_name = "简单技能回复"
        self.announce_test(
            "测试一",
            "简单技能回复",
            "唤醒音箱并说出固定回复关键词，固定回复技能应命中并朗读预设回复",
        )

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "echo"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_ECHO_REPLY
                and E2E_ECHO_KEYWORD in (e.get("text") or "")
            )

        watcher = self.start_playback_watch()
        mark = now_ms()
        ev = self.voice_say_expect(E2E_ECHO_KEYWORD, pred)
        if ev is None:
            self.fail_test(f"固定回复技能未按预期响应（最后事件：{self.last_event_str()}）")
            return
        dialog_id = str(ev.get("dialog_id") or "")
        self.assert_local_tts_played(
            dialog_id, E2E_ECHO_REPLY, mark, watcher=watcher
        )
        self.wait_activity_idle(6.0)
        self.pass_test(
            f"固定回复技能命中并确认本地播报完成（{self.device_mode()}）：{E2E_ECHO_REPLY}"
        )

    def test_tts(self) -> None:
        self.test_name = "文字播报"
        self.announce_test(
            "测试二",
            "文字播报",
            "通过 HTTP 接口下发文字，音箱朗读指定内容并正常结束",
        )
        self.wait_activity_idle(6.0)
        watcher = self.start_playback_watch()
        mark = now_ms()
        try:
            resp = self.api(
                "POST",
                "/api/v1/speak",
                {"device_id": self.device_id, "text": "文字播报测试成功"},
            )
        except Exception:
            self.fail_test("HTTP 文字播报接口调用失败")
            return
        if not (
            isinstance(resp, dict)
            and resp.get("ok") is True
            and resp.get("accepted") is True
            and not resp.get("skipped_reason")
        ):
            self.fail_test(
                f"文字播报未被接受（实际）: {json.dumps(resp, ensure_ascii=False)}"
            )
            return
        self.assert_local_tts_played(
            "", "文字播报测试成功", mark, timeout=10.0, watcher=watcher
        )
        try:
            self.wait_device(
                6.0,
                lambda dev: dev.get("activity") is None,
                error="文字播报结束后设备仍未回到空闲状态",
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        self.pass_test(
            f"HTTP 文字播报已由本地播报完成（{self.device_mode()}）"
        )

    def test_webhook(self) -> None:
        self.test_name = "出站 Webhook"
        if not self.ensure_webhook_ready():
            self.fail_test("无法准备本地 mock webhook 服务或规则")
            return
        assert self.mock is not None
        self.mock.clear()
        time.sleep(0.6)
        self.announce_test(
            "测试三",
            "出站 Webhook",
            "唤醒并说出关键词，技能向外部 Webhook 转发请求并朗读返回文本",
        )

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "webhook"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_WEBHOOK_REPLY
                and E2E_WEBHOOK_KEYWORD in (e.get("text") or "")
            )

        watcher = self.start_playback_watch()
        mark = now_ms()
        ev = self.voice_say_expect(E2E_WEBHOOK_KEYWORD, pred)
        if ev is None:
            self.fail_test(f"Webhook 技能未按预期响应（最后事件：{self.last_event_str()}）")
            return
        dialog_id = str(ev.get("dialog_id") or "")
        self.assert_local_tts_played(
            dialog_id, E2E_WEBHOOK_REPLY, mark, watcher=watcher
        )
        rec = self.wait_mock_received(E2E_WEBHOOK_KEYWORD, self.device_id, 4.0)
        if rec is None:
            self.fail_test("mock webhook 未收到语音转发请求")
            return
        if not (
            rec.get("method") == "POST"
            and E2E_WEBHOOK_KEYWORD in (rec.get("body") or "")
        ):
            self.fail_test(f"mock webhook 收到的请求内容不符: {rec}")
            return
        self.pass_test(f"Webhook 已转发语音指令并返回回复：{E2E_WEBHOOK_REPLY}")

    def test_music_play(self) -> None:
        self.test_name = "语音播放媒体"
        if not self.media_available():
            self.skip_test(
                self.media_skip_reason or "未检测到可用的 music/radio 技能或可播放曲目"
            )
            return
        self.announce_test(
            "测试四",
            "语音播放媒体",
            "用语音指令播放背景媒体，音箱进入播放状态并保持媒体焦点",
        )
        self.media_start()
        self.media_wait_playing_for(self.media_min_play_seconds)
        self.media_title = self.dev_fmt("active_media.title")
        self.pass_test(
            f"语音播放媒体并持续播放 {self.media_min_play_seconds:g} 秒："
            f"{self.media_title or self.media_skill}"
        )

    def test_music_resume(self) -> None:
        self.test_name = "音乐中断续播"
        if not self.media_available():
            self.skip_test(
                self.media_skip_reason or "未检测到可用的 music/radio 技能或可播放曲目"
            )
            return
        self.announce_test(
            "测试五",
            "播放中唤醒技能（自动续播）",
            f"语音播放媒体并持续 {self.media_min_play_seconds:g} 秒后唤醒并执行固定回复，"
            "回复结束后媒体应从暂停位置自动续播，并持续播放 "
            f"{self.media_resume_play_seconds:g} 秒供人工确认",
        )
        self.ensure_media_playing()
        self.media_wait_playing_for(self.media_min_play_seconds)
        title_before = self.dev_fmt("active_media.title")
        self.media_title = title_before
        watcher = self.start_playback_watch()
        mark = now_ms()

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "echo"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_ECHO_REPLY
            )

        ev = self.voice_say_expect(E2E_ECHO_KEYWORD, pred)
        if ev is None:
            self.fail_test(f"播放中唤醒固定回复失败（最后事件：{self.last_event_str()}）")
            return
        echo_dialog = str(ev.get("dialog_id") or "")
        self.assert_local_tts_played(
            echo_dialog, E2E_ECHO_REPLY, mark, watcher=watcher
        )
        self.server_log_wait(
            {"event": "media.resume.requested", "skill_id": self.media_skill},
            mark,
            self.media_resume_timeout,
            predicate=lambda e: e.get("media_session_id") == self.media_session_id,
            error=(
                "核心未向媒体技能发送 resume_requested 回调"
                f"（media_session_id={self.media_session_id}）"
            ),
        )
        resume_started_timeout = max(
            self.media_resume_timeout,
            self.media_playback_timeout + (10.0 if self.is_cloud() else 0.0),
        )
        resume_logs = self.server_log_wait(
            {"event": "media.started", "skill_id": self.media_skill},
            mark,
            resume_started_timeout,
            predicate=lambda e: e.get("media_session_id") == self.media_session_id
            and e.get("backend") == self.device_mode(),
            error=lambda: (
                "回复结束后媒体未在音箱上确认自动续播"
                f"（active_media={self.dev_fmt('active_media')}）"
            ),
        )
        seek_ms = ""
        if self.media_skill == "music":
            seek_ms = self.log_seek_ms(resume_logs)
            if not seek_ms:
                self.fail_test(
                    "续播日志中缺少暂停位置 seek_ms"
                    f"（日志：{fmt_value(dig(resume_logs[0], 'fields.seek_ms'))}）"
                )
                return
            min_seek_ms = int(self.media_min_play_seconds * 1000 - 5000)
            if int(seek_ms) < min_seek_ms:
                self.fail_test(
                    f"续播位置过小：seek_ms={seek_ms}ms（预期 >= {min_seek_ms}ms），"
                    "疑似从头重新播放"
                )
                return
        self.wait_resumed_playing()
        self.media_wait_playing_for(self.media_resume_play_seconds)
        after_title = self.dev_fmt("active_media.title")
        if title_before and after_title != title_before:
            self.fail_test(f"续播曲目发生变化：原={title_before} 现={after_title}")
            return
        if self.media_skill == "music":
            self.pass_test(
                f"媒体收到 resume_requested，从 {seek_ms}ms 处自动续播并持续播放 "
                f"{self.media_resume_play_seconds:g} 秒供人工确认："
                f"{after_title or self.media_skill}"
            )
        else:
            self.pass_test(
                "媒体收到 resume_requested，自动续播并持续播放 "
                f"{self.media_resume_play_seconds:g} 秒供人工确认："
                f"{after_title or self.media_skill}"
            )

    def test_music_user_pause(self) -> None:
        self.test_name = "手动暂停不续播"
        if not self.media_available():
            self.skip_test(
                self.media_skip_reason or "未检测到可用的 music/radio 技能或可播放曲目"
            )
            return
        if self.media_skill != "music":
            self.skip_test(
                f"当前媒体技能 {self.media_skill} 不支持语音暂停（仅 music 技能支持“本地暂停”）"
            )
            return
        self.announce_test(
            "测试六",
            "语音暂停后唤醒其他技能",
            f"媒体持续播放 {self.media_min_play_seconds:g} 秒后语音说出“本地暂停”，"
            "再唤醒并执行 Webhook 技能，回复结束后媒体应保持暂停 "
            f"{self.media_no_resume_hold_seconds:g} 秒以上而不会自动续播",
        )
        if not self.ensure_webhook_ready():
            self.fail_test("无法准备本地 mock webhook 服务或规则")
            return
        self.ensure_media_playing()
        self.media_wait_playing_for(self.media_min_play_seconds)
        if (
            self.voice_say_expect(
                "本地暂停",
                lambda e: e.get("matched_skill") == "music"
                and e.get("handled") is True
                and e.get("failed") is False,
            )
            is None
        ):
            self.fail_test(f"语音暂停指令未按预期响应（最后事件：{self.last_event_str()}）")
            return
        try:
            self.wait_device(
                5.0,
                lambda dev: ((dev.get("active_media") or {}).get("state"))
                == "paused_by_user",
                error=lambda: (
                    "语音暂停后媒体状态不是 paused_by_user"
                    f"（active_media={self.dev_fmt('active_media')}）"
                ),
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        watcher = self.start_playback_watch()
        mark = now_ms()
        assert self.mock is not None
        self.mock.clear()

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "webhook"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_WEBHOOK_REPLY
                and E2E_WEBHOOK_KEYWORD in (e.get("text") or "")
            )

        ev = self.voice_say_expect(E2E_WEBHOOK_KEYWORD, pred)
        if ev is None:
            self.fail_test(
                f"手动暂停后唤醒 Webhook 技能失败（最后事件：{self.last_event_str()}）"
            )
            return
        self.assert_local_tts_played(
            str(ev.get("dialog_id") or ""),
            E2E_WEBHOOK_REPLY,
            mark,
            watcher=watcher,
        )
        if self.wait_mock_received(E2E_WEBHOOK_KEYWORD, self.device_id, 4.0) is None:
            self.fail_test("Webhook 技能未向 mock 服务转发语音请求")
            return
        try:
            self.http_hold(
                "/api/v1/devices",
                self.media_no_resume_hold_seconds,
                lambda devices: (
                    (self.find_device(devices).get("active_media") or {}).get("state")
                    == "paused_by_user"
                ),
            )
        except WaitError:
            st = self.dev_fmt("active_media.state")
            self.fail_test(f"手动暂停的媒体在技能回复后状态变化为：{st or '无'}")
            return
        if not self.no_resume_requested_since(mark):
            self.fail_test("手动暂停的媒体仍收到 resume_requested")
            return
        if self.logs_has(self.media_skill, mark, "resume_requested", 0.3):
            self.fail_test("媒体技能日志中出现 resume_requested")
            return
        self.pass_test(
            "手动暂停的媒体在 Webhook 技能回复后保持 paused_by_user 超过 "
            f"{self.media_no_resume_hold_seconds:g} 秒，未自动续播"
        )

    def test_music_global_stop(self) -> None:
        self.test_name = "停止指令终止播放"
        if not self.media_available():
            self.skip_test(
                self.media_skip_reason or "未检测到可用的 music/radio 技能或可播放曲目"
            )
            return
        self.announce_test(
            "测试七",
            "播放中发出停止指令",
            "播放中说出全局停止指令（安静），媒体立即停止并释放焦点，之后不会自动续播",
        )
        self.ensure_media_playing()
        self.media_wait_playing_for(self.media_min_play_seconds)
        mark = now_ms()
        if (
            self.voice_say_expect(
                "安静",
                lambda e: e.get("matched_skill") == "core:quiet"
                and e.get("handled") is True
                and e.get("failed") is False,
            )
            is None
        ):
            self.fail_test(
                f"全局停止语音指令未按预期响应（最后事件：{self.last_event_str()}）"
            )
            return
        try:
            self.wait_device(
                8.0,
                lambda dev: dev.get("active_media") is None,
                error=lambda: (
                    "停止指令后媒体焦点未释放"
                    f"（active_media={self.dev_fmt('active_media')}）"
                ),
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        self.server_log_wait(
            {"event": "media.focus_lost", "skill_id": self.media_skill},
            mark,
            6.0,
            predicate=lambda e: e.get("reason") == "stopped_by_user",
            error="核心未向媒体技能发送 focus_lost(stopped_by_user) 回调",
        )
        if not self.logs_match(
            self.media_skill, mark, r"focus_lost|lost media focus", 6.0
        ):
            self.fail_test("媒体技能日志中未出现 focus_lost 处理记录")
            return
        try:
            self.http_hold(
                "/api/v1/devices",
                self.media_no_resume_hold_seconds,
                lambda devices: (
                    self.find_device(devices).get("active_media") is None
                    and self.find_device(devices).get("playback_status") != "playing"
                ),
                error="停止后媒体又恢复播放",
            )
        except WaitError as exc:
            self.fail_test(
                f"{exc}（active_media={self.dev_fmt('active_media')}）"
            )
            return
        if not self.no_resume_requested_since(mark):
            self.fail_test("全局停止后仍收到 resume_requested")
            return
        self.pass_test(
            "全局停止指令释放媒体焦点，保持静音 "
            f"{self.media_no_resume_hold_seconds:g} 秒且未自动续播"
        )

    def test_tts_interrupt(self) -> None:
        self.test_name = "长文本播报打断"
        self.announce_test(
            "测试八",
            "长文本播报被打断",
            "长文本播报过程中唤醒并执行固定回复，旧播报立即终止（旧请求被中止而非播完），只保留新回复",
        )
        self.wait_activity_idle(8.0)
        rcfile = self.tmp_dir / "long_tts.rc"
        outfile = self.tmp_dir / "long_tts.out"
        for path in (rcfile, outfile):
            try:
                path.unlink()
            except FileNotFoundError:
                pass
        mark = now_ms()
        result: Dict[str, Any] = {
            "done": False,
            "status": None,
            "body": "",
            "error": None,
        }

        def background_speak() -> None:
            try:
                status, raw = self.raw_request(
                    "POST",
                    "/api/v1/speak",
                    {"device_id": self.device_id, "text": LONG_TTS_TEXT},
                )
                result["status"] = status
                result["body"] = raw
            except Exception as exc:
                result["error"] = str(exc)
            finally:
                try:
                    if result["status"] is not None and result["status"] < 400:
                        outfile.write_text(result["body"] or "", encoding="utf-8")
                        rcfile.write_text("0\n", encoding="utf-8")
                    else:
                        detail = result["error"] or (
                            f"[api] POST /api/v1/speak -> HTTP {result['status']}: "
                            f"{(result['body'] or '')[:800]}"
                        )
                        outfile.write_text(detail + "\n", encoding="utf-8")
                        rcfile.write_text("1\n", encoding="utf-8")
                except Exception:
                    pass
                result["done"] = True

        threading.Thread(
            target=background_speak, name="xa-e2e-long-tts", daemon=True
        ).start()
        try:
            self.wait_device(
                6.0,
                lambda dev: dev.get("activity") == "announcing",
                error="长文本播报未进入 announcing 状态",
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        self.server_log_wait(
            {"event": "tts.requested"},
            mark,
            4.0,
            predicate=lambda e: e.get("device_id") == self.device_id,
            error="未在日志中检测到长文本播报请求（tts.requested）",
        )
        time.sleep(self.long_tts_start_delay)
        watcher = self.start_playback_watch()
        interrupt_mark = now_ms()

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "echo"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_ECHO_REPLY
            )

        ev = self.voice_say_expect(
            E2E_ECHO_KEYWORD,
            pred,
            skip_idle=True,
            timeout=self.interrupt_reply_timeout,
            attempts=1,
        )
        if ev is None:
            self.fail_test(
                "长文本播报中唤醒固定回复失败或未在 "
                f"{self.interrupt_reply_timeout:g} 秒内被打断"
                f"（最后事件：{self.last_event_str()}）"
            )
            return
        echo_dialog = str(ev.get("dialog_id") or "")
        self.assert_local_tts_played(
            echo_dialog,
            E2E_ECHO_REPLY,
            interrupt_mark,
            timeout=self.interrupt_reply_timeout,
            watcher=watcher,
            allow_previous_audio=True,
        )
        for _ in range(20):
            if result["done"]:
                break
            time.sleep(0.25)
        if not result["done"]:
            self.fail_test("旧的 /api/v1/speak 请求在被打断后未及时结束")
            return
        old_rc = (
            0
            if result["status"] is not None and result["status"] < 400
            else 1
        )
        if old_rc == 0:
            out = ""
            try:
                out = outfile.read_text(encoding="utf-8")
            except Exception:
                pass
            self.fail_test(
                f"旧长文本播报请求完整返回成功，说明未被真正打断（输出：{out}）"
            )
            return
        self.server_log_wait(
            {"event": "playback.interrupted", "dialog_id": echo_dialog},
            interrupt_mark,
            3.0,
            error="未在日志中检测到打断前台播报事件（playback.interrupted）",
        )
        time.sleep(1.5)
        try:
            self.wait_device(
                6.0,
                lambda dev: dev.get("activity") is None
                and dev.get("playback_status") != "playing",
                error=lambda: (
                    "打断后音箱未恢复空闲"
                    f"（activity={self.dev_fmt('activity')}）"
                ),
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        self.pass_test(
            f"旧长文本播报已被中止（请求退出码 {old_rc}），固定回复在 "
            f"{self.interrupt_reply_timeout:g} 秒内完成"
        )

    def test_dnd_proactive(self) -> None:
        self.test_name = "勿扰模式（主动播报）"
        self.announce_test(
            "测试九",
            "勿扰模式（主动播报）",
            "开启静音时段后普通主动文字播报被跳过，携带 force 的强制播报仍可通过",
        )
        self.modified_dnd = True
        assert self.dnd_backup is not None
        try:
            self.dnd_apply(self.dnd_backup, True, True, True)
        except Exception:
            self.fail_test("设置全时段 DND 失败")
            return
        try:
            self.wait_queue(
                4.0,
                lambda q: q.get("dnd_active_now") is True,
                error="DND 未进入生效状态",
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        self.wait_activity_idle(5.0)
        skip_mark = now_ms()
        try:
            resp = self.api(
                "POST",
                "/api/v1/speak",
                {
                    "device_id": self.device_id,
                    "text": "这条静音时段播报应当被跳过",
                },
            )
        except Exception:
            self.fail_test("静音时段普通播报请求调用失败")
            return
        if not (
            isinstance(resp, dict)
            and resp.get("accepted") is False
            and resp.get("skipped_reason") == "dnd_active"
        ):
            self.fail_test(
                f"静音时段普通播报未被跳过（实际）: {json.dumps(resp, ensure_ascii=False)}"
            )
            return
        skipped_tts = self.server_logs(
            {"event": "tts.requested", "device_id": self.device_id}, skip_mark
        )
        if any(
            (e.get("fields") or {}).get("text") == "这条静音时段播报应当被跳过"
            for e in skipped_tts
        ):
            self.fail_test("静音时段普通播报虽被标记跳过，但仍发送了本地播报")
            return
        watcher = self.start_playback_watch()
        force_mark = now_ms()
        try:
            resp = self.api(
                "POST",
                "/api/v1/speak",
                {
                    "device_id": self.device_id,
                    "text": "紧急通知突破静音",
                    "force": True,
                },
            )
        except Exception:
            self.fail_test("强制播报请求调用失败")
            return
        if not (isinstance(resp, dict) and resp.get("accepted") is True):
            self.fail_test(
                f"force 强制播报未被接受（实际）: {json.dumps(resp, ensure_ascii=False)}"
            )
            return
        self.assert_local_tts_played(
            "", "紧急通知突破静音", force_mark, timeout=10.0, watcher=watcher
        )
        self.pass_test("静音时段普通播报被跳过，force 强制播报经本地确认播完")

    def test_dnd_voice_reply(self) -> None:
        self.test_name = "勿扰模式（语音技能）"
        self.announce_test(
            "测试十",
            "勿扰模式（语音技能回复）",
            "静音时段内唤醒音箱执行固定回复，语音技能回复不受勿扰模式影响",
        )
        try:
            self.wait_queue(2.0, lambda q: q.get("dnd_active_now") is True)
        except WaitError:
            if self.dnd_backup is not None:
                try:
                    self.dnd_apply(self.dnd_backup, True, True, True)
                except Exception:
                    pass

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "echo"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_ECHO_REPLY
            )

        watcher = self.start_playback_watch()
        mark = now_ms()
        ev = self.voice_say_expect(E2E_ECHO_KEYWORD, pred)
        if ev is None:
            self.fail_test(f"静音时段语音技能回复失败（最后事件：{self.last_event_str()}）")
            return
        self.assert_local_tts_played(
            str(ev.get("dialog_id") or ""),
            E2E_ECHO_REPLY,
            mark,
            watcher=watcher,
        )
        self.pass_test("静音时段语音技能固定回复经本地确认播完")

    def test_dnd_no_resume(self) -> None:
        self.test_name = "勿扰策略关闭续播"
        if not self.media_available():
            self.skip_test(
                self.media_skip_reason or "未检测到可用的 music/radio 技能或可播放曲目"
            )
            return
        self.announce_test(
            "测试十一",
            "勿扰策略关闭自动续播",
            f"关闭中断后自动续播开关，媒体持续播放 {self.media_min_play_seconds:g} 秒后"
            f"被唤醒回复打断后，应保持 suspended 至少 {self.media_no_resume_hold_seconds:g} "
            "秒且不自动恢复播放",
        )
        self.modified_dnd = True
        assert self.dnd_backup is not None
        try:
            self.dnd_apply(self.dnd_backup, False, False, False)
        except Exception:
            self.fail_test("设置 resume_music_after_interrupt=false 失败")
            return
        try:
            self.wait_queue(4.0, lambda q: q.get("dnd_active_now") is False)
        except WaitError:
            pass
        self.ensure_media_playing()
        self.media_wait_playing_for(self.media_min_play_seconds)
        watcher = self.start_playback_watch()
        mark = now_ms()

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "echo"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_ECHO_REPLY
            )

        ev = self.voice_say_expect(E2E_ECHO_KEYWORD, pred)
        if ev is None:
            self.fail_test(f"播放中唤醒固定回复失败（最后事件：{self.last_event_str()}）")
            return
        self.assert_local_tts_played(
            str(ev.get("dialog_id") or ""),
            E2E_ECHO_REPLY,
            mark,
            watcher=watcher,
        )
        try:
            self.http_hold(
                "/api/v1/devices",
                self.media_no_resume_hold_seconds,
                lambda devices: (
                    (self.find_device(devices).get("active_media") or {}).get("state")
                    == "suspended"
                ),
            )
        except WaitError:
            st = self.dev_fmt("active_media.state")
            if st == "playing":
                self.fail_test("关闭自动续播后媒体仍自动恢复播放")
            else:
                self.fail_test(f"预期媒体停留在 suspended，实际状态：{st or '无'}")
            return
        if not self.no_resume_requested_since(mark):
            self.fail_test("关闭自动续播后仍收到 resume_requested")
            return
        if self.logs_has(self.media_skill, mark, "resume_requested", 0.3):
            self.fail_test("媒体技能日志中出现 resume_requested")
            return
        if self.dnd_backup is not None:
            try:
                self.dnd_apply(self.dnd_backup, False, False, True)
            except Exception:
                pass
        self.stop_all_playback()
        self.pass_test(
            "关闭自动续播后媒体保持 suspended "
            f"{self.media_no_resume_hold_seconds:g} 秒且未收到 resume_requested"
        )

    def test_factory_interrupt(self) -> None:
        self.test_name = "打断原厂播报"
        if self.skip_factory:
            self.skip_test("已指定 --skip-factory")
            return
        if not self.factory_supported():
            self.skip_test(
                "原厂交互测试需要 cloud 模式，或 agent 模式且语音输入为 xiaomi_aivs_hook"
                f"（mode={self.device_json.get('mode')}，"
                f"input={self.dev_fmt('input_provider_active')}）"
            )
            return
        self.announce_test(
            "测试十二",
            "打断原厂播报",
            "先向原厂提出较长问题，原厂开始播报后唤醒并执行固定回复技能，原厂播报应立即停止，仅播报技能回复",
        )
        self.wait_activity_idle(8.0)
        ask_mark = now_ms()
        if (
            self.voice_say_expect(
                self.factory_long_query,
                lambda e: e.get("matched_skill") is None
                and e.get("handled") is False
                and e.get("failed") is False,
            )
            is None
        ):
            self.fail_test(
                f"原厂问题未被识别为原厂处理（最后事件：{self.last_event_str()}）"
            )
            return
        if self.is_cloud():
            # Cloud mode has no hook events; confirm factory playback by polling speaker status.
            self.wait_playback_status(
                "playing",
                10.0,
                error="未检测到原厂回答开始播放，无法确认原厂播报来源",
            )
        else:
            self.server_log_wait(
                {"event": "factory.dialog.started"},
                ask_mark,
                8.0,
                predicate=lambda e: e.get("device_id") == self.device_id,
                error="未检测到原厂对话开始事件（请确认原厂服务可用、Hook 已生效）",
            )
        time.sleep(self.factory_speech_delay)
        watcher = self.start_playback_watch()
        mark = now_ms()

        def pred(e: Dict[str, Any]) -> bool:
            return (
                e.get("matched_skill") == "echo"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_ECHO_REPLY
            )

        ev = self.voice_say_expect(
            E2E_ECHO_KEYWORD,
            pred,
            skip_idle=True,
            timeout=self.interrupt_reply_timeout,
            attempts=1,
        )
        if ev is None:
            self.fail_test(
                "原厂播报中唤醒固定回复失败或未在 "
                f"{self.interrupt_reply_timeout:g} 秒内打断"
                f"（最后事件：{self.last_event_str()}）"
            )
            return
        echo_dialog = str(ev.get("dialog_id") or "")
        # Confirm the expected local reply was requested, started on the speaker, and
        # finished completely (identifies the response source as the local skill).
        self.assert_local_tts_played(
            echo_dialog,
            E2E_ECHO_REPLY,
            mark,
            timeout=self.interrupt_reply_timeout,
            watcher=watcher,
            allow_previous_audio=True,
        )
        if self.is_cloud():
            # After the local reply completes, nothing else (e.g. a resumed factory
            # answer) should still be playing.
            self.assert_playback_not_playing_for(
                3.0, "本地回复结束后仍有音频在播放（原厂回复可能未被停止）"
            )
        else:
            self.server_log_wait(
                {"event": "playback.interrupted", "dialog_id": echo_dialog},
                mark,
                3.0,
                error="未发送打断原厂播报的指令（缺少 playback.interrupted 日志）",
            )
            self.server_log_wait(
                {"event": "preempt.suppressed", "dialog_id": echo_dialog},
                mark,
                3.0,
                error="语音拦截未记录接管事件（preempt.suppressed）",
            )
        self.wait_activity_idle(6.0)
        self.pass_test(
            f"原厂长播报被技能语音指令打断并仅播报技能回复：{E2E_ECHO_REPLY}"
        )

    def test_factory_interruption_music_resume(self) -> None:
        self.test_name = "被原厂播报打断"
        if self.skip_factory:
            self.skip_test("已指定 --skip-factory")
            return
        if not self.media_available():
            self.skip_test(
                self.media_skip_reason or "未检测到可用的 music/radio 技能或可播放曲目"
            )
            return
        if not self.factory_supported():
            self.skip_test(
                "原厂交互测试需要 cloud 模式，或 agent 模式且语音输入为 xiaomi_aivs_hook"
                f"（mode={self.device_json.get('mode')}，"
                f"input={self.dev_fmt('input_provider_active')}）"
            )
            return
        self.announce_test(
            "测试十三",
            "音乐播放中被原厂问答打断",
            f"音乐持续播放 {self.media_min_play_seconds:g} 秒后向原厂提问，"
            "原厂回答结束后音乐应从原位置自动续播，并持续播放 "
            f"{self.media_resume_play_seconds:g} 秒供人工确认",
        )
        self.ensure_media_playing()
        self.media_wait_playing_for(self.media_min_play_seconds)
        title_before = self.dev_fmt("active_media.title")
        mark = now_ms()
        if (
            self.voice_say_expect(
                self.factory_query,
                lambda e: e.get("matched_skill") is None
                and e.get("handled") is False
                and e.get("failed") is False,
            )
            is None
        ):
            self.fail_test(
                f"音乐播放中原厂问题未被识别为原厂处理（最后事件：{self.last_event_str()}）"
            )
            return
        # The factory question must be answered by factory, not claimed by a local skill.
        local_tts = self.server_logs(
            {"event": "tts.requested", "device_id": self.device_id}, mark
        )
        if local_tts:
            self.fail_test(
                "原厂问答被本地技能接管并发送了本地播报（不应出现本地 TTS）"
            )
            return
        if self.is_cloud():
            # Cloud fallback tracks the unknown factory dialog and suspends background media.
            self.wait_device(
                5.0,
                lambda dev: ((dev.get("active_media") or {}).get("state"))
                == "suspended",
                error=lambda: (
                    "原厂问答期间音乐未被挂起"
                    f"（active_media={self.dev_fmt('active_media')}）"
                ),
            )
        else:
            self.server_log_wait(
                {"event": "factory.dialog.started"},
                mark,
                8.0,
                predicate=lambda e: e.get("device_id") == self.device_id,
                error="未检测到原厂对话开始事件",
            )
            self.server_log_wait(
                {"event": "factory.dialog.finished"},
                mark,
                self.factory_reply_timeout,
                predicate=lambda e: e.get("device_id") == self.device_id,
                error=f"等待原厂对话结束超时（{self.factory_reply_timeout:g}s）",
            )
        self.server_log_wait(
            {"event": "media.resume.requested", "skill_id": self.media_skill},
            mark,
            self.factory_resume_timeout,
            predicate=lambda e: e.get("media_session_id") == self.media_session_id,
            error=lambda: (
                "原厂回答结束后核心未发送 resume_requested"
                f"（active_media={self.dev_fmt('active_media')}）"
            ),
        )
        resume_started_timeout = max(
            self.factory_resume_timeout,
            self.media_playback_timeout + (10.0 if self.is_cloud() else 0.0),
        )
        resume_logs = self.server_log_wait(
            {"event": "media.started", "skill_id": self.media_skill},
            mark,
            resume_started_timeout,
            predicate=lambda e: e.get("media_session_id") == self.media_session_id
            and e.get("backend") == self.device_mode(),
            error=lambda: (
                "原厂回答结束后媒体未在音箱上确认自动续播"
                f"（active_media={self.dev_fmt('active_media')}）"
            ),
        )
        seek_ms = ""
        if self.media_skill == "music":
            seek_ms = self.log_seek_ms(resume_logs)
            if not seek_ms:
                self.fail_test(
                    "原厂打断后续播日志中缺少暂停位置 seek_ms"
                    f"（日志：{fmt_value(dig(resume_logs[0], 'fields.seek_ms'))}）"
                )
                return
            min_seek_ms = int(self.media_min_play_seconds * 1000 - 5000)
            if int(seek_ms) < min_seek_ms:
                self.fail_test(
                    f"原厂打断后续播位置过小：seek_ms={seek_ms}ms"
                    f"（预期 >= {min_seek_ms}ms），疑似从头重新播放"
                )
                return
        self.wait_resumed_playing()
        self.media_wait_playing_for(self.media_resume_play_seconds)
        after_title = self.dev_fmt("active_media.title")
        if title_before and after_title != title_before:
            self.fail_test(
                f"原厂打断后续播曲目发生变化：原={title_before} 现={after_title}"
            )
            return
        if self.media_skill == "music":
            self.pass_test(
                f"原厂回答结束后媒体从 {seek_ms}ms 处自动续播并持续播放 "
                f"{self.media_resume_play_seconds:g} 秒供人工确认："
                f"{after_title or self.media_skill}"
            )
        else:
            self.pass_test(
                "原厂回答结束后媒体自动续播并持续播放 "
                f"{self.media_resume_play_seconds:g} 秒供人工确认："
                f"{after_title or self.media_skill}"
            )

    def test_custom_wake_word(self) -> None:
        self.test_name = "自定义唤醒词"
        if self.skip_custom_wake:
            self.skip_test("已指定 --skip-custom-wake")
            return
        inputs = dig(self.device_json, "speaker_caps.inputs")
        if not (
            isinstance(inputs, list)
            and any(
                isinstance(i, dict) and i.get("id") == "xiaomi_aec_uplink"
                for i in inputs
            )
        ):
            self.skip_test("当前音箱不支持 xiaomi_aec_uplink 语音输入")
            return
        self.modified_voice = True
        assert self.voice_backup is not None
        try:
            self.voice_engine_merge(self.voice_backup, self.custom_wake_word)
        except Exception:
            self.skip_test("无法更新独立语音引擎配置")
            return
        try:
            self.http_wait(
                "/api/v1/system/voice-engine",
                12.0,
                lambda d: isinstance(d, dict)
                and d.get("connected") is True
                and (d.get("settings") or {}).get("enabled") is True,
            )
        except WaitError:
            err = ""
            try:
                snap = self.api("GET", "/api/v1/system/voice-engine")
                if isinstance(snap, dict):
                    err = str(snap.get("last_error") or "")
            except Exception:
                pass
            try:
                self.voice_engine_restore(self.voice_backup)
            except Exception:
                pass
            self.skip_test(
                f"xa-voice 未连接（{err or '请检查语音引擎地址与服务'}）"
            )
            return
        time.sleep(0.8)
        self.announce_test(
            "测试十四",
            "自定义唤醒词",
            "独立语音引擎检测到自定义唤醒词后唤醒音箱，并正确执行固定回复指令",
        )
        self.modified_provider = True
        try:
            self.api(
                "PUT",
                f"/api/v1/devices/{self.device_id}/input-provider",
                {"provider_id": "xiaomi_aec_uplink"},
            )
        except Exception:
            self.fail_test("切换语音输入方案为 xiaomi_aec_uplink 失败")
            return
        try:
            self.wait_device(
                12.0,
                lambda dev: dev.get("input_provider_active")
                == "xiaomi_aec_uplink",
                error=lambda: (
                    "音箱未切换到 xiaomi_aec_uplink"
                    f"（当前：{self.dev_fmt('input_provider_active')}）"
                ),
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        try:
            self.http_wait(
                "/api/v1/system/voice-engine",
                10.0,
                lambda d: isinstance(d, dict)
                and any(
                    isinstance(u, dict) and u.get("device_id") == self.device_id
                    for u in (d.get("active_uplinks") or [])
                ),
                error="独立语音引擎未收到音箱音频上行",
            )
        except WaitError as exc:
            self.fail_test(str(exc))
            return
        time.sleep(1.0)
        detected = False
        assert self.sse is not None
        for attempt in range(1, 4):
            mark = self.sse.mark()
            self.say_text(self.custom_wake_word)
            try:
                self.sse.wait(
                    mark,
                    12.0,
                    "preempt_event",
                    lambda e: e.get("device_id") == self.device_id
                    and e.get("stage") == "wake_detected"
                    and self.custom_wake_word in (e.get("detail") or ""),
                )
                detected = True
                break
            except WaitError:
                print(
                    f"  [warn] 第 {attempt}/3 次未检测到自定义唤醒词（{self.custom_wake_word}）",
                    file=sys.stderr,
                )
        if not detected:
            self.fail_test(
                f"自定义唤醒词未被独立语音引擎检测到（{self.custom_wake_word}）"
            )
            return
        print(f"  检测到自定义唤醒词：{self.custom_wake_word}")
        time.sleep(self.custom_cmd_delay)
        mark = self.sse.mark()
        watcher = self.start_playback_watch()
        tts_mark = now_ms()
        self.say_text(E2E_ECHO_KEYWORD)
        try:
            ev = self.sse.wait(
                mark,
                self.reply_timeout,
                "voice_activity",
                lambda e: e.get("device_id") == self.device_id
                and str(e.get("dialog_id", "")).startswith("xv-")
                and e.get("matched_skill") == "echo"
                and e.get("handled") is True
                and e.get("failed") is False
                and (e.get("reply") or "") == E2E_ECHO_REPLY,
            )
        except WaitError:
            self.fail_test("自定义唤醒词唤醒后未能执行固定回复技能")
            return
        self.assert_local_tts_played(
            str(ev.get("dialog_id") or ""),
            E2E_ECHO_REPLY,
            tts_mark,
            watcher=watcher,
        )
        self.pass_test(
            f"自定义唤醒词 {self.custom_wake_word} 唤醒并执行固定回复成功"
        )

    # ------------------------------------------------------------------
    # Orchestration
    # ------------------------------------------------------------------
    def run_case(self, fn: Callable[[], None]) -> None:
        try:
            fn()
        except DieError:
            raise
        except KeyboardInterrupt:
            raise
        except Exception as exc:
            self.fail_test(str(exc) or exc.__class__.__name__)
        finally:
            self.stop_playback_watch()

    def run(self) -> int:
        self.check_environment()
        if self.dry_run:
            self.print_plan()
            return 0
        self.backup_configs()
        self.prepare_media()
        self.setup_baseline()
        self.start_sse()
        print()
        print(f"========== 开始语音端到端测试（唤醒词：{self.wake_word}）==========")
        cases: List[Callable[[], None]] = [
            self.test_echo,
            self.test_tts,
            self.test_webhook,
            self.test_music_play,
            self.test_music_resume,
            self.test_music_user_pause,
            self.test_music_global_stop,
            self.test_tts_interrupt,
            self.test_dnd_proactive,
            self.test_dnd_voice_reply,
            self.test_dnd_no_resume,
        ]
        for fn in cases:
            self.run_case(fn)
        # 恢复 DND 为关闭状态供后续测试使用（最终由 cleanup 还原原始策略）
        if self.modified_dnd and self.dnd_backup is not None:
            try:
                self.dnd_apply(self.dnd_backup, False, False, True)
            except Exception:
                pass
        for fn in (self.test_factory_interrupt, self.test_factory_interruption_music_resume):
            self.run_case(fn)
        self.run_case(self.test_custom_wake_word)

        print()
        print("================ 测试汇总 ================")
        if self.results:
            for status, name, detail in self.results:
                print(f"  {status:<4}  {name} — {detail}")
        print(f"通过: {self.passed}  失败: {self.failed}  跳过: {self.skipped}")
        return 1 if self.failed > 0 else 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--server",
        default=os.environ.get("XA_SERVER_URL") or "http://127.0.0.1:37890",
        help="xa-server 地址（默认 http://127.0.0.1:37890）",
    )
    parser.add_argument(
        "--token",
        default=os.environ.get("XA_ADMIN_TOKEN", ""),
        help="管理员 Token（也可设置 XA_ADMIN_TOKEN）",
    )
    parser.add_argument(
        "--device",
        default="",
        help="目标音箱 device_id（默认自动选择唯一的在线音箱助手）",
    )
    parser.add_argument("--wake-word", default="小爱同学", help="唤醒词（默认 小爱同学）")
    parser.add_argument(
        "--voice", default="Tingting", help="say 发音人（默认 Tingting）"
    )
    parser.add_argument("--rate", default="", help="say 语速（可选，传给 say -r）")
    parser.add_argument(
        "--custom-wake-word",
        default="豆包豆包",
        help="自定义唤醒词测试使用的唤醒词（默认 豆包豆包）",
    )
    parser.add_argument(
        "--music-query",
        default="天黑黑",
        help="music 技能语音点播关键词（默认 天黑黑，语音说“本地播放天黑黑”）",
    )
    parser.add_argument(
        "--factory-query",
        default="现在几点",
        help="原厂简短问答问题（默认 现在几点）",
    )
    parser.add_argument(
        "--factory-long-query",
        default="从一数到一百",
        help="原厂较长播报问题（默认 从一数到一百）",
    )
    parser.add_argument(
        "--mock-host",
        default=os.environ.get("E2E_MOCK_HOST", ""),
        help="xa-server 访问本机 mock webhook 使用的主机/IP（默认自动探测）",
    )
    parser.add_argument(
        "--skip-custom-wake", action="store_true", help="跳过自定义唤醒词测试"
    )
    parser.add_argument(
        "--skip-music", action="store_true", help="跳过音乐及媒体中断测试"
    )
    parser.add_argument(
        "--skip-factory", action="store_true", help="跳过原厂响应交互测试"
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="仅检查环境并打印测试计划，不发声、不修改配置",
    )
    parser.add_argument(
        "--keep-artifacts",
        action="store_true",
        help="成功时也保留临时目录（SSE / 日志 / 备份）",
    )
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    try:
        sys.stdout.reconfigure(line_buffering=True)
    except Exception:
        pass
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.wake_word == args.custom_wake_word:
        print("错误: --wake-word 与 --custom-wake-word 不能相同", file=sys.stderr)
        return 2
    app = VoiceE2E(args)

    def _handle_term(signum: int, frame: Any) -> None:
        raise SystemExit(143)

    try:
        signal.signal(signal.SIGTERM, _handle_term)
    except Exception:
        pass
    code = 0
    try:
        code = app.run()
    except DieError as exc:
        print(f"错误: {exc}", file=sys.stderr)
        code = 2
    except KeyboardInterrupt:
        code = 130
    except SystemExit as exc:
        code = exc.code if isinstance(exc.code, int) else 1
    finally:
        try:
            app.cleanup()
        except Exception as exc:
            print(f"  [warn] 清理异常: {exc}", file=sys.stderr)
    return code


if __name__ == "__main__":
    sys.exit(main())
