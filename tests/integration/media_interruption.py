"""Media interruption/resume, pause stickiness, global stop, DND resume policy and TTS interruption."""
import asyncio
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid
from pathlib import Path

from mock_agent import MockAgentState

ROOT = Path(__file__).resolve().parents[2]
LONG_TTS = "这是一段用于验证长文本播报被语音指令打断的测试内容。" * 4

MEDIA_SKILL = r'''#!/usr/bin/env python3
import json, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TRACK_URL = 'https://example.local/stream.mp3'
EVENTS = os.path.join(os.getcwd(), 'media-events.jsonl')

def record(data):
    with open(EVENTS, 'a', encoding='utf-8') as f:
        f.write(json.dumps(data, ensure_ascii=False) + '\n')

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def reply(self, data):
        raw = json.dumps(data, ensure_ascii=False).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)
    def do_GET(self):
        if self.path == '/health':
            self.reply({'status': 'ok', 'skill_id': os.environ['XA_SKILL_ID']})
        else:
            self.reply({})
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])) or b'{}')
        if self.path == '/invoke/media':
            record(req)
            if req.get('event') == 'resume_requested':
                self.reply({'actions': [{
                    'type': 'play_media',
                    'source': {'type': 'url', 'url': TRACK_URL, 'direct': True},
                    'title': 'Test Track',
                    'duration_sec': 1200,
                    'seek_ms': req.get('position_ms'),
                    'resumable': True,
                }]})
            else:
                self.reply({'actions': []})
            return
        record({'voice': req.get('text'), 'dialog_id': req.get('dialog_id')})
        if req.get('text') == 'playmusic':
            self.reply({'handled': True, 'actions': [{
                'type': 'play_media',
                'source': {'type': 'url', 'url': TRACK_URL, 'direct': True},
                'title': 'Test Track',
                'duration_sec': 1200,
                'resumable': True,
            }]})
        elif req.get('text') == 'pausemusic':
            self.reply({'handled': True, 'actions': [{'type': 'pause'}]})
        else:
            self.reply({'handled': False, 'actions': []})

host, port = os.environ['XA_SKILL_LISTEN_ADDR'].split(':')
ThreadingHTTPServer((host, int(port)), Handler).serve_forever()
'''

CHAT_SKILL = r'''#!/usr/bin/env python3
import json, os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LONG_TTS = __LONG_TTS__

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def reply(self, data):
        raw = json.dumps(data, ensure_ascii=False).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)
    def do_GET(self):
        if self.path == '/health':
            self.reply({'status': 'ok', 'skill_id': os.environ['XA_SKILL_ID']})
        else:
            self.reply({})
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])) or b'{}')
        if self.path == '/invoke/media':
            self.reply({'actions': []})
            return
        text = req.get('text')
        if text == 'longtts':
            self.reply({'handled': True, 'actions': [{'type': 'speak', 'text': LONG_TTS}]})
        elif text == 'reply':
            self.reply({'handled': True, 'actions': [{'type': 'speak', 'text': 'NEW_REPLY'}]})
        else:
            self.reply({'handled': False, 'actions': []})

host, port = os.environ['XA_SKILL_LISTEN_ADDR'].split(':')
ThreadingHTTPServer((host, int(port)), Handler).serve_forever()
'''


def install_skill(root, skill_id, script, permissions, keywords):
    folder = root / 'data/custom-skills' / skill_id
    (folder / 'bin').mkdir(parents=True, exist_ok=True)
    entry = folder / 'bin' / skill_id
    entry.write_text(script.replace('#!/usr/bin/env python3', '#!' + sys.executable, 1))
    entry.chmod(0o755)
    manifest = f'''id = "{skill_id}"
name = "{skill_id}"
version = "0.1.0"
entrypoint = "bin/{skill_id}"
permissions = {json.dumps(permissions)}
[triggers]
priority = 90
keywords = {json.dumps(keywords)}
'''
    (folder / 'skill.toml').write_text(manifest)


def http_json(method, url, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method,
                                 headers={'Content-Type': 'application/json'} if data else {})
    with urllib.request.urlopen(req, timeout=5) as response:
        raw = response.read()
        return json.loads(raw) if raw else {}


async def wait_for(predicate, timeout=7.0, message='condition not met'):
    try:
        async with asyncio.timeout(timeout):
            while not predicate():
                await asyncio.sleep(0.05)
    except TimeoutError as exc:
        raise AssertionError(message) from exc


async def exercise(base, root, agent):
    device_id = agent.device_id
    events_file = root / 'data/custom-skills/media/media-events.jsonl'

    def media_events():
        if not events_file.exists():
            return []
        return [json.loads(line) for line in events_file.read_text(encoding='utf-8').splitlines() if line.strip()]

    def resumes():
        return [entry for entry in media_events() if entry.get('event') == 'resume_requested']

    def plays():
        return [payload for kind, payload in agent.commands if kind == 'play_url']

    def active_media():
        devices = http_json('GET', base + '/api/v1/devices')
        for device in devices:
            if device['device_id'] == device_id:
                return device.get('active_media')
        return None

    async def send(kind, **payload):
        await agent.ws_send_queue.put(dict(
            kind=kind,
            payload=payload,
            msg_id=str(uuid.uuid4()),
            ts_ms=int(time.time() * 1000),
        ))

    async def voice(text, dialog_id):
        await send('voice_command', text=text, dialog_id=dialog_id, voiceprint_name='')

    async def start_music(dialog_id, position_ms):
        before = len(plays())
        await voice('playmusic', dialog_id)
        await wait_for(lambda: len(plays()) > before, message='play_media did not produce play_url')
        track = plays()[-1]
        assert track.get('seek_ms') is None, track
        await send('playback_state', status='playing', event='state_changed',
                   playback_id=track['playback_id'], position_ms=position_ms)
        await asyncio.sleep(0.25)
        return track

    # 1. Interrupting a playing track with a skill reply resumes from the frozen position.
    first_track = await start_music('play-one', 30_000)
    resume_count = len(resumes())
    play_count = len(plays())
    speaks_before = len(agent.speaks)
    await voice('reply', 'interrupt-one')
    await wait_for(lambda: len(agent.speaks) > speaks_before and agent.speaks[-1] == 'NEW_REPLY',
                   message='interrupting skill reply was not spoken')
    await wait_for(lambda: len(resumes()) > resume_count, timeout=8,
                   message='ResumeRequested was not dispatched after dialog grace')
    resume = resumes()[-1]
    assert resume['position_ms'] is not None and resume['position_ms'] >= 30_000, resume
    await wait_for(lambda: len(plays()) > play_count,
                   message='resumed media was not dispatched to the speaker')
    resumed_track = plays()[-1]
    assert resumed_track['playback_id'] != first_track['playback_id']
    assert resumed_track.get('seek_ms') == resume['position_ms'], resumed_track
    assert any(kind == 'playback_ctrl' and payload == {'action': 'pause'}
               for kind, payload in agent.commands), agent.commands
    assert not any(entry.get('voice') == 'reply' for entry in media_events())
    print('interrupting skill reply resumes media from paused position: passed')

    # 2. User pause before an interrupting reply must remain paused and never auto-resume.
    await send('playback_state', status='playing', event='state_changed',
               playback_id=resumed_track['playback_id'], position_ms=31_000)
    await asyncio.sleep(0.2)
    await voice('pausemusic', 'pause-one')
    await wait_for(lambda: (active_media() or {}).get('state') == 'paused_by_user',
                   message='media was not marked paused_by_user')
    resumes_before = len(resumes())
    plays_before = len(plays())
    speaks_before = len(agent.speaks)
    await voice('reply', 'interrupt-two')
    await wait_for(lambda: len(agent.speaks) > speaks_before and agent.speaks[-1] == 'NEW_REPLY',
                   message='reply after user pause was not spoken')
    await asyncio.sleep(3.2)
    assert len(resumes()) == resumes_before, 'paused_by_user media must not auto-resume'
    assert len(plays()) == plays_before, 'paused_by_user media must not be replayed'
    assert (active_media() or {}).get('state') == 'paused_by_user'
    print('user-paused media stays paused after interrupting reply: passed')

    # 3. Global stop ("安静") interrupts playback, revokes focus and never resumes.
    await voice('安静', 'quiet-one')
    await wait_for(lambda: any(entry.get('event') == 'focus_lost'
                               and entry.get('reason') == 'stopped_by_user'
                               for entry in media_events()), message='focus_lost(stopped_by_user) missing')
    await wait_for(lambda: any(kind == 'interrupt' for kind, _ in agent.commands),
                   message='global stop did not send interrupt')
    resumes_before = len(resumes())
    plays_before = len(plays())
    await asyncio.sleep(3.2)
    assert len(resumes()) == resumes_before and len(plays()) == plays_before
    assert active_media() is None, active_media()
    stopped_logs = http_json('GET', base + '/api/v1/logs?tail=2000&dialog_id=quiet-one')['logs']
    assert any(entry['event'] == 'dialog.stopped' for entry in stopped_logs), stopped_logs
    assert not any(entry.get('voice') == '安静' for entry in media_events())
    print('global stop silences playback and never resumes: passed')

    # 4. DND policy disabling resume_after_interrupt suppresses automatic resume.
    http_json('PUT', base + '/api/v1/system/dnd', {
        'enabled': False, 'start_time': '00:00', 'end_time': '00:00',
        'resume_music_after_interrupt': False,
    })
    await start_music('play-four', 45_000)
    resumes_before = len(resumes())
    plays_before = len(plays())
    speaks_before = len(agent.speaks)
    await voice('reply', 'interrupt-four')
    await wait_for(lambda: len(agent.speaks) > speaks_before and agent.speaks[-1] == 'NEW_REPLY',
                   message='reply with resume disabled was not spoken')
    await asyncio.sleep(3.2)
    assert len(resumes()) == resumes_before, 'resume must stay disabled by DND policy'
    assert len(plays()) == plays_before
    assert (active_media() or {}).get('state') == 'suspended'
    http_json('PUT', base + '/api/v1/system/dnd', {
        'enabled': False, 'start_time': '00:00', 'end_time': '00:00',
        'resume_music_after_interrupt': True,
    })
    print('resume_after_interrupt=false suppresses resume: passed')

    # Clear the suspended track before the TTS interruption case.
    await voice('安静', 'quiet-two')
    await wait_for(lambda: active_media() is None, message='media focus was not cleared')

    # 5. A new voice command aborts an in-flight long TTS reply and only speaks the new reply.
    agent.defer_speaks = 1
    await voice('longtts', 'long-tts')
    await wait_for(lambda: len(agent.deferred_speaks) == 1,
                   timeout=5, message='long TTS speak command was not observed')
    long_msg_id, long_payload = agent.deferred_speaks[0]
    assert long_payload['text'] == LONG_TTS
    long_index = next(i for i, (kind, payload) in enumerate(agent.commands)
                      if kind == 'speak' and payload.get('dialog_id') == 'long-tts')
    await voice('reply', 'new-reply')
    await wait_for(lambda: any(kind == 'speak' and payload.get('dialog_id') == 'new-reply'
                               and payload['text'] == 'NEW_REPLY'
                               for kind, payload in agent.commands),
                   timeout=5, message='new reply was not spoken after interrupt')
    interrupt_index = next(i for i, (kind, payload) in enumerate(agent.commands)
                           if kind == 'interrupt' and payload.get('dialog_id') == 'new-reply')
    new_index = next(i for i, (kind, payload) in enumerate(agent.commands)
                     if kind == 'speak' and payload.get('dialog_id') == 'new-reply'
                     and payload['text'] == 'NEW_REPLY')
    assert long_index < interrupt_index < new_index, agent.commands
    await wait_for(lambda: any(entry['event'] == 'dialog.finished'
                               for entry in http_json(
                                   'GET', base + '/api/v1/logs?tail=2000&dialog_id=new-reply')['logs']),
                   message='new reply did not finish')
    long_logs = http_json('GET', base + '/api/v1/logs?tail=2000&dialog_id=long-tts')['logs']
    long_events = [entry['event'] for entry in long_logs]
    assert 'dialog.started' in long_events and 'dialog.cancelled' in long_events, long_events
    assert 'dialog.finished' not in long_events, long_events
    assert agent.deferred_speaks[0][0] == long_msg_id
    print('long TTS interrupted by new voice command, only new reply remains: passed')


async def main():
    with tempfile.TemporaryDirectory(prefix='xa-media-') as work:
        root = Path(work)
        (root / 'skills').mkdir()
        install_skill(root, 'media', MEDIA_SKILL, ['play_media', 'media_control'],
                      ['playmusic', 'pausemusic'])
        install_skill(root, 'chat', CHAT_SKILL.replace('__LONG_TTS__', json.dumps(LONG_TTS)), [],
                      ['longtts', 'reply'])
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        base = f'http://127.0.0.1:{port}'
        (root / 'data/server_settings.json').write_text(json.dumps({'speaker_server_url': base}))
        env = dict(NO_PROXY='*', PATH=os.environ['PATH'], HOME=str(root))
        server = subprocess.Popen(
            [ROOT / 'target/debug/xa-server', '--bind', f'127.0.0.1:{port}',
             '--data-dir', 'data', '--skills-dir', 'skills'],
            cwd=root, env=env,
        )
        agent_task = None
        try:
            async with asyncio.timeout(15):
                while True:
                    try:
                        skills = http_json('GET', base + '/api/v1/skills')
                        states = {item['id']: item['status'] for item in skills}
                        if states.get('media') == 'running' and states.get('chat') == 'running':
                            break
                    except Exception:
                        pass
                    await asyncio.sleep(0.1)
            granted = http_json('PUT', base + '/api/v1/skills/media/permissions',
                                {'version': '0.1.0', 'permissions': ['play_media', 'media_control']})
            assert sorted(granted['granted_permissions']) == ['media_control', 'play_media']
            agent = MockAgentState('media-fixture')
            agent_task = asyncio.create_task(agent.connect(port))
            await asyncio.wait_for(agent.connected.wait(), 5)
            await exercise(base, root, agent)
        finally:
            if agent_task:
                agent_task.cancel()
                try:
                    await agent_task
                except asyncio.CancelledError:
                    pass
            server.terminate()
            try:
                server.wait(5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == '__main__':
    asyncio.run(main())
