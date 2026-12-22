import { useEffect, useState } from 'react'
import Notice from './Notice'
import VoiceEngineSummary from './VoiceEngineSummary'
import VoiceAddress from './VoiceAddress'
import { useVoiceProbe } from './useVoiceProbe'
import type {
  DeviceSummary,
  VoiceEngineSettings,
  VoiceEngineSnapshot,
  WyomingTtsVoice,
  WyomingWakeModel,
  XaVoiceStatus,
} from './types'

type Props = {
  snap: VoiceEngineSnapshot | null
  form: VoiceEngineSettings
  onChange: (next: VoiceEngineSettings) => void
  onSave: () => Promise<void>
  onReset: () => void
  onOpenAdmin: () => void
  devices: DeviceSummary[]
  devicesLoaded: boolean
  applicableCount: number
  onNavigateDevices: () => void
  speakerServerUrl: string
  toast: (level: string, message: string) => void
  adminRefreshKey: number
}

function wakeLabel(m: WyomingWakeModel): string {
  return (m.phrase || m.description || m.name).trim()
}

const KOKORO_V1_1_SPEAKERS: readonly string[] = [
  'af_maple', 'af_sol', 'bf_vale', 'zf_001', 'zf_002', 'zf_003', 'zf_004', 'zf_005', 'zf_006',
  'zf_007', 'zf_008', 'zf_017', 'zf_018', 'zf_019', 'zf_021', 'zf_022', 'zf_023', 'zf_024',
  'zf_026', 'zf_027', 'zf_028', 'zf_032', 'zf_036', 'zf_038', 'zf_039', 'zf_040', 'zf_042',
  'zf_043', 'zf_044', 'zf_046', 'zf_047', 'zf_048', 'zf_049', 'zf_051', 'zf_059', 'zf_060',
  'zf_067', 'zf_070', 'zf_071', 'zf_072', 'zf_073', 'zf_074', 'zf_075', 'zf_076', 'zf_077',
  'zf_078', 'zf_079', 'zf_083', 'zf_084', 'zf_085', 'zf_086', 'zf_087', 'zf_088', 'zf_090',
  'zf_092', 'zf_093', 'zf_094', 'zf_099', 'zm_009', 'zm_010', 'zm_011', 'zm_012', 'zm_013',
  'zm_014', 'zm_015', 'zm_016', 'zm_020', 'zm_025', 'zm_029', 'zm_030', 'zm_031', 'zm_033',
  'zm_034', 'zm_035', 'zm_037', 'zm_041', 'zm_045', 'zm_050', 'zm_052', 'zm_053', 'zm_054',
  'zm_055', 'zm_056', 'zm_057', 'zm_058', 'zm_061', 'zm_062', 'zm_063', 'zm_064', 'zm_065',
  'zm_066', 'zm_068', 'zm_069', 'zm_080', 'zm_081', 'zm_082', 'zm_089', 'zm_091', 'zm_095',
  'zm_096', 'zm_097', 'zm_098', 'zm_100',
]

const KNOWN_TTS_SAMPLE_RATES: Record<string, string> = {
  'tts-vits-zh-aishell3': '16kHz',
  'tts-matcha-zh-baker': '24kHz',
  'tts-kokoro-multi-lang-v1_1': '24kHz',
  'tts-vits-zh-hf-fanchen-c': '24kHz',
  'tts-vits-zh-ll': '24kHz',
}

function formatTtsVoiceLabel(v: WyomingTtsVoice): string {
  const srMatch = v.description?.match(/(\d+(?:\.\d+)?)\s*kHz/i)
  const sampleRate = KNOWN_TTS_SAMPLE_RATES[v.name] ?? (srMatch ? `${srMatch[1]}kHz` : null)
  const speakerCount = v.speakers?.length ?? 0
  const meta: string[] = []
  if (sampleRate) meta.push(sampleRate)
  if (speakerCount > 0) meta.push(`${speakerCount}音色`)
  const suffix = meta.length > 0 ? `(${meta.join(', ')})` : ''
  return `${v.name}${suffix}${v.installed ? '' : '（未安装）'}`
}

function speakerOptions(voice: WyomingTtsVoice) {
  const groups = new Map<string, { id: string; label: string }[]>()
  const tags: Record<string, string> = { zf: '中文女声', zm: '中文男声', af: '美式英语女声', bf: '英式英语女声' }
  const speakers = voice.speakers ?? []
  for (const [index, { name: id }] of speakers.entries()) {
    const code = voice.name === 'tts-kokoro-multi-lang-v1_1' ? KOKORO_V1_1_SPEAKERS[Number(id)] : undefined
    const start = index - index % 20
    const tag = code ? tags[code.slice(0, 2)] : speakers.length > 20
      ? `音色 ${start + 1}–${Math.min(start + 20, speakers.length)}` : ''
    const group = groups.get(tag) ?? []
    group.push({ id, label: code ? `#${id} · ${code}（${tag}）` : `音色 #${id}` })
    groups.set(tag, group)
  }
  return Array.from(groups, ([tag, entries]) => {
    const options = entries.map(({ id, label }) => <option key={id} value={id}>{label}</option>)
    return tag ? <optgroup key={tag} label={tag}>{options}</optgroup> : options
  })
}

function ProbeControl({ probe, summary, label = '测试连接' }: {
  probe: ReturnType<typeof useVoiceProbe>
  summary: string
  label?: string
}) {
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-2">
      <span role="status" className={`text-xs break-all ${probe.error ? 'text-amber-700' : 'text-slate-600'}`}>
        {!probe.enabled ? '请填写服务地址' : probe.loading ? '探测中…' : probe.error
          ? `探测失败：${probe.error}` : probe.result ? `已连接 · ${summary}` : ''}
      </span>
      <button type="button" className="xa-action secondary sm" disabled={!probe.enabled || probe.loading} onClick={probe.run}>
        {label}
      </button>
    </div>
  )
}

export default function VoiceServicesCard({
  snap,
  form,
  onChange,
  onSave,
  onReset,
  onOpenAdmin,
  devices,
  devicesLoaded,
  applicableCount,
  onNavigateDevices,
  speakerServerUrl,
  toast,
  adminRefreshKey,
}: Props) {
  const [adminStatus, setAdminStatus] = useState<XaVoiceStatus | null>()
  const [customVoiceInput, setCustomVoiceInput] = useState(false)
  const [customSpeakerInput, setCustomSpeakerInput] = useState(false)

  // TTS audition state
  const onlineDevices = devices.filter((d) => d.online)
  const [previewText, setPreviewText] = useState('你好，我是你的语音助手。')
  const [chosenDevice, setChosenDevice] = useState('')
  const previewDevice = chosenDevice ? onlineDevices.find(d => d.device_id === chosenDevice) : onlineDevices[0]
  const previewDeviceId = previewDevice?.device_id ?? ''
  const needsServerUrl = previewDevice?.mode === 'cloud' && form.tts.provider !== 'factory' && !speakerServerUrl.trim()
  const [previewing, setPreviewing] = useState(false)
  const [saving, setSaving] = useState(false)


  useEffect(() => {
    const controller = new AbortController()
    fetch('/api/v1/voice/admin/status', { signal: controller.signal })
      .then(res => res.ok ? res.json() : null)
      .then(status => { if (!controller.signal.aborted) setAdminStatus(status) })
      .catch(() => { if (!controller.signal.aborted) setAdminStatus(null) })
    return () => controller.abort()
  }, [adminRefreshKey])

  const ensureModelLoaded = (modelId: string, installed?: boolean) => {
    if (!modelId || installed === false || !adminStatus) return
    if (adminStatus.loaded_models.includes(modelId)) return
    void fetch(`/api/v1/voice/admin/models/${encodeURIComponent(modelId)}/load`, { method: 'POST' })
      .then(async (res) => {
        if (!res.ok) return
        const sRes = await fetch('/api/v1/voice/admin/status')
        if (sRes.ok) setAdminStatus(await sRes.json())
      })
      .catch(() => {})
  }

  const dirty = !!snap && JSON.stringify(form) !== JSON.stringify(snap.settings)
  const custom = form.input_mode === 'custom'
  const openAiAsr = form.asr.provider === 'open_ai'
  const kws = useVoiceProbe(custom ? form.kws.endpoint : '', adminRefreshKey)
  const asr = useVoiceProbe(custom ? form.asr.endpoint : '', adminRefreshKey,
    openAiAsr ? 'openai' : 'wyoming', openAiAsr ? form.asr.api_key : undefined)
  const tts = useVoiceProbe(form.tts.provider === 'wyoming' ? form.tts.endpoint : '', adminRefreshKey)
  const discoveredWake = (kws.result?.info?.wake ?? []).flatMap(p => p.models ?? []).filter(m => m.installed)
  const wakeProbed = !!kws.result
  const discoveredWakeIds = new Set(discoveredWake.map(m => m.name))
  const programs = asr.result?.info?.asr ?? []
  const discoveredAsrModels = programs.flatMap(p => p.models ?? [])
  const discoveredOpenAiAsrModels = asr.result?.models ?? []
  const discoveredTtsVoices = (tts.result?.info?.tts ?? []).flatMap(p => p.voices ?? [])
  // A previous server's capability must not authorize built-in VAD on a new address.
  const savedBuiltinSupport = snap?.settings.asr.provider === 'wyoming'
    && snap.settings.asr.endpoint.trim() === form.asr.endpoint.trim()
    && !snap.settings.asr.requires_external_vad
  const needsExternalVad = openAiAsr || (programs.length
    ? programs.some(p => p.requires_external_vad !== false)
    : !savedBuiltinSupport)
  const incompatibleVad = custom && needsExternalVad && form.vad.provider === 'asr_builtin'

  const selectedTtsVoiceObj = discoveredTtsVoices.find((v) => v.name === form.tts.voice)

  const handlePreviewTts = async () => {
    if (!previewDeviceId || !previewText.trim()) {
      toast('error', '请先选择一台在线音箱试听')
      return
    }
    if (needsServerUrl) {
      toast('error', '小米云端模式播放第三方 TTS 需先配置“音箱访问服务器地址”')
      return
    }
    setPreviewing(true)
    try {
      const res = await fetch('/api/v1/voice/tts/preview', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          device_id: previewDeviceId,
          text: previewText.trim(),
          tts: form.tts,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', `试听失败：${data.error ?? res.status}`)
      } else {
        toast('success', '已向目标音箱发送试听语音')
      }
    } catch {
      toast('error', '试听请求失败，请检查网络后重试')
    } finally {
      setPreviewing(false)
    }
  }

  const handleSave = async () => {
    setSaving(true)
    try {
      await onSave()
    } catch {
      toast('error', '保存请求失败，请检查网络后重试')
    } finally {
      setSaving(false)
    }
  }

  return (
    <div className="min-w-0 space-y-4">

      {/* Legacy config reset warning */}
      {snap?.legacy_config_reset && (
        <Notice tone="warning" title="检测到旧版语音引擎配置，已自动重置为原厂默认">
          新版本已升级为标准 Wyoming 协议架构，不兼容旧版 WebSocket 地址与旧模型目录，请按下方表单重新配置并保存。
        </Notice>
      )}

      {/* Optional xa-voice engine bar (non-blocking for third-party services) */}
      <div className="xa-card border bg-white flex flex-wrap items-center justify-between gap-3">
        <div className="space-y-1">
          <VoiceEngineSummary status={adminStatus} loading={adminStatus === undefined} />
          {adminStatus === null && <p className="text-xs text-slate-500">使用原厂或第三方服务无需连接本地引擎。</p>}
        </div>
        <button type="button" className="xa-action secondary shrink-0" onClick={onOpenAdmin}>
          管理本地引擎
        </button>
      </div>

      {/* Section 1: Voice Input */}
      <fieldset aria-label="语音输入" disabled={saving} className="xa-card min-w-0 border bg-white space-y-3 [&_input]:scroll-mb-28 [&_select]:scroll-mb-28">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 className="text-base font-semibold text-slate-900">语音输入</h3>
            <p className="mt-1 text-xs text-slate-600">选择音箱如何唤醒、断句和识别语音。</p>
          </div>
          <div role="group" aria-label="输入模式" className="inline-flex flex-wrap rounded-md border border-slate-200 bg-slate-100 p-0.5">
            {(
              [
                ['factory', '原厂输入'],
                ['custom', '自定义输入'],
              ] as const
            ).map(([mode, label]) => (
              <button
                key={mode}
                type="button"
                onClick={() => onChange({ ...form, input_mode: mode })}
                aria-pressed={form.input_mode === mode}
                className="xa-option"
              >
                {label}
              </button>
            ))}
          </div>
        </div>

        {/* Applicable devices summary */}
        {devicesLoaded && (
          <Notice
            tone={
              form.input_mode === 'custom' && applicableCount === 0
                ? 'warning'
                : 'muted'
            }
            title={
              devices.length === 0
                ? '尚未添加音箱'
                : form.input_mode === 'factory'
                  ? `全部 ${devices.length} 台音箱保持小爱原厂语音输入`
                  : applicableCount === 0
                    ? '当前没有音箱正在上传语音'
                    : `${applicableCount} / ${devices.length} 台音箱正在上传语音`
            }
            action={
              devices.length === 0 || (form.input_mode === 'custom' && applicableCount < devices.length) ? (
                <button
                  type="button"
                  className="xa-action secondary shrink-0 w-full sm:w-auto"
                  onClick={onNavigateDevices}
                >
                  查看设备
                </button>
              ) : undefined
            }
          >
            {custom ? '保存后，支持音频采集的在线音箱助手将切换到自定义输入，其他音箱保留原厂输入。' : '使用小爱原厂唤醒词和语音识别，可单独更改语音输出。'}
            {custom && snap?.settings.input_mode === 'custom' && (
              <span className="block">已保存的唤醒服务：{snap.connected ? 'KWS 已连接' : '等待 KWS 连接'}</span>
            )}
          </Notice>
        )}

        {form.input_mode === 'custom' && (
          <div className="space-y-4">
            {/* KWS */}
            <div className="rounded-md border border-slate-200 bg-slate-50/60 p-3 sm:p-4 space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <h4 className="text-sm font-semibold text-slate-800">1. 唤醒词检测（KWS）</h4>
                <ProbeControl probe={kws} summary={`${discoveredWake.length} 个可用唤醒词`} label="测试连接并刷新词表" />
              </div>
              <div>
                <label htmlFor="voice-kws" className="block text-xs font-semibold text-slate-600 mb-1">
                  Wyoming KWS 服务地址
                </label>
                <VoiceAddress service="kws" value={form.kws.endpoint}
                  onChange={endpoint => onChange({ ...form, kws: { ...form.kws, endpoint } })}
                />
              </div>

              <div className="space-y-1.5">
                <div className="flex flex-wrap items-center justify-between gap-1 text-xs">
                  <span className="font-semibold text-slate-600">
                    启用唤醒词（至少选择一个）
                  </span>
                  <span className="text-slate-500">已选 {form.kws.enabled_wake_words.length} 个</span>
                </div>

                {discoveredWake.length === 0 && form.kws.enabled_wake_words.length === 0 ? (
                  <p className="text-xs text-amber-700 bg-amber-50 border border-amber-200 rounded-lg px-3 py-2">
                    {wakeProbed ? '暂无可用唤醒词。请在模型管理中添加唤醒词后刷新词表。' : '连接服务后可选择唤醒词。'}
                  </p>
                ) : (
                  <div className="flex flex-wrap gap-2">
                    {discoveredWake.map((m) => {
                      const checked = form.kws.enabled_wake_words.includes(m.name)
                      return (
                        <label
                          key={m.name}
                          className={`inline-flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs cursor-pointer transition ${checked
                            ? 'border-accent-500 bg-accent-50 text-accent-700 font-semibold'
                            : 'border-slate-200 bg-white text-slate-700'
                            }`}
                        >
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={(e) => {
                              const cur = form.kws.enabled_wake_words
                              const next = e.target.checked
                                ? [...cur, m.name]
                                : cur.filter((x) => x !== m.name)
                              onChange({ ...form, kws: { ...form.kws, enabled_wake_words: next } })
                            }}
                          />
                          {wakeLabel(m)}
                        </label>
                      )
                    })}

                    {/* Show saved wake IDs not returned by provider as "已失效" without auto-replacing */}
                    {form.kws.enabled_wake_words.filter(id => !discoveredWakeIds.has(id)).map(
                      (id) => (
                        <span
                          key={id}
                          className={`inline-flex items-center gap-1.5 rounded-md border px-2.5 py-1.5 text-xs break-all ${wakeProbed ? 'border-amber-200 bg-amber-50 text-amber-700' : 'border-slate-200 text-slate-600'}`}
                        >
                          <span>
                            {id}
                            {wakeProbed ? '（已失效）' : '（待刷新确认）'}
                          </span>
                          <button
                            type="button"
                            aria-label={`移除 ${id}`}
                            className="hover:underline"
                            onClick={() =>
                              onChange({
                                ...form,
                                kws: {
                                  ...form.kws,
                                  enabled_wake_words: form.kws.enabled_wake_words.filter(
                                    (x) => x !== id,
                                  ),
                                },
                              })
                            }
                          >
                            移除
                          </button>
                        </span>
                      ),
                    )}
                  </div>
                )}

                {snap?.wake_conflicts && snap.wake_conflicts.length > 0 && (
                  <p className="text-xs text-amber-700">
                    唤醒词技能冲突：
                    {snap.wake_conflicts
                      .map((c) => `「${c.wake_word}」(${c.skills.join(' / ')})`)
                      .join('；')}
                  </p>
                )}
              </div>
            </div>

            {/* VAD */}
            <div className="rounded-md border border-slate-200 bg-slate-50/60 p-3 sm:p-4 space-y-3">
              <h4 className="text-sm font-semibold text-slate-800">2. 语音断句（VAD）</h4>
              {incompatibleVad && (
                <p role="alert" className="text-xs text-amber-700">
                  {!openAiAsr && !programs.length ? '请先测试识别服务，确认是否支持自行断句，或切换到 xa-voice。' : '当前识别服务不支持自行断句，请切换到 xa-voice 后保存。'}
                </p>
              )}
              <div className="grid sm:grid-cols-3 gap-3">
                <div>
                  <label htmlFor="voice-vad-mode" className="block text-xs font-semibold text-slate-600 mb-1">VAD 模式</label>
                  <select
                    id="voice-vad-mode"
                    value={form.vad.provider}
                    onChange={(e) =>
                      onChange({
                        ...form,
                        asr: { ...form.asr, requires_external_vad: needsExternalVad },
                        vad: {
                          ...form.vad,
                          provider: e.target.value as 'xa_voice' | 'asr_builtin',
                        },
                      })
                    }
                    className="w-full"
                  >
                    <option value="xa_voice">xa-voice（Wyoming VAD）</option>
                    <option value="asr_builtin" disabled={needsExternalVad}>
                      由 ASR 自行断句{needsExternalVad ? '（当前 ASR 不支持）' : ''}
                    </option>
                  </select>
                </div>
                <div>
                  <label htmlFor="voice-wait" className="block text-xs font-semibold text-slate-600 mb-1">
                    等待说话超时（秒）
                  </label>
                  <input
                    id="voice-wait"
                    type="number"
                    min={2}
                    max={30}
                    value={form.vad.wait_speech_timeout_sec}
                    onChange={(e) =>
                      onChange({
                        ...form,
                        vad: {
                          ...form.vad,
                          wait_speech_timeout_sec: Number(e.target.value) || 5,
                        },
                      })
                    }
                    className="w-full"
                  />
                </div>
                <div>
                  <label htmlFor="voice-max" className="block text-xs font-semibold text-slate-600 mb-1">
                    最长录音上限（秒）
                  </label>
                  <input
                    id="voice-max"
                    type="number"
                    min={5}
                    max={60}
                    value={form.vad.max_record_sec}
                    onChange={(e) =>
                      onChange({
                        ...form,
                        vad: {
                          ...form.vad,
                          max_record_sec: Number(e.target.value) || 30,
                        },
                      })
                    }
                    className="w-full"
                  />
                </div>
              </div>
              {form.vad.provider === 'xa_voice' && (
                <div>
                  <label htmlFor="voice-vad" className="block text-xs font-semibold text-slate-600 mb-1">
                    xa-voice VAD 服务地址
                  </label>
                  <VoiceAddress service="vad" value={form.vad.endpoint}
                    onChange={endpoint => onChange({ ...form, vad: { ...form.vad, endpoint } })}
                  />
                </div>
              )}
            </div>

            {/* ASR */}
            <div className="rounded-md border border-slate-200 bg-slate-50/60 p-3 sm:p-4 space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <h4 className="text-sm font-semibold text-slate-800">3. 语音识别（ASR）</h4>
                <ProbeControl probe={asr} summary={openAiAsr
                  ? `${discoveredOpenAiAsrModels.length} 个模型`
                  : `${discoveredAsrModels.length} 个模型 · ${needsExternalVad ? '需外部断句' : '支持自行断句'}`} />
              </div>
              <div className="grid sm:grid-cols-2 gap-3">
                <div>
                  <label htmlFor="voice-asr-provider" className="block text-xs font-semibold text-slate-600 mb-1">服务类型</label>
                  <select
                    id="voice-asr-provider"
                    value={form.asr.provider}
                    onChange={(e) => {
                      const nextProvider = e.target.value as 'wyoming' | 'open_ai'
                      onChange({
                        ...form,
                        asr: {
                          ...form.asr,
                          provider: nextProvider,
                          requires_external_vad: true,
                        },
                        vad: { ...form.vad, provider: 'xa_voice' },
                      })
                    }}
                    className="w-full"
                  >
                    <option value="wyoming">Wyoming Protocol</option>
                    <option value="open_ai">OpenAI 兼容接口（/audio/transcriptions）</option>
                  </select>
                </div>
                <div>
                  <label htmlFor="voice-asr" className="block text-xs font-semibold text-slate-600 mb-1">
                    {form.asr.provider === 'wyoming' ? 'Wyoming ASR 地址' : 'OpenAI 兼容 Base URL'}
                  </label>
                  <VoiceAddress service="asr" value={form.asr.endpoint} openAi={openAiAsr}
                    onChange={endpoint => onChange({ ...form, asr: { ...form.asr, endpoint } })}
                  />
                </div>
                {form.asr.provider === 'open_ai' && (
                  <div>
                    <label htmlFor="voice-asr-key" className="block text-xs font-semibold text-slate-600 mb-1">
                      API Key（已保存时不回显明文）
                    </label>
                    <input
                      id="voice-asr-key"
                      type="password"
                      value={form.asr.api_key ?? ''}
                      onChange={(e) =>
                        onChange({
                          ...form,
                          asr: { ...form.asr, api_key: e.target.value || null },
                        })
                      }
                      placeholder="sk-..."
                      className="w-full"
                    />
                  </div>
                )}
                <div>
                  <label htmlFor="voice-asr-model" className="block text-xs font-semibold text-slate-600 mb-1">识别模型</label>
                  {!openAiAsr && discoveredAsrModels.length > 0 ? (
                    <select
                      id="voice-asr-model"
                      value={form.asr.model}
                      onChange={(e) => {
                        const val = e.target.value
                        onChange({ ...form, asr: { ...form.asr, model: val } })
                        const nextModel = discoveredAsrModels.find((m) => m.name === val)
                        ensureModelLoaded(val, nextModel?.installed)
                      }}
                      className="w-full"
                    >
                      {!discoveredAsrModels.some(m => m.name === form.asr.model) && (
                        <option value={form.asr.model}>{form.asr.model ? `${form.asr.model}（未发现）` : '服务默认模型'}</option>
                      )}
                      {discoveredAsrModels.map((m) => (
                        <option key={m.name} value={m.name}>
                          {m.name}
                          {m.installed ? '' : '（未安装）'}
                        </option>
                      ))}
                    </select>
                  ) : (
                    <>
                      <input
                        id="voice-asr-model"
                        type="text"
                        list="openai-asr-models"
                        value={form.asr.model}
                        onChange={(e) =>
                          onChange({ ...form, asr: { ...form.asr, model: e.target.value } })
                        }
                        placeholder="whisper-1 / asr-sensevoice-small"
                        className="w-full"
                      />
                      <datalist id="openai-asr-models">
                        {discoveredOpenAiAsrModels.map((id) => (
                          <option key={id} value={id} />
                        ))}
                      </datalist>
                    </>
                  )}
                </div>
                <div>
                  <label htmlFor="voice-language" className="block text-xs font-semibold text-slate-600 mb-1">识别语言</label>
                  <select
                    id="voice-language"
                    value={form.asr.language}
                    onChange={(e) =>
                      onChange({ ...form, asr: { ...form.asr, language: e.target.value } })
                    }
                    className="w-full"
                  >
                    <option value="zh">中文（zh）</option>
                    <option value="en">英文（en）</option>
                    <option value="auto">自动识别（auto）</option>
                  </select>
                </div>
              </div>
              {form.asr.provider === 'open_ai' && (
                <p className="text-[11px] text-slate-500">
                  提示：启用远程 ASR 后，仅唤醒后经 VAD 切出的有效指令音频会发送至该外部接口。
                </p>
              )}
            </div>

            {snap?.last_error && (
              <div className="rounded-lg border border-amber-300 bg-amber-50 px-3 py-2 text-xs text-amber-800">
                当前连接提示：{snap.last_error}
              </div>
            )}
          </div>
        )}
      </fieldset>

      {/* Section 2: Voice Output (TTS) */}
      <fieldset aria-label="语音输出" disabled={saving} className="xa-card min-w-0 border bg-white space-y-4 [&_input]:scroll-mb-28 [&_select]:scroll-mb-28">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 className="text-base font-semibold text-slate-900">语音输出</h3>
            <p className="mt-1 text-xs text-slate-600">设置回复和播报使用的语音合成服务（TTS）。</p>
          </div>
          {form.tts.provider === 'wyoming' && (
            <ProbeControl probe={tts} summary={`${discoveredTtsVoices.length} 个合成模型`} />
          )}
        </div>

        <div className="grid sm:grid-cols-2 gap-3">
          <div>
            <label htmlFor="voice-tts-provider" className="block text-xs font-semibold text-slate-600 mb-1">语音合成服务</label>
            <select
              id="voice-tts-provider"
              value={form.tts.provider}
              onChange={(e) => {
                setCustomSpeakerInput(false)
                setCustomVoiceInput(false)
                onChange({
                  ...form,
                  tts: {
                    ...form.tts,
                    provider: e.target.value as 'factory' | 'wyoming' | 'open_ai',
                  },
                })
              }}
              className="w-full"
            >
              <option value="factory">小爱原厂 TTS</option>
              <option value="wyoming">Wyoming Protocol（xa-voice / Piper 等）</option>
              <option value="open_ai">OpenAI 兼容接口（/audio/speech）</option>
            </select>
          </div>

          {form.tts.provider !== 'factory' && (
            <div>
              <label htmlFor="voice-tts" className="block text-xs font-semibold text-slate-600 mb-1">
                {form.tts.provider === 'wyoming' ? 'Wyoming TTS 地址' : 'OpenAI 兼容 Base URL'}
              </label>
              <VoiceAddress service="tts" value={form.tts.endpoint} openAi={form.tts.provider === 'open_ai'}
                onChange={endpoint => onChange({ ...form, tts: { ...form.tts, endpoint } })}
              />
            </div>
          )}

          {form.tts.provider === 'open_ai' && (
            <>
              <div>
                <label htmlFor="voice-tts-key" className="block text-xs font-semibold text-slate-600 mb-1">API Key</label>
                <input
                  id="voice-tts-key"
                  type="password"
                  value={form.tts.api_key ?? ''}
                  onChange={(e) =>
                    onChange({
                      ...form,
                      tts: { ...form.tts, api_key: e.target.value || null },
                    })
                  }
                  placeholder="sk-..."
                  className="w-full"
                />
              </div>
              <div>
                <label htmlFor="voice-tts-model" className="block text-xs font-semibold text-slate-600 mb-1">合成模型</label>
                <input
                  id="voice-tts-model"
                  type="text"
                  value={form.tts.model}
                  onChange={(e) =>
                    onChange({ ...form, tts: { ...form.tts, model: e.target.value } })
                  }
                  placeholder="tts-1"
                  className="w-full"
                />
              </div>
            </>
          )}

          {form.tts.provider !== 'factory' && (() => {
            const openaiVoices = [
              'alloy',
              'ash',
              'coral',
              'echo',
              'fable',
              'nova',
              'onyx',
              'sage',
              'shimmer',
            ]
            const isWyoming = form.tts.provider === 'wyoming'
            const hasVoiceOptions = isWyoming ? discoveredTtsVoices.length > 0 : true
            const inList = isWyoming
              ? discoveredTtsVoices.some((v) => v.name === form.tts.voice)
              : openaiVoices.includes(form.tts.voice)
            const showManualVoice = !hasVoiceOptions || customVoiceInput || (!inList && !!form.tts.voice)

            return (
              <div className="space-y-1.5">
                <label htmlFor="voice-voice" className="block text-xs font-semibold text-slate-600">{isWyoming ? '合成模型' : '音色'}</label>
                {hasVoiceOptions && (
                  <select
                    id="voice-voice"
                    value={showManualVoice ? '__custom__' : form.tts.voice}
                    onChange={(e) => {
                      const val = e.target.value
                      if (val === '__custom__') {
                        setCustomVoiceInput(true)
                        return
                      }
                      setCustomVoiceInput(false)
                      if (isWyoming) {
                        const nextVoiceObj = discoveredTtsVoices.find((v) => v.name === val)
                        const nextSpeakers = nextVoiceObj?.speakers ?? []
                        const keepSpeaker =
                          !!form.tts.speaker &&
                          nextSpeakers.some((sp) => sp.name === form.tts.speaker)
                        setCustomSpeakerInput(false)
                        ensureModelLoaded(val, nextVoiceObj?.installed)
                        onChange({
                          ...form,
                          tts: {
                            ...form.tts,
                            voice: val,
                            speaker:
                              nextSpeakers.length > 0
                                ? keepSpeaker
                                  ? form.tts.speaker
                                  : nextSpeakers[0].name
                                : null,
                          },
                        })
                      } else {
                        onChange({ ...form, tts: { ...form.tts, voice: val } })
                      }
                    }}
                    className="w-full"
                  >
                    {!form.tts.voice && <option value="">请选择或手动输入</option>}
                    {isWyoming
                      ? discoveredTtsVoices.map((v) => (
                        <option key={v.name} value={v.name}>
                          {formatTtsVoiceLabel(v)}
                        </option>
                      ))
                      : openaiVoices.map((v) => (
                        <option key={v} value={v}>
                          {v}
                        </option>
                      ))}
                    <option value="__custom__">手动输入…</option>
                  </select>
                )}
                {showManualVoice && (
                  <input
                    id={hasVoiceOptions ? 'voice-manual-voice' : 'voice-voice'}
                    aria-label={isWyoming ? '手动输入合成模型' : '手动输入音色'}
                    type="text"
                    value={form.tts.voice}
                    onChange={(e) => {
                      setCustomVoiceInput(true)
                      onChange({ ...form, tts: { ...form.tts, voice: e.target.value } })
                    }}
                    placeholder={isWyoming ? 'tts-vits-zh-aishell3' : 'alloy'}
                    className="w-full"
                  />
                )}
              </div>
            )
          })()}

          {form.tts.provider === 'wyoming' && (() => {
            const speakers = selectedTtsVoiceObj?.speakers ?? []
            const hasSpeakers = speakers.length > 0
            const currentSpeaker = form.tts.speaker ?? ''
            const inSpeakerList = speakers.some((sp) => sp.name === currentSpeaker)
            const showManualSpeaker =
              !hasSpeakers || customSpeakerInput || (!inSpeakerList && !!form.tts.speaker)

            return (
              <div className="space-y-1.5">
                <label htmlFor="voice-speaker" className="block text-xs font-semibold text-slate-600">
                  音色
                </label>
                {hasSpeakers && (
                  <select
                    id="voice-speaker"
                    value={showManualSpeaker ? '__custom__' : currentSpeaker}
                    onChange={(e) => {
                      const val = e.target.value
                      if (val === '__custom__') {
                        setCustomSpeakerInput(true)
                        return
                      }
                      setCustomSpeakerInput(false)
                      onChange({ ...form, tts: { ...form.tts, speaker: val || null } })
                    }}
                    className="w-full"
                  >
                    <option value="">模型默认音色</option>
                    {selectedTtsVoiceObj && speakerOptions(selectedTtsVoiceObj)}
                    <option value="__custom__">手动输入…</option>
                  </select>
                )}
                {showManualSpeaker && (
                  <input
                    id={hasSpeakers ? 'voice-manual-speaker' : 'voice-speaker'}
                    aria-label="手动输入音色编号"
                    type="text"
                    value={form.tts.speaker ?? ''}
                    onChange={(e) => {
                      setCustomSpeakerInput(true)
                      onChange({
                        ...form,
                        tts: { ...form.tts, speaker: e.target.value.trim() || null },
                      })
                    }}
                    placeholder="留空使用模型默认音色"
                    className="w-full"
                  />
                )}
              </div>
            )
          })()}
        </div>

        {form.tts.provider !== 'factory' && (
          <div className="space-y-2.5 rounded-lg border border-slate-200 bg-slate-50/70 p-3">
            <div className="flex flex-wrap items-center gap-4 text-xs text-slate-700">
              <label className="inline-flex items-center gap-2 cursor-pointer">
                <input
                  type="checkbox"
                  checked={form.tts.fallback_to_factory}
                  onChange={(e) =>
                    onChange({
                      ...form,
                      tts: { ...form.tts, fallback_to_factory: e.target.checked },
                    })
                  }
                />
                外部合成失败时自动回退小爱原厂 TTS
              </label>
              {form.tts.provider === 'wyoming' && (
                <label className="inline-flex items-center gap-2 cursor-pointer">
                  <input
                    type="checkbox"
                    checked={form.tts.send_speed_extension}
                    onChange={(e) =>
                      onChange({
                        ...form,
                        tts: { ...form.tts, send_speed_extension: e.target.checked },
                      })
                    }
                  />
                  发送 xa-voice 语速扩展参数
                </label>
              )}
            </div>

            {(form.tts.provider === 'open_ai' || form.tts.send_speed_extension) && (
              <div className="flex items-center gap-3 text-xs text-slate-600">
                <label htmlFor="voice-speed" className="shrink-0 tabular-nums">语速：{form.tts.speed.toFixed(2)}×</label>
                <input
                  id="voice-speed"
                  type="range"
                  min={0.5}
                  max={2.0}
                  step={0.05}
                  value={form.tts.speed}
                  onChange={(e) =>
                    onChange({
                      ...form,
                      tts: { ...form.tts, speed: Number(e.target.value) },
                    })
                  }
                  className="min-w-0 flex-1"
                />
              </div>
            )}

            <p className="text-xs text-slate-600">
              音箱助手支持流式播放。小米云端通过局域网播放，需先配置“音箱访问服务器地址”。
            </p>
          </div>
        )}

        {/* TTS Audition */}
        <div className="space-y-3 border-t border-slate-200 pt-3">
          <div className="flex flex-wrap items-baseline gap-x-2 gap-y-1">
            <h4 className="text-sm font-semibold text-slate-900">试听</h4>
            <p className="text-xs text-slate-600">使用当前配置在所选音箱上播放，无需先保存。</p>
          </div>
          <div className="grid grid-cols-1 md:grid-cols-[minmax(0,1fr)_minmax(0,200px)_auto] gap-2.5 items-end">
            <div>
              <label htmlFor="voice-preview-text" className="block text-xs font-semibold text-slate-600 mb-1">试听文本</label>
              <input
                id="voice-preview-text"
                type="text"
                value={previewText}
                onChange={(e) => setPreviewText(e.target.value)}
                className="w-full"
              />
            </div>
            <div>
              <label htmlFor="voice-preview-device" className="block text-xs font-semibold text-slate-600 mb-1">试听音箱</label>
              <select
                id="voice-preview-device"
                value={previewDeviceId}
                disabled={!onlineDevices.length}
                onChange={(e) => setChosenDevice(e.target.value)}
                className="w-full"
              >
                {!previewDevice && <option value="">{!devicesLoaded ? '加载中…' : onlineDevices.length ? '原音箱已离线，请重新选择' : '暂无在线音箱'}</option>}
                {onlineDevices.map((d) => (
                    <option key={d.device_id} value={d.device_id}>
                      {d.name} ({d.mode === 'agent' ? '助手' : '云端'})
                    </option>
                ))}
              </select>
            </div>
            <button
              type="button"
              className="xa-action secondary"
              disabled={previewing || !previewDeviceId || !previewText.trim() || needsServerUrl}
              onClick={handlePreviewTts}
            >
              {previewing ? '发送中…' : '发送试听'}
            </button>
          </div>
          {needsServerUrl && <p role="status" className="text-xs text-amber-700">请先配置“音箱访问服务器地址”，或改用音箱助手试听。</p>}
        </div>
      </fieldset>

      {/* Section 3: Interaction */}
      <fieldset aria-label="交互设置" disabled={saving} className="xa-card min-w-0 border bg-white space-y-3 [&_input]:scroll-mb-28 [&_select]:scroll-mb-28">
        <div>
          <h3 className="text-base font-semibold text-slate-900">交互设置</h3>
          <p className="mt-1 text-xs text-slate-600">设置自定义语音输入的唤醒反馈和对话方式。</p>
        </div>

        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-[minmax(0,1.5fr)_repeat(3,minmax(0,1fr))] items-end text-xs text-slate-700">
          <div>
            <label htmlFor="voice-reply" className="block text-xs font-semibold text-slate-600 mb-1">
              唤醒回答文本
            </label>
            <input
              id="voice-reply"
              type="text"
              value={form.interaction.wake_reply_text ?? ''}
              onChange={(e) =>
                onChange({
                  ...form,
                  interaction: {
                    ...form.interaction,
                    wake_sound: true,
                    wake_reply: true,
                    wake_reply_text: e.target.value,
                  },
                })
              }
              placeholder="我在（留空仅播放提示音）"
              className="w-full"
            />
          </div>
          {(
            [
              ['wake_led', '唤醒灯效'],
              ['continuous_dialog', '连续对话'],
              ['allow_barge_in', '允许语音打断'],
            ] as const
          ).map(([key, label]) => (
            <label
              key={key}
              className="inline-flex items-center gap-2 rounded-lg border border-slate-200 bg-slate-50/70 px-3 py-2 min-h-[var(--control-h)] cursor-pointer"
            >
              <input
                type="checkbox"
                checked={form.interaction[key]}
                onChange={(e) =>
                  onChange({
                    ...form,
                    interaction: { ...form.interaction, [key]: e.target.checked },
                  })
                }
              />
              {label}
            </label>
          ))}
        </div>
      </fieldset>

      {/* Footer Actions */}
      {(dirty || saving) && (
        <div className="sticky bottom-[calc(4.75rem+env(safe-area-inset-bottom))] md:bottom-0 z-10 flex flex-wrap items-center justify-end gap-2 rounded border border-slate-200 bg-white p-2 sm:p-3 shadow-md">
          <span role="status" className="mr-auto text-xs font-semibold text-amber-700">
            {incompatibleVad ? '请先调整断句模式' : '有未保存的更改'}
          </span>
          <button type="button" className="xa-action secondary" disabled={saving} onClick={() => {
            setCustomVoiceInput(false)
            setCustomSpeakerInput(false)
            onReset()
          }}>
            放弃更改
          </button>
          <button
            type="button"
            className="xa-action"
            disabled={saving || incompatibleVad}
            onClick={handleSave}
          >
            {saving ? '保存中…' : '保存并应用'}
          </button>
        </div>
      )}
    </div>
  )
}
