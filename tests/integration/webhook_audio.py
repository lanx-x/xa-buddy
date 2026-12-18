"""Real Webhook subprocess, local HTTP fixture and simulated speaker."""
import asyncio
from collections import Counter
from contextlib import suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from mock_agent import MockAgentState, stage_skills

ROOT = Path(__file__).resolve().parents[2]
CLIP = b"test-audio"


class Source(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.hits[self.path] += 1
        body = CLIP
        mime = "audio/mpeg"
        if self.path in ("/plain", "/auth"):
            action = dict(type="play_audio", source=dict(type="url", url=self.server.base + self.path + "-clip"))
            if self.path == "/auth":
                action["source"]["headers"] = {"Authorization": "Bearer fixture"}
            body = json.dumps(action).encode()
            mime = "application/json"
        elif self.path == "/radio":
            body = json.dumps(dict(actions=[
                dict(type="send_udp", via="server", packet=dict(
                    address="127.0.0.1", port=self.server.port, payload=[1, 2, 255])),
                dict(type="play_media", title="Radio", resumable=False,
                     source=dict(type="url", url=self.server.base + "/radio-clip")),
            ])).encode()
            mime = "application/json"
        elif self.path in ("/pause", "/resume", "/stop"):
            body = json.dumps(dict(type=self.path[1:])).encode()
            mime = "application/json"
        elif self.path in ("/batch", "/bad"):
            actions = [dict(type="set_volume", value=42)]
            if self.path == "/bad":
                actions.append(dict(type="set_volume", value=101))
            else:
                actions.extend(dict(type="play_audio", source=dict(type="url", url=self.server.base + path))
                               for path in ("/first", "/second"))
                actions.append(dict(type="speak", text="done"))
            body = json.dumps(dict(actions=actions)).encode()
            mime = "application/json"
        elif self.path == "/auth-clip" and self.headers.get("Authorization") != "Bearer fixture":
            return self.send_error(403)
        self.send_response(200)
        self.send_header("Content-Type", mime)
        if self.path != "/live":
            self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path != "/question":
            return self.do_GET()
        turn = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.turns.append(turn)
        if turn["in_session"]:
            action = dict(type="speak", text="answered")
        else:
            action = dict(type="play_audio", expect_reply=dict(timeout_secs=30),
                          source=dict(type="url", url=self.server.base + "/auth-clip",
                                      headers={"Authorization": "Bearer fixture"}))
        body = json.dumps(action).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def fetch(url, method="GET", headers=None):
    with urlopen(Request(url, method=method, headers=headers or {}), timeout=3) as r:
        return r.status, r.read()


async def exercise(base, source):
    async with asyncio.timeout(12):
        while True:
            try:
                _, raw = await asyncio.to_thread(fetch, base + "/api/v1/skills")
                if any(s["id"] == "rules" and s["status"] == "running" for s in json.loads(raw)):
                    break
            except OSError:
                pass
            await asyncio.sleep(.1)
    agent = MockAgentState("fixture")
    task = asyncio.create_task(agent.connect(int(base.rsplit(":", 1)[1])))

    async def emit(kind, **payload):
        await agent.ws_send_queue.put(dict(kind=kind, payload=payload,
            msg_id=str(time.time_ns()), ts_ms=int(time.time()*1000)))

    try:
        await asyncio.wait_for(agent.connected.wait(), 5)
        for index, name in enumerate(CASES, 1):
            await emit("voice_command", text=name, dialog_id=name)
            async with asyncio.timeout(5):
                while len(agent.play_urls) < index:
                    await asyncio.sleep(.03)
            url = agent.play_urls[-1]
            assert url.startswith(base + "/audio/reply/"), url
            # The relay must remain readable after the play command is acknowledged.
            await asyncio.sleep(.15)
            if name in ("getclip", "postclip", "live"):
                assert await asyncio.to_thread(fetch, url, "HEAD") == (200, b"")
            if name in ("getclip", "postclip"):
                assert await asyncio.to_thread(fetch, url, "GET", {"Range": "bytes=1-3"}) == (206, CLIP[1:4])
            assert await asyncio.to_thread(fetch, url) == (200, CLIP)
            assert source.hits["/" + name] == 1
            await emit("playback_state", status="idle", event="finished")
            async with asyncio.timeout(3):
                while True:
                    await asyncio.sleep(.05)
                    try:
                        await asyncio.to_thread(fetch, url, "HEAD")
                    except HTTPError as error:
                        assert error.code == 404, error
                        break
            print(name, "passed")
        async def wait_until(condition):
            async with asyncio.timeout(5):
                while not condition():
                    await asyncio.sleep(.03)

        agent.commands.clear()
        await emit("voice_command", text="batch", dialog_id="batch")
        await wait_until(lambda: len(agent.play_urls) > len(CASES))
        first_id = agent.playback_id
        assert first_id
        controls = [(kind, payload) for kind, payload in agent.commands if kind in ("playback_ctrl", "play_url")]
        assert controls[0] == ("playback_ctrl", {"action": {"set_volume": {"volume": 42}}}), controls
        for i, path in enumerate(("/first", "/second"), 1):
            await asyncio.sleep(.15)
            assert len(agent.play_urls) == len(CASES) + i and not agent.speaks
            url = agent.play_urls[-1]
            assert url.startswith(base + "/audio/reply/")
            assert await asyncio.to_thread(fetch, url) == (200, CLIP)
            assert source.hits[path] == 1
            if i == 2:
                assert first_id != agent.playback_id
                await emit("playback_state", status="idle", event="finished", playback_id=first_id)
                await asyncio.sleep(.15)
                assert not agent.speaks
            await emit("playback_state", status="idle", event="finished")
            if i == 1:
                await wait_until(lambda: len(agent.play_urls) > len(CASES) + 1)
        await wait_until(lambda: "done" in agent.speaks)
        agent.commands.clear()
        await emit("voice_command", text="bad", dialog_id="bad")
        await wait_until(lambda: len(agent.speaks) == 2)
        assert "协议" in agent.speaks[-1]
        assert not any(kind == "playback_ctrl" for kind, _ in agent.commands)
        _, raw = await asyncio.to_thread(fetch, base + "/api/v1/logs?dialog_id=batch&skill_id=rules")
        entries = json.loads(raw)["logs"]
        assert any(e["target"] == "xa_skill_rules" and e.get("stream") == "stdout"
                   and e.get("backend") == "agent" for e in entries)
        assert len({e["session_id"] for e in entries}) == 1
        clips = [e["playback_id"] for e in entries if e["event"] == "playback.finished"]
        assert len(set(clips)) == 2
        agent.commands.clear()
        count = len(agent.play_urls)
        await emit("voice_command", text="question", dialog_id="ask")
        await wait_until(lambda: len(agent.play_urls) > count)
        assert await asyncio.to_thread(fetch, agent.play_urls[-1]) == (200, CLIP)
        await emit("playback_state", status="idle", event="finished")
        await wait_until(lambda: any(cmd == "dialog_finished" for cmd, _ in agent.commands))
        await emit("voice_command", text="yes", dialog_id="answer")
        await wait_until(lambda: "answered" in agent.speaks)
        first, second = source.turns
        assert not first["in_session"] and second["in_session"]
        assert first["session_id"] == second["session_id"] and second["text"] == "yes"
        assert first["dialog_id"] != second["dialog_id"]
        print("authenticated audio and keyword-free follow-up passed")
        _, raw = await asyncio.to_thread(fetch, base + "/api/v1/logs?tail=2000")
        assert b"Bearer fixture" not in raw and b"/audio/reply/" not in raw
        print("ordered batch, stale event and invalid batch passed")
        for name, action in (("pause", "pause"), ("resume", "play"), ("stop", "pause")):
            agent.commands.clear()
            await emit("voice_command", text=name, dialog_id=name)
            await wait_until(lambda: ("playback_ctrl", {"action": action}) in agent.commands)
            assert source.hits["/" + name] == 1
            if name == "stop":
                assert any(cmd == "interrupt" for cmd, _ in agent.commands)
        print("pause, resume and stop passed")
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.bind(("127.0.0.1", 0))
            udp.settimeout(4)
            source.port = udp.getsockname()[1]
            count = len(agent.play_urls)
            await emit("voice_command", text="radio", dialog_id="radio")
            await wait_until(lambda: len(agent.play_urls) > count)
            assert await asyncio.to_thread(udp.recv, 16) == bytes([1, 2, 255])
            url = agent.play_urls[-1]
            assert url.startswith(base + "/audio/reply/"), url
            assert await asyncio.to_thread(fetch, url) == (200, CLIP)
        print("send_udp and play_media passed")
    finally:
        task.cancel()
        with suppress(asyncio.CancelledError):
            await task


CASES = ["getclip", "postclip", "live", "plain", "auth"]
with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Source) as src:
    src.base = f"http://127.0.0.1:{src.server_port}"
    src.hits = Counter()
    src.turns = []
    threading.Thread(target=src.serve_forever, daemon=True).start()
    stage_skills(Path(tmp), "rules")
    cfg = Path(tmp) / "data/skills/rules/config.json"
    cfg.parent.mkdir(parents=True)
    cfg.write_text(json.dumps({"rules": [
        dict(id=k, enabled=True, keywords=[k], response=dict(mode="remote", allow_udp=k == "radio", method="GET" if k == "getclip" else "POST", url=src.base + "/" + k))
        for k in CASES + ["batch", "bad", "pause", "resume", "stop", "radio", "question"]]}))
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:%d" % sock.getsockname()[1]
    base = "http://" + addr
    data_dir = Path(tmp) / "data"
    data_dir.mkdir(exist_ok=True)
    (data_dir / "server_settings.json").write_text(json.dumps({"speaker_server_url": base}))
    server = subprocess.Popen([ROOT / "target/debug/xa-server", "--bind", addr, "--skills-dir", "skills"],
                              cwd=tmp, env=dict(PATH=os.environ["PATH"], NO_PROXY="*", HOME=tmp))
    try:
        asyncio.run(exercise(base, src))
    finally:
        server.terminate()
        try:
            server.wait(5)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()
        src.shutdown()
