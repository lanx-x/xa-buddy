"""Run a temporary HTTP skill and a simulated speaker against the real server."""
import asyncio
import contextlib
import datetime
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid

from mock_agent import MockAgentState

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = r'''
import json, os, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass

    def respond(self, result):
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        self.wfile.write(json.dumps(result).encode())

    def do_GET(self):
        assert self.path == '/health'
        self.respond({'status': 'ok', 'skill_id': os.environ['XA_SKILL_ID']})

    def do_POST(self):
        assert self.headers['Authorization'] == 'Bearer ' + os.environ['XA_SKILL_SECRET']
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        name = req.get('cron_id', 'event')
        with open('calls', 'a') as f:
            f.write(json.dumps(req) + '\n')
        if name == 'slow':
            time.sleep(1.35)
            return self.respond({'actions': []})
        if name == 'event':
            assert self.path == '/invoke/event'
            assert req['device_id'] == 'fixture' and req['event'] == 'state_changed'
            return self.respond({'actions': [{'type':'set_volume','value': 43}]})
        assert self.path == '/invoke/cron'
        volume = {'tick':42, 'denied':99, 'changed':45}[name]
        self.respond({'device_id':'default','actions':[{'type':'set_volume','value':volume}]})

host,port = os.environ['XA_SKILL_LISTEN_ADDR'].split(':')
ThreadingHTTPServer((host,int(port)), Handler).serve_forever()
'''


def install(root, name, jobs):
    folder = root / 'data/custom-skills' / name
    folder.mkdir(parents=True, exist_ok=True)
    entry = folder / 'run'
    if not entry.exists():
        entry.write_text('#!' + sys.executable + '\n' + SCRIPT)
        entry.chmod(0o755)
    events = ['playback_state_changed'] if name == 'clock' else []
    manifest = f"""id = "{name}"
name = "{name}"
version = "1"
entrypoint = "run"
permissions = ["set_volume", "proactive"]
[triggers]
events = {json.dumps(events)}
"""
    for job in jobs:
        manifest += f'[[crons]]\nid = "{job}"\nexpr = "* * * * * *"\n'
    (folder / 'skill.toml').write_text(manifest)
    return folder / 'calls'


async def wait_for(check):
    async with asyncio.timeout(8):
        while not check():
            await asyncio.sleep(.05)


async def main(root):
    calls = install(root, 'clock', ['tick', 'slow'])
    denied = install(root, 'untrusted', ['denied'])

    def timestamps(name):
        if not calls.exists():
            return []
        rows = [json.loads(line) for line in calls.read_text().splitlines()]
        return [datetime.datetime.fromisoformat(r['triggered_at'])
                for r in rows if r.get('cron_id') == name]

    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    addr = f'127.0.0.1:{port}'
    base = 'http://' + addr + '/api/v1/'

    def request(path, body=None):
        data = json.dumps(body).encode() if body is not None else None
        req = urllib.request.Request(base + path, data=data, method='PUT' if data else 'POST',
                                     headers={'Content-Type': 'application/json'})
        with urllib.request.urlopen(req, timeout=6) as res:
            return json.load(res)

    agent = MockAgentState('fixture')

    def volumes():
        return [p['action']['set_volume']['volume'] for cmd, p in agent.commands
                if cmd == 'playback_ctrl' and 'set_volume' in p['action']]

    env = dict(PATH=os.environ['PATH'], HOME=str(root), NO_PROXY='*', TZ='UTC')
    proc = subprocess.Popen([ROOT / 'target/debug/xa-server', '--bind', addr, '--data-dir', 'data',
                             '--skills-dir', 'skills'], cwd=root, env=env)
    connection = None
    try:
        await wait_for(lambda: calls.exists() and denied.exists())
        for skill_id, permissions in [('clock', ['set_volume', 'proactive']), ('untrusted', ['set_volume'])]:
            granted = await asyncio.to_thread(request, f'skills/{skill_id}/permissions',
                                              dict(version='1', permissions=permissions))
            assert sorted(granted['granted_permissions']) == sorted(permissions)
        connection = asyncio.create_task(agent.connect(port))
        await asyncio.wait_for(agent.connected.wait(), 5)
        await wait_for(lambda: 42 in volumes())
        await agent.ws_send_queue.put(dict(kind='playback_state', msg_id=str(uuid.uuid4()),
            ts_ms=int(time.time()*1000), payload=dict(status='playing',event='state_changed')))
        await wait_for(lambda: 43 in volumes())
        await wait_for(lambda: len(timestamps('slow')) >= 2)
        ticks = timestamps('tick')
        assert len(ticks) == len(set(ticks)) >= 3
        assert all(t.utcoffset() == datetime.timedelta(0) and not t.microsecond for t in ticks)
        slow = timestamps('slow')
        assert (slow[1]-slow[0]).total_seconds() >= 2
        assert 99 not in volumes()
        print('cron, event, local time, non-overlap and missing proactive grant passed')

        await asyncio.to_thread(request, 'system/dnd', dict(enabled=True, start_time='00:00',
                                end_time='00:00', resume_music_after_interrupt=True))
        await asyncio.sleep(.2)
        before = volumes()
        n = len(timestamps('tick'))
        await wait_for(lambda: len(timestamps('tick')) > n)
        await asyncio.sleep(.2)
        assert volumes() == before
        await asyncio.to_thread(request, 'skills/clock/disable')
        count = len(timestamps('tick'))
        await asyncio.sleep(1.2)
        assert len(timestamps('tick')) == count
        await asyncio.to_thread(request, 'system/dnd', dict(enabled=False, start_time='00:00',
                                end_time='00:00', resume_music_after_interrupt=True))
        await asyncio.to_thread(request, 'skills/clock/enable')
        await wait_for(lambda: len(volumes()) > len(before))
        install(root, 'clock', ['changed', 'changed'])
        try:
            await asyncio.to_thread(request, 'skills/clock/restart')
            raise AssertionError('duplicate job accepted')
        except urllib.error.HTTPError as err:
            assert err.code == 400 and b'duplicate cron id' in err.read()
        install(root, 'clock', ['changed'])
        await asyncio.to_thread(request, 'skills/clock/restart')
        await asyncio.to_thread(request, 'skills/rescan')
        await wait_for(lambda: volumes().count(45) >= 2)
        changed = timestamps('changed')
        assert len(changed) == len(set(changed))
        assert volumes()[-2:] == [45, 45] and 99 not in volumes()
        print('DND, disable, enable, validation, restart and rescan passed')
    finally:
        if connection:
            connection.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await connection
        proc.terminate()
        proc.wait(8)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as directory:
        asyncio.run(main(Path(directory)))
