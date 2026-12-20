import type { DeviceSummary } from './types'

// xa-voice only receives audio when the agent reports audio-stream mode active.
export function voiceEngineApplicability(devices: DeviceSummary[]) {
  const applicable = devices.filter(
    dev => dev.online && dev.mode === 'agent' && dev.voice_input_mode === 'audio_stream',
  )
  return { applicable: applicable.length, total: devices.length }
}
