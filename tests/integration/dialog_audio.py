"""Run after cargo build -p xa-server. Requires Python 3.11+ and websockets >= 14."""
import asyncio
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid
from urllib.error import HTTPError

import websockets

ROOT = Path(__file__).resolve().parents[2]
SKILL = '''#!/usr/bin/env python3
import json, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Paths must still refer to the server data tree after changing into the skill directory.
root = os.environ['XA_DATA_DIR']
assert os.path.isabs(root) and os.path.isdir(root)
assert os.environ['XA_CONFIG_PATH'] == os.path.join(root, 'config.json')
assert os.path.isfile('skill.toml')

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "audio/mpeg")
        self.end_headers()
        self.wfile.write(b"{}" if self.path == "/health" else self.path.encode())

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        name = 'two' if req.get('in_session') else 'one'
        self.send_response(200)
        self.send_header('Content-Type','application/json')
        self.end_headers()
        self.wfile.write(json.dumps(dict(handled=True, continue_session=name=='one',
            reply_audio=dict(url=f'http://{addr}/{name}.mp3'))).encode())

addr = os.environ['XA_SKILL_LISTEN_ADDR']
host, port = addr.split(':')
ThreadingHTTPServer((host,int(port)), Handler).serve_forever()
'''


def fetch(url):
    with urllib.request.urlopen(url, timeout=2) as response:
        return response.read()


async def exercise(base):
    speaker = 'speaker-01'
    async with websockets.connect('ws' + base[4:] + '/api/v1/agent/ws',
                                  additional_headers={'X-Device-Id': speaker}) as ws:
        async def send(kind, **payload):
            msg = dict(msg_id=str(uuid.uuid4()), ts_ms=int(time.time()*1000), kind=kind)
            if payload:
                msg['payload'] = payload
            await ws.send(json.dumps(msg))

        async def expect(kind, timeout=4):
            try:
                async with asyncio.timeout(timeout):
                    while True:
                        msg = json.loads(await ws.recv())
                        cmd = msg['kind']
                        print('received', cmd, flush=True)
                        if cmd == 'ping':
                            await send('pong')
                            continue
                        await send('command_ack', reply_to=msg['msg_id'], ok=True)
                        if cmd == kind:
                            return msg.get('payload', {})
                        assert cmd not in ('reopen_mic', 'play_url'), msg
            except TimeoutError:
                if kind:
                    raise AssertionError(f'missing {kind}')

        await send('hello', device_id=speaker, vendor='xiaomi', model='LX06',
                   hostname='example.local', agent_version='test',
                   speaker_caps=dict(inputs=[], outputs=['media_url'], reopen_mic=True,
                                     capture_all=True, send_udp=False))
        await expect('sync_voice_triggers')
        for turn, phrase in [('one', 'quiz'), ('two', '答案')]:
            await send('voice_command', dialog_id=turn, text=phrase)
            play = await expect('play_url')
            url = play['url']
            assert url.startswith(base + '/audio/reply/'), url
            assert await asyncio.to_thread(fetch, url) == f'/{turn}.mp3'.encode()
            await send('playback_state', status='idle', event='finished', playback_id='stale')
            await expect(None, .35)
            await send('playback_state', status='idle', event='finished',
                       playback_id=play['playback_id'])
            if turn == 'one':
                await expect('reopen_mic')
            await expect(None, .5)
            try:
                await asyncio.to_thread(fetch, url)
                raise AssertionError('expired audio still available')
            except HTTPError as exc:
                assert exc.code == 404

        await send('voice_command', dialog_id='interrupted', text='quiz')
        pending = await expect('play_url')
        await send('voice_command', dialog_id='stop', text='停止')
        await expect('dialog_finished')
        await send('playback_state', status='idle', event='finished',
                   playback_id=pending['playback_id'])
        await expect(None, .5)
        try:
            await asyncio.to_thread(fetch, pending['url'])
            raise AssertionError('cancelled relay still available')
        except HTTPError as exc:
            assert exc.code == 404


async def main():
    with tempfile.TemporaryDirectory() as tmp:
        skills = Path(tmp) / 'skills'
        # Exercise both make dev's target/debug fallback and a custom script after setup.
        dev = skills / 'dev-test'
        dev.mkdir(parents=True)
        (dev / 'skill.toml').write_text('''id="dev-test"
name="Dev test"
version="0.1.0"
entrypoint="bin/dev-test"
''')
        binary = Path(tmp) / 'target/debug/dev-test'
        binary.parent.mkdir(parents=True)
        binary.write_text(SKILL.replace("/usr/bin/env python3", sys.executable))
        binary.chmod(0o755)
        quiz = Path(tmp) / 'data/custom-skills/quiz'
        (quiz / 'bin').mkdir(parents=True)
        (quiz / 'skill.toml').write_text('''id="quiz"
name="Quiz"
version="0.1.0"
setup='test -d "$XA_DATA_DIR" && test "$XA_CONFIG_PATH" = "$XA_DATA_DIR/config.json" && test -f skill.toml'
entrypoint="bin/quiz"
[triggers]
priority=90
keywords=["quiz"]
''')
        script = quiz / 'bin/quiz'
        script.write_text(SKILL.replace("/usr/bin/env python3", sys.executable))
        script.chmod(0o755)
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            addr = '127.0.0.1:%d' % sock.getsockname()[1]
        base = 'http://' + addr
        env = dict(NO_PROXY="*", PATH=os.environ['PATH'], XA_AUDIO_BASE_URL=base, HOME=tmp)
        server = subprocess.Popen([ROOT / 'target/debug/xa-server', '--bind', addr,
                                   '--data-dir', 'data', '--skills-dir', 'skills'], cwd=tmp, env=env)
        try:
            for _ in range(100):
                assert server.poll() is None
                try:
                    data = await asyncio.to_thread(fetch, base + '/api/v1/skills')
                    states = {item['id']: item['status'] for item in json.loads(data)}
                    if states == {'quiz': 'running', 'dev-test': 'running'}:
                        break
                except OSError:
                    pass
                await asyncio.sleep(.1)
            else:
                raise AssertionError('skill startup failed')
            await exercise(base)
        finally:
            server.terminate()
            try:
                server.wait(5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == '__main__':
    asyncio.run(main())
