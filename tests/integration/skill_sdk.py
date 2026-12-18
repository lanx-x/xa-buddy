"""Generated SDK entry point, external skills, API proxy and active actions."""
import asyncio
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from mock_agent import MockAgentState, stage_skills

ROOT = Path(__file__).resolve().parents[2]


def request(url, body=None, method=None):
    data = None if body is None else json.dumps(body).encode()
    with urlopen(Request(url, method=method, data=data, headers={"Content-Type": "application/json"}), timeout=5) as res:
        return json.load(res)


async def exercise(root):
    stage_skills(root, "rules", "schedule", "llm", "radio", "music", "wol")
    for name in ("greeting", "denied"):
        folder = root / "skills" / name
        folder.mkdir()
        shutil.copy(ROOT.parent / "xa-buddy-skills/target/debug/examples/greeting", folder / "run")
        (folder / "skill.toml").write_text(f'''id = "{name}"
name = "{name}"
version = "1"
entrypoint = "run"
permissions = ["proactive", "set_volume"]
[triggers]
keywords = ["{name}"]
''')
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    addr = f"127.0.0.1:{port}"
    base = "http://" + addr
    env = dict(PATH=os.environ["PATH"], HOME=str(root), NO_PROXY="*")
    server = subprocess.Popen([ROOT / "target/debug/xa-server", "--bind", addr, "--skills-dir", "skills"],
                              cwd=root, env=env)
    connection = None
    try:
        async with asyncio.timeout(12):
            while True:
                try:
                    skills = await asyncio.to_thread(request, base + "/api/v1/skills")
                    if len([s for s in skills if s["status"] == "running"]) == 8:
                        break
                except URLError:
                    pass
                await asyncio.sleep(.1)
        granted = await asyncio.to_thread(request, base + "/api/v1/skills/denied/permissions",
                                          {"version": "1", "permissions": ["proactive"]}, "PUT")
        assert granted["granted_permissions"] == ["proactive"]
        agent = MockAgentState("fixture")
        connection = asyncio.create_task(agent.connect(port))
        await asyncio.wait_for(agent.connected.wait(), 5)
        rules_url = base + "/skills/rules/api/config"
        local = {"id": "hello", "enabled": True, "keywords": ["你好"],
                 "response": {"mode": "local", "actions": [{"type": "speak", "text": "你好呀"}]}}
        saved = await asyncio.to_thread(request, rules_url, {"rules": [local]}, "PUT")
        local["response"]["actions"][0]["expect_reply"] = {}
        try:
            await asyncio.to_thread(request, rules_url, {"rules": [local]}, "PUT")
        except HTTPError as error:
            assert error.code == 400
        else:
            raise AssertionError("local rules must reject expect_reply")
        assert await asyncio.to_thread(request, rules_url) == saved
        preview = await asyncio.to_thread(request, base + "/skills/rules/api/test",
                                          {"text": "你好", "dry_run": True})
        assert preview["actions"] == saved["rules"][0]["response"]["actions"]
        assert not agent.speaks
        for path in ["music/api/servers", "radio/api/config", "llm/api/providers", "wol/api/hosts"]:
            await asyncio.to_thread(request, base + "/skills/" + path)
        result = await asyncio.to_thread(request, base + "/skills/schedule/api/test-summary", {})
        assert result["accepted"] and result["text"] in agent.speaks
        agent.commands.clear()
        try:
            await asyncio.to_thread(request, base + "/skills/denied/api/announce", "fixture")
        except HTTPError as error:
            assert error.code == 403, error
        else:
            raise AssertionError("missing volume permission")
        assert not any(k in ("playback_ctrl", "speak") for k, _ in agent.commands)
        result = await asyncio.to_thread(request, base + "/skills/greeting/api/announce", "fixture")
        assert result == {"media_session_id": None}
        assert [k for k, _ in agent.commands if k in ("playback_ctrl", "speak")] == ["playback_ctrl", "speak"]
        assert agent.speaks[-1] == "你好"
        print("SDK entry, skill APIs, permissions and ordered execution passed")
    finally:
        if connection:
            connection.cancel()
        server.terminate()
        try:
            server.wait(5)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        asyncio.run(exercise(Path(directory)))
