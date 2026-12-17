#!/usr/bin/env python3
"""
Phase 2 End-to-End Integration Test for xa-buddy.

Launches:
  1. Mock LX06 xa-agent (outbound WebSocket)
  2. Local UDP WoL magic-packet listener (verifies exact 102-byte WoL packet)
  3. Local Outbound Webhook HTTP receiver
  4. Real `xa-server` binary spawning real `xa-skill-wol` and `xa-skill-rules` subprocesses

Verifies all Phase 2 ROADMAP acceptance criteria:
  - Connection & binding of LX06 speaker
  - HTTP push token auth, normal TTS speak, DND skip, and `force: true` DND bypass
  - Voice command -> xa-skill-wol -> 102-byte WoL magic packet received + TTS feedback reply
  - Voice command -> xa-skill-rules outbound forwarding -> reply spoken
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


from mock_agent import MockAgentState, stage_skills


async def run_outbound_webhook_receiver(port: int, received: list):
    async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        try:
            raw = await reader.read(65536)
            parts = raw.split(b"\r\n\r\n", 1)
            body = parts[1].decode("utf-8", errors="ignore") if len(parts) > 1 else "{}"
            data = json.loads(body) if body.strip() else {}
            received.append(data)
            resp_body = f"已转发指令: {data.get('text', '')}".encode("utf-8")
            resp = (
                "HTTP/1.1 200 OK\r\n"
                "Content-Type: text/plain\r\n"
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
    repo_root = Path(__file__).resolve().parents[2]
    server_bin = repo_root / "target" / "debug" / "xa-server"
    server_port = free_port()
    wol_listen_port = free_port(socket.SOCK_DGRAM)
    outbound_wh_port = free_port()

    tmp_data = Path(tempfile.mkdtemp(prefix="xa-phase2-e2e-"))
    stop_event = asyncio.Event()
    agent_state = MockAgentState("lx06-e2e-test")
    wol_packets = []
    outbound_received = []

    outbound_server = await run_outbound_webhook_receiver(outbound_wh_port, outbound_received)
    wol_task = asyncio.create_task(run_wol_udp_listener(wol_listen_port, wol_packets, stop_event))

    agent_task = None
    stage_skills(tmp_data, "wol", "rules")
    proc = subprocess.Popen(
        [
            str(server_bin),
            "--bind", f"127.0.0.1:{server_port}",
            "--data-dir", str(tmp_data),
            "--skills-dir", str(tmp_data / "skills"),
        ],
        cwd=str(repo_root),
        stdout=None,
        stderr=subprocess.STDOUT,
        text=True,
    )

    base = f"http://127.0.0.1:{server_port}"
    try:
        # 1. Wait for xa-server health + both skills running
        print("[1/6] Waiting for xa-server and official skills (wol, rules) to start...")
        deadline = time.time() + 15
        skills_ready = False
        while time.time() < deadline:
            try:
                st, skills = await ahttp_json("GET", f"{base}/api/v1/skills")
                if st == 200:
                    by_id = {s["id"]: s for s in skills}
                    if (
                        by_id.get("wol", {}).get("status") == "running"
                        and by_id.get("rules", {}).get("status") == "running"
                    ):
                        skills_ready = True
                        break
            except Exception:
                pass
            await asyncio.sleep(0.25)
        assert skills_ready, "Skills wol and rules did not reach running state"
        print("      OK: wol and rules skills are running.")

        agent_task = asyncio.create_task(agent_state.connect(server_port))
        await asyncio.wait_for(agent_state.connected.wait(), timeout=5.0)
        await asyncio.sleep(0.2)
        st, devs = await ahttp_json("GET", f"{base}/api/v1/devices")
        assert st == 200 and any(d["device_id"] == "lx06-e2e-test" and d["online"] for d in devs), f"Devices: {devs}"
        print("      OK: LX06 connected and online.")

        # 3. Configure rules skill & test inbound token, normal speak, DND skip, and force: true bypass
        print("[3/6] Testing HTTP push (token auth, normal speak, DND skip, force bypass)...")
        wh_cfg = {

            "rules": [
                {
                    "id": "rule-weather",
                    "name": "天气转发",
                    "keywords": ["查一下天气"],
                    "regex": [],
                    "enabled": True,
                    "response": {"mode": "remote", "url": f"http://127.0.0.1:{outbound_wh_port}/hook"},
                }
            ],
        }
        st, _ = await ahttp_json("PUT", f"{base}/api/v1/skills/rules/config", wh_cfg)
        assert st == 200

        st, _ = await ahttp_json("PUT", f"{base}/api/v1/system/http-api",
                                 {"enabled": True, "token": "phase2-secret-token", "default_device_id": "lx06-e2e-test"})
        assert st == 200
        # 3a. Missing token -> 401
        st, _ = await ahttp_json("POST", f"{base}/api/v1/push", {"text": "未鉴权消息"})
        assert st == 401, f"Expected 401 without token, got {st}"

        # 3b. Non-DND normal speak -> accepted == True
        st, res = await ahttp_json(
            "POST",
            f"{base}/api/v1/push",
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
            f"{base}/api/v1/push",
            {"text": "这条应该被静音跳过"},
            headers={"Authorization": "Bearer phase2-secret-token"},
        )
        assert st == 200 and res.get("accepted") is False and res.get("skipped_reason") == "dnd_active", f"Expected DND skip: {res}"
        assert "这条应该被静音跳过" not in agent_state.speaks

        # 3d. force: true during DND -> breaks through DND!
        st, res = await ahttp_json(
            "POST",
            f"{base}/api/v1/push",
            {"text": "紧急告警突破静音", "force": True},
            headers={"Authorization": "Bearer phase2-secret-token"},
        )
        assert st == 200 and res.get("accepted") is True, f"Expected force bypass: {res}"
        assert "紧急告警突破静音" in agent_state.speaks
        print("      OK: HTTP push auth, normal speak, DND skip, and force bypass verified.")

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

        # Speaker forwarding carries only a datagram. The mock never transmits it.
        assert not agent_state.datagrams
        wol_cfg["hosts"][0]["broadcast"] = "192.168.1.255"
        st, _ = await ahttp_json("PUT", f"{base}/api/v1/skills/wol/config", wol_cfg)
        assert st == 200
        wake_url = f"{base}/skills/wol/api/wake/desktop"
        st, res = await ahttp_json("POST", wake_url, {"via_device_id": agent_state.device_id})
        assert st == 502 and "dnd_active" in res["error"] and not agent_state.datagrams
        st, _ = await ahttp_json("PUT", f"{base}/api/v1/system/dnd",
            {"enabled":False, "start_time":"00:00","end_time":"00:00","resume_music_after_interrupt":True})
        assert st == 200
        st, res = await ahttp_json("POST", wake_url, {"via_device_id": agent_state.device_id})
        assert st == 200, (st, res)
        assert agent_state.datagrams == [{
            "address": "192.168.1.255", "port": wol_listen_port, "payload": list(expected_pkt)
        }]
        st, _ = await ahttp_json("POST", wake_url, {"via_device_id": "missing-speaker"})
        assert st == 502
        assert len(agent_state.datagrams) == 1
        print("      OK: The skill built identical bytes for local and speaker delivery.")

        # 5. Outbound Webhook voice forwarding
        print("[5/6] Testing VoiceCommand -> xa-skill-rules outbound forwarding...")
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
        print("[6/6] Testing hot disable and re-enable of rules skill without restarting xa-server...")
        server_pid_before = proc.pid
        st, res = await ahttp_json("POST", f"{base}/api/v1/skills/rules/disable")
        assert st == 200 and res.get("status") == "stopped", f"Disable failed: {st} {res}"

        st, _ = await ahttp_json("GET", f"{base}/skills/rules/api/status")
        assert st == 503, f"Expected 503 while disabled, got {st}"

        # Re-enable skill
        st, res = await ahttp_json("POST", f"{base}/api/v1/skills/rules/enable")
        assert st == 200 and res.get("status") == "running", f"Enable failed: {st} {res}"

        st, _ = await ahttp_json("GET", f"{base}/skills/rules/api/status")
        assert st == 200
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
        if agent_task:
            agent_task.cancel()
        outbound_server.close()
        wol_task.cancel()
        shutil.rmtree(tmp_data, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
