import { useCallback, useEffect, useState } from 'react'
import Modal from './Modal'
import type {
  DeviceSummary,
  WakeTestHitEvent,
  XaVoiceAdminConfig,
  XaVoiceHotwords,
  XaVoiceModelItem,
  XaVoiceOnlineOwwModel,
  XaVoiceOwwModel,
  XaVoiceStatus,
  XaVoiceWakeWord,
} from './types'

type Props = {
  adminConfig: XaVoiceAdminConfig
  onAdminConfigChange: (next: XaVoiceAdminConfig) => Promise<boolean>
  devices: DeviceSummary[]
  wakeTestHits: WakeTestHitEvent[]
  onClearWakeTestHits: () => void
  onMutated: () => void
  onDismiss: () => void
  onHostChange: (host: HTMLDialogElement | null) => void
  toast: (level: string, message: string) => void
}

function fmtBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return '—'
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
}

const KIND_LABELS: Record<'kws' | 'vad' | 'asr' | 'tts', string> = {
  kws: '唤醒词检测（KWS）',
  vad: '语音活动检测（VAD）',
  asr: '语音识别（ASR）',
  tts: '语音合成（TTS）',
}

export default function XaVoiceAdminModal({
  adminConfig,
  onAdminConfigChange,
  devices,
  wakeTestHits,
  onClearWakeTestHits,
  onMutated,
  onDismiss,
  onHostChange,
  toast,
}: Props) {
  const [tab, setTab] = useState<'models' | 'wake' | 'hotwords'>('models')
  const [adminUrl, setAdminUrl] = useState(adminConfig.url)
  const [adminToken, setAdminToken] = useState(adminConfig.token ?? '')
  const [loading, setLoading] = useState(false)
  const [busyId, setBusyId] = useState<string | null>(null)
  const [offlineErr, setOfflineErr] = useState<string | null>(null)

  const [status, setStatus] = useState<XaVoiceStatus | null>(null)
  const [models, setModels] = useState<XaVoiceModelItem[]>([])
  const [wakeWords, setWakeWords] = useState<XaVoiceWakeWord[]>([])
  const [owwModels, setOwwModels] = useState<XaVoiceOwwModel[]>([])
  const [onlineOwwModels, setOnlineOwwModels] = useState<XaVoiceOnlineOwwModel[]>([])
  const [onlineOwwSource, setOnlineOwwSource] = useState<string | null>(null)
  const [loadingOnlineOww, setLoadingOnlineOww] = useState(false)
  const [showOnlineOww, setShowOnlineOww] = useState(false)
  const [hotwords, setHotwords] = useState<XaVoiceHotwords | null>(null)
  const [userHotwordsText, setUserHotwordsText] = useState('')

  // Add wake word form
  const [newPhrase, setNewPhrase] = useState('')
  const [newBoost, setNewBoost] = useState('1.5')
  const [newThresh, setNewThresh] = useState('')

  // Wake test form: any online agent speaker can be switched into audio-stream test mode
  const pcmDevices = devices.filter((d) => d.online && d.mode === 'agent')
  const [testDeviceId, setTestDeviceId] = useState(pcmDevices[0]?.device_id ?? '')
  const [testSelectedWords, setTestSelectedWords] = useState<string[]>([])
  const [testing, setTesting] = useState(false)

  const refreshAll = useCallback(async () => {
    setLoading(true)
    setOfflineErr(null)
    try {
      const [sRes, mRes, wRes, oRes, hRes] = await Promise.all([
        fetch('/api/v1/voice/admin/status'),
        fetch('/api/v1/voice/admin/models'),
        fetch('/api/v1/voice/admin/wake-words'),
        fetch('/api/v1/voice/admin/wake-models'),
        fetch('/api/v1/voice/admin/asr-hotwords'),
      ])
      if (!sRes.ok) {
        const err = await sRes.json().catch(() => ({}))
        setStatus(null)
        setOfflineErr(err.error ?? `xa-voice 管理服务不可达 (HTTP ${sRes.status})`)
        return
      }
      setStatus(await sRes.json())
      if (mRes.ok) {
        const md = await mRes.json()
        setModels(md.models ?? [])
      }
      if (wRes.ok) {
        const wd = await wRes.json()
        setWakeWords(wd.wake_words ?? [])
      }
      if (oRes.ok) {
        const od = await oRes.json()
        setOwwModels(od.wake_models ?? [])
      }
      if (hRes.ok) {
        const hd: XaVoiceHotwords = await hRes.json()
        setHotwords(hd)
        setUserHotwordsText((hd.user_hotwords ?? []).join(', '))
      }
    } catch (e) {
      setStatus(null)
      setOfflineErr(`连接 xa-voice 失败：${String(e)}`)
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => {
    void refreshAll()
  }, [refreshAll])

  const hasDownloading =
    (busyId !== null && (busyId.endsWith(':install') || busyId.endsWith(':update'))) ||
    models.some((m) => m.disk_state === 'downloading')

  useEffect(() => {
    if (!hasDownloading) return
    let cancelled = false
    const poll = async () => {
      try {
        const res = await fetch('/api/v1/voice/admin/models')
        if (!res.ok || cancelled) return
        const data = await res.json()
        if (!cancelled && Array.isArray(data.models)) {
          setModels(data.models)
        }
      } catch {
        // ignore transient poll errors
      }
    }
    const timer = window.setInterval(() => void poll(), 600)
    void poll()
    return () => {
      cancelled = true
      window.clearInterval(timer)
    }
  }, [hasDownloading])

  useEffect(() => {
    if (!testDeviceId && pcmDevices.length > 0) {
      setTestDeviceId(pcmDevices[0].device_id)
    }
  }, [pcmDevices, testDeviceId])

  const saveAdminConn = async () => {
    const ok = await onAdminConfigChange({
      url: adminUrl.trim(),
      token: adminToken.trim() ? adminToken.trim() : null,
    })
    if (ok) {
      await refreshAll()
    }
  }

  const runModelAction = async (
    model: XaVoiceModelItem,
    action: 'install' | 'load' | 'unload' | 'update' | 'rollback' | 'restore-builtin' | 'delete',
  ) => {
    if (
      (action === 'install' || action === 'update') &&
      model.commercial_use === 'prohibited' &&
      !window.confirm(`「${model.name}」仅限非商用个人使用（${model.notice}）。确认下载？`)
    ) {
      return
    }
    if (action === 'delete' && !window.confirm(`确认删除已下载的模型「${model.name}」？`)) {
      return
    }
    setBusyId(`${model.id}:${action}`)
    try {
      const url =
        action === 'delete'
          ? `/api/v1/voice/admin/models/${encodeURIComponent(model.id)}`
          : `/api/v1/voice/admin/models/${encodeURIComponent(model.id)}/${action}`
      const res = await fetch(url, {
        method: action === 'delete' ? 'DELETE' : 'POST',
        headers: action === 'delete' ? undefined : { 'Content-Type': 'application/json' },
        body: action === 'delete' ? undefined : JSON.stringify({}),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', data.error ?? `操作失败 (HTTP ${res.status})`)
      } else {
        toast('success', `模型 ${model.name} 操作成功`)
        await refreshAll()
        onMutated()
      }
    } finally {
      setBusyId(null)
    }
  }

  const uploadOfflineArchive = async (model: XaVoiceModelItem, file: File) => {
    setBusyId(`${model.id}:upload`)
    try {
      const buf = await file.arrayBuffer()
      const res = await fetch(
        `/api/v1/voice/admin/models/${encodeURIComponent(model.id)}/install`,
        {
          method: 'POST',
          headers: {
            'Content-Type': 'application/octet-stream',
            'X-Filename': file.name,
          },
          body: buf,
        },
      )
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', data.error ?? `离线包导入失败 (HTTP ${res.status})`)
      } else {
        toast('success', `已导入离线包：${model.name}`)
        await refreshAll()
        onMutated()
      }
    } finally {
      setBusyId(null)
    }
  }

  const checkUpdates = async () => {
    setBusyId('check-updates')
    try {
      const res = await fetch('/api/v1/voice/admin/models/check-updates', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({}),
      })
      if (res.ok) {
        const d = await res.json()
        setModels(d.models ?? [])
        toast('success', '已完成模型更新检查')
      } else {
        toast('error', '检查更新失败')
      }
    } finally {
      setBusyId(null)
    }
  }

  const updateLoadPolicy = async (policy: 'on_demand' | 'manual' | 'resident') => {
    const res = await fetch('/api/v1/voice/admin/settings', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ load_policy: policy }),
    })
    if (res.ok) {
      toast('success', '加载策略已更新')
      await refreshAll()
    } else {
      toast('error', '更新加载策略失败')
    }
  }

  const addWakeWord = async () => {
    const phrase = newPhrase.trim()
    if (!phrase) return
    const body: Record<string, unknown> = {
      phrase,
      boosting_score: Number.parseFloat(newBoost) || 1.5,
    }
    if (newThresh.trim()) {
      body.trigger_threshold = Number.parseFloat(newThresh)
    }
    const res = await fetch('/api/v1/voice/admin/wake-words', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    })
    const data = await res.json().catch(() => ({}))
    if (!res.ok) {
      toast('error', data.error ?? '添加唤醒词失败')
    } else {
      setNewPhrase('')
      toast('success', `已添加唤醒词「${phrase}」（需在主表单手动勾选启用）`)
      await refreshAll()
      onMutated()
    }
  }

  const deleteWakeWord = async (id: string, phrase: string) => {
    if (!window.confirm(`确认删除唤醒词「${phrase}」？若主表单已勾选将变为已失效状态。`)) return
    const res = await fetch(`/api/v1/voice/admin/wake-words/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    })
    if (res.ok) {
      toast('success', `已删除唤醒词「${phrase}」`)
      await refreshAll()
      onMutated()
    } else {
      const err = await res.json().catch(() => ({}))
      toast('error', err.error ?? '删除失败')
    }
  }

  const uploadOwwModel = async (file: File) => {
    setBusyId('oww-upload')
    try {
      const buf = await file.arrayBuffer()
      const res = await fetch('/api/v1/voice/admin/wake-models', {
        method: 'POST',
        headers: {
          'Content-Type': 'application/octet-stream',
          'X-Filename': file.name,
        },
        body: buf,
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', data.error ?? '专词模型上传失败')
      } else {
        toast('success', `已上传专词模型 ${data.name}`)
        await refreshAll()
        onMutated()
      }
    } finally {
      setBusyId(null)
    }
  }

  const deleteOwwModel = async (id: string, name: string) => {
    if (!window.confirm(`确认删除专词模型「${name}」？`)) return
    const res = await fetch(`/api/v1/voice/admin/wake-models/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    })
    if (res.ok) {
      toast('success', `已删除专词模型「${name}」`)
      await refreshAll()
      if (showOnlineOww) void loadOnlineOwwModels(false)
      onMutated()
    }
  }

  const loadOnlineOwwModels = async (refresh = false) => {
    setShowOnlineOww(true)
    setLoadingOnlineOww(true)
    try {
      const q = refresh ? '?refresh=1' : ''
      const res = await fetch(`/api/v1/voice/admin/wake-models/online${q}`)
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', data.error ?? '拉取在线预训练专词列表失败')
      } else {
        setOnlineOwwModels(data.wake_models ?? [])
        setOnlineOwwSource(data.source ?? null)
      }
    } finally {
      setLoadingOnlineOww(false)
    }
  }

  const installOnlineOwwModel = async (item: XaVoiceOnlineOwwModel) => {
    setBusyId(`oww-install:${item.slug}`)
    try {
      const res = await fetch('/api/v1/voice/admin/wake-models/install', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          slug: item.slug,
          filename: item.filename,
          download_url: item.download_url,
          display_name: item.name,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        toast('error', data.error ?? `下载专词模型 ${item.name} 失败`)
      } else {
        toast('success', `已下载并安装专词模型 ${data.name ?? item.name}`)
        await refreshAll()
        setOnlineOwwModels((prev) =>
          prev.map((m) => (m.slug === item.slug ? { ...m, installed: true } : m)),
        )
        onMutated()
      }
    } finally {
      setBusyId(null)
    }
  }

  const saveHotwords = async () => {
    const list = userHotwordsText
      .split(/[,，\n]/)
      .map((s) => s.trim())
      .filter(Boolean)
    const res = await fetch('/api/v1/voice/admin/asr-hotwords', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ user_hotwords: list }),
    })
    if (res.ok) {
      setHotwords(await res.json())
      toast('success', 'ASR 热词已保存')
    } else {
      toast('error', '保存热词失败')
    }
  }

  const startWakeTest = async () => {
    if (!testDeviceId) {
      toast('error', '请先选择一台支持音频采集的在线音箱')
      return
    }
    const words =
      testSelectedWords.length > 0
        ? testSelectedWords
        : [
            ...wakeWords.map((w) => w.id),
            ...owwModels.map((o) => o.id),
          ].slice(0, 3)
    if (words.length === 0) {
      toast('error', '请先添加至少一个唤醒词或上传专词模型')
      return
    }
    onClearWakeTestHits()
    const res = await fetch('/api/v1/voice/wake-test/start', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        device_id: testDeviceId,
        wake_words: words,
        duration_sec: 30,
      }),
    })
    const data = await res.json().catch(() => ({}))
    if (res.ok) {
      setTesting(true)
      toast('success', '唤醒词限时测试已启动（30 秒，不触发技能、不保存录音）')
    } else {
      toast('error', data.error ?? '启动测试失败')
    }
  }

  const stopWakeTest = async () => {
    await fetch('/api/v1/voice/wake-test/stop', { method: 'POST' })
    setTesting(false)
    toast('info', '已停止唤醒词测试，恢复正常监听')
  }

  const allTestCandidates = [
    ...wakeWords.map((w) => ({ id: w.id, label: `${w.phrase}（文本）` })),
    ...owwModels.map((o) => ({ id: o.id, label: `${o.name}（专词）` })),
  ]

  return (
    <Modal size="logs" onDismiss={onDismiss} onHostChange={onHostChange}>
      <div className="p-5 sm:p-6 space-y-4 max-h-[85vh] overflow-y-auto">
        <div className="flex flex-wrap items-start justify-between gap-3 pr-8">
          <div>
            <h3 id="title-logs" className="text-base font-semibold text-slate-900">
              xa-voice 引擎管理
            </h3>
            <p className="text-xs text-slate-500 mt-0.5">
              独立管理本地模型、自定义文本唤醒词、openWakeWord 专词与 ASR 热词；默认零模型加载启动。
            </p>
          </div>
          {status ? (
            <div className="flex flex-wrap items-center gap-2 text-xs">
              <span className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full bg-emerald-100 text-emerald-700 font-semibold">
                <span className="w-2 h-2 rounded-full bg-emerald-500" />
                运行正常 v{status.version}
              </span>
              <span className="px-2 py-1 rounded-md bg-slate-100 text-slate-700">
                CPU 线程 {status.cpu_threads}
              </span>
              <span className="px-2 py-1 rounded-md bg-slate-100 text-slate-700">
                内存 {status.rss_mb} MB
              </span>
              <span className="px-2 py-1 rounded-md bg-slate-100 text-slate-700">
                已加载 {status.loaded_models_count} 个模型
              </span>
            </div>
          ) : (
            <span className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-full bg-slate-100 text-slate-600 text-xs font-semibold">
              <span className="w-2 h-2 rounded-full bg-slate-400" />
              {loading ? '连接中…' : '未连接'}
            </span>
          )}
        </div>

        {/* Admin connection config bar */}
        <div className="rounded-lg border border-slate-200 bg-slate-50/80 p-3 grid sm:grid-cols-[1fr_1fr_auto] gap-2.5 items-end">
          <div>
            <label className="block text-[11px] font-semibold text-slate-600 mb-1">
              xa-voice 管理地址（HTTP）
            </label>
            <input
              type="text"
              value={adminUrl}
              onChange={(e) => setAdminUrl(e.target.value)}
              placeholder="http://xa-voice:37900"
              className="w-full"
            />
          </div>
          <div>
            <label className="block text-[11px] font-semibold text-slate-600 mb-1">
              管理令牌（XA_VOICE_TOKEN，可选）
            </label>
            <input
              type="password"
              value={adminToken}
              onChange={(e) => setAdminToken(e.target.value)}
              placeholder="未设置可留空"
              className="w-full"
            />
          </div>
          <button
            type="button"
            className="xa-action secondary"
            onClick={saveAdminConn}
            disabled={loading}
          >
            {loading ? '连接中…' : '保存并连接'}
          </button>
        </div>

        {offlineErr && (
          <div className="rounded-lg border border-amber-300 bg-amber-50/90 px-3.5 py-2.5 text-xs text-amber-800">
            {offlineErr}（未部署 xa-voice 时仍可在主页面使用第三方 Wyoming / OpenAI 服务）
          </div>
        )}

        {status && (
          <>
            {/* Tab Bar */}
            <div className="flex flex-wrap items-center justify-between gap-2 border-b border-slate-200 pb-2">
              <div className="flex gap-1.5">
                {(
                  [
                    ['models', '模型管理'],
                    ['wake', '唤醒词与测试'],
                    ['hotwords', 'ASR 热词'],
                  ] as const
                ).map(([id, label]) => (
                  <button
                    key={id}
                    type="button"
                    onClick={() => setTab(id)}
                    className={`px-3 py-1.5 rounded-lg text-xs font-semibold transition ${
                      tab === id
                        ? 'bg-accent-600 text-white'
                        : 'bg-slate-100 text-slate-700 hover:bg-slate-200'
                    }`}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <div className="flex items-center gap-2 text-xs">
                <span className="text-slate-500">加载策略：</span>
                <select
                  value={status.load_policy}
                  onChange={(e) =>
                    updateLoadPolicy(e.target.value as 'on_demand' | 'manual' | 'resident')
                  }
                  className="text-xs py-1 px-2"
                >
                  <option value="on_demand">按需加载（推荐）</option>
                  <option value="manual">仅手动加载</option>
                  <option value="resident">常驻</option>
                </select>
              </div>
            </div>

            {/* Tab 1: Model Management */}
            {tab === 'models' && (
              <div className="space-y-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <p className="text-xs text-slate-500">
                    模型仅在手动卸载或同类别切换模型时释放内存（不设空闲定时卸载）。镜像仅预置中文唤醒模型。
                  </p>
                  <button
                    type="button"
                    className="xa-action secondary text-xs"
                    onClick={checkUpdates}
                    disabled={busyId === 'check-updates'}
                  >
                    {busyId === 'check-updates' ? '检查中…' : '检查更新'}
                  </button>
                </div>

                {(['kws', 'vad', 'asr', 'tts'] as const).map((kind) => {
                  const group = models.filter((m) => m.kind === kind)
                  if (group.length === 0) return null
                  return (
                    <div key={kind} className="space-y-2">
                      <h4 className="text-xs font-bold uppercase tracking-wide text-slate-500">
                        {KIND_LABELS[kind]}
                      </h4>
                      <div className="space-y-2">
                        {group.map((m) => (
                          <div
                            key={m.id}
                            className="rounded-lg border border-slate-200 bg-white p-3 flex flex-col sm:flex-row sm:items-center justify-between gap-3"
                          >
                            <div className="space-y-1 min-w-0">
                              <div className="flex flex-wrap items-center gap-1.5">
                                <span className="font-semibold text-sm text-slate-900">
                                  {m.name}
                                </span>
                                <span className="text-[11px] px-1.5 py-0.5 rounded bg-slate-100 text-slate-600">
                                  {m.active_version ?? m.catalog_version}
                                </span>
                                {m.has_builtin && (
                                  <span className="text-[11px] px-1.5 py-0.5 rounded bg-accent-50 text-accent-700 font-medium">
                                    镜像预置
                                  </span>
                                )}
                                {m.commercial_use === 'prohibited' && (
                                  <span className="text-[11px] px-1.5 py-0.5 rounded bg-amber-100 text-amber-800 font-medium">
                                    仅非商用
                                  </span>
                                )}
                                <span
                                  className={`text-[11px] px-1.5 py-0.5 rounded font-semibold ${
                                    m.runtime_state === 'ready'
                                      ? 'bg-emerald-100 text-emerald-700'
                                      : m.runtime_state === 'failed'
                                        ? 'bg-red-100 text-red-700'
                                        : 'bg-slate-100 text-slate-600'
                                  }`}
                                >
                                  {m.runtime_state === 'ready'
                                    ? '已加载'
                                    : m.runtime_state === 'loading'
                                      ? '加载中'
                                      : m.runtime_state === 'failed'
                                        ? '加载失败'
                                        : m.installed
                                          ? '已安装 · 未加载'
                                          : '未安装'}
                                </span>
                              </div>
                              <div className="text-[11px] font-mono text-slate-500 break-all">
                                ID: {m.id}
                              </div>
                              <p className="text-xs text-slate-500">
                                {m.description} · 语言：{m.languages.join('/')} · 体积：
                                {m.installed ? fmtBytes(m.actual_disk_bytes || m.disk_bytes) : `下载约 ${fmtBytes(m.download_bytes)}`}
                              </p>
                              {(m.disk_state === 'downloading' || m.download_progress) && (() => {
                                const prog = m.download_progress
                                const pct = prog?.percent ?? null
                                const stageLabel =
                                  prog?.stage === 'extracting'
                                    ? '解压中…'
                                    : prog?.stage === 'verifying'
                                      ? '校验中…'
                                      : pct !== null
                                        ? `下载中 ${pct.toFixed(1)}%`
                                        : '下载中…'
                                return (
                                  <div className="pt-1 space-y-1 max-w-md">
                                    <div className="flex items-center justify-between gap-2 text-[11px] text-slate-600 dark:text-slate-300">
                                      <span className="font-medium">{stageLabel}</span>
                                      {prog && prog.total_bytes > 0 && (
                                        <span className="font-mono text-slate-500">
                                          {fmtBytes(prog.downloaded_bytes)} / {fmtBytes(prog.total_bytes)}
                                        </span>
                                      )}
                                    </div>
                                    <div className="h-1.5 w-full rounded-full bg-slate-200 dark:bg-slate-700 overflow-hidden">
                                      <div
                                        className={`h-full rounded-full bg-accent-600 transition-all duration-300 ${
                                          pct === null ? 'w-1/3 animate-pulse' : ''
                                        }`}
                                        style={pct !== null ? { width: `${Math.min(100, Math.max(2, pct))}%` } : undefined}
                                      />
                                    </div>
                                  </div>
                                )
                              })()}
                              {m.occupants.length > 0 && (
                                <p className="text-[11px] text-accent-700">
                                  占用中：{m.occupants.join(', ')}
                                </p>
                              )}
                              {m.error && (
                                <p className="text-[11px] text-red-600">错误：{m.error}</p>
                              )}
                            </div>

                            <div className="flex flex-wrap items-center gap-1.5 shrink-0">
                              {!m.installed ? (
                                <>
                                  <button
                                    type="button"
                                    className="xa-action text-xs"
                                    disabled={busyId !== null}
                                    onClick={() => runModelAction(m, 'install')}
                                  >
                                    {busyId === `${m.id}:install` ? '下载中…' : '下载'}
                                  </button>
                                  <label className="xa-action secondary text-xs cursor-pointer">
                                    离线包
                                    <input
                                      type="file"
                                      accept=".tar.bz2,.tar.gz,.zip,.onnx"
                                      className="hidden"
                                      onChange={(e) => {
                                        const f = e.target.files?.[0]
                                        if (f) void uploadOfflineArchive(m, f)
                                        e.target.value = ''
                                      }}
                                    />
                                  </label>
                                </>
                              ) : (
                                <>
                                  {m.runtime_state === 'ready' ? (
                                    <button
                                      type="button"
                                      className="xa-action secondary text-xs"
                                      disabled={busyId !== null || m.ref_count > 0}
                                      onClick={() => runModelAction(m, 'unload')}
                                    >
                                      卸载释放
                                    </button>
                                  ) : (
                                    <button
                                      type="button"
                                      className="xa-action text-xs"
                                      disabled={busyId !== null}
                                      onClick={() => runModelAction(m, 'load')}
                                    >
                                      {busyId === `${m.id}:load` ? '加载中…' : '加载'}
                                    </button>
                                  )}
                                  {m.update_available && (
                                    <button
                                      type="button"
                                      className="xa-action text-xs"
                                      disabled={busyId !== null}
                                      onClick={() => runModelAction(m, 'update')}
                                    >
                                      更新 ({m.latest_version})
                                    </button>
                                  )}
                                  {m.previous_version && (
                                    <button
                                      type="button"
                                      className="xa-action secondary text-xs"
                                      disabled={busyId !== null}
                                      onClick={() => runModelAction(m, 'rollback')}
                                    >
                                      回退
                                    </button>
                                  )}
                                  {m.has_builtin && m.active_source !== 'builtin' && (
                                    <button
                                      type="button"
                                      className="xa-action secondary text-xs"
                                      disabled={busyId !== null}
                                      onClick={() => runModelAction(m, 'restore-builtin')}
                                    >
                                      恢复预置
                                    </button>
                                  )}
                                  {m.active_source !== 'builtin' && (
                                    <button
                                      type="button"
                                      className="xa-action secondary text-xs text-red-600"
                                      disabled={busyId !== null || m.ref_count > 0}
                                      onClick={() => runModelAction(m, 'delete')}
                                    >
                                      删除
                                    </button>
                                  )}
                                </>
                              )}
                            </div>
                          </div>
                        ))}
                      </div>
                    </div>
                  )
                })}
              </div>
            )}

            {/* Tab 2: Wake Words + OWW + Timed Test */}
            {tab === 'wake' && (
              <div className="space-y-5">
                {/* Custom text wake words */}
                <div className="space-y-2.5">
                  <h4 className="text-xs font-bold text-slate-700">
                    自定义文本唤醒词（Sherpa-ONNX KWS）
                  </h4>
                  <div className="grid sm:grid-cols-[1fr_90px_90px_auto] gap-2 items-end">
                    <div>
                      <label className="block text-[11px] text-slate-500 mb-1">唤醒词文本</label>
                      <input
                        type="text"
                        value={newPhrase}
                        onChange={(e) => setNewPhrase(e.target.value)}
                        placeholder="例如：你好小智、贾维斯"
                        className="w-full"
                      />
                    </div>
                    <div>
                      <label className="block text-[11px] text-slate-500 mb-1">增强权重</label>
                      <input
                        type="number"
                        step="0.1"
                        min="0.1"
                        max="5.0"
                        value={newBoost}
                        onChange={(e) => setNewBoost(e.target.value)}
                        className="w-full"
                      />
                    </div>
                    <div>
                      <label className="block text-[11px] text-slate-500 mb-1">阈值(可选)</label>
                      <input
                        type="number"
                        step="0.05"
                        min="0.05"
                        max="0.95"
                        value={newThresh}
                        onChange={(e) => setNewThresh(e.target.value)}
                        placeholder="自动"
                        className="w-full"
                      />
                    </div>
                    <button type="button" className="xa-action" onClick={addWakeWord}>
                      添加
                    </button>
                  </div>

                  {wakeWords.length === 0 ? (
                    <p className="text-xs text-slate-500">尚未添加自定义文本唤醒词。</p>
                  ) : (
                    <div className="flex flex-wrap gap-2">
                      {wakeWords.map((w) => (
                        <span
                          key={w.id}
                          className="inline-flex items-center gap-2 rounded-full border border-slate-200 bg-slate-50 px-3 py-1 text-xs text-slate-800"
                        >
                          <span className="font-semibold">{w.phrase}</span>
                          <span className="text-[11px] text-slate-500">
                            ×{w.boosting_score} / ≥{w.trigger_threshold}
                          </span>
                          {w.builtin ? (
                            <span className="text-[10px] font-medium text-slate-400">默认</span>
                          ) : (
                            <button
                              type="button"
                              className="text-slate-400 hover:text-red-600"
                              onClick={() => deleteWakeWord(w.id, w.phrase)}
                              aria-label={`删除 ${w.phrase}`}
                            >
                              ✕
                            </button>
                          )}
                        </span>
                      ))}
                    </div>
                  )}
                </div>

                {/* Uploaded OWW models */}
                <div className="space-y-2.5 border-t border-slate-200 pt-4">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div>
                      <h4 className="text-xs font-bold text-slate-700">
                        预训练专词模型（openWakeWord .onnx）
                      </h4>
                      <p className="text-[11px] text-slate-500">
                        需先在「模型管理」下载 oww-base 特征提取模型；支持在线拉取预训练模型或本地上传 .onnx。
                      </p>
                    </div>
                    <div className="flex items-center gap-2">
                      <button
                        type="button"
                        className="xa-action secondary text-xs"
                        disabled={loadingOnlineOww}
                        onClick={() => void loadOnlineOwwModels(showOnlineOww)}
                      >
                        {loadingOnlineOww
                          ? '拉取中…'
                          : showOnlineOww
                            ? '刷新在线列表'
                            : '在线预训练列表'}
                      </button>
                      <label className="xa-action secondary text-xs cursor-pointer">
                        {busyId === 'oww-upload' ? '上传中…' : '+ 上传 .onnx 模型'}
                        <input
                          type="file"
                          accept=".onnx"
                          className="hidden"
                          onChange={(e) => {
                            const f = e.target.files?.[0]
                            if (f) void uploadOwwModel(f)
                            e.target.value = ''
                          }}
                        />
                      </label>
                    </div>
                  </div>
                  {showOnlineOww && (
                    <div className="rounded-lg border border-slate-200 bg-slate-50/70 p-3 space-y-2">
                      <div className="flex items-center justify-between gap-2 text-[11px] text-slate-500">
                        <span>
                          在线预训练专词列表
                          {onlineOwwSource === 'github'
                            ? '（GitHub Release 实时拉取）'
                            : onlineOwwSource === 'builtin_fallback'
                              ? '（内置官方列表）'
                              : ''}
                        </span>
                        <button
                          type="button"
                          className="text-slate-500 hover:underline"
                          onClick={() => setShowOnlineOww(false)}
                        >
                          收起
                        </button>
                      </div>
                      {loadingOnlineOww && onlineOwwModels.length === 0 ? (
                        <p className="text-xs text-slate-500">正在拉取在线模型列表…</p>
                      ) : onlineOwwModels.length === 0 ? (
                        <p className="text-xs text-slate-500">未获取到可用的在线专词模型。</p>
                      ) : (
                        <div className="space-y-1.5">
                          {onlineOwwModels.map((m) => {
                            const installing = busyId === `oww-install:${m.slug}`
                            return (
                              <div
                                key={m.slug}
                                className="flex items-center justify-between gap-2 rounded-lg border border-slate-200 bg-white px-3 py-2 text-xs"
                              >
                                <div className="min-w-0">
                                  <span className="font-semibold text-slate-900">{m.name}</span>{' '}
                                  <span className="text-slate-500">
                                    ({m.filename} · {fmtBytes(m.size_bytes)})
                                  </span>
                                  <div className="text-[11px] text-slate-400">{m.license}</div>
                                </div>
                                {m.installed ? (
                                  <span className="shrink-0 text-[11px] font-medium text-emerald-600">
                                    已安装
                                  </span>
                                ) : (
                                  <button
                                    type="button"
                                    className="xa-action primary text-xs shrink-0"
                                    disabled={installing || busyId !== null}
                                    onClick={() => void installOnlineOwwModel(m)}
                                  >
                                    {installing ? '下载中…' : '下载'}
                                  </button>
                                )}
                              </div>
                            )
                          })}
                        </div>
                      )}
                    </div>
                  )}
                  {owwModels.length === 0 ? (
                    <p className="text-xs text-slate-500">尚未上传专词模型。</p>
                  ) : (
                    <div className="space-y-1.5">
                      {owwModels.map((o) => (
                        <div
                          key={o.id}
                          className="flex items-center justify-between rounded-lg border border-slate-200 bg-white px-3 py-2 text-xs"
                        >
                          <div>
                            <span className="font-semibold text-slate-900">{o.name}</span>{' '}
                            <span className="text-slate-500">
                              ({o.filename} · {fmtBytes(o.size_bytes)})
                            </span>
                          </div>
                          <button
                            type="button"
                            className="text-red-600 hover:underline"
                            onClick={() => deleteOwwModel(o.id, o.name)}
                          >
                            删除
                          </button>
                        </div>
                      ))}
                    </div>
                  )}
                </div>

                {/* Timed Wake-Word Test */}
                <div className="space-y-2.5 border-t border-slate-200 pt-4">
                  <h4 className="text-xs font-bold text-slate-700">真实音箱唤醒词测试（限时 30 秒）</h4>
                  <p className="text-[11px] text-slate-500">
                    启动测试可能触发对应 KWS 模型按需加载；测试期间仅上报命中日志，不触发任何技能、不长期保存音频。
                  </p>
                  <div className="grid sm:grid-cols-[1fr_auto] gap-2.5 items-end">
                    <div>
                      <label className="block text-[11px] text-slate-500 mb-1">测试音箱</label>
                      <select
                        value={testDeviceId}
                        onChange={(e) => setTestDeviceId(e.target.value)}
                        className="w-full"
                      >
                        {pcmDevices.length === 0 ? (
                          <option value="">暂无支持 PCM 上行的在线音箱</option>
                        ) : (
                          pcmDevices.map((d) => (
                            <option key={d.device_id} value={d.device_id}>
                              {d.name} ({d.device_id})
                            </option>
                          ))
                        )}
                      </select>
                    </div>
                    {!testing ? (
                      <button
                        type="button"
                        className="xa-action"
                        disabled={pcmDevices.length === 0 || allTestCandidates.length === 0}
                        onClick={startWakeTest}
                      >
                        开始测试
                      </button>
                    ) : (
                      <button type="button" className="xa-action secondary" onClick={stopWakeTest}>
                        停止测试
                      </button>
                    )}
                  </div>
                  {allTestCandidates.length > 0 && (
                    <div className="flex flex-wrap gap-2">
                      {allTestCandidates.map((cand) => {
                        const checked = testSelectedWords.includes(cand.id)
                        return (
                          <label
                            key={cand.id}
                            className="inline-flex items-center gap-1.5 text-xs text-slate-700 cursor-pointer"
                          >
                            <input
                              type="checkbox"
                              checked={checked}
                              onChange={(e) =>
                                setTestSelectedWords((prev) =>
                                  e.target.checked
                                    ? [...prev, cand.id]
                                    : prev.filter((x) => x !== cand.id),
                                )
                              }
                            />
                            {cand.label}
                          </label>
                        )
                      })}
                    </div>
                  )}
                  <div className="rounded-lg border border-slate-200 bg-slate-50 p-2.5 max-h-36 overflow-y-auto space-y-1 text-xs font-mono">
                    {wakeTestHits.length === 0 ? (
                      <div className="text-slate-400">
                        {testing ? '监听中，请对着音箱说出唤醒词…' : '暂无测试命中记录'}
                      </div>
                    ) : (
                      wakeTestHits.map((h, i) => (
                        <div key={`${h.ts}-${i}`} className="flex items-center justify-between text-emerald-700">
                          <span>
                            {h.ts} · {h.wake_word}
                          </span>
                          <span>
                            ✓ 命中{h.score != null ? ` (${h.score.toFixed(2)})` : ''}
                          </span>
                        </div>
                      ))
                    )}
                  </div>
                </div>
              </div>
            )}

            {/* Tab 3: ASR Hotwords */}
            {tab === 'hotwords' && (
              <div className="space-y-4">
                {hotwords && !hotwords.supported_by_active_asr && (
                  <div className="rounded-lg border border-amber-300 bg-amber-50 px-3 py-2 text-xs text-amber-800">
                    当前激活的本地 ASR 模型为 <strong>{hotwords.active_asr_model || '未选择'}</strong>
                    ，暂不支持热词增强（仅 <code>asr-zipformer-zh</code> 生效）；下方词表仍会安全保留。
                  </div>
                )}
                <div className="space-y-1.5">
                  <label className="block text-xs font-semibold text-slate-700">
                    用户自定义热词（中/英文逗号或换行分隔）
                  </label>
                  <textarea
                    rows={3}
                    value={userHotwordsText}
                    onChange={(e) => setUserHotwordsText(e.target.value)}
                    placeholder="米家, 玄关灯, 筒灯, 戴森"
                    className="w-full"
                  />
                  <div className="flex justify-end">
                    <button type="button" className="xa-action text-xs" onClick={saveHotwords}>
                      保存用户热词
                    </button>
                  </div>
                </div>

                <div className="space-y-1.5 border-t border-slate-200 pt-3">
                  <h4 className="text-xs font-semibold text-slate-700">
                    已启用技能自动同步热词（只读）
                  </h4>
                  {hotwords && hotwords.skill_hotwords.length > 0 ? (
                    <div className="flex flex-wrap gap-1.5">
                      {hotwords.skill_hotwords.map((w) => (
                        <span
                          key={w}
                          className="px-2 py-0.5 rounded bg-slate-100 text-xs text-slate-700"
                        >
                          {w}
                        </span>
                      ))}
                    </div>
                  ) : (
                    <p className="text-xs text-slate-500">暂无技能同步热词。</p>
                  )}
                </div>
              </div>
            )}
          </>
        )}
      </div>
    </Modal>
  )
}
