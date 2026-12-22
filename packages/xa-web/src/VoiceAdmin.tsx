import { useCallback, useEffect, useRef, useState } from 'react'
import Modal from './Modal'
import VoiceModelList from './VoiceModelList'
import VoiceAddress from './VoiceAddress'
import VoiceEngineSummary from './VoiceEngineSummary'
import type {
  ActiveWakeTestSnapshot,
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
  tab: 'models' | 'wake' | 'hotwords'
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

export default function VoiceAdmin({
  adminConfig,
  onAdminConfigChange,
  devices,
  wakeTestHits,
  onClearWakeTestHits,
  onMutated,
  tab,
  onHostChange,
  toast,
}: Props) {
  const [confirmation, setConfirmation] = useState<{
    message: string
    action: '下载' | '删除'
    run: () => Promise<void>
  } | null>(null)
  const [connectionOpen, setConnectionOpen] = useState(false)
  const [savingConnection, setSavingConnection] = useState(false)
  const [savingWords, setSavingWords] = useState(false)
  const [adminUrl, setAdminUrl] = useState(adminConfig.url)
  const [adminToken, setAdminToken] = useState(adminConfig.token ?? '')
  const [loading, setLoading] = useState(true)
  const [busyId, setBusyId] = useState<string | null>(null)
  const [offlineErr, setOfflineErr] = useState<string | null>(null)

  const [status, setStatus] = useState<XaVoiceStatus | null>(null)
  const [models, setModels] = useState<XaVoiceModelItem[]>([])
  const [wakeWords, setWakeWords] = useState<XaVoiceWakeWord[]>([])
  const [owwModels, setOwwModels] = useState<XaVoiceOwwModel[]>([])
  const [addingOww, setAddingOww] = useState(false)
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
  const [testDeadline, setTestDeadline] = useState<number | null>(null)
  const [remaining, setRemaining] = useState(0)
  const [testPending, setTestPending] = useState<'sync' | 'start' | 'stop' | null>('sync')
  const testing = testDeadline !== null || testPending === 'stop'
  const testLocked = testing || testPending !== null
  const hotwordsDirty = useRef(false)
  const reportError = useCallback((error: unknown) => {
    toast('error', error instanceof Error ? error.message : String(error))
  }, [toast])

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
        setConnectionOpen(true)
        setOfflineErr(err.error ?? `xa-voice 管理服务不可达 (HTTP ${sRes.status})`)
        return
      }
      setStatus(await sRes.json())
      setModels(mRes.ok ? (await mRes.json()).models ?? [] : [])
      setWakeWords(wRes.ok ? (await wRes.json()).wake_words ?? [] : [])
      setOwwModels(oRes.ok ? (await oRes.json()).wake_models ?? [] : [])
      if (hRes.ok) {
        const hd: XaVoiceHotwords = await hRes.json()
        setHotwords(hd)
        if (!hotwordsDirty.current) setUserHotwordsText((hd.user_hotwords ?? []).join(', '))
      } else {
        setHotwords(null)
      }
      const failed = ['模型', '唤醒词', '专词模型', '热词'].filter(
        (_, i) => ![mRes, wRes, oRes, hRes][i].ok,
      )
      if (failed.length) setOfflineErr(`${failed.join('、')}读取失败，请刷新重试。`)
    } catch (e) {
      setStatus(null)
      setConnectionOpen(true)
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
    if (!testLocked && !pcmDevices.some((d) => d.device_id === testDeviceId)) {
      setTestDeviceId(pcmDevices[0]?.device_id ?? '')
    }
  }, [pcmDevices, testDeviceId, testLocked])

  const saveAdminConn = async () => {
    setSavingConnection(true)
    try {
      const ok = await onAdminConfigChange({
        url: adminUrl.trim(),
        token: adminToken.trim() || null,
      })
      if (ok) {
        setConnectionOpen(false)
        if (adminConfig.url !== adminUrl.trim()) {
          hotwordsDirty.current = false
          setUserHotwordsText('')
        }
        setTestSelectedWords([])
        await refreshAll()
      }
    } catch (error) {
      reportError(error)
    } finally {
      setSavingConnection(false)
    }
  }

  const runModelAction = async (
    model: XaVoiceModelItem,
    action: 'install' | 'load' | 'unload' | 'update' | 'rollback' | 'restore-builtin' | 'delete',
    confirmed = false,
  ) => {
    const restricted = (action === 'install' || action === 'update') && model.commercial_use === 'prohibited'
    if (!confirmed && (restricted || action === 'delete')) {
      setConfirmation({
        action: restricted ? '下载' : '删除',
        message: restricted
          ? `「${model.name}」仅限非商用个人使用。${model.notice ?? ''} 确认下载？`
          : `确认删除已下载的模型「${model.name}」？`,
        run: () => runModelAction(model, action, true),
      })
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
    } catch (error) {
      reportError(error)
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
    } catch (error) {
      reportError(error)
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
    } catch (error) {
      reportError(error)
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

  const saveWords = async (save: () => Promise<void>) => {
    setSavingWords(true)
    try {
      await save()
    } catch (error) {
      reportError(error)
    } finally {
      setSavingWords(false)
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
      toast('success', `已添加唤醒词「${phrase}」，请在语音配置中勾选启用`)
      await refreshAll()
      onMutated()
    }
  }

  const deleteWakeWord = async (id: string, phrase: string) => {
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

  const deleteOwwModel = async (id: string, name: string) => {
    const res = await fetch(`/api/v1/voice/admin/wake-models/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    })
    if (res.ok) {
      toast('success', `已删除专词模型「${name}」`)
      await refreshAll()
      onMutated()
    } else {
      const err = await res.json().catch(() => ({}))
      toast('error', err.error ?? '删除专词模型失败')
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
      hotwordsDirty.current = false
      toast('success', 'ASR 热词已保存')
    } else {
      toast('error', '保存热词失败')
    }
  }

  const showActiveTest = useCallback((test: ActiveWakeTestSnapshot) => {
    setTestDeviceId(test.device_id)
    setTestSelectedWords(test.wake_words)
    setRemaining(test.remaining_sec)
    setTestDeadline(Date.now() + test.remaining_sec * 1000)
  }, [])

  useEffect(() => {
    const controller = new AbortController()
    const sync = async () => {
      try {
        const res = await fetch('/api/v1/voice/config', { signal: controller.signal })
        if (!res.ok) throw new Error(`读取唤醒测试状态失败 (HTTP ${res.status})`)
        const { wake_test } = await res.json()
        if (!controller.signal.aborted && wake_test) showActiveTest(wake_test)
      } catch (error) {
        if (!controller.signal.aborted) reportError(error)
      } finally {
        if (!controller.signal.aborted) setTestPending(null)
      }
    }
    void sync()
    return () => controller.abort()
  }, [showActiveTest, reportError])

  const allTestCandidates = [
    ...wakeWords.map((w) => ({ id: w.id, label: `${w.phrase}（文本）` })),
    ...owwModels.map((o) => ({ id: o.id, label: `${o.name}（专词）` })),
  ]
  const selectedWords = testSelectedWords.filter(id => allTestCandidates.some(c => c.id === id))
  const selectionHint = !allTestCandidates.length
    ? '请先在上方添加唤醒词或专词模型。'
    : !selectedWords.length ? '请至少勾选一个唤醒词，再开始测试。' : ''

  const startWakeTest = async () => {
    if (!testDeviceId) {
      toast('error', '请先选择一台支持音频采集的在线音箱')
      return
    }
    if (!selectedWords.length) {
      toast('info', selectionHint)
      return
    }
    setTestPending('start')
    try {
      const res = await fetch('/api/v1/voice/wake-test/start', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ device_id: testDeviceId, wake_words: selectedWords, duration_sec: 30 }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok || !data.wake_test) throw new Error(data.error ?? '启动测试失败')
      onClearWakeTestHits()
      showActiveTest(data.wake_test)
      toast('success', '测试已启动，请对着音箱说出唤醒词')
    } catch (error) {
      reportError(error)
    } finally {
      setTestPending(null)
    }
  }

  const stopWakeTest = useCallback(async (expired: boolean) => {
    setTestPending('stop')
    try {
      if (expired) {
        // Stop is global. Don't interrupt a newer test started in another client.
        const state = await fetch('/api/v1/voice/config')
        if (!state.ok) throw new Error('无法确认测试状态，请重试停止测试')
        const { wake_test } = await state.json()
        if (wake_test?.remaining_sec > 0) {
          showActiveTest(wake_test)
          return
        }
      }
      const res = await fetch('/api/v1/voice/wake-test/stop', { method: 'POST' })
      if (!res.ok) {
        const data = await res.json().catch(() => ({}))
        throw new Error(data.error ?? `停止测试失败 (HTTP ${res.status})`)
      }
      setTestDeadline(null)
      setRemaining(0)
      toast('info', expired ? '唤醒词测试已结束' : '已停止唤醒词测试')
    } catch (error) {
      if (expired) setTestDeadline(0)
      reportError(error)
    } finally {
      setTestPending(null)
    }
  }, [reportError, showActiveTest, toast])

  useEffect(() => {
    if (!testDeadline || testPending !== null) return
    const timer = window.setInterval(() => {
      const seconds = Math.max(0, Math.ceil((testDeadline - Date.now()) / 1000))
      setRemaining(seconds)
      if (seconds === 0) {
        window.clearInterval(timer)
        setTestDeadline(null)
        void stopWakeTest(true)
      }
    }, 250)
    return () => window.clearInterval(timer)
  }, [testDeadline, testPending, stopWakeTest])

  return (
      <div className="min-w-0 space-y-4 [overflow-wrap:anywhere]">
        <section className="xa-card border bg-white space-y-3" aria-label="xa-voice 引擎">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <VoiceEngineSummary status={status} loading={loading} />
            <div className="flex flex-wrap items-center gap-2">
              {status && tab === 'models' && (
                <label className="flex w-full sm:w-auto flex-wrap items-center gap-2 text-xs text-slate-600">
                  加载策略
                  <select
                    className="flex-1 sm:flex-none"
                    value={status.load_policy}
                    disabled={loading}
                    onChange={(e) => void updateLoadPolicy(e.target.value as XaVoiceStatus['load_policy']).catch(reportError)}
                  >
                    <option value="on_demand">按需加载（推荐）</option>
                    <option value="manual">仅手动加载</option>
                    <option value="resident">常驻</option>
                  </select>
                </label>
              )}
              <button type="button" className="xa-action secondary" disabled={loading || savingConnection} onClick={refreshAll}>刷新</button>
              <button type="button" className="xa-action secondary" aria-expanded={connectionOpen}
                aria-controls="voice-admin-connection" onClick={() => setConnectionOpen(!connectionOpen)}>
                {connectionOpen ? '收起设置' : '连接设置'}
              </button>
            </div>
          </div>
          {offlineErr && (
            <div role="alert" className="rounded border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800">
              {offlineErr}
              {!status && <p>未部署 xa-voice 时，仍可在语音配置中使用第三方 Wyoming / OpenAI 服务。</p>}
            </div>
          )}
          <div id="voice-admin-connection" hidden={!connectionOpen}>
            <form className="flex flex-wrap items-end gap-3 border-t border-slate-200 pt-3"
              onSubmit={(e) => { e.preventDefault(); void saveAdminConn() }}>
              <div className="min-w-0 flex-[1_1_220px] space-y-1 text-xs text-slate-600">
                <label htmlFor="voice-admin">管理地址（HTTP）</label>
                <VoiceAddress service="admin" value={adminUrl} onChange={setAdminUrl} />
              </div>
              <label className="min-w-0 flex-[1_1_220px] space-y-1 text-xs text-slate-600">
                管理令牌（XA_VOICE_TOKEN，可选）
                <input type="password" value={adminToken} onChange={(e) => setAdminToken(e.target.value)}
                  placeholder="未设置可留空" className="block w-full" />
              </label>
              <button type="submit" className="xa-action" disabled={loading || savingConnection || savingWords || busyId !== null || testLocked}>
                {savingConnection ? '连接中…' : '保存并连接'}
              </button>
            </form>
          </div>
        </section>

        {status && (
          <>

            {/* Tab 1: Model Management */}
            {tab === 'models' && (
              <VoiceModelList
                models={models}
                kindLabels={KIND_LABELS}
                fmtBytes={fmtBytes}
                busyId={busyId}
                checkUpdates={checkUpdates}
                runModelAction={runModelAction}
                uploadOfflineArchive={uploadOfflineArchive}
              />
            )}

            {/* Tab 2: Wake Words + OWW + Timed Test */}
            {tab === 'wake' && (
              <div className="space-y-4">
                {/* Custom text wake words */}
                <div className="xa-card border bg-white space-y-3">
                  <h4 className="text-sm font-semibold text-slate-900">
                    自定义文本唤醒词（Sherpa-ONNX KWS）
                  </h4>
                  <form className="grid grid-cols-2 lg:grid-cols-[minmax(0,1fr)_100px_100px_auto] gap-2 items-end"
                    onSubmit={(e) => { e.preventDefault(); void saveWords(addWakeWord) }}>
                    <div className="col-span-2 lg:col-span-1">
                      <label htmlFor="voice-phrase" className="block text-xs text-slate-600 mb-1">唤醒词文本</label>
                      <input
                        id="voice-phrase"
                        required
                        disabled={savingWords}
                        type="text"
                        value={newPhrase}
                        onChange={(e) => setNewPhrase(e.target.value)}
                        placeholder="例如：你好小智、贾维斯"
                        className="w-full"
                      />
                    </div>
                    <div>
                      <label htmlFor="voice-boost" className="block text-xs text-slate-600 mb-1">增强权重</label>
                      <input
                        id="voice-boost"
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
                      <label htmlFor="voice-threshold" className="block text-xs text-slate-600 mb-1">阈值（可选）</label>
                      <input
                        id="voice-threshold"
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
                    <button type="submit" className="xa-action col-span-2 lg:col-span-1" disabled={!newPhrase.trim() || loading || savingWords}>
                      添加唤醒词
                    </button>
                  </form>

                  {wakeWords.length === 0 ? (
                    <p className="text-xs text-slate-500">尚未添加自定义文本唤醒词。</p>
                  ) : (
                    <div className="flex flex-wrap gap-2">
                      {wakeWords.map((w) => (
                        <span
                          key={w.id}
                          className="inline-flex max-w-full flex-wrap items-center gap-2 rounded border border-slate-200 bg-slate-50 px-3 py-1 text-xs text-slate-800"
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
                              className="size-6 text-rose-600 hover:underline"
                              disabled={testLocked}
                              onClick={() => setConfirmation({
                                action: '删除',
                                message: `确认删除唤醒词「${w.phrase}」？语音配置中已选用的此唤醒词将失效。`,
                                run: () => deleteWakeWord(w.id, w.phrase),
                              })}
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
                <div className="xa-card border bg-white space-y-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="min-w-0 flex-1">
                      <h4 className="text-sm font-semibold text-slate-900">
                        预训练专词模型（openWakeWord）
                      </h4>
                      <p className="mt-1 text-xs text-slate-500">
                        使用前请在「模型管理」中下载 oww-base 特征提取模型。
                      </p>
                    </div>
                    <button type="button" className="xa-action" aria-haspopup="dialog"
                      disabled={busyId !== null || loading} onClick={() => setAddingOww(true)}>添加</button>
                  </div>
                  {owwModels.length === 0 ? (
                    <p className="text-xs text-slate-500">尚未添加专词模型。</p>
                  ) : (
                    <div className="space-y-1.5">
                      {owwModels.map((o) => (
                        <div
                          key={o.id}
                          className="flex items-center justify-between gap-2 rounded border border-slate-200 bg-white px-3 py-2 text-xs"
                        >
                          <div>
                            <span className="font-semibold text-slate-900">{o.name}</span>{' '}
                            <span className="text-slate-500">
                              ({o.filename} · {fmtBytes(o.size_bytes)})
                            </span>
                          </div>
                          <button
                            type="button"
                            className="shrink-0 text-rose-600 hover:underline"
                            aria-label={`删除 ${o.name}`}
                            disabled={testLocked || busyId !== null}
                            onClick={() => setConfirmation({
                              action: '删除',
                              message: `确认删除专词模型「${o.name}」？`,
                              run: () => deleteOwwModel(o.id, o.name),
                            })}
                          >
                            删除
                          </button>
                        </div>
                      ))}
                    </div>
                  )}
                </div>

                {/* Timed Wake-Word Test */}
                <div className="xa-card border bg-white space-y-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <h4 className="text-sm font-semibold text-slate-900">音箱唤醒测试（30 秒）</h4>
                    {testing && <span role="timer" className="text-sm font-semibold tabular-nums text-accent-700">
                      {remaining > 0 ? `剩余 ${remaining} 秒` : testPending ? '正在结束…' : '停止未确认，请重试'}
                    </span>}
                  </div>
                  <p className="text-xs text-slate-500">
                    启动测试可能触发对应 KWS 模型按需加载；测试期间仅上报命中日志，不触发任何技能、不长期保存音频。
                  </p>
                  <div className="grid sm:grid-cols-[minmax(0,1fr)_auto] gap-2.5 items-end">
                    <div>
                      <label htmlFor="voice-test-device" className="block text-xs text-slate-600 mb-1">测试音箱</label>
                      <select
                        id="voice-test-device"
                        disabled={testLocked}
                        value={testDeviceId}
                        onChange={(e) => setTestDeviceId(e.target.value)}
                        className="w-full"
                      >
                        {testing && !pcmDevices.some((d) => d.device_id === testDeviceId) && (
                          <option value={testDeviceId}>{testDeviceId}（离线）</option>
                        )}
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
                        disabled={testLocked || !testDeviceId || pcmDevices.length === 0 || !selectedWords.length}
                        aria-describedby="wake-selection-hint"
                        onClick={startWakeTest}
                      >
                        {testPending === 'start' ? '启动中…' : '开始测试'}
                      </button>
                    ) : (
                      <button type="button" className="xa-action secondary" disabled={testPending !== null}
                        onClick={() => void stopWakeTest(false)}>
                        {testPending === 'stop' ? '停止中…' : '停止测试'}
                      </button>
                    )}
                  </div>
                  {allTestCandidates.length > 0 && (
                    <fieldset className="flex min-w-0 flex-wrap gap-2" disabled={testLocked}>
                      <legend className="mb-2 text-xs font-semibold text-slate-600">测试唤醒词</legend>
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
                    </fieldset>
                  )}
                  <p id="wake-selection-hint" role="status" className="text-xs text-slate-600">
                    {selectionHint || `已选择 ${selectedWords.length} 个唤醒词，仅测试勾选的词。`}
                  </p>
                  <div role="log" aria-label="唤醒测试记录" className="rounded border border-slate-200 bg-slate-50 p-2.5 max-h-36 overflow-y-auto space-y-1 text-xs font-mono">
                    {wakeTestHits.length === 0 ? (
                      <div className="text-slate-400">
                        {testing && remaining > 0 ? '监听中，请对着音箱说出唤醒词…' : '暂无测试命中记录'}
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
              <div className="xa-card border bg-white space-y-4">
                {hotwords && !hotwords.supported_by_active_asr && (
                  <div className="rounded border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800">
                    当前激活的本地 ASR 模型为 <strong>{hotwords.active_asr_model || '未选择'}</strong>
                    ，暂不支持热词增强（仅 <code>asr-zipformer-zh</code> 生效）；下方词表仍会安全保留。
                  </div>
                )}
                <div className="space-y-1.5">
                  <label htmlFor="voice-hotwords" className="block text-sm font-semibold text-slate-700">
                    用户自定义热词（中/英文逗号或换行分隔）
                  </label>
                  <textarea
                    id="voice-hotwords"
                    disabled={!hotwords || savingWords}
                    rows={5}
                    value={userHotwordsText}
                    onChange={(e) => {
                      hotwordsDirty.current = true
                      setUserHotwordsText(e.target.value)
                    }}
                    placeholder="米家, 玄关灯, 筒灯, 戴森"
                    className="w-full"
                  />
                  <div className="flex justify-end">
                    <button type="button" className="xa-action text-xs" disabled={!hotwords || loading || savingWords} onClick={() => void saveWords(saveHotwords)}>
                      {savingWords ? '保存中…' : '保存用户热词'}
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
        {addingOww && tab === 'wake' && (
          <AddWakeModel onHostChange={onHostChange} onDismiss={() => setAddingOww(false)}
            onAdded={(name) => {
              setAddingOww(false)
              toast('success', `已添加专词模型「${name}」`)
              void refreshAll()
              onMutated()
            }} />
        )}
        {confirmation && (
          <Modal size="install" onDismiss={() => setConfirmation(null)} onHostChange={onHostChange}>
            <div className="space-y-4 p-5 sm:p-6">
              <h3 id="title-install" className="pr-8 text-base font-semibold text-slate-900">确认{confirmation.action}</h3>
              <p className="text-sm text-slate-600">{confirmation.message}</p>
              <div className="flex justify-end gap-2">
                <button type="button" className="xa-action secondary" onClick={() => setConfirmation(null)}>取消</button>
                <button type="button" className={confirmation.action === '删除' ? 'xa-action danger' : 'xa-action'}
                  onClick={() => {
                    setConfirmation(null)
                    void confirmation.run().catch(reportError)
                  }}>
                  确认{confirmation.action}
                </button>
              </div>
            </div>
          </Modal>
        )}
      </div>
  )
}

function AddWakeModel({ onHostChange, onDismiss, onAdded }: {
  onHostChange: Props['onHostChange']
  onDismiss: () => void
  onAdded: (name: string) => void
}) {
  const [online, setOnline] = useState(true)
  const [catalog, setCatalog] = useState<XaVoiceOnlineOwwModel[]>([])
  const [source, setSource] = useState('')
  const [refresh, setRefresh] = useState(0)
  const [loading, setLoading] = useState(true)
  const [loadError, setLoadError] = useState('')
  const [slug, setSlug] = useState('')
  const [file, setFile] = useState<File | null>(null)
  const [pending, setPending] = useState(false)
  const [error, setError] = useState('')
  const selected = catalog.find(item => item.slug === slug && !item.installed)
  const base = '/api/v1/voice/admin/wake-models'

  useEffect(() => {
    const controller = new AbortController()
    const load = async () => {
      setLoading(true)
      setLoadError('')
      try {
        const res = await fetch(`${base}/online${refresh ? '?refresh=1' : ''}`, { signal: controller.signal })
        const data = await res.json()
        if (!res.ok) throw new Error(data.error || '读取在线列表失败')
        if (controller.signal.aborted) return
        setSource(data.source)
        setCatalog(data.wake_models ?? [])
      } catch (err) {
        if (!controller.signal.aborted) setLoadError(err instanceof Error ? err.message : '读取在线列表失败')
      } finally {
        if (!controller.signal.aborted) setLoading(false)
      }
    }
    void load()
    return () => controller.abort()
  }, [refresh])

  const submit = async () => {
    if (pending || (online ? !selected || loading || !!loadError : !file)) return
    setPending(true)
    setError('')
    try {
      let res: Response
      if (online && selected) {
        res = await fetch(`${base}/install`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            slug: selected.slug, filename: selected.filename,
            download_url: selected.download_url, display_name: selected.name,
          }),
        })
      } else if (file) {
        res = await fetch(`${base}?filename=${encodeURIComponent(file.name)}`, {
          method: 'POST', headers: { 'Content-Type': 'application/octet-stream' }, body: file,
        })
      } else return
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || '添加失败，请重试')
      onAdded(data.name ?? (online ? selected?.name : file?.name))
    } catch (err) {
      setError(err instanceof Error ? err.message : '添加失败，请重试')
      setPending(false)
    }
  }

  return (
    <Modal size="permissions" onHostChange={onHostChange} onDismiss={() => { if (!pending) onDismiss() }}>
      <header className="xa-dialog-header">
        <h3 id="title-permissions" className="font-semibold">添加预训练专词模型</h3>
      </header>
      <div className="xa-dialog-tabs">
        <div role="group" aria-label="添加方式" className="inline-flex rounded-md bg-slate-100 p-1">
          {['在线模型', '本地上传'].map((label, i) => (
            <button key={label} type="button" className="xa-option" disabled={pending}
              aria-pressed={online === (i === 0)} onClick={() => { setOnline(i === 0); setError('') }}>
              {label}
            </button>
          ))}
        </div>
      </div>
      <div className="xa-dialog-body space-y-3 text-xs text-slate-600">
        {online ? (
          <>
            <div className="flex items-center justify-between gap-2">
              <span>{source === 'github' ? 'GitHub Releases' : source === 'builtin_fallback' ? '内置官方列表' : 'openWakeWord'}</span>
              <button type="button" className="xa-action secondary sm" disabled={loading || pending}
                onClick={() => { setRefresh(v => v + 1); setSlug(''); setError('') }}>刷新列表</button>
            </div>
            {loading ? <p role="status">正在获取在线模型…</p>
              : loadError ? <p role="alert">{loadError}，请刷新列表或改用本地上传。</p>
              : !catalog.length ? <p>暂无在线模型，可切换到本地上传。</p>
              : <fieldset className="divide-y divide-slate-200 rounded border border-slate-200" disabled={pending}>
                <legend className="sr-only">选择在线专词模型</legend>
                {catalog.map(m => (
                  <label key={m.slug} className={`flex items-center gap-3 p-3 ${m.installed ? '' : 'cursor-pointer hover:bg-slate-50'} ${slug === m.slug ? 'bg-accent-50' : ''}`}>
                    <input type="radio" name="online-oww" disabled={m.installed} checked={slug === m.slug} onChange={() => { setSlug(m.slug); setError('') }} />
                    <span className="min-w-0 flex-1 space-y-1">
                      <strong className="block text-sm text-slate-900">{m.name}</strong>
                      <span className="block">{m.filename} · {fmtBytes(m.size_bytes)}</span>
                      <span className="block text-slate-500">{m.license}</span>
                    </span>
                    {m.installed && <span className="shrink-0 text-emerald-700">已安装</span>}
                  </label>
                ))}
              </fieldset>}
          </>
        ) : (
          <div className="flex flex-col items-center gap-3 rounded border border-dashed border-slate-300 bg-slate-50 p-5 text-center">
            <p>{file ? `${file.name} · ${fmtBytes(file.size)}` : '请选择 openWakeWord 专词模型文件（.onnx，最大 20 MB）。'}</p>
            <label className="xa-action secondary cursor-pointer focus-within:outline-2 focus-within:outline-accent-600">
              {file ? '重新选择' : '选择文件'}
              <input type="file" accept=".onnx" className="sr-only" disabled={pending} onChange={e => {
                const next = e.target.files?.[0]
                if (!next) return
                e.target.value = ''
                const message = !/\.onnx$/i.test(next.name) ? '仅支持 .onnx 文件。'
                  : !next.size || next.size > 20 * 1024 * 1024 ? '文件不能为空或超过 20 MB。' : ''
                setError(message)
                setFile(message ? null : next)
              }} />
            </label>
          </div>
        )}
        {error && <p role="alert" className="text-[var(--danger-text)]">{error}</p>}
      </div>
      <footer className="xa-dialog-footer">
        <button type="button" className="xa-action secondary" disabled={pending} onClick={onDismiss}>取消</button>
        <button type="button" className="xa-action" disabled={pending || (online ? !selected || loading || !!loadError : !file)}
          onClick={submit}>{online ? pending ? '下载中…' : '下载并添加' : pending ? '上传中…' : '上传并添加'}</button>
      </footer>
    </Modal>
  )
}
