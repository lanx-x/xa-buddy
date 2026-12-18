import { test } from 'node:test'
import assert from 'node:assert/strict'
import { devicePlayback } from '../src/devicePlayback.ts'

const media = { owner_kind: 'skill', owner_id: 'music', title: '测试曲目', state: 'playing', resumable: true }
const device = (overrides = {}) => ({ online: true, playback_status: 'playing', active_media: media, ...overrides })

test('only confirmed playing media displays a title and enables pause', () => {
  const view = devicePlayback(device())
  assert.equal(view.label, '正在播放')
  assert.equal(view.visibleMedia, media)
  assert.equal(view.canPause, true)
  assert.equal(view.canResume, false)
  const idle = devicePlayback(device({ playback_status: 'idle' }))
  assert.equal(idle.visibleMedia, null)
  assert.equal(idle.label, '空闲')
  assert.equal(idle.canPause, false)
  assert.equal(idle.canResume, false)
})

test('paused or suspended media can resume only when restorable', () => {
  for (const state of ['paused_by_user', 'suspended']) {
    const view = devicePlayback(device({ playback_status: 'idle', active_media: { ...media, state } }))
    assert.equal(view.canResume, true)
    assert.equal(view.canPause, false)
    assert.notEqual(view.mediaLabel, '正在播放')
    assert.equal(devicePlayback(device({ active_media: { ...media, state, resumable: false } })).canResume, false)
  }
})

test('stopped, offline, foreground activity and pending tracks disable invalid actions', () => {
  for (const dev of [
    device({ active_media: null, playback_status: 'paused' }),
    device({ online: false }),
    device({ activity: 'announcing' }),
    device({ active_media: { ...media, state: 'starting' } }),
    device({ active_media: { ...media, state: 'awaiting_next_track' } }),
  ]) {
    const view = devicePlayback(dev)
    assert.equal(view.canResume, false)
    assert.equal(view.canPause, false)
    assert.equal(view.visibleMedia, null)
  }
})

test('native media paused by the user resumes only with confirmed paused hardware', () => {
  const native = { owner_kind: 'factory', state: 'paused_by_user', resumable: true }
  assert.equal(devicePlayback(device({ active_media: native, playback_status: 'paused' })).canResume, true)
  assert.equal(devicePlayback(device({ active_media: native, playback_status: 'idle' })).canResume, false)
  const stopped = devicePlayback(device({ active_media: null, playback_status: 'paused' }))
  assert.equal(stopped.label, '空闲')
  assert.equal(stopped.canResume, false)
})

test('a stopped skill cannot restore its media', () => {
  const paused = device({ active_media: { ...media, state: 'paused_by_user' } })
  assert.equal(devicePlayback(paused, []).canResume, false)
  assert.equal(devicePlayback(paused, [{ id: 'music', status: 'stopped' }]).canResume, false)
  assert.equal(devicePlayback(paused, [{ id: 'music', status: 'running' }]).canResume, true)
})
