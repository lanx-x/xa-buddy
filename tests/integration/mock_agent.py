"""Outbound test speaker. Build both sibling workspaces before running phase tests."""
import asyncio
import json
from pathlib import Path
import shutil
import time
import uuid

import websockets


def stage_skills(data, *skills):
    root = Path(__file__).resolve().parents[2]
    external = root.parent / 'xa-buddy-skills'
    for skill in skills:
        name = 'xa-skill-' + skill
        src = external / 'skills' / skill
        dest = data / 'skills' / skill
        (dest / 'bin').mkdir(parents=True)
        shutil.copy(src / 'skill.toml', dest)
        shutil.copytree(src / 'ui', dest / 'ui')
        shutil.copy(external / 'target/debug' / name, dest / 'bin')


class MockAgentState:
    def __init__(self, device_id):
        self.device_id = device_id
        self.speaks = []
        self.play_urls = []
        self.commands = []
        self.ws_send_queue = asyncio.Queue()
        self.connected = asyncio.Event()
        self.playback_id = None
        self.datagrams = []
        self.defer_speaks = 0
        self.deferred_speaks = []

    async def connect(self, port):
        async with websockets.connect(f'ws://127.0.0.1:{port}/api/v1/agent/ws',
                                      additional_headers={'X-Device-Id': self.device_id}) as ws:
            async def send(kind, **payload):
                msg = dict(msg_id=str(uuid.uuid4()), ts_ms=int(time.time()*1000), kind=kind)
                if payload:
                    msg['payload'] = payload
                await ws.send(json.dumps(msg))

            await send('hello', device_id=self.device_id, vendor='xiaomi', model='LX06',
                       hostname='example.local', agent_version='test', speaker_caps={'send_udp': True})

            async def forward():
                while True:
                    msg = await self.ws_send_queue.get()
                    if msg['kind'] == 'playback_state':
                        msg['payload'].setdefault('playback_id', self.playback_id)
                    await ws.send(json.dumps(msg))

            sender = asyncio.create_task(forward())
            try:
                async for data in ws:
                    msg = json.loads(data)
                    cmd = msg['kind']
                    payload = msg.get('payload', {})
                    if cmd == 'ping':
                        await send('pong')
                        continue
                    self.commands.append((cmd, payload))
                    if cmd == 'send_udp':
                        self.datagrams.append(payload)
                    elif cmd == 'speak':
                        self.speaks.append(payload['text'])
                        if self.defer_speaks > 0:
                            self.defer_speaks -= 1
                            self.deferred_speaks.append((msg['msg_id'], payload))
                            continue
                    elif cmd == 'play_url':
                        self.play_urls.append(payload['url'])
                        self.playback_id = payload.get('playback_id')
                    await send('command_ack', reply_to=msg['msg_id'], ok=True)
                    if cmd == 'sync_voice_triggers':
                        self.connected.set()
            finally:
                sender.cancel()
