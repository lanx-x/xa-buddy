import { test } from 'node:test'
import assert from 'node:assert/strict'
import { voiceEngineApplicability } from '../src/voiceEngineApplicability.ts'

const speaker = overrides => ({
  online: true,
  mode: 'agent',
  voice_input_mode: 'audio_stream',
  ...overrides,
})

test('only online Agent devices with audio-stream mode are applicable', () => {
  assert.deepEqual(voiceEngineApplicability([
    speaker({}),
    speaker({ mode: 'cloud' }),
    speaker({ online: false }),
    speaker({ voice_input_mode: 'local' }),
    speaker({ voice_input_mode: null }),
  ]), { applicable: 1, total: 5 })
})

test('local transcript fallback is not applicable to xa-voice', () => {
  assert.deepEqual(voiceEngineApplicability([
    speaker({ voice_input_mode: 'local' }),
  ]), { applicable: 0, total: 1 })
})

test('empty devices do not produce an applicable device', () => {
  assert.deepEqual(voiceEngineApplicability([]), { applicable: 0, total: 0 })
})
