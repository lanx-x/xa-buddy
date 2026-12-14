#!/usr/bin/env python3
"""
Phase 2 End-to-End Integration Test for xa-companion.

Launches:
  1. Mock LX06 xa-agent (UDP discovery responder + WebSocket server)
  2. Local UDP WoL magic-packet listener (verifies exact 102-byte WoL packet)
  3. Local Outbound Webhook HTTP receiver
  4. Real `xa-server` binary spawning real `xa-skill-wol` and `xa-skill-webhook` subprocesses

Verifies all Phase 2 ROADMAP acceptance criteria:
  - Auto UDP discovery & binding of LX06 speaker
  - Inbound Webhook token auth, normal TTS speak, DND skip, and `force: true` DND bypass
  - Voice command -> xa-skill-wol -> 102-byte WoL magic packet received + TTS feedback reply
  - Voice command -> xa-skill-webhook outbound forwarding -> reply spoken
  - Hot disable & re-enable of a Skill without restarting xa-server
"""

import asyncio
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

try:
    import websockets
except ImportError:
    websockets = None


def free_port(kind=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, kind) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_json(method, url, body=None, headers=None):
    hdrs = {"Content-Type": "application/json"}
    if headers:
        hdrs.update(headers)
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8")
        try:
            parsed = json.loads(raw) if raw else {}
        except Exception:
            parsed = {"raw": raw}
        return e.code, parsed


async def ahttp_json(method, url, body=None, headers=None):
    return await asyncio.to_thread(http_json, method, url, body, headers)


class MockAgentState:
    def __init__(self, device_id, ws_port):
        self.device_id = device_id
        self.ws_port = ws_port
        self.speaks = []
        self.play_urls = []
        self.wols = []
        self.ws_send_queue = asyncio.Queue()
        self.connected = asyncio.Event()


async def run_udp_discovery_responder(discover_port, state: MockAgentState, stop_event: asyncio.Event):
    loop = asyncio.get_running_loop()
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
    except AttributeError:
        pass
    sock.bind(("0.0.0.0", discover_port))
    sock.setblocking(False)

    while not stop_event.is_set():
        try:
            data, peer = await asyncio.wait_for(loop.sock_recvfrom(sock, 2048), timeout=0.2)
        except asyncio.TimeoutError:
            continue
        except Exception:
            break
        try:
            req = json.loads(data.decode("utf-8"))
        except Exception:
            continue
        if req.get("type") == "xa_discover_req":
            resp = {
                "type": "xa_discover_resp",
                "version": 1,
                "nonce": req.get("nonce", ""),
                "device": {
                    "device_id": state.device_id,
                    "model": "LX06",
                    "hostname": "LX06-Mock",
                    "ws_port": state.ws_port,
                    "agent_version": "0.1.0",
                    "capabilities": ["tts", "play_url", "pcm_stream", "wol"],
                },
            }
            sock.sendto(json.dumps(resp).encode("utf-8"), peer)
    sock.close()


async def run_minimal_ws_server(state: MockAgentState):
    """Minimal RFC6455 WebSocket server using pure Python stdlib so zero third-party packages are needed."""
    import base64
    import hashlib
    import struct

    async def send_text_frame(writer: asyncio.StreamWriter, text: str):
        payload = text.encode("utf-8")
        header = bytearray([0x81])
        n = len(payload)
        if n < 126:
            header.append(n)
        elif n < 65536:
            header.append(126)
            header.extend(struct.pack("!H", n))
        else:
            header.append(127)
            header.extend(struct.pack("!Q", n))
        writer.write(bytes(header) + payload)
        await writer.drain()

    async def recv_frame(reader: asyncio.StreamReader):
        b1b2 = await reader.readexactly(2)
        opcode = b1b2[0] & 0x0F
        masked = (b1b2[1] & 0x80) != 0
        length = b1b2[1] & 0x7F
        if length == 126:
            length = struct.unpack("!H", await reader.readexactly(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", await reader.readexactly(8))[0]
        mask_key = await reader.readexactly(4) if masked else b""
        payload = bytearray(await reader.readexactly(length))
        if masked:
            for i in range(length):
                payload[i] ^= mask_key[i % 4]
        return opcode, bytes(payload)

    async def handle_client(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        try:
            req_data = await reader.readuntil(b"\r\n\r\n")
            headers = {}
            for line in req_data.decode("utf-8", errors="ignore").split("\r\n")[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()
            key = headers["sec-websocket-key"]
            accept = base64.b64encode(
                hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
            ).decode()
            resp = (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            writer.write(resp.encode())
            await writer.drain()

            # Send initial Hello frame
            hello = {
                "msg_id": "hello-1",
                "ts_ms": int(time.time() * 1000),
                "kind": "hello",
                "payload": {
                    "device_id": state.device_id,
                    "model": "LX06",
                    "hostname": "LX06-Mock",
                    "ws_port": state.ws_port,
                    "agent_version": "0.1.0",
                    "capabilities": ["tts", "play_url", "pcm_stream", "wol"],
                },
            }
            await send_text_frame(writer, json.dumps(hello))
            state.connected.set()

            async def pump_outbound():
                while True:
                    msg = await state.ws_send_queue.get()
                    await send_text_frame(writer, json.dumps(msg))

            pump_task = asyncio.create_task(pump_outbound())
            try:
                while True:
                    opcode, payload = await recv_frame(reader)
                    if opcode == 0x8:  # Close
                        break
                    if opcode == 0x1:  # Text
                        env = json.loads(payload.decode("utf-8"))
                        kind = env.get("kind")
                        pl = env.get("payload", {})
                        msg_id = env.get("msg_id", "")
                        if kind == "ping":
                            await send_text_frame(
                                writer,
                                json.dumps(
                                    {"msg_id": f"pong-{msg_id}", "ts_ms": int(time.time() * 1000), "kind": "pong"}
                                ),
                            )
                            continue
                        if kind == "speak":
                            state.speaks.append(pl.get("text", ""))
                        elif kind == "play_url":
                            state.play_urls.append(pl.get("url", ""))
                        elif kind == "send_wol":
                            state.wols.append(pl)
                        ack = {
                            "msg_id": f"ack-{msg_id}",
                            "ts_ms": int(time.time() * 1000),
                            "kind": "command_ack",
                            "payload": {"reply_to": msg_id, "ok": True, "error": None},
                        }
                        await send_text_frame(writer, json.dumps(ack))
            finally:
                pump_task.cancel()
        except Exception:
            pass
        finally:
            writer.close()

    return await asyncio.start_server(handle_client, "0.0.0.0", state.ws_port)


async def run_outbound_webhook_receiver(port: int, received: list):
    async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        try:
            raw = await reader.read(65536)
            parts = raw.split(b"\r\n\r\n", 1)
            body = parts[1].decode("utf-8", errors="ignore") if len(parts) > 1 else "{}"
            data = json.loads(body) if body.strip() else {}
            received.append(data)
            resp_body = json.dumps({"reply": f"已转发指令: {data.get('text', '')}"}).encode("utf-8")
            resp = (
                "HTTP/1.1 200 OK\r\n"
                "Content-Type: application/json\r\n"
                f"Content-Length: {len(resp_body)}\r\n"
                "Connection: close\r\n\r\n"
            ).encode("utf-8") + resp_body
            writer.write(resp)
            await writer.drain()
        finally:
            writer.close()

    return await asyncio.start_server(handle, "127.0.0.1", port)


async def run_wol_udp_listener(port: int, packets: list, stop_event: asyncio.Event):
    loop = asyncio.get_running_loop()
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", port))
    sock.setblocking(False)
    while not stop_event.is_set():
        try:
            data, _peer = await asyncio.wait_for(loop.sock_recvfrom(sock, 2048), timeout=0.2)
            packets.append(data)
        except asyncio.TimeoutError:
            continue
        except Exception:
            break
    sock.close()


async def main():
    repo_root = Path(__file__).resolve().parent.parent
    server_bin = repo_root / "target" / "debug" / "xa-server"
    wol_bin = repo_root / "target" / "debug" / "xa-skill-wol"
    webhook_bin = repo_root / "target" / "debug" / "xa-skill-webhook"

    for b in (server_bin, wol_bin, webhook_bin):
        if not b.is_file():
            print(f"ERROR: missing binary {b}. Run `cargo build --workspace` first.", file=sys.stderr)
            return 1

    server_port = free_port()
    agent_ws_port = free_port()
    discover_port = free_port(socket.SOCK_DGRAM)
    wol_listen_port = free_port(socket.SOCK_DGRAM)
    outbound_wh_port = free_port()

    tmp_data = Path(tempfile.mkdtemp(prefix="xa-phase2-e2e-"))
    stop_event = asyncio.Event()
    agent_state = MockAgentState("lx06-e2e-test", agent_ws_port)
    wol_packets = []
    outbound_received = []

    ws_server = await run_minimal_ws_server(agent_state)
    outbound_server = await run_outbound_webhook_receiver(outbound_wh_port, outbound_received)
    udp_task = asyncio.create_task(run_udp_discovery_responder(discover_port, agent_state, stop_event))
    wol_task = asyncio.create_task(run_wol_udp_listener(wol_listen_port, wol_packets, stop_event))

    proc = subprocess.Popen(
        [
            str(server_bin),
            "--bind", f"127.0.0.1:{server_port}",
            "--data-dir", str(tmp_data),
            "--skills-dir", str(repo_root / "packages" / "xa-server" / "xa-skill"),
            "--discover-port", str(discover_port),
        ],
        cwd=str(repo_root),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )

    base = f"http://127.0.0.1:{server_port}"
    try:
        # 1. Wait for xa-server health + both skills running
        print("[1/6] Waiting for xa-server and official skills (wol, webhook) to start...")
        deadline = time.time() + 15
        skills_ready = False
        while time.time() < deadline:
            try:
                st, skills = await ahttp_json("GET", f"{base}/api/v1/skills")
                if st == 200:
                    by_id = {s["id"]: s for s in skills}
                    if (
                        by_id.get("wol", {}).get("status") == "running"
                        and by_id.get("webhook", {}).get("status") == "running"
                    ):
                        skills_ready = True
                        break
            except Exception:
                pass
            await asyncio.sleep(0.25)
        assert skills_ready, "Skills wol and webhook did not reach running state"
        print("      OK: wol and webhook skills are running.")

        # 2. Verify auto-discovery & connection of LX06
        print("[2/6] Verifying LAN UDP auto-discovery and connection to mock LX06...")
        try:
            await asyncio.wait_for(agent_state.connected.wait(), timeout=3.0)
        except asyncio.TimeoutError:
            # On macOS loopback-only environments, 255.255.255.255 broadcast may not loop back;
            # trigger scan with unicast hint 127.0.0.1 and bind.
            st, scan_res = await ahttp_json(
                "POST",
                f"{base}/api/v1/devices/scan",
                {"timeout_ms": 1000, "unicast_hints": ["127.0.0.1"]},
            )
            assert st == 200 and len(scan_res.get("devices", [])) >= 1, f"UDP discovery failed: {scan_res}"
            dev = scan_res["devices"][0]
            st, _ = await ahttp_json(
                "POST",
                f"{base}/api/v1/devices",
                {
                    "device_id": dev["device"]["device_id"],
                    "name": dev["device"]["hostname"],
                    "mode": "enhanced_lan",
                    "host": dev["ip"],
                    "ws_port": dev["device"]["ws_port"],
                    "model": dev["device"]["model"],
                },
            )
            assert st == 201
            await asyncio.wait_for(agent_state.connected.wait(), timeout=5.0)

        await asyncio.sleep(0.2)
        st, devs = await ahttp_json("GET", f"{base}/api/v1/devices")
        assert st == 200 and any(d["device_id"] == "lx06-e2e-test" and d["online"] for d in devs), f"Devices: {devs}"
        print("      OK: LX06 discovered and online.")

        # 3. Configure Webhook skill & test inbound token, normal speak, DND skip, and force: true bypass
        print("[3/6] Testing inbound Webhook (token auth, normal speak, DND skip, force bypass)...")
        wh_cfg = {
            "inbound_token": "phase2-secret-token",
            "default_device_id": "lx06-e2e-test",
            "outbound_rules": [
                {
                    "id": "rule-weather",
                    "name": "天气转发",
                    "keywords": ["查一下天气"],
                    "regex": [],
                    "url": f"http://127.0.0.1:{outbound_wh_port}/hook",
                }
            ],
        }
        st, _ = await ahttp_json("PUT", f"{base}/api/v1/skills/webhook/config", wh_cfg)
        assert st == 200

        # 3a. Missing token -> 401
        st, _ = await ahttp_json("POST", f"{base}/skills/webhook/api/push", {"text": "未鉴权消息"})
        assert st == 401, f"Expected 401 without token, got {st}"

        # 3b. Non-DND normal speak -> accepted == True
        st, res = await ahttp_json(
            "POST",
            f"{base}/skills/webhook/api/push",
            {"text": "非静音时段播报成功"},
            headers={"Authorization": "Bearer phase2-secret-token"},
        )
        assert st == 200 and res.get("accepted") is True, f"Unexpected normal push: {st} {res}"
        assert "非静音时段播报成功" in agent_state.speaks

        # 3c. Enable 24-hour DND (00:00 - 00:00) -> normal push skipped
        st, _ = await ahttp_json(
            "PUT",
            f"{base}/api/v1/system/dnd",
            {
                "enabled": True,
                "start_time": "00:00",
                "end_time": "00:00",
                "resume_music_after_interrupt": True,
            },
        )
        assert st == 200
        st, res = await ahttp_json(
            "POST",
            f"{base}/skills/webhook/api/push",
            {"text": "这条应该被静音跳过"},
            headers={"Authorization": "Bearer phase2-secret-token"},
        )
        assert st == 200 and res.get("accepted") is False and res.get("skipped_reason") == "dnd_active", f"Expected DND skip: {res}"
        assert "这条应该被静音跳过" not in agent_state.speaks

        # 3d. force: true during DND -> breaks through DND!
        st, res = await ahttp_json(
            "POST",
            f"{base}/skills/webhook/api/push",
            {"text": "紧急告警突破静音", "force": True},
            headers={"Authorization": "Bearer phase2-secret-token"},
        )
        assert st == 200 and res.get("accepted") is True, f"Expected force bypass: {res}"
        assert "紧急告警突破静音" in agent_state.speaks
        print("      OK: Inbound Webhook auth, normal speak, DND skip, and force bypass verified.")

        # 4. Configure WoL skill & send VoiceCommand -> verify 102-byte WoL packet + TTS reply
        print("[4/6] Testing VoiceCommand -> xa-skill-wol -> 102-byte WoL magic packet + TTS reply...")
        wol_cfg = {
            "hosts": [
                {
                    "name": "台式机",
                    "aliases": ["主力机", "desktop"],
                    "mac": "AA:BB:CC:DD:EE:FF",
                    "broadcast": "127.0.0.1",
                    "port": wol_listen_port,
                    "via_device_id": "server",
                }
            ]
        }
        st, _ = await ahttp_json("PUT", f"{base}/api/v1/skills/wol/config", wol_cfg)
        assert st == 200

        await agent_state.ws_send_queue.put(
            {
                "msg_id": "vc-wol-1",
                "ts_ms": int(time.time() * 1000),
                "kind": "voice_command",
                "payload": {
                    "dialog_id": "dlg-wol-001",
                    "text": "帮我唤醒台式机",
                    "voiceprint_name": "owner",
                },
            }
        )

        # Wait for WoL packet and voice feedback speak (voice bypasses active DND!)
        deadline = time.time() + 5
        while time.time() < deadline and (not wol_packets or "已向台式机发送唤醒信号" not in agent_state.speaks):
            await asyncio.sleep(0.1)

        assert len(wol_packets) >= 1, "Did not receive WoL UDP magic packet"
        pkt = wol_packets[0]
        expected_pkt = b"\xff" * 6 + bytes.fromhex("AABBCCDDEEFF") * 16
        assert len(pkt) == 102 and pkt == expected_pkt, f"Malformed WoL packet len={len(pkt)}"
        assert "已向台式机发送唤醒信号" in agent_state.speaks, f"Missing WoL TTS reply: {agent_state.speaks}"
        print("      OK: 102-byte WoL magic packet received and TTS feedback spoken (even during DND).")

        # 5. Outbound Webhook voice forwarding
        print("[5/6] Testing VoiceCommand -> xa-skill-webhook outbound forwarding...")
        await agent_state.ws_send_queue.put(
            {
                "msg_id": "vc-wh-1",
                "ts_ms": int(time.time() * 1000),
                "kind": "voice_command",
                "payload": {
                    "dialog_id": "dlg-wh-001",
                    "text": "帮我查一下天气",
                    "voiceprint_name": "owner",
                },
            }
        )
        deadline = time.time() + 5
        while time.time() < deadline and "已转发指令: 帮我查一下天气" not in agent_state.speaks:
            await asyncio.sleep(0.1)
        assert len(outbound_received) >= 1, "Outbound webhook did not receive POST"
        assert "已转发指令: 帮我查一下天气" in agent_state.speaks
        print("      OK: Outbound webhook forwarded voice command and spoke reply.")

        # 6. Hot disable & re-enable skill without restarting xa-server
        print("[6/6] Testing hot disable and re-enable of webhook skill without restarting xa-server...")
        server_pid_before = proc.pid
        st, res = await ahttp_json("POST", f"{base}/api/v1/skills/webhook/disable")
        assert st == 200 and res.get("status") == "stopped", f"Disable failed: {st} {res}"

        # Disabled skill proxy returns 503
        st, _ = await ahttp_json(
            "POST",
            f"{base}/skills/webhook/api/push",
            {"text": "禁用期间", "force": True},
            headers={"Authorization": "Bearer phase2-secret-token"},
        )
        assert st == 503, f"Expected 503 while disabled, got {st}"

        # Re-enable skill
        st, res = await ahttp_json("POST", f"{base}/api/v1/skills/webhook/enable")
        assert st == 200 and res.get("status") == "running", f"Enable failed: {st} {res}"

        # Immediately functional again
        st, res = await ahttp_json(
            "POST",
            f"{base}/skills/webhook/api/push",
            {"text": "热重启恢复播报", "force": True},
            headers={"Authorization": "Bearer phase2-secret-token"},
        )
        assert st == 200 and res.get("accepted") is True, f"Push after re-enable failed: {st} {res}"
        assert "热重启恢复播报" in agent_state.speaks
        assert proc.poll() is None and proc.pid == server_pid_before
        print("      OK: Hot disable -> 503 -> hot enable -> 200 verified with same xa-server PID.")

        print("\nALL PHASE 2 INTEGRATION TESTS PASSED!")
        return 0
    finally:
        stop_event.set()
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        if proc.returncode not in (0, -15, None):
            out = proc.stdout.read() if proc.stdout else ""
            if out:
                print("--- xa-server log ---\n" + out)
        ws_server.close()
        outbound_server.close()
        udp_task.cancel()
        wol_task.cancel()
        shutil.rmtree(tmp_data, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
