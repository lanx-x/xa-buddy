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
import json, os, sys, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

# Paths must still refer to the server data tree after changing into the skill directory.
root = os.environ['XA_DATA_DIR']
assert os.path.isabs(root) and os.path.isdir(root)
assert os.environ['XA_CONFIG_PATH'] == os.path.join(root, 'config.json')
assert os.path.isfile('skill.toml')

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if self.path.startswith('/audio/'):
            assert self.headers['Authorization']=='Bearer '+os.environ['XA_SKILL_SECRET']
        self.send_response(200)
        self.send_header("Content-Type", "audio/mpeg")
        self.end_headers()
        self.wfile.write(b"{}" if self.path == "/health" else self.path.encode())

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        if self.path=='/invoke/media':
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"actions":[]}')
            return
        assert req['session_id']
        if req['text']=='quiz deny':
            call=urllib.request.Request(os.environ['XA_CORE_API_URL']+'/actions',
                data=json.dumps(dict(device_id=req['device_id'],actions=[dict(type='speak',text='bad')])).encode(),
                headers={'Content-Type':'application/json','Authorization':'Bearer '+os.environ['XA_SKILL_SECRET'],
                         'x-xa-panel':'spoofed'})
            try: urllib.request.urlopen(call,timeout=3)
            except urllib.error.HTTPError as exc: assert exc.code==403
            else: raise AssertionError('forged panel accepted')
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"handled":true,"actions":[{"type":"play_audio","source":{"type":"file","path":"one.mp3"}},{"type":"pause"}]}')
            return
        print('diagnostic on stderr',file=sys.stderr,flush=True)
        print(json.dumps(dict(level="WARN", event="fixture.notice",message="test notice",
             skill_id="wrong", fields={"authorization":"Bearer SECRET_VALUE","text":req["text"]})), flush=True)
        if req['text']=='quiz music':
            action=dict(type="play_media",title="Test song",duration_sec=218,
                        source=dict(type="url",url="https://example.local/music.mp3",direct=True))
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps(dict(handled=True,actions=[action])).encode())
            return
        name = 'two' if req.get('in_session') else 'one'
        self.send_response(200)
        self.send_header('Content-Type','application/json')
        self.end_headers()
        action = dict(type='play_audio', source=dict(type='file', path='one.mp3')
                      if name == 'one' else dict(type='stream', id=name))
        if name == 'one':
            action['expect_reply'] = {}
        self.wfile.write(json.dumps(dict(handled=True, actions=[action])).encode())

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
        # Subscribe after connection. The first playback change must not imply a new connection.
        events = urllib.request.urlopen(base+'/api/v1/events', timeout=3)
        def read_turn():
            seen = []
            for line in events:
                if not line.startswith(b'data:'):
                    continue
                row = json.loads(line[5:])
                kind = row['event_type']
                if kind == 'device_status':
                    assert row['change'] == 'playback', row
                    seen.append(row['playback_status'])
                elif kind in ('voice_received', 'mic_opened', 'voice_activity'):
                    seen.append(kind)
                    assert row['dialog_id'] == turn
                    if kind == 'voice_received':
                        assert row['text'] == phrase
                    if kind == 'voice_activity':
                        assert not row['failed'] and row['matched_skill'] == 'quiz'
                        return seen
            raise AssertionError('missing turn result')

        for turn, phrase in [('one', 'quiz'), ('two', '答案')]:
            await send('preempt_event', stage='suppressed', dialog_id=turn)
            await send('voice_command', dialog_id=turn, text=phrase)
            await send('preempt_event', stage='dialog_finish', dialog_id=turn,
                       counts=dict(speech=50, display=50, other=1))
            play = await expect('play_url')
            await send('playback_state', status='playing', event='state_changed',
                       playback_id=play['playback_id'])
            url = play['url']
            assert url.startswith(base + '/audio/reply/'), url
            assert await asyncio.to_thread(fetch, url) == (b'/one.mp3' if turn=='one' else b'/audio/two')
            await send('playback_state', status='idle', event='finished', playback_id='stale')
            await expect(None, .35)
            await send('playback_state', status='idle', event='finished',
                       playback_id=play['playback_id'])
            if turn == 'one':
                await expect('reopen_mic')
            await expect(None, .5)
            expected = ['voice_received', 'playing', 'idle']
            if turn == 'one':
                expected.append('mic_opened')
            seen = await asyncio.to_thread(read_turn)
            assert seen == expected + ['voice_activity'], seen
            try:
                await asyncio.to_thread(fetch, url)
                raise AssertionError('expired audio still available')
            except HTTPError as exc:
                assert exc.code == 404

        events.close()

        def logs(query=''):
            return json.loads(fetch(base+'/api/v1/logs?tail=2000&'+query))['logs']

        entries = await asyncio.to_thread(logs)
        assert len([e for e in entries if e['event']=='preempt.suppressed' and e['level']=='INFO']) == 2
        assert [e['fields']['timeout_secs'] for e in entries if e['event']=='session.waiting'] == [10]
        summaries = [e for e in entries if e['event']=='preempt.summary']
        assert len(summaries)==2 and all(e['level']=='DEBUG' and e['fields']['total']==101 for e in summaries)
        assert any(e['fields'].get('authorization')=='Bearer SECRET_VALUE' for e in entries)
        assert [e['fields']['text'] for e in entries if e['event']=='dialog.started'] == ['quiz', '答案']
        assert any(e['level']=='INFO' and e.get('stream')=='stderr' and e['message']=='diagnostic on stderr' for e in entries)
        notices = await asyncio.to_thread(logs,'skill_id=quiz&level=WARN&event=fixture.notice')
        assert len(notices)==2 and all(e['level']=='WARN' for e in notices)
        conversations = await asyncio.to_thread(logs,'conversations=true&device_id=speaker-01&backend=agent')
        starts = [e for e in conversations if e['event']=='dialog.started']
        assert [e['dialog_id'] for e in starts]==['one','two'], starts
        assert starts[0]['session_id']==starts[1]['session_id']
        for turn in ('one','two'):
            rows = [e for e in conversations if e['dialog_id']==turn]
            events = [e['event'] for e in rows]
            assert events.index('audio.registered') < events.index('audio.response') < events.index('playback.finished') < events.index('audio.revoked'), events
            ids = {e['playback_id'] for e in rows if e['event'] in ('audio.registered','audio.response','playback.finished','audio.revoked')}
            assert len(ids)==1, ids
            if turn=='one':
                assert events.index('mic.opened')>events.index('playback.finished')
            else:
                assert 'mic.opened' not in events
        skill = json.loads(fetch(base+'/api/v1/skills/quiz/logs'))['logs']
        assert set(e['id'] for e in skill)==set(e['id'] for e in entries if e.get('skill_id')=='quiz')
        with urllib.request.urlopen(base+'/api/v1/events', timeout=3) as stream:
            await send('voice_command', dialog_id='miss', text='没有触发的语句', voiceprint_name='测试用户')
            await expect(None, .5)
            def read_activity():
                for line in stream:
                    if line.startswith(b'data:'):
                        data = json.loads(line[5:])
                        if data.get('dialog_id') == 'miss' and 'matched_skill' in data:
                            return data
                raise AssertionError('missing voice activity')
            activity = await asyncio.to_thread(read_activity)
            assert activity['text']=='没有触发的语句' and activity['voiceprint_name']=='测试用户'
            assert activity['matched_skill'] is None
        missed = logs('conversations=true&dialog_id=miss')
        assert any(e['event']=='dialog.started' and e['fields']['text']=='没有触发的语句' and e['fields']['voiceprint_name']=='测试用户' for e in missed), missed
        assert any(e['event']=='dialog.finished' and not e['fields']['handled'] for e in missed), missed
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
        assert any(e['event']=='dialog.cancelled' for e in logs('dialog_id=interrupted'))
        await send('voice_command',dialog_id='denied',text='quiz deny')
        await expect('dialog_finished')
        assert any(e['event']=='dialog.error' and 'media_control' in str(e) for e in logs('dialog_id=denied'))
        await send('voice_command', dialog_id='music', text='quiz music')
        track = await expect('play_url')
        await expect('dialog_finished')
        def media_rows():
            return logs('conversations=true&dialog_id=music&skill_id=quiz')
        rows = media_rows()
        assert [e['event'] for e in rows if e['event'].startswith('media.')] == ['media.requested','media.ack'], rows
        response = next(e['fields']['response'] for e in rows if e['event']=='skill.responded')
        assert response['handled'] and response['actions'][0]['type']=='play_media'
        await send('playback_state', status='idle', event='finished', playback_id=track['playback_id'])
        await expect(None,.2)
        warning = next(e for e in media_rows() if e['event']=='media.early_finish')
        assert warning['level']=='WARN' and warning['fields']['title']=='Test song'
        assert warning['fields']['duration_sec']==218 and not warning['fields']['reported_playing']
        for _ in range(2):
            await send('playback_state', status='playing', event='state_changed', playback_id=track['playback_id'])
        await expect(None,.2)
        rows = media_rows()
        assert len({e['session_id'] for e in rows}) == 1
        assert [e['event'] for e in rows if e['event'].startswith('media.')] == [
            'media.requested','media.ack','media.early_finish','media.started']
        assert all(e['playback_id']==track['playback_id'] for e in rows if e['event'].startswith('media.'))
        urllib.request.urlopen(urllib.request.Request(base+'/api/v1/skills/quiz/logs',method='DELETE')).close()
        assert not logs('skill_id=quiz') and logs()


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
permissions=["play_media","media_control"]
version="0.1.0"
setup='test -d "$XA_DATA_DIR" && test "$XA_CONFIG_PATH" = "$XA_DATA_DIR/config.json" && test -f skill.toml'
entrypoint="bin/quiz"
[triggers]
priority=90
keywords=["quiz"]
''')
        (quiz/'one.mp3').write_bytes(b'/one.mp3')
        script = quiz / 'bin/quiz'
        script.write_text(SKILL.replace("/usr/bin/env python3", sys.executable))
        script.chmod(0o755)
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            addr = '127.0.0.1:%d' % sock.getsockname()[1]
        base = 'http://' + addr
        data_dir = Path(tmp) / 'data'
        data_dir.mkdir(exist_ok=True)
        (data_dir / 'server_settings.json').write_text(json.dumps({'speaker_server_url': base}))
        env = dict(NO_PROXY="*", PATH=os.environ['PATH'], HOME=tmp)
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
            req = urllib.request.Request(base + '/api/v1/skills/quiz/permissions',
                data=json.dumps(dict(version='0.1.0', permissions=['play_media'])).encode(),
                method='PUT', headers={'Content-Type':'application/json'})
            granted = json.loads(await asyncio.to_thread(fetch, req))
            assert granted['granted_permissions'] == ['play_media']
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
