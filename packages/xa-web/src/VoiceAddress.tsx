import { useRef } from 'react'
import { defaultVoiceEngineSettings } from './types'

const defaults = defaultVoiceEngineSettings()

export default function VoiceAddress({ service, value, onChange, openAi = false }: {
  service: 'kws' | 'vad' | 'asr' | 'tts' | 'admin'
  value: string
  onChange: (address: string) => void
  openAi?: boolean
}) {
  const input = useRef<HTMLInputElement>(null)
  const address = service === 'admin' ? defaults.xa_voice_admin.url : defaults[service].endpoint
  return (
    <div className="flex items-center gap-2">
      <input
        ref={input}
        id={`voice-${service}`}
        type={service === 'admin' ? 'url' : 'text'}
        value={value}
        onChange={e => onChange(e.target.value)}
        placeholder={openAi ? 'https://api.example.com/v1' : address}
        className="w-full flex-1"
      />
      {!openAi && !value.trim() && (
        <button type="button" className="xa-action secondary shrink-0"
          title={`使用 xa-voice 默认地址：${address}`}
          aria-label={`使用默认值：${address}`}
          onClick={() => {
            onChange(address)
            input.current?.focus()
          }}>
          使用默认值
        </button>
      )}
    </div>
  )
}
