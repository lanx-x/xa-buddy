import type { DeviceSummary } from './types'

// Use the active provider, not the requested one: an Agent may fall back to
// transcript mode if audio capture fails. Audio-stream providers feed xa-voice.
export function voiceEngineApplicability(devices: DeviceSummary[]) {
  const applicable = devices.filter(dev => {
    if (!dev.online || dev.mode !== 'agent' || !dev.input_provider_active) return false
    const provider = dev.speaker_caps?.inputs.find(input => input.id === dev.input_provider_active)
    return provider
      ? provider.kind === 'audio_stream'
      : ['xiaomi_aec_uplink', 'pcm_uplink'].includes(dev.input_provider_active)
  })
  return { applicable: applicable.length, total: devices.length }
}
