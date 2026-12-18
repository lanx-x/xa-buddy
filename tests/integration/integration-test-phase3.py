#!/usr/bin/env python3
"""
Phase 3 End-to-End Integration Test for xa-buddy.

Launches:
  1. Mock LX06 xa-agent (WebSocket server)
  2. Mock Jellyfin media server (Users, Views/Libraries, Audio Search, HTTP Range Stream)
  3. Mock iCalendar (.ics) HTTP server
  4. Real `xa-server` binary (with rust-embed React Web UI) spawning all 4 official Skills:
     `wol`, `rules`, `jellyfin`, `schedule`

Verifies all Phase 3 acceptance criteria:
  - Embedded React Web Shell served directly at `/` + custom Skill UIs at `/skills/jellyfin/ui/` & `/skills/schedule/ui/`
  - Adding & testing Jellyfin media library, searching tracks, voice playback, and `track_finished` auto-advance
  - Signed HTTP `Range` proxy audio streaming via `/audio/reply/{token}`
  - Schedule `.ics` subscription + weekly timetable, voice query, and DND-aware reminder/summary broadcast
"""

import os
import asyncio
import base64
import hashlib
import json
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import date
from pathlib import Path


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def http_req(method, url, body=None, headers=None):
    hdrs = {}
    if body is not None:
        hdrs["Content-Type"] = "application/json"
    if headers:
        hdrs.update(headers)
    data = json.dumps(body).encode("utf-8") if isinstance(body, (dict, list)) else body
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            return resp.status, dict(resp.headers), resp.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


async def ahttp_json(method, url, body=None, headers=None):
    st, hdrs, raw = await asyncio.to_thread(http_req, method, url, body, headers)
    return st, json.loads(raw.decode("utf-8")) if raw else {}


async def ahttp_raw(method, url, headers=None):
    return await asyncio.to_thread(http_req, method, url, None, headers)


from mock_agent import MockAgentState, stage_skills


async def run_mock_jellyfin_and_ics(port: int):
    fake_audio = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"
    today_ymd = date.today().strftime("%Y%m%d")
    ics_body = (
        "BEGIN:VCALENDAR\r\n"
        "VERSION:2.0\r\n"
        "BEGIN:VEVENT\r\n"
        "UID:ics-phase3-1\r\n"
        "SUMMARY:项目评审会议\r\n"
        "LOCATION:大会议室\r\n"
        f"DTSTART:{today_ymd}T150000\r\n"
        f"DTEND:{today_ymd}T160000\r\n"
        "END:VEVENT\r\n"
        "END:VCALENDAR\r\n"
    ).encode("utf-8")

    async def handle(reader, writer):
        try:
            raw = await reader.readuntil(b"\r\n\r\n")
            lines = raw.decode("utf-8", errors="ignore").split("\r\n")
            req_line = lines[0].split(" ")
            path = req_line[1] if len(req_line) > 1 else "/"
            headers = {}
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()

            def respond(status_line, ctype, body_bytes, extra_hdrs=None):
                h = f"HTTP/1.1 {status_line}\r\nContent-Type: {ctype}\r\nContent-Length: {len(body_bytes)}\r\n"
                if extra_hdrs:
                    for k, v in extra_hdrs.items():
                        h += f"{k}: {v}\r\n"
                h += "Connection: close\r\n\r\n"
                writer.write(h.encode("utf-8") + body_bytes)

            if path == "/calendar.ics":
                respond("200 OK", "text/calendar; charset=utf-8", ics_body)
            elif path == "/Users":
                if headers.get("x-emby-token") != "jf-secret-key":
                    respond("401 Unauthorized", "application/json", b'{"error":"bad token"}')
                else:
                    respond("200 OK", "application/json", json.dumps([{"Id": "user-1", "Name": "admin"}]).encode())
            elif path.startswith("/Users/user-1/Views"):
                respond(
                    "200 OK",
                    "application/json",
                    json.dumps(
                        {"Items": [{"Id": "lib-music-1", "Name": "无损音乐", "CollectionType": "music"}]}
                    ).encode(),
                )
            elif path.startswith("/Users/user-1/Items"):
                items = [
                    {
                        "Id": "track-001",
                        "Name": "晴天",
                        "Artists": ["周杰伦"],
                        "Album": "叶惠美",
                        "RunTimeTicks": 40000000,
                    },
                    {
                        "Id": "track-002",
                        "Name": "七里香",
                        "Artists": ["周杰伦"],
                        "Album": "七里香",
                        "RunTimeTicks": 2990000000,
                    },
                ]
                respond("200 OK", "application/json", json.dumps({"Items": items}).encode())
            elif path.startswith("/Audio/") and "/stream" in path:
                rng = headers.get("range", "")
                if rng.startswith("bytes="):
                    start_s, end_s = rng[6:].split("-", 1)
                    start = int(start_s)
                    end = int(end_s) if end_s else len(fake_audio) - 1
                    chunk = fake_audio[start : end + 1]
                    respond(
                        "206 Partial Content",
                        "audio/mpeg",
                        chunk,
                        {
                            "Accept-Ranges": "bytes",
                            "Content-Range": f"bytes {start}-{end}/{len(fake_audio)}",
                        },
                    )
                else:
                    respond("200 OK", "audio/mpeg", fake_audio, {"Accept-Ranges": "bytes"})
            else:
                respond("404 Not Found", "application/json", b'{"error":"not found"}')
            await writer.drain()
        finally:
            writer.close()

    return await asyncio.start_server(handle, "127.0.0.1", port)


async def main():
    repo_root = Path(__file__).resolve().parents[2]
    server_bin = repo_root / "target" / "debug" / "xa-server"
    server_port = free_port()
    mock_http_port = free_port()
    tmp_data = Path(tempfile.mkdtemp(prefix="xa-phase3-e2e-"))
    (tmp_data / "server_settings.json").write_text(json.dumps({"speaker_server_url": f"http://127.0.0.1:{server_port}"}))

    agent_state = MockAgentState("lx06-phase3")
    mock_http = await run_mock_jellyfin_and_ics(mock_http_port)

    agent_task = None
    stage_skills(tmp_data, "wol", "rules", "music", "schedule")
    proc = subprocess.Popen(
        [
            str(server_bin),
            "--bind",
            f"127.0.0.1:{server_port}",
            "--data-dir",
            str(tmp_data),
            "--skills-dir",
            str(tmp_data / "skills"),
        ],
        cwd=str(repo_root),
        env=dict(os.environ),
        stdout=None,
        stderr=subprocess.STDOUT,
        text=True,
    )

    base = f"http://127.0.0.1:{server_port}"
    try:
        # 1. Wait for all 4 skills to run
        print("[1/5] Waiting for xa-server and all 4 official skills (wol, rules, music, schedule)...")
        deadline = time.time() + 15
        ready = False
        while time.time() < deadline:
            try:
                st, skills = await ahttp_json("GET", f"{base}/api/v1/skills")
                if st == 200:
                    by_id = {s["id"]: s for s in skills}
                    if all(by_id.get(k, {}).get("status") == "running" for k in ("wol", "rules", "music", "schedule")):
                        ready = True
                        break
            except Exception:
                pass
            await asyncio.sleep(0.25)
        assert ready, "Not all 4 skills reached running state"
        print("      OK: All 4 official skills are running.")

        # 2. Verify embedded React Web shell & Skill UI mounts
        print("[2/5] Verifying rust-embed React Web Shell and Skill custom UIs...")
        st, _, html = await ahttp_raw("GET", f"{base}/")
        assert st == 200 and b"xa-buddy" in html and b"/assets/" in html, f"Embedded SPA check failed: {st}"
        st, _, jf_ui = await ahttp_raw("GET", f"{base}/skills/music/ui/")
        assert st == 200 and b"Jellyfin" in jf_ui and "飞牛音乐".encode("utf-8") in jf_ui
        st, _, sc_ui = await ahttp_raw("GET", f"{base}/skills/schedule/ui/")
        assert st == 200 and "日程管理".encode("utf-8") in sc_ui
        print("      OK: Embedded SPA + Music UI + Schedule UI served directly from xa-server.")

        agent_task = asyncio.create_task(agent_state.connect(server_port))
        await asyncio.wait_for(agent_state.connected.wait(), timeout=5.0)

        # 3. Music: add media library, test connection, proxy Range stream, voice play + track_finished auto-advance
        print("[3/5] Testing xa-skill-music (add/edit library, search, proxy Range stream, voice play, auto-advance)...")
        st, _ = await ahttp_json(
            "PUT",
            f"{base}/skills/music/api/settings",
            {"stream_mode": "proxy", "default_device_id": "lx06-phase3"},
        )
        assert st == 200

        st, add_res = await ahttp_json(
            "POST",
            f"{base}/skills/music/api/servers",
            {
                "name": "家庭 Jellyfin",
                "kind": "jellyfin",
                "base_url": f"http://127.0.0.1:{mock_http_port}",
                "api_key": "jf-secret-key",
                "library_ids": ["lib-music-1"],
                "enabled": True,
            },
        )
        assert st == 200 and add_res.get("ok") is True
        srv_id = add_res["id"]

        # Edit existing library without re-entering api_key
        st, edit_res = await ahttp_json(
            "POST",
            f"{base}/skills/music/api/servers",
            {
                "id": srv_id,
                "name": "家庭 Jellyfin (已编辑)",
                "kind": "jellyfin",
                "base_url": f"http://127.0.0.1:{mock_http_port}",
                "library_ids": ["lib-music-1"],
                "enabled": True,
            },
        )
        assert st == 200 and edit_res.get("id") == srv_id

        st, test_res = await ahttp_json("POST", f"{base}/skills/music/api/servers/{srv_id}/test")
        assert st == 200 and test_res["libraries"][0]["id"] == "lib-music-1", f"Music test failed: {test_res}"

        st, search_res = await ahttp_json(
            "GET", f"{base}/skills/music/api/search?q={urllib.parse.quote('晴天')}"
        )
        assert st == 200 and len(search_res.get("tracks", [])) == 2

        # Voice command: 本地播放晴天
        await agent_state.ws_send_queue.put(
            {
                "msg_id": "vc-jf-1",
                "ts_ms": int(time.time() * 1000),
                "kind": "voice_command",
                "payload": {"dialog_id": "dlg-jf-1", "text": "本地播放音乐", "voiceprint_name": ""},
            }
        )
        deadline = time.time() + 5
        while time.time() < deadline and len(agent_state.play_urls) < 1:
            await asyncio.sleep(0.1)
        assert len(agent_state.play_urls) == 1
        first_stream_url = agent_state.play_urls[0]
        assert "/audio/reply/" in first_stream_url

        # Verify HTTP Range request on the signed stream URL returns 206 Partial Content
        st, hdrs, chunk = await ahttp_raw("GET", first_stream_url, headers={"Range": "bytes=0-9"})
        assert st == 206 and chunk == b"0123456789", f"Range proxy failed: {st} {chunk}"

        # Finish the four-second test track after the buffering grace window.
        await asyncio.sleep(4)
        # Emit track_finished -> auto-advance to 2nd track!
        await agent_state.ws_send_queue.put(
            {
                "msg_id": "pb-fin-1",
                "ts_ms": int(time.time() * 1000),
                "kind": "playback_state",
                "payload": {"status": "idle", "event": "finished"},
            }
        )
        deadline = time.time() + 5
        while time.time() < deadline and len(agent_state.play_urls) < 2:
            await asyncio.sleep(0.1)
        assert len(agent_state.play_urls) >= 2, "Auto-advance on track_finished did not trigger"
        assert (await ahttp_raw("GET", first_stream_url))[0] == 404
        print("      OK: Jellyfin library, voice play, 206 Range stream, and track_finished auto-advance verified.")

        # 4. Schedule: ICS subscription + voice query
        print("[4/5] Testing xa-skill-schedule (.ics subscription, voice query)...")
        st, _ = await ahttp_json(
            "PUT",
            f"{base}/skills/schedule/api/config",
            {
                "default_device_id": "lx06-phase3",
                "daily_summary_enabled": True,
                "daily_summary_time": "07:30",
                "remind_before_minutes": 30,
                "ics_subscriptions": [
                    {
                        "id": "sub-1",
                        "name": "公司日历",
                        "url": f"http://127.0.0.1:{mock_http_port}/calendar.ics",
                        "enabled": True,
                    }
                ],
            },
        )
        assert st == 200
        st, ref_res = await ahttp_json("POST", f"{base}/skills/schedule/api/ics/refresh")
        assert st == 200 and ref_res.get("events") == 1

        # Voice query: 今天有什么日程
        await agent_state.ws_send_queue.put(
            {
                "msg_id": "vc-sc-1",
                "ts_ms": int(time.time() * 1000),
                "kind": "voice_command",
                "payload": {"dialog_id": "dlg-sc-1", "text": "今天有什么日程", "voiceprint_name": ""},
            }
        )
        deadline = time.time() + 5
        while time.time() < deadline and not any("项目评审会议" in s for s in agent_state.speaks):
            await asyncio.sleep(0.1)
        assert any("项目评审会议" in s for s in agent_state.speaks), f"Speaks: {agent_state.speaks}"
        print("      OK: .ics event spoken on voice query.")

        # 5. Schedule summary obeys DND (accepted when off, skipped when DND active)
        print("[5/5] Testing schedule summary DND enforcement...")
        st, res = await ahttp_json("POST", f"{base}/skills/schedule/api/test-summary", {})
        assert st == 200 and res.get("accepted") is True, (st, res)
        async with asyncio.timeout(5):
            while len(agent_state.play_urls) < 3:
                await asyncio.sleep(.05)

        st, _ = await ahttp_json(
            "PUT",
            f"{base}/api/v1/system/dnd",
            {"enabled": True, "start_time": "00:00", "end_time": "00:00", "resume_music_after_interrupt": True},
        )
        assert st == 200
        st, res = await ahttp_json("POST", f"{base}/skills/schedule/api/test-summary", {})
        assert st == 200 and res.get("accepted") is False and res.get("skipped_reason") == "dnd_active"
        print("      OK: Schedule proactive broadcast obeys global DND policy.")

        print("\nALL PHASE 3 INTEGRATION TESTS PASSED!")
        return 0
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        if agent_task:
            agent_task.cancel()
        mock_http.close()
        shutil.rmtree(tmp_data, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
