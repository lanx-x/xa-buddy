import { test } from 'node:test'
import assert from 'node:assert/strict'
import { voiceEngineApplicability } from '../src/voiceEngineApplicability.ts'

const speaker = overrides => ({
  online: true,
  mode: 'agent',
  input_provider_id: 'xiaomi_aec_uplink',
  input_provider_active: 'xiaomi_aec_uplink',
  speaker_caps: { inputs: [
    { id: 'xiaomi_aec_uplink', kind: 'audio_stream' },
    { id: 'xiaomi_aivs_hook', kind: 'transcript' },
  ] },
  ...overrides,
})

test('only online Agent devices with active audio streaming are applicable', () => {
  assert.deepEqual(voiceEngineApplicability([
    speaker({}),
    speaker({ mode: 'cloud' }),
    speaker({ online: false }),
    speaker({ input_provider_active: 'xiaomi_aivs_hook' }),
    speaker({ input_provider_active: null }),
  ]), { applicable: 1, total: 5 })
})

test('generic audio uplinks also use the independent voice engine', () => {
  assert.deepEqual(voiceEngineApplicability([
    speaker({ input_provider_active: 'pcm_uplink', speaker_caps: { inputs: [{ id: 'pcm_uplink', kind: 'audio_stream' }] } }),
  ]), { applicable: 1, total: 1 })
})

test('empty and fallback-only devices do not produce an applicable device', () => {
  assert.deepEqual(voiceEngineApplicability([]), { applicable: 0, total: 0 })
  assert.deepEqual(voiceEngineApplicability([speaker({ input_provider_active: 'xiaomi_log_poll' })]), { applicable: 0, total: 1 })
})
