import { useCallback, useEffect, useState } from 'react'
import Notice from './Notice'
import type {
  DeviceSummary,
  VoiceEngineSettings,
  VoiceEngineSnapshot,
  WyomingAsrModel,
  WyomingInfo,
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

function formatSpeakerLabel(voiceName: string, speakerId: string): string {
  if (voiceName === 'tts-kokoro-multi-lang-v1_1') {
    const idx = Number(speakerId)
    if (Number.isInteger(idx) && idx >= 0 && idx < KOKORO_V1_1_SPEAKERS.length) {
      const code = KOKORO_V1_1_SPEAKERS[idx]
      const tag = code.startsWith('zf_')
        ? '中文女声'
        : code.startsWith('zm_')
          ? '中文男声'
          : code.startsWith('af_')
            ? '美式英语女声'
            : code.startsWith('bf_')
              ? '英式英语女声'
              : ''
      return tag ? `#${speakerId} · ${code}（${tag}）` : `#${speakerId} · ${code}`
    }
  }
  return `说话人 #${speakerId}`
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
  const [adminStatus, setAdminStatus] = useState<XaVoiceStatus | null>(null)
  const [probing, setProbing] = useState<string | null>(null)
  const [discoveredWake, setDiscoveredWake] = useState<WyomingWakeModel[]>([])
  const [wakeProbed, setWakeProbed] = useState(false)
  const [discoveredAsrModels, setDiscoveredAsrModels] = useState<WyomingAsrModel[]>([])
  const [discoveredOpenAiAsrModels, setDiscoveredOpenAiAsrModels] = useState<string[]>([])
  const [discoveredTtsVoices, setDiscoveredTtsVoices] = useState<WyomingTtsVoice[]>([])
  const [customVoiceInput, setCustomVoiceInput] = useState(false)
  const [customSpeakerInput, setCustomSpeakerInput] = useState(false)

  // TTS audition state
  const onlineDevices = devices.filter((d) => d.online)
  const [previewText, setPreviewText] = useState('你好，我是你的语音助手。')
  const [previewDeviceId, setPreviewDeviceId] = useState(onlineDevices[0]?.device_id ?? '')
  const [previewing, setPreviewing] = useState(false)
  const [saving, setSaving] = useState(false)

  useEffect(() => {
    if (!previewDeviceId && onlineDevices.length > 0) {
      setPreviewDeviceId(onlineDevices[0].device_id)
    }
  }, [onlineDevices, previewDeviceId])

  const loadAdminStatus = useCallback(async () => {
    try {
      const res = await fetch('/api/v1/voice/admin/status')
      if (res.ok) {
        setAdminStatus(await res.json())
      } else {
        setAdminStatus(null)
      }
    } catch {
      setAdminStatus(null)
    }
  }, [])

  const probeWyoming = useCallback(
    async (
      target: 'kws' | 'asr' | 'tts',
      endpoint: string,
      silent = false,
    ) => {
      if (!endpoint.trim()) return
      setProbing(target)
      try {
        const res = await fetch('/api/v1/voice/probe', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ provider: 'wyoming', endpoint: endpoint.trim() }),
        })
        const data = await res.json().catch(() => ({}))
        if (!res.ok) {
          if (!silent) toast('error', `探测失败：${data.error ?? res.status}`)
          return
        }
        const info: WyomingInfo = data.info
        if (target === 'kws') {
          const allWake = (info.wake ?? []).flatMap((p) => p.models ?? []).filter((m) => m.installed)
          setDiscoveredWake(allWake)
          setWakeProbed(true)
          if (!silent) toast('success', `已连接唤醒词服务，发现 ${allWake.length} 个可用唤醒词`)
        } else if (target === 'asr') {
          const progs = info.asr ?? []
          const reqVad = progs.length > 0 ? progs.some((p) => p.requires_external_vad !== false) : true
          const models = progs.flatMap((p) => p.models ?? [])
          setDiscoveredAsrModels(models)
          onChange({
            ...form,
            asr: {
              ...form.asr,
              requires_external_vad: reqVad,
              model:
                form.asr.model ||
                models.find((m) => m.installed)?.name ||
                models[0]?.name ||
                '',
            },
            vad: reqVad ? { ...form.vad, provider: 'xa_voice' } : form.vad,
          })
          if (!silent) {
            toast(
              'success',
              `已连接 Wyoming ASR（${models.length} 个模型${reqVad ? '，需 xa-voice VAD 断句' : '，支持自行断句'}）`,
            )
          }
        } else if (target === 'tts') {
          const voices = (info.tts ?? []).flatMap((p) => p.voices ?? [])
          setDiscoveredTtsVoices(voices)
          if (voices.length > 0) {
            const matched = voices.find((v) => v.name === form.tts.voice)
            const nextVoice = matched ?? voices.find((v) => v.installed) ?? voices[0]
            const nextSpeakers = nextVoice?.speakers ?? []
            const hasCurrentSpeaker =
              !!form.tts.speaker && nextSpeakers.some((sp) => sp.name === form.tts.speaker)
            const nextSpeaker =
              nextSpeakers.length > 0
                ? hasCurrentSpeaker
                  ? form.tts.speaker
                  : nextSpeakers[0].name
                : null
            if (nextVoice && (nextVoice.name !== form.tts.voice || nextSpeaker !== form.tts.speaker)) {
              onChange({
                ...form,
                tts: {
                  ...form.tts,
                  voice: nextVoice.name,
                  speaker: nextSpeaker,
                },
              })
            }
          }
          if (!silent) toast('success', `已连接 Wyoming TTS，发现 ${voices.length} 个音色`)
        }
      } finally {
        setProbing(null)
      }
    },
    [form, onChange, toast],
  )

  const probeOpenAiAsr = async () => {
    setProbing('asr')
    try {
      const res = await fetch('/api/v1/voice/probe', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          provider: 'openai',
          endpoint: form.asr.endpoint,
          api_key: form.asr.api_key ?? null,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', `探测模型列表失败（仍可手动填写模型名）：${data.error ?? res.status}`)
      } else {
        const list: string[] = data.models ?? []
        setDiscoveredOpenAiAsrModels(list)
        toast('success', `连接成功，获取到 ${list.length} 个模型`)
      }
    } finally {
      setProbing(null)
    }
  }

  useEffect(() => {
    void loadAdminStatus()
  }, [loadAdminStatus, adminRefreshKey])

  useEffect(() => {
    if (form.input_mode === 'custom' && form.kws.endpoint.trim()) {
      void probeWyoming('kws', form.kws.endpoint, true)
    }
    if (form.input_mode === 'custom' && form.asr.provider === 'wyoming' && form.asr.endpoint.trim()) {
      void probeWyoming('asr', form.asr.endpoint, true)
    }
    if (form.tts.provider === 'wyoming' && form.tts.endpoint.trim()) {
      void probeWyoming('tts', form.tts.endpoint, true)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [adminRefreshKey, form.tts.provider, form.tts.endpoint, form.asr.provider, form.asr.endpoint])

  const needsExternalVad =
    form.asr.provider === 'open_ai' ||
    (form.asr.provider === 'wyoming' && form.asr.requires_external_vad)

  const discoveredWakeIds = new Set(discoveredWake.map((m) => m.name))
  const staleEnabledWakeIds = wakeProbed
    ? form.kws.enabled_wake_words.filter((id) => !discoveredWakeIds.has(id))
    : []

  const selectedTtsVoiceObj = discoveredTtsVoices.find((v) => v.name === form.tts.voice)

  const handlePreviewTts = async () => {
    if (!previewDeviceId) {
      toast('error', '请先选择一台在线音箱试听')
      return
    }
    const dev = onlineDevices.find((d) => d.device_id === previewDeviceId)
    if (dev?.mode === 'cloud' && form.tts.provider !== 'factory' && !speakerServerUrl.trim()) {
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
          text: previewText,
          tts: form.tts,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', `试听失败：${data.error ?? res.status}`)
      } else {
        toast('success', '已向目标音箱发送试听语音')
      }
    } finally {
      setPreviewing(false)
    }
  }

  const handleSave = async () => {
    setSaving(true)
    try {
      await onSave()
    } finally {
      setSaving(false)
    }
  }

  return (
    <div className="xa-card border bg-white space-y-5">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h3 className="text-base font-semibold text-slate-900">语音设置</h3>
          <p className="text-xs text-slate-500 mt-0.5">
            全局统一配置音箱的唤醒词检测（KWS）、端点检测（VAD）、语音识别（ASR）与语音合成（TTS）
          </p>
        </div>
        <span
          className={`inline-flex items-center gap-1.5 text-xs px-2.5 py-1 rounded-full font-semibold ${form.input_mode === 'factory'
            ? 'bg-slate-100 text-slate-600'
            : snap?.connected
              ? 'bg-emerald-100 text-emerald-700'
              : 'bg-amber-100 text-amber-700'
            }`}
        >
          <span
            className={`w-2 h-2 rounded-full ${form.input_mode === 'factory'
              ? 'bg-slate-400'
              : snap?.connected
                ? 'bg-emerald-500'
                : 'bg-amber-500'
              }`}
          />
          {form.input_mode === 'factory'
            ? '原厂输入'
            : snap?.connected
              ? 'KWS 已连接'
              : '等待 KWS 连接'}
        </span>
      </div>

      {/* Legacy config reset warning */}
      {snap?.legacy_config_reset && (
        <Notice tone="warning" title="检测到旧版语音引擎配置，已自动重置为原厂默认">
          新版本已升级为标准 Wyoming 协议架构，不兼容旧版 WebSocket 地址与旧模型目录，请按下方表单重新配置并保存。
        </Notice>
      )}

      {/* Optional xa-voice engine bar (non-blocking for third-party services) */}
      <div className="rounded-xl border border-slate-200 bg-slate-50/80 px-4 py-3 flex flex-wrap items-center justify-between gap-3">
        <div className="space-y-0.5">
          <div className="flex items-center gap-2">
            <span className="text-sm font-semibold text-slate-900">xa-voice 本地语音引擎（可选）</span>
            <span
              className={`inline-flex items-center gap-1 text-[11px] px-2 py-0.5 rounded-full font-semibold ${adminStatus
                ? 'bg-emerald-100 text-emerald-700'
                : 'bg-slate-200 text-slate-600'
                }`}
            >
              <span
                className={`w-1.5 h-1.5 rounded-full ${adminStatus ? 'bg-emerald-500' : 'bg-slate-400'
                  }`}
              />
              {adminStatus
                ? `已连接 · ${adminStatus.loaded_models_count} 个模型已加载 · ${adminStatus.rss_mb} MB`
                : '未连接（可仅使用第三方服务）'}
            </span>
          </div>
          <p className="text-xs text-slate-500">
            管理预置/按需下载模型、自定义中文唤醒词、openWakeWord 专词上传与 ASR 热词。
          </p>
        </div>
        <button type="button" className="xa-action secondary shrink-0" onClick={onOpenAdmin}>
          管理 xa-voice
        </button>
      </div>

      {/* Section 1: Voice Input */}
      <div className="space-y-4 border-t border-slate-200 pt-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h4 className="text-sm font-semibold text-slate-900">输入设置</h4>
          <div className="inline-flex rounded-lg border border-slate-200 bg-slate-100 p-0.5">
            {(
              [
                ['factory', '原厂语音输入'],
                ['custom', '自定义语音输入'],
              ] as const
            ).map(([mode, label]) => (
              <button
                key={mode}
                type="button"
                onClick={() => onChange({ ...form, input_mode: mode })}
                aria-pressed={form.input_mode === mode}
                className={`px-3 py-1 rounded-md text-xs font-semibold transition ${form.input_mode === mode
                  ? 'bg-white text-slate-900 shadow-xs'
                  : 'text-slate-600 hover:text-slate-900'
                  }`}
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
                    ? '当前没有在线音箱支持自定义语音输入（需音箱助手 + PCM 上行）'
                    : `适用设备：${applicableCount} / ${devices.length} 台支持自定义输入，其余保留原厂输入`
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
            小米云端模式音箱固定保留原厂语音输入；语音输出（TTS）则可独立于输入模式配置。
          </Notice>
        )}

        {form.input_mode === 'custom' && (
          <div className="space-y-4">
            {/* KWS */}
            <div className="rounded-xl border border-slate-200 bg-slate-50/60 p-4 space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-xs font-bold text-slate-800">1. 唤醒词检测（KWS · Wyoming Protocol）</span>
                <button
                  type="button"
                  className="xa-action secondary text-xs"
                  disabled={probing === 'kws'}
                  onClick={() => probeWyoming('kws', form.kws.endpoint)}
                >
                  {probing === 'kws' ? '探测中…' : '测试连接'}
                </button>
              </div>
              <div>
                <label className="block text-xs font-semibold text-slate-600 mb-1">
                  Wyoming KWS 服务地址
                </label>
                <input
                  type="text"
                  value={form.kws.endpoint}
                  onChange={(e) =>
                    onChange({ ...form, kws: { ...form.kws, endpoint: e.target.value } })
                  }
                  placeholder="tcp://xa-voice:10400"
                  className="w-full"
                />
              </div>

              <div className="space-y-1.5">
                <div className="flex items-center justify-between text-xs">
                  <span className="font-semibold text-slate-600">
                    启用唤醒词（仅勾选服务端已提供的词；添加词请前往 xa-voice 管理弹窗）
                  </span>
                  <span className="text-slate-500">已选 {form.kws.enabled_wake_words.length} 个</span>
                </div>

                {discoveredWake.length === 0 && form.kws.enabled_wake_words.length === 0 ? (
                  <p className="text-xs text-amber-700 bg-amber-50 border border-amber-200 rounded-lg px-3 py-2">
                    尚未获取到可用唤醒词。请点击「测试连接并刷新词表」，或在「管理 xa-voice → 唤醒词」中添加唤醒词后刷新。
                  </p>
                ) : (
                  <div className="flex flex-wrap gap-2">
                    {discoveredWake.map((m) => {
                      const checked = form.kws.enabled_wake_words.includes(m.name)
                      return (
                        <label
                          key={m.name}
                          className={`inline-flex items-center gap-1.5 rounded-lg border px-2.5 py-1.5 text-xs cursor-pointer transition ${checked
                            ? 'border-accent-500 bg-accent-50 text-accent-900 font-semibold'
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
                    {(wakeProbed ? staleEnabledWakeIds : form.kws.enabled_wake_words.filter((id) => !discoveredWakeIds.has(id))).map(
                      (id) => (
                        <span
                          key={id}
                          className="inline-flex items-center gap-1.5 rounded-lg border border-red-300 bg-red-50 px-2.5 py-1.5 text-xs text-red-700"
                        >
                          <span>
                            {id}
                            {wakeProbed ? '（已失效）' : '（待刷新确认）'}
                          </span>
                          <button
                            type="button"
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
            <div className="rounded-xl border border-slate-200 bg-slate-50/60 p-4 space-y-3">
              <span className="block text-xs font-bold text-slate-800">2. 语音活动检测（VAD）</span>
              <div className="grid sm:grid-cols-3 gap-3">
                <div>
                  <label className="block text-xs font-semibold text-slate-600 mb-1">VAD 模式</label>
                  <select
                    value={form.vad.provider}
                    onChange={(e) =>
                      onChange({
                        ...form,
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
                  <label className="block text-xs font-semibold text-slate-600 mb-1">
                    等待说话超时（秒）
                  </label>
                  <input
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
                  <label className="block text-xs font-semibold text-slate-600 mb-1">
                    最长录音上限（秒）
                  </label>
                  <input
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
                  <label className="block text-xs font-semibold text-slate-600 mb-1">
                    xa-voice VAD 服务地址
                  </label>
                  <input
                    type="text"
                    value={form.vad.endpoint}
                    onChange={(e) =>
                      onChange({ ...form, vad: { ...form.vad, endpoint: e.target.value } })
                    }
                    placeholder="tcp://xa-voice:10700"
                    className="w-full"
                  />
                </div>
              )}
            </div>

            {/* ASR */}
            <div className="rounded-xl border border-slate-200 bg-slate-50/60 p-4 space-y-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-xs font-bold text-slate-800">3. 语音识别（ASR）</span>
                <button
                  type="button"
                  className="xa-action secondary text-xs"
                  disabled={probing === 'asr'}
                  onClick={() =>
                    form.asr.provider === 'wyoming'
                      ? probeWyoming('asr', form.asr.endpoint)
                      : probeOpenAiAsr()
                  }
                >
                  {probing === 'asr' ? '探测中…' : '测试连接'}
                </button>
              </div>
              <div className="grid sm:grid-cols-2 gap-3">
                <div>
                  <label className="block text-xs font-semibold text-slate-600 mb-1">服务类型</label>
                  <select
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
                  <label className="block text-xs font-semibold text-slate-600 mb-1">
                    {form.asr.provider === 'wyoming' ? 'Wyoming ASR 地址' : 'OpenAI 兼容 Base URL'}
                  </label>
                  <input
                    type="text"
                    value={form.asr.endpoint}
                    onChange={(e) =>
                      onChange({ ...form, asr: { ...form.asr, endpoint: e.target.value } })
                    }
                    placeholder={
                      form.asr.provider === 'wyoming'
                        ? 'tcp://xa-voice:10300'
                        : 'https://api.example.com/v1'
                    }
                    className="w-full"
                  />
                </div>
                {form.asr.provider === 'open_ai' && (
                  <div>
                    <label className="block text-xs font-semibold text-slate-600 mb-1">
                      API Key（已保存时不回显明文）
                    </label>
                    <input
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
                  <label className="block text-xs font-semibold text-slate-600 mb-1">识别模型</label>
                  {form.asr.provider === 'wyoming' && discoveredAsrModels.length > 1 ? (
                    <select
                      value={form.asr.model}
                      onChange={(e) =>
                        onChange({ ...form, asr: { ...form.asr, model: e.target.value } })
                      }
                      className="w-full"
                    >
                      {discoveredAsrModels.map((m) => (
                        <option key={m.name} value={m.name}>
                          {m.name}
                          {m.installed ? '' : '（未安装）'}
                        </option>
                      ))}
                    </select>
                  ) : form.asr.provider === 'wyoming' && discoveredAsrModels.length === 1 ? (
                    <input
                      type="text"
                      readOnly
                      value={discoveredAsrModels[0].name}
                      className="w-full opacity-75"
                    />
                  ) : (
                    <>
                      <input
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
                  <label className="block text-xs font-semibold text-slate-600 mb-1">识别语言</label>
                  <select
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
      </div>

      {/* Section 2: Voice Output (TTS) */}
      <div className="space-y-3 border-t border-slate-200 pt-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h4 className="text-sm font-semibold text-slate-900">输出设置</h4>
          {form.tts.provider === 'wyoming' && (
            <button
              type="button"
              className="xa-action secondary text-xs"
              disabled={probing === 'tts'}
              onClick={() => probeWyoming('tts', form.tts.endpoint)}
            >
              {probing === 'tts' ? '探测中…' : '测试连接'}
            </button>
          )}
        </div>

        <div className="grid sm:grid-cols-2 gap-3">
          <div>
            <label className="block text-xs font-semibold text-slate-600 mb-1">语音合成服务</label>
            <select
              value={form.tts.provider}
              onChange={(e) =>
                onChange({
                  ...form,
                  tts: {
                    ...form.tts,
                    provider: e.target.value as 'factory' | 'wyoming' | 'open_ai',
                  },
                })
              }
              className="w-full"
            >
              <option value="factory">小爱原厂 TTS</option>
              <option value="wyoming">Wyoming Protocol（xa-voice / Piper 等）</option>
              <option value="open_ai">OpenAI 兼容接口（/audio/speech）</option>
            </select>
          </div>

          {form.tts.provider !== 'factory' && (
            <div>
              <label className="block text-xs font-semibold text-slate-600 mb-1">
                {form.tts.provider === 'wyoming' ? 'Wyoming TTS 地址' : 'OpenAI 兼容 Base URL'}
              </label>
              <input
                type="text"
                value={form.tts.endpoint}
                onChange={(e) =>
                  onChange({ ...form, tts: { ...form.tts, endpoint: e.target.value } })
                }
                placeholder={
                  form.tts.provider === 'wyoming'
                    ? 'tcp://xa-voice:10200'
                    : 'https://api.example.com/v1'
                }
                className="w-full"
              />
            </div>
          )}

          {form.tts.provider === 'open_ai' && (
            <>
              <div>
                <label className="block text-xs font-semibold text-slate-600 mb-1">API Key</label>
                <input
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
                <label className="block text-xs font-semibold text-slate-600 mb-1">模型</label>
                <input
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
                <label className="block text-xs font-semibold text-slate-600">模型</label>
                {hasVoiceOptions && (
                  <select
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
                    type="text"
                    value={form.tts.voice}
                    onChange={(e) =>
                      onChange({ ...form, tts: { ...form.tts, voice: e.target.value } })
                    }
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
            const currentSpeaker = form.tts.speaker ?? (hasSpeakers ? speakers[0].name : '')
            const inSpeakerList = speakers.some((sp) => sp.name === currentSpeaker)
            const showManualSpeaker =
              !hasSpeakers || customSpeakerInput || (!inSpeakerList && !!form.tts.speaker)

            return (
              <div className="space-y-1.5">
                <label className="block text-xs font-semibold text-slate-600">
                  音色
                </label>
                {hasSpeakers && (
                  <select
                    value={showManualSpeaker ? '__custom__' : currentSpeaker}
                    onChange={(e) => {
                      const val = e.target.value
                      if (val === '__custom__') {
                        setCustomSpeakerInput(true)
                        return
                      }
                      setCustomSpeakerInput(false)
                      onChange({ ...form, tts: { ...form.tts, speaker: val } })
                    }}
                    className="w-full"
                  >
                    {speakers.map((sp) => (
                      <option key={sp.name} value={sp.name}>
                        {formatSpeakerLabel(form.tts.voice, sp.name)}
                      </option>
                    ))}
                    <option value="__custom__">手动输入…</option>
                  </select>
                )}
                {showManualSpeaker && (
                  <input
                    type="text"
                    value={form.tts.speaker ?? ''}
                    onChange={(e) =>
                      onChange({
                        ...form,
                        tts: { ...form.tts, speaker: e.target.value.trim() || null },
                      })
                    }
                    placeholder="0"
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
                <span>语速：{form.tts.speed.toFixed(2)}x</span>
                <input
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
                  className="flex-1"
                />
              </div>
            )}

            <p className="text-[11px] text-slate-500">
              音箱助手模式走实时 PCM 流低延迟边收边播；小米云端模式由服务端生成短时局域网 HTTP 音频地址播放（需填写下方“音箱访问服务器地址”）。
            </p>
          </div>
        )}

        {/* TTS Audition */}
        <div className="grid sm:grid-cols-[1fr_200px_auto] gap-2.5 items-end">
          <div>
            <label className="block text-xs font-semibold text-slate-600 mb-1">试听文本</label>
            <input
              type="text"
              value={previewText}
              onChange={(e) => setPreviewText(e.target.value)}
              className="w-full"
            />
          </div>
          <div>
            <label className="block text-xs font-semibold text-slate-600 mb-1">试听音箱</label>
            <select
              value={previewDeviceId}
              onChange={(e) => setPreviewDeviceId(e.target.value)}
              className="w-full"
            >
              {onlineDevices.length === 0 ? (
                <option value="">暂无在线音箱</option>
              ) : (
                onlineDevices.map((d) => (
                  <option key={d.device_id} value={d.device_id}>
                    {d.name} ({d.mode === 'agent' ? '助手' : '云端'})
                  </option>
                ))
              )}
            </select>
          </div>
          <button
            type="button"
            className="xa-action secondary"
            disabled={previewing || onlineDevices.length === 0}
            onClick={handlePreviewTts}
          >
            {previewing ? '播报中…' : '选择音箱试听'}
          </button>
        </div>
      </div>

      {/* Section 3: Interaction */}
      <div className="space-y-3 border-t border-slate-200 pt-4">
        <h4 className="text-sm font-semibold text-slate-900">交互设置</h4>

        <div className="grid sm:grid-cols-2 gap-3">
          <div>
            <label className="block text-xs font-semibold text-slate-600 mb-1">唤醒效果</label>
            <select
              value={
                form.interaction.wake_sound && form.interaction.wake_reply
                  ? 'both'
                  : form.interaction.wake_sound
                    ? 'sound'
                    : form.interaction.wake_reply
                      ? 'reply'
                      : 'none'
              }
              onChange={(e) => {
                const mode = e.target.value
                onChange({
                  ...form,
                  interaction: {
                    ...form.interaction,
                    wake_sound: mode === 'sound' || mode === 'both',
                    wake_reply: mode === 'reply' || mode === 'both',
                  },
                })
              }}
              className="w-full"
            >
              <option value="sound">仅提示音</option>
              <option value="reply">仅唤醒回答</option>
              <option value="both">提示音 + 唤醒回答</option>
              <option value="none">静音（无提示音/回答）</option>
            </select>
          </div>
          {form.interaction.wake_reply && (
            <div>
              <label className="block text-xs font-semibold text-slate-600 mb-1">
                唤醒回答文本
              </label>
              <input
                type="text"
                value={form.interaction.wake_reply_text ?? ''}
                onChange={(e) =>
                  onChange({
                    ...form,
                    interaction: { ...form.interaction, wake_reply_text: e.target.value },
                  })
                }
                placeholder="我在"
                className="w-full"
              />
            </div>
          )}
        </div>

        <div className="grid grid-cols-2 sm:grid-cols-3 gap-2.5 text-xs text-slate-700">
          {(
            [
              ['wake_led', '唤醒灯效'],
              ['continuous_dialog', '连续对话'],
              ['allow_barge_in', '允许语音打断'],
            ] as const
          ).map(([key, label]) => (
            <label
              key={key}
              className="inline-flex items-center gap-2 rounded-lg border border-slate-200 bg-slate-50/70 px-3 py-2 cursor-pointer"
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
      </div>

      {/* Footer Actions */}
      <div className="xa-actions border-t border-slate-200 pt-4 flex flex-wrap justify-end gap-2">
        <button type="button" className="xa-action secondary" onClick={onReset}>
          取消更改
        </button>
        <button
          type="button"
          className="xa-action"
          disabled={saving}
          onClick={handleSave}
        >
          {saving ? '保存中…' : '保存并应用'}
        </button>
      </div>
    </div>
  )
}
