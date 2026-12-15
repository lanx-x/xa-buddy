import { createPortal } from 'react-dom'
import Modal from './Modal'
import NavIcon, { hasArtwork } from './PanelIcon'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import SkillFrame from './SkillFrame'
import SchemaForm, { type JsonSchemaProperty } from './SchemaForm'
import { SchemeDiagram } from './SchemeDiagram'
import SpeakerArt, { getSpeakerProductName } from './SpeakerArt'
import type {
  ActivityEntry,
  DeviceSummary,
  DndPolicy,
  HostedAgentInfo,
  HttpApiConfig,
  InputProviderDesc,
  QrStartResponse,
  QueueSnapshot,
  RemoteCatalogSkill,
  RemoteSourceCatalog,
  ServerLogEntry,
  SkillLogEntry,
  SkillPathsMeta,
  SkillSummary,
  VoiceEngineSettings,
  VoiceEngineSnapshot,
  XiaomiCloudStatus,
} from './types'

type NavTab = 'devices' | 'skills' | 'system' | 'activity' | `panel:${string}`
type ThemeMode = 'light' | 'dark' | 'system'

const IS_DEMO_MODE = import.meta.env.VITE_DEMO_MODE === 'true'
const ROUTE_BASE = (import.meta.env.BASE_URL || '/').replace(/\/+$/, '')

function parseRoute(pathname: string): NavTab {
  let clean = pathname
  if (ROUTE_BASE && clean.startsWith(ROUTE_BASE)) {
    clean = clean.slice(ROUTE_BASE.length) || '/'
  }
  clean = clean.replace(/\/+$/, '') || '/'
  if (clean === '/skills') return 'skills'
  if (clean === '/system') return 'system'
  if (clean === '/activity') return 'activity'
  if (clean.startsWith('/panel/')) {
    const id = decodeURIComponent(clean.slice('/panel/'.length)).trim()
    if (id) return `panel:${id}`
  }
  return 'devices'
}

function readCurrentRoute(): NavTab {
  if (IS_DEMO_MODE) {
    const hashPath = window.location.hash.replace(/^#/, '') || '/'
    return parseRoute(hashPath)
  }
  return parseRoute(window.location.pathname)
}

function routeToPath(tab: NavTab): string {
  if (tab.startsWith('panel:')) {
    return `/panel/${encodeURIComponent(tab.slice('panel:'.length))}`
  }
  return `/${tab}`
}

const THEMES: { id: ThemeMode; label: string; icon: string }[] = [
  { id: 'light', label: '浅色', icon: '☀' },
  { id: 'dark', label: '暗色', icon: '☾' },
  { id: 'system', label: '系统', icon: '◐' },
]

const EVENT_STYLES: Record<string, { border: string; badge: string; label: string }> = {
  voice_activity: {
    border: 'border-l-violet-500',
    badge: 'bg-violet-100 text-violet-700',
    label: '语音指令',
  },
  device_discovered: {
    border: 'border-l-sky-500',
    badge: 'bg-sky-100 text-sky-700',
    label: '发现设备',
  },
  device_status: {
    border: 'border-l-emerald-500',
    badge: 'bg-emerald-100 text-emerald-700',
    label: '设备状态',
  },
  skill_status: {
    border: 'border-l-amber-500',
    badge: 'bg-amber-100 text-amber-700',
    label: '技能状态',
  },
  preempt_event: {
    border: 'border-l-rose-500',
    badge: 'bg-rose-100 text-rose-700',
    label: '语音拦截',
  },
  input_provider_status: {
    border: 'border-l-accent-500',
    badge: 'bg-accent-100 text-accent-700',
    label: '输入方案',
  },
  audio_dispatch: {
    border: 'border-l-cyan-500',
    badge: 'bg-cyan-100 text-cyan-700',
    label: '语音/播放',
  },
}

function isImageIcon(icon?: string | null): boolean {
  if (!icon) return false
  const s = icon.trim()
  return (
    s.startsWith('http://') ||
    s.startsWith('https://') ||
    s.startsWith('data:') ||
    s.startsWith('/')
  )
}

function SkillIcon({
  id,
  name,
  icon,
  size = 'md',
  muted = false,
}: {
  id: string
  name: string
  icon?: string | null
  size?: 'sm' | 'md'
  muted?: boolean
}) {
  const dim = size === 'sm' ? 'w-8 h-8 rounded-md text-xs' : 'w-11 h-11 rounded-lg text-sm'
  if (isImageIcon(icon)) {
    return (
      <div
        className={`${dim} ${muted ? 'opacity-85' : ''} overflow-hidden bg-slate-100 border border-slate-200/80 flex items-center justify-center shrink-0 shadow-xs`}
      >
        <img src={icon!} alt={name} className="w-full h-full object-cover" />
      </div>
    )
  }
  if (hasArtwork(id)) {
    return <span className={muted ? 'opacity-70' : undefined}><NavIcon name={id} size={size === 'sm' ? 28 : 40} /></span>
  }
  const symbol = icon?.trim()
  return (
    <div
      className={`${dim} bg-slate-100 border border-slate-200 text-slate-600 ${muted ? 'opacity-80' : ''} flex items-center justify-center font-semibold shrink-0`}
    >
      {symbol ? (
        <span className={size === 'sm' ? 'text-base leading-none' : 'text-xl leading-none'}>
          {symbol}
        </span>
      ) : (
        id.slice(0, 2).toUpperCase()
      )}
    </div>
  )
}

const ENABLE_SKILL_SOURCES = false

export default function App() {
  const [tab, setTab] = useState<NavTab>(() => readCurrentRoute())
  const [theme, setTheme] = useState<ThemeMode>(() => {
    const saved = localStorage.getItem('xa-theme')
    return saved === 'light' || saved === 'dark' || saved === 'system' ? saved : 'system'
  })
  const iframeRef = useRef<HTMLIFrameElement | null>(null)
  const pageIframeRef = useRef<HTMLIFrameElement | null>(null)
  const [pagePanelKey, setPagePanelKey] = useState(0)
  const [devices, setDevices] = useState<DeviceSummary[]>([])

  const navigate = useCallback((next: NavTab) => {
    setTab(next)
    const targetPath = routeToPath(next)
    if (IS_DEMO_MODE) {
      const targetHash = `#${targetPath}`
      if (window.location.hash !== targetHash) {
        window.location.hash = targetHash
      }
      return
    }
    const fullPath = ROUTE_BASE ? `${ROUTE_BASE}${targetPath}` : targetPath
    if (window.location.pathname !== fullPath) {
      window.history.pushState({}, '', fullPath)
    }
  }, [])

  useEffect(() => {
    const onRouteChange = () => setTab(readCurrentRoute())
    const evt = IS_DEMO_MODE ? 'hashchange' : 'popstate'
    window.addEventListener(evt, onRouteChange)
    return () => window.removeEventListener(evt, onRouteChange)
  }, [])
  const [skills, setSkills] = useState<SkillSummary[]>([])
  const [dnd, setDnd] = useState<DndPolicy>({
    enabled: false,
    start_time: '23:00',
    end_time: '07:30',
    schedule: {
      '1': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '2': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '3': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '4': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '5': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '6': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '7': { enabled: true, start_time: '23:00', end_time: '07:30' },
    },
    resume_music_after_interrupt: true,
  })
  const [dndBatchStart, setDndBatchStart] = useState('23:00')
  const [dndBatchEnd, setDndBatchEnd] = useState('07:30')
  const [httpApi, setHttpApi] = useState<HttpApiConfig>({
    enabled: true,
    token: '',
    default_device_id: null,
  })
  const [httpPushTestText, setHttpPushTestText] = useState('')
  const [httpPushTestForce, setHttpPushTestForce] = useState(false)
  const [httpPushTesting, setHttpPushTesting] = useState(false)
  const [queue, setQueue] = useState<QueueSnapshot | null>(null)
  const [activities, setActivities] = useState<ActivityEntry[]>([])
  const [dialogHost, setDialogHost] = useState<HTMLDialogElement | null>(null)
  const [toast, setToast] = useState<{ level: string; message: string } | null>(null)

  // Docked right-hand Skill Side Panel (defaults to 40% of non-sidebar width, draggable!)
  const [drawerSkill, setDrawerSkill] = useState<SkillSummary | null>(null)
  const [drawerKey, setDrawerKey] = useState(0)
  const [panelPct, setPanelPct] = useState<number>(() => {
    const saved = Number(localStorage.getItem('xa-panel-pct'))
    return Number.isFinite(saved) && saved >= 22 && saved <= 75 ? saved : 40
  })
  const [isDraggingPanel, setIsDraggingPanel] = useState(false)
  const workspaceRef = useRef<HTMLDivElement | null>(null)

  const startPanelDrag = (e: React.MouseEvent) => {
    e.preventDefault()
    setIsDraggingPanel(true)
    const onMove = (ev: MouseEvent) => {
      const box = workspaceRef.current?.getBoundingClientRect()
      if (!box || box.width <= 0) return
      const rightWidth = box.right - ev.clientX
      const pct = Math.min(75, Math.max(22, (rightWidth / box.width) * 100))
      setPanelPct(pct)
    }
    const onUp = () => {
      setIsDraggingPanel(false)
      window.removeEventListener('mousemove', onMove)
      window.removeEventListener('mouseup', onUp)
    }
    window.addEventListener('mousemove', onMove)
    window.addEventListener('mouseup', onUp)
  }

  useEffect(() => {
    localStorage.setItem('xa-panel-pct', String(Math.round(panelPct)))
  }, [panelPct])

  // Add speaker modal (cloud multi-account + local auto-scan & deploy)
  const [showAddModal, setShowAddModal] = useState(false)
  const [addModalTab, setAddModalTab] = useState<'cloud' | 'local'>('cloud')
  const [agentInfo, setAgentInfo] = useState<HostedAgentInfo | null>(null)
  const [agentServerUrl, setAgentServerUrl] = useState<string>(() => {
    return localStorage.getItem('xa-agent-server-url') || window.location.origin
  })
  const [updatingDeviceId, setUpdatingDeviceId] = useState<string | null>(null)
  const [migratingServerUrl, setMigratingServerUrl] = useState(false)
  const [switchingVoiceDeviceId, setSwitchingVoiceDeviceId] = useState<string | null>(null)
  const [switchingModeDeviceId, setSwitchingModeDeviceId] = useState<string | null>(null)
  const [showHiddenDevices, setShowHiddenDevices] = useState(false)
  const prevDeviceStateRef = useRef<Record<string, { online: boolean; playback_status: string }>>({})
  const [xiaomiCloud, setXiaomiCloud] = useState<XiaomiCloudStatus | null>(null)
  const [qrSession, setQrSession] = useState<QrStartResponse | null>(null)
  const [qrStatusText, setQrStatusText] = useState<string>('')
  const [startingQr, setStartingQr] = useState(false)
  const [syncingAccountId, setSyncingAccountId] = useState<string | null>(null)
  const qrPollTimerRef = useRef<number | null>(null)
  const [ttsInputs, setTtsInputs] = useState<Record<string, string>>({})
  const [volumeDrafts, setVolumeDrafts] = useState<Record<string, number>>({})
  const [volumeBusyId, setVolumeBusyId] = useState<string | null>(null)

  useEffect(() => {
    if (agentServerUrl.trim()) {
      localStorage.setItem('xa-agent-server-url', agentServerUrl.trim())
    }
  }, [agentServerUrl])

  // Skill catalog collapse state (persisted)
  const [catalogOpen, setCatalogOpen] = useState<boolean>(() => {
    const saved = localStorage.getItem('xa-skill-catalog-open')
    return saved === null ? true : saved === '1'
  })
  const [showAddSkillModal, setShowAddSkillModal] = useState(false)
  const [skillPathsMeta, setSkillPathsMeta] = useState<SkillPathsMeta | null>(null)
  const [uploadingSkillZip, setUploadingSkillZip] = useState(false)
  const [draggingSkillZip, setDraggingSkillZip] = useState(false)
  const [rescanningSkills, setRescanningSkills] = useState(false)
  const [restartingSkillId, setRestartingSkillId] = useState<string | null>(null)
  const [logModalSkill, setLogModalSkill] = useState<SkillSummary | null>(null)
  const [skillLogs, setSkillLogs] = useState<SkillLogEntry[]>([])
  const [skillLogsAutoRefresh, setSkillLogsAutoRefresh] = useState(true)
  const [loadingSkillLogs, setLoadingSkillLogs] = useState(false)
  const [skillLogStream, setSkillLogStream] = useState<'all' | 'stdout' | 'stderr' | 'system'>('all')
  const [skillLogQuery, setSkillLogQuery] = useState('')

  // Server logs viewer state (in /activity tab)
  const [activityView, setActivityView] = useState<'server_logs' | 'events'>('server_logs')
  const [serverLogs, setServerLogs] = useState<ServerLogEntry[]>([])
  const [serverLogCategory, setServerLogCategory] = useState<string>('all')
  const [serverLogLevel, setServerLogLevel] = useState<string>('DEBUG')
  const [serverLogQuery, setServerLogQuery] = useState('')
  const [serverLogsAutoRefresh, setServerLogsAutoRefresh] = useState(true)
  const [loadingServerLogs, setLoadingServerLogs] = useState(false)

  // Third-party skill sources (store)
  const [remoteSources, setRemoteSources] = useState<RemoteSourceCatalog[]>([])
  const [loadingCatalog, setLoadingCatalog] = useState(false)
  const [showAddSource, setShowAddSource] = useState(false)
  const [sourceName, setSourceName] = useState('')
  const [sourceUrl, setSourceUrl] = useState('')
  const [installingUrl, setInstallingUrl] = useState<string | null>(null)

  useEffect(() => {
    localStorage.setItem('xa-skill-catalog-open', catalogOpen ? '1' : '0')
  }, [catalogOpen])

  // Skill config & trigger editor modal state
  const [editingSkill, setEditingSkill] = useState<SkillSummary | null>(null)
  const [configObj, setConfigObj] = useState<Record<string, unknown>>({})
  const [configText, setConfigText] = useState('')
  const [configMode, setConfigMode] = useState<'form' | 'json'>('form')
  const [triggerPriority, setTriggerPriority] = useState(50)
  const [triggerKeywordsText, setTriggerKeywordsText] = useState('')
  const [triggerRegexText, setTriggerRegexText] = useState('')
  const [triggerWakeWordsText, setTriggerWakeWordsText] = useState('')
  const [triggerEvents, setTriggerEvents] = useState<string[]>([])

  // Independent xa-voice engine settings & status
  const [voiceEngineSnap, setVoiceEngineSnap] = useState<VoiceEngineSnapshot | null>(null)
  const [voiceEngineForm, setVoiceEngineForm] = useState<VoiceEngineSettings>({
    enabled: false,
    url: 'ws://127.0.0.1:37900/ws',
    token: '',
    wake_mode: 'pretrained',
    global_wake_words: ['贾维斯'],
    oww_models: ['hey_jarvis'],
    oww_threshold: 0.5,
    asr_mode: 'local_hotwords',
    asr_extra_hotwords: [],
    asr_remote_url: '',
    asr_remote_api_key: '',
    asr_remote_model: 'FunAudioLLM/SenseVoiceSmall',
    default_tts_voice: '',
    default_tts_speed: 1.0,
  })
  const [voiceGlobalWakeText, setVoiceGlobalWakeText] = useState('贾维斯')
  const [voiceExtraHotwordsText, setVoiceExtraHotwordsText] = useState('')

  const showToast = useCallback((level: string, message: string) => {
    setToast({ level, message })
  }, [])

  useEffect(() => {
    if (!toast) return
    const timer = window.setTimeout(() => setToast(null), 3500)
    return () => window.clearTimeout(timer)
  }, [toast])

  const loadDevices = useCallback(async () => {
    const res = await fetch('/api/v1/devices')
    if (res.ok) setDevices(await res.json())
  }, [])

  const loadSkills = useCallback(async () => {
    const res = await fetch('/api/v1/skills')
    if (res.ok) setSkills(await res.json())
  }, [])

  const loadSystem = useCallback(async () => {
    const [dRes, qRes, vRes, hRes] = await Promise.all([
      fetch('/api/v1/system/dnd'),
      fetch('/api/v1/system/queue'),
      fetch('/api/v1/system/voice-engine'),
      fetch('/api/v1/system/http-api'),
    ])
    if (dRes.ok) setDnd(await dRes.json())
    if (qRes.ok) setQueue(await qRes.json())
    if (hRes.ok) setHttpApi(await hRes.json())
    if (vRes.ok) {
      const snap: VoiceEngineSnapshot = await vRes.json()
      setVoiceEngineSnap(snap)
      setVoiceEngineForm(snap.settings)
      setVoiceGlobalWakeText((snap.settings.global_wake_words ?? []).join(', '))
      setVoiceExtraHotwordsText((snap.settings.asr_extra_hotwords ?? []).join(', '))
    }
  }, [])

  useEffect(() => {
    localStorage.setItem('xa-theme', theme)
    const mq = window.matchMedia('(prefers-color-scheme: dark)')
    const applyResolved = () => {
      const resolved = theme === 'system' ? (mq.matches ? 'dark' : 'light') : theme
      document.documentElement.dataset.theme = resolved
      document.documentElement.classList.toggle('dark', resolved === 'dark')
      document.documentElement.style.colorScheme = resolved
      iframeRef.current?.contentWindow?.postMessage({ type: 'xa:context', theme: resolved }, '*')
      pageIframeRef.current?.contentWindow?.postMessage(
        { type: 'xa:context', theme: resolved },
        '*',
      )
    }
    applyResolved()
    if (theme === 'system') {
      mq.addEventListener('change', applyResolved)
      return () => mq.removeEventListener('change', applyResolved)
    }
  }, [theme])

  const loadRemoteCatalog = useCallback(async () => {
    setLoadingCatalog(true)
    try {
      const res = await fetch('/api/v1/skill-sources/catalog')
      if (res.ok) {
        const data = await res.json()
        setRemoteSources(data.sources ?? [])
      }
    } finally {
      setLoadingCatalog(false)
    }
  }, [])

  const loadAgentInfo = useCallback(async () => {
    const res = await fetch('/api/v1/agent/info')
    if (res.ok) setAgentInfo(await res.json())
  }, [])

  const loadXiaomiCloud = useCallback(async () => {
    const res = await fetch('/api/v1/cloud/xiaomi/status')
    if (res.ok) setXiaomiCloud(await res.json())
  }, [])

  useEffect(() => {
    loadDevices()
    loadSkills()
    loadSystem()
    if (ENABLE_SKILL_SOURCES) loadRemoteCatalog()
    loadAgentInfo()
    loadXiaomiCloud()
  }, [loadDevices, loadSkills, loadSystem, loadRemoteCatalog, loadAgentInfo, loadXiaomiCloud])

  useEffect(() => {
    return () => {
      if (qrPollTimerRef.current !== null) {
        window.clearInterval(qrPollTimerRef.current)
      }
    }
  }, [])

  // SSE real-time event stream
  useEffect(() => {
    const es = new EventSource('/api/v1/events')
    const push = (type: string, summary: string, raw: unknown) => {
      setActivities((prev) => [
        {
          id: `${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
          ts: new Date().toLocaleTimeString(),
          type,
          summary,
          raw,
        },
        ...prev.slice(0, 99),
      ])
    }

    es.addEventListener('device_status', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      const prev = prevDeviceStateRef.current[data.device_id]
      const nextOnline = Boolean(data.online)
      const nextPlay = String(data.playback_status ?? 'idle')
      const playText: Record<string, string> = {
        playing: '开始播放',
        paused: '已暂停',
        idle: '播放空闲',
      }

      if (!prev || prev.online !== nextOnline) {
        push(
          'device_online',
          `${data.device_id} · ${nextOnline ? '设备已上线' : '设备已离线'}`,
          data,
        )
      }
      if (prev && prev.playback_status !== nextPlay) {
        push(
          'playback_status',
          `${data.device_id} · ${playText[nextPlay] ?? nextPlay}`,
          data,
        )
      }
      prevDeviceStateRef.current[data.device_id] = {
        online: nextOnline,
        playback_status: nextPlay,
      }
      loadDevices()
    })

    es.addEventListener('voice_activity', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      push(
        'voice_activity',
        `[${data.device_id}] 「${data.text}」 → ${data.matched_skill ?? '未命中技能'} (${data.elapsed_ms}ms)`,
        data,
      )
    })

    es.addEventListener('skill_status', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      push('skill_status', `技能 ${data.skill_id} 状态变更：${data.status}`, data)
      loadSkills()
    })

    es.addEventListener('preempt_event', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      const target = [data.namespace, data.name].filter(Boolean).join('.')
      const detail = data.detail ? ` (${data.detail})` : ''
      push(
        'preempt_event',
        `[${data.device_id}] ${data.stage}${target ? ` · ${target}` : ''}${detail}`,
        data,
      )
    })

    es.addEventListener('input_provider_status', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      push(
        'input_provider_status',
        `[${data.device_id}] 输入方案生效：${data.active}${data.detail ? `（${data.detail}）` : ''}`,
        data,
      )
      loadDevices()
    })

    es.addEventListener('audio_dispatch', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      const actLabel = data.action === 'speak' ? '播报语音' : '推送音频'
      const statusSuffix = data.accepted
        ? ''
        : ` [跳过/失败: ${data.skipped_reason ?? 'unknown'}]`
      push(
        'audio_dispatch',
        `[${data.device_id}] 技能 ${data.skill_id} ${actLabel}：${data.detail}${statusSuffix}`,
        data,
      )
    })

    return () => es.close()
  }, [loadDevices, loadSkills])

  // Bridge postMessage toasts from embedded Skill drawer iframes
  useEffect(() => {
    const onMessage = (e: MessageEvent) => {
      if (e.source !== iframeRef.current?.contentWindow && e.source !== pageIframeRef.current?.contentWindow) return
      if (e.data?.type === 'xa:toast' && typeof e.data.message === 'string' && e.data.message) {
        showToast(e.data.level ?? 'info', e.data.message)
      }
    }
    window.addEventListener('message', onMessage)
    return () => window.removeEventListener('message', onMessage)
  }, [showToast])

  const bindDevice = async (payload: Record<string, unknown>): Promise<boolean> => {
    const res = await fetch('/api/v1/devices', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    })
    if (res.ok) {
      showToast('success', `已绑定音箱 ${payload.device_id}`)
      loadDevices()
      return true
    } else {
      const err = await res.json().catch(() => ({}))
      showToast('error', `绑定失败: ${err.error ?? res.status}`)
      return false
    }
  }

  const unbindDevice = async (id: string) => {
    await fetch(`/api/v1/devices/${encodeURIComponent(id)}`, { method: 'DELETE' })
    showToast('info', `已解绑设备 ${id}`)
    loadDevices()
  }

  const toggleHideDevice = async (dev: DeviceSummary, hidden: boolean) => {
    const res = await fetch(`/api/v1/devices/${encodeURIComponent(dev.device_id)}/hidden`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ hidden }),
    })
    if (res.ok) {
      showToast('info', hidden ? `已隐藏音箱 ${dev.name}` : `已恢复显示音箱 ${dev.name}`)
      await loadDevices()
    } else {
      showToast('error', '更新设备显示状态失败')
    }
  }

  const testTts = async (id: string, customText?: string) => {
    const text = (customText ?? '').trim() || '小爱搭子控制台测试播报成功'
    const res = await fetch(`/api/v1/devices/${encodeURIComponent(id)}/test-tts`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ text, force: true }),
    })
    showToast(res.ok ? 'success' : 'error', res.ok ? `已播报：${text}` : '下发失败，请检查设备在线状态')
  }

  const controlDevice = async (id: string, action: 'play' | 'pause') => {
    await fetch(`/api/v1/devices/${encodeURIComponent(id)}/control`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ action }),
    })
  }

  const commitDeviceVolume = async (id: string, rawValue: number) => {
    const value = Math.max(0, Math.min(100, Math.round(rawValue)))
    setVolumeBusyId(id)
    try {
      const res = await fetch(`/api/v1/devices/${encodeURIComponent(id)}/control`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ action: 'volume', value }),
      })
      if (!res.ok) {
        const err = await res.json().catch(() => ({ error: res.statusText }))
        showToast('error', `设置音量失败：${err.error ?? res.statusText}`)
        return
      }
      const data = await res.json().catch(() => ({}))
      const applied = typeof data.volume === 'number' ? data.volume : value
      setDevices((prev) =>
        prev.map((d) => (d.device_id === id ? { ...d, volume: applied } : d)),
      )
    } catch (e) {
      showToast('error', `设置音量失败：${String(e)}`)
    } finally {
      setVolumeDrafts((prev) => {
        if (!(id in prev)) return prev
        const next = { ...prev }
        delete next[id]
        return next
      })
      setVolumeBusyId((cur) => (cur === id ? null : cur))
    }
  }

  const switchDeviceInputProvider = async (dev: DeviceSummary, opt: InputProviderDesc) => {
    setSwitchingVoiceDeviceId(dev.device_id)
    try {
      const res = await fetch(
        `/api/v1/devices/${encodeURIComponent(dev.device_id)}/input-provider`,
        {
          method: 'PUT',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ provider_id: opt.id, params: {} }),
        },
      )
      if (!res.ok) {
        const err = await res.json().catch(() => ({ error: res.statusText }))
        showToast('error', `切换输入方案失败：${err.error ?? res.statusText}`)
        return
      }
      showToast('success', `${dev.name} 已切换为「${opt.label}」`)
      await loadDevices()
    } catch {
      showToast('error', '切换输入方案请求失败')
    } finally {
      setSwitchingVoiceDeviceId(null)
    }
  }

  const switchDeviceMode = async (dev: DeviceSummary, targetMode: 'enhanced_lan' | 'cloud') => {
    if (dev.mode === targetMode) return
    setSwitchingModeDeviceId(dev.device_id)
    try {
      const res = await fetch(`/api/v1/devices/${encodeURIComponent(dev.device_id)}/mode`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ mode: targetMode }),
      })
      if (!res.ok) {
        const err = await res.json().catch(() => ({ error: res.statusText }))
        showToast('error', `切换通道失败：${err.error ?? res.statusText}`)
        return
      }
      showToast(
        'success',
        `${dev.name} 已切换至${targetMode === 'cloud' ? '官方云端模式' : '固件增强模式'}`,
      )
      await loadDevices()
    } catch {
      showToast('error', '切换通道请求失败')
    } finally {
      setSwitchingModeDeviceId(null)
    }
  }

  const stopQrPolling = () => {
    if (qrPollTimerRef.current !== null) {
      window.clearInterval(qrPollTimerRef.current)
      qrPollTimerRef.current = null
    }
  }

  const startXiaomiQrLogin = async () => {
    stopQrPolling()
    setStartingQr(true)
    setQrStatusText('正在向小米服务器申请登录二维码...')
    try {
      const res = await fetch('/api/v1/cloud/xiaomi/qr/start', { method: 'POST' })
      if (!res.ok) {
        const err = await res.json().catch(() => ({ error: res.statusText }))
        showToast('error', `获取二维码失败：${err.error ?? res.statusText}`)
        setQrStatusText('')
        return
      }
      const data: QrStartResponse = await res.json()
      setQrSession(data)
      setQrStatusText('请打开手机「米家 App」或「小米账号 → 扫一扫」确认授权')

      qrPollTimerRef.current = window.setInterval(async () => {
        try {
          const stRes = await fetch(
            `/api/v1/cloud/xiaomi/qr/status?session_id=${encodeURIComponent(data.session_id)}`,
          )
          if (!stRes.ok) return
          const st = await stRes.json()
          if (st.status === 'approved') {
            stopQrPolling()
            setQrSession(null)
            setQrStatusText('')
            showToast('success', `小米账号绑定成功 (UID: ${st.user_id ?? ''})，正在同步音箱`)
            await loadXiaomiCloud()
            await loadDevices()
          } else if (st.status === 'expired' || st.status === 'error') {
            stopQrPolling()
            setQrStatusText(st.error || '二维码已过期，请点击刷新重试')
          }
        } catch {
          // ignore transient poll errors
        }
      }, 2000)
    } catch {
      showToast('error', '申请小米登录二维码失败')
      setQrStatusText('')
    } finally {
      setStartingQr(false)
    }
  }

  const syncXiaomiCloud = async (userId?: string) => {
    setSyncingAccountId(userId ?? '__all__')
    try {
      const url = userId
        ? `/api/v1/cloud/xiaomi/sync?user_id=${encodeURIComponent(userId)}`
        : '/api/v1/cloud/xiaomi/sync'
      const res = await fetch(url, { method: 'POST' })
      const data = await res.json().catch(() => ({}))
      if (res.ok) {
        showToast(
          'success',
          `已从小米云端同步 ${data.synced ?? 0} 台音箱（同 SN 自动合并）`,
        )
        await loadXiaomiCloud()
        await loadDevices()
      } else {
        showToast('error', `同步失败：${data.error ?? res.statusText}`)
      }
    } finally {
      setSyncingAccountId(null)
    }
  }

  const unbindXiaomiCloud = async (userId: string) => {
    stopQrPolling()
    const res = await fetch(
      `/api/v1/cloud/xiaomi/unbind?user_id=${encodeURIComponent(userId)}`,
      { method: 'DELETE' },
    )
    if (res.ok) {
      showToast('info', `已解绑小米账号 (UID ${userId})`)
      await loadXiaomiCloud()
      await loadDevices()
    } else {
      showToast('error', '解绑失败')
    }
  }

  const migrateOnlineAgentsServerUrl = async () => {
    const cleanUrl = agentServerUrl.trim().replace(/\/+$/, '')
    if (!cleanUrl) {
      showToast('error', '请先填写新的 xa-server 访问地址')
      return
    }
    const targets = devices.filter((d) => d.mode !== 'cloud' && d.online)
    if (targets.length === 0) {
      showToast('info', '当前没有在线的本地 Agent 音箱可推送')
      return
    }
    setMigratingServerUrl(true)
    try {
      let okCount = 0
      let failCount = 0
      for (const dev of targets) {
        try {
          const res = await fetch(
            `/api/v1/devices/${encodeURIComponent(dev.device_id)}/remote-server`,
            {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ server_url: cleanUrl }),
            },
          )
          if (res.ok) okCount += 1
          else failCount += 1
        } catch {
          failCount += 1
        }
      }
      if (okCount > 0 && failCount === 0) {
        showToast('success', `已将新服务端地址推送至 ${okCount} 台在线音箱，正在自动重连`)
      } else if (okCount > 0) {
        showToast('info', `成功推送 ${okCount} 台，失败 ${failCount} 台`)
      } else {
        showToast('error', '推送失败，请确认音箱端 xa-agent 已升级到支持地址迁移的版本')
      }
    } finally {
      setMigratingServerUrl(false)
    }
  }

  const updateDeviceAgent = async (dev: DeviceSummary) => {
    setUpdatingDeviceId(dev.device_id)
    try {
      const cleanUrl = agentServerUrl.trim().replace(/\/+$/, '')
      const res = await fetch(`/api/v1/devices/${encodeURIComponent(dev.device_id)}/update-agent`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          server_url: cleanUrl || undefined,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (res.ok) {
        showToast(
          'success',
          `${dev.name} 已接收更新指令 (v${data.version ?? ''})，音箱端正在重启并自动重连`,
        )
        setTimeout(() => loadDevices(), 2500)
      } else {
        showToast('error', `更新失败: ${data.error ?? res.status}`)
      }
    } finally {
      setUpdatingDeviceId(null)
    }
  }

  const copyCommand = async (cmd: string, label = '安装命令') => {
    try {
      if (navigator.clipboard && window.isSecureContext) {
        await navigator.clipboard.writeText(cmd)
        showToast('success', `已复制${label}`)
        return
      }
      const ta = document.createElement('textarea')
      ta.value = cmd
      ta.setAttribute('readonly', '')
      ta.style.position = 'fixed'
      ta.style.top = '-9999px'
      ta.style.left = '-9999px'
      const host = dialogHost ?? document.body
      const previous = document.activeElement
      host.appendChild(ta)
      try {
        ta.focus()
        ta.select()
        if (!document.execCommand('copy')) throw new Error('Copy failed')
        showToast('success', `已复制${label}`)
      } finally {
        ta.remove()
        if (previous instanceof HTMLElement) previous.focus({ preventScroll: true })
      }
    } catch {
      showToast('error', '复制失败，请手动选中命令复制')
    }
  }

  const buildInstallScriptUrl = () => {
    const base = (agentServerUrl.trim() || window.location.origin).replace(/\/+$/, '')
    const params = new URLSearchParams()
    params.set('server_url', base)
    return `${base}/api/v1/agent/install.sh?${params.toString()}`
  }

  const toggleSkill = async (s: SkillSummary) => {
    const op = s.enabled ? 'disable' : 'enable'
    const res = await fetch(`/api/v1/skills/${encodeURIComponent(s.id)}/${op}`, { method: 'POST' })
    if (res.ok) {
      if (s.enabled && drawerSkill?.id === s.id) setDrawerSkill(null)
      showToast('success', `${s.name} 已${s.enabled ? '热禁用' : '热启用'}`)
      loadSkills()
    } else {
      const err = await res.json().catch(() => ({}))
      showToast('error', err.error ?? '操作失败')
    }
  }

  const loadSkillPathsMeta = async () => {
    try {
      const res = await fetch('/api/v1/skills/meta')
      if (res.ok) setSkillPathsMeta(await res.json())
    } catch {
      // ignore
    }
  }

  const rescanMountedSkills = async () => {
    setRescanningSkills(true)
    try {
      const res = await fetch('/api/v1/skills/rescan', { method: 'POST' })
      if (res.ok) {
        const list: SkillSummary[] = await res.json()
        setSkills(list)
        showToast('success', `扫描完成，当前共发现 ${list.length} 个技能`)
      } else {
        const err = await res.json().catch(() => ({}))
        showToast('error', `扫描失败: ${err.error ?? res.status}`)
      }
    } finally {
      setRescanningSkills(false)
    }
  }

  const restartSkill = async (s: SkillSummary) => {
    setRestartingSkillId(s.id)
    try {
      const res = await fetch(`/api/v1/skills/${encodeURIComponent(s.id)}/restart`, {
        method: 'POST',
      })
      if (res.ok) {
        showToast('success', `${s.name} 已热重启`)
        await loadSkills()
        if (logModalSkill?.id === s.id) {
          fetchSkillLogs(s.id)
        }
      } else {
        const err = await res.json().catch(() => ({}))
        showToast('error', `重启失败: ${err.error ?? res.status}`)
      }
    } finally {
      setRestartingSkillId(null)
    }
  }

  const fetchSkillLogs = useCallback(async (skillId: string) => {
    setLoadingSkillLogs(true)
    try {
      const res = await fetch(`/api/v1/skills/${encodeURIComponent(skillId)}/logs?tail=300`)
      if (res.ok) {
        const data = await res.json()
        setSkillLogs(data.logs ?? [])
      }
    } finally {
      setLoadingSkillLogs(false)
    }
  }, [])

  const clearSkillLogs = async (skillId: string) => {
    const res = await fetch(`/api/v1/skills/${encodeURIComponent(skillId)}/logs`, {
      method: 'DELETE',
    })
    if (res.ok) {
      setSkillLogs([])
      showToast('info', '已清空技能日志')
    }
  }

  const fetchServerLogs = useCallback(async () => {
    setLoadingServerLogs(true)
    try {
      const params = new URLSearchParams({ tail: '400' })
      if (serverLogCategory && serverLogCategory !== 'all') {
        params.set('category', serverLogCategory)
      }
      if (serverLogLevel && serverLogLevel !== 'ALL') {
        params.set('level', serverLogLevel)
      }
      if (serverLogQuery.trim()) {
        params.set('q', serverLogQuery.trim())
      }
      const res = await fetch(`/api/v1/logs?${params.toString()}`)
      if (res.ok) {
        const data = await res.json()
        setServerLogs(data.logs ?? [])
      }
    } finally {
      setLoadingServerLogs(false)
    }
  }, [serverLogCategory, serverLogLevel, serverLogQuery])

  const clearServerLogs = async () => {
    const res = await fetch('/api/v1/logs', { method: 'DELETE' })
    if (res.ok) {
      setServerLogs([])
      showToast('info', '已清空服务端日志')
    }
  }

  useEffect(() => {
    if (tab !== 'activity' || activityView !== 'server_logs') return
    fetchServerLogs()
    if (!serverLogsAutoRefresh) return
    const timer = window.setInterval(fetchServerLogs, 2000)
    return () => window.clearInterval(timer)
  }, [tab, activityView, serverLogsAutoRefresh, fetchServerLogs])

  useEffect(() => {
    if (!logModalSkill) return
    fetchSkillLogs(logModalSkill.id)
    if (!skillLogsAutoRefresh) return
    const timer = window.setInterval(() => {
      fetchSkillLogs(logModalSkill.id)
    }, 2000)
    return () => window.clearInterval(timer)
  }, [logModalSkill, skillLogsAutoRefresh, fetchSkillLogs])

  const uploadSkillZip = async (file: File) => {
    if (
      !file.name.toLowerCase().endsWith('.zip') &&
      file.type !== 'application/zip' &&
      file.type !== 'application/x-zip-compressed'
    ) {
      showToast('error', '仅支持上传 .zip 格式的技能包')
      return
    }
    setUploadingSkillZip(true)
    try {
      const buf = await file.arrayBuffer()
      const res = await fetch('/api/v1/skills/install', {
        method: 'POST',
        headers: { 'Content-Type': 'application/zip' },
        body: buf,
      })
      if (res.ok) {
        showToast('success', `已热安装 Skill 包: ${file.name}`)
        loadSkills()
        loadRemoteCatalog()
      } else {
        const err = await res.json().catch(() => ({}))
        showToast('error', `安装失败: ${err.error ?? res.status}`)
      }
    } finally {
      setUploadingSkillZip(false)
    }
  }

  const addSkillSource = async () => {
    const url = sourceUrl.trim()
    if (!url) {
      showToast('error', '请填写第三方技能源地址')
      return
    }
    const res = await fetch('/api/v1/skill-sources', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ name: sourceName.trim() || undefined, url }),
    })
    if (res.ok) {
      showToast('success', '已添加第三方技能源')
      setSourceName('')
      setSourceUrl('')
      setShowAddSource(false)
      loadRemoteCatalog()
    } else {
      const err = await res.json().catch(() => ({}))
      showToast('error', err.error ?? '添加技能源失败')
    }
  }

  const deleteSkillSource = async (id: string) => {
    const res = await fetch(`/api/v1/skill-sources/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    })
    if (res.ok) {
      showToast('success', '已移除技能源')
      loadRemoteCatalog()
    } else {
      showToast('error', '移除技能源失败')
    }
  }

  const installRemoteSkill = async (item: RemoteCatalogSkill) => {
    setInstallingUrl(item.download_url)
    try {
      const res = await fetch('/api/v1/skill-sources/install', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ download_url: item.download_url }),
      })
      if (res.ok) {
        showToast('success', `已安装技能：${item.name} (v${item.version})`)
        await loadSkills()
        await loadRemoteCatalog()
      } else {
        const err = await res.json().catch(() => ({}))
        showToast('error', `安装失败: ${err.error ?? res.status}`)
      }
    } finally {
      setInstallingUrl(null)
    }
  }

  const openSkillConfig = async (s: SkillSummary) => {
    const res = await fetch(`/api/v1/skills/${encodeURIComponent(s.id)}/config`)
    const data = res.ok ? await res.json() : {}
    const safeObj = data && typeof data === 'object' && !Array.isArray(data) ? data : {}
    setEditingSkill(s)
    setConfigObj(safeObj)
    setConfigText(JSON.stringify(safeObj, null, 2))
    setConfigMode(s.config_schema ? 'form' : 'json')
    setTriggerPriority(s.triggers.priority)
    setTriggerKeywordsText(s.triggers.keywords.join(', '))
    setTriggerRegexText(s.triggers.regex.join('\n'))
    setTriggerWakeWordsText((s.triggers.wake_words ?? []).join(', '))
    setTriggerEvents(s.triggers.events)
  }

  const switchConfigMode = (next: 'form' | 'json') => {
    if (next === configMode) return
    if (next === 'json') {
      setConfigText(JSON.stringify(configObj, null, 2))
      setConfigMode('json')
    } else {
      try {
        const parsed = JSON.parse(configText)
        if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
          setConfigObj(parsed)
          setConfigMode('form')
        } else {
          showToast('error', '顶层 JSON 必须是对象才能切回表单模式')
        }
      } catch {
        showToast('error', 'JSON 语法有误，无法切回表单模式')
      }
    }
  }

  const resetSkillTriggers = async () => {
    if (!editingSkill) return
    const res = await fetch(`/api/v1/skills/${encodeURIComponent(editingSkill.id)}/triggers`, {
      method: 'DELETE',
    })
    if (res.ok) {
      const updated: SkillSummary = await res.json()
      setEditingSkill(updated)
      setTriggerPriority(updated.triggers.priority)
      setTriggerKeywordsText(updated.triggers.keywords.join(', '))
      setTriggerRegexText(updated.triggers.regex.join('\n'))
      setTriggerWakeWordsText((updated.triggers.wake_words ?? []).join(', '))
      setTriggerEvents(updated.triggers.events)
      showToast('info', '已恢复为 skill.toml 默认触发规则')
      loadSkills()
    }
  }

  const [savingConfig, setSavingConfig] = useState(false)
  const saveSkillConfig = async () => {
    if (savingConfig) return
    setSavingConfig(true)
    try {
      await persistSkillConfig()
    } catch {
      showToast('error', '保存失败，请检查网络连接')
    } finally {
      setSavingConfig(false)
    }
  }

  const persistSkillConfig = async () => {
    if (!editingSkill) return
    let payload: unknown = configObj
    if (configMode === 'json') {
      try {
        payload = JSON.parse(configText)
      } catch {
        showToast('error', 'JSON 格式无效，请检查语法')
        return
      }
    }

    // 1. Save custom triggers (keywords, regex, priority)
    const keywords = triggerKeywordsText
      .split(/[,，\n]/)
      .map((s) => s.trim())
      .filter(Boolean)
    const regex = triggerRegexText
      .split('\n')
      .map((s) => s.trim())
      .filter(Boolean)
    const wake_words = triggerWakeWordsText
      .split(/[,，\n]/)
      .map((s) => s.trim())
      .filter(Boolean)

    const trigRes = await fetch(`/api/v1/skills/${encodeURIComponent(editingSkill.id)}/triggers`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        priority: Number(triggerPriority) || 0,
        keywords,
        regex,
        events: triggerEvents,
        wake_words,
      }),
    })
    if (!trigRes.ok) {
      const err = await trigRes.json().catch(() => ({}))
      showToast('error', `触发规则保存失败: ${err.error ?? trigRes.status}`)
      return
    }

    // 2. Save skill business config only when this skill manages config in the modal
    const triggersOnlyModal = !editingSkill.config_schema && Boolean(editingSkill.ui_mount)
    if (triggersOnlyModal) {
      showToast('success', `已保存并热生效 ${editingSkill.name} 的语音触发规则`)
      setEditingSkill(null)
      loadSkills()
      return
    }

    const res = await fetch(`/api/v1/skills/${encodeURIComponent(editingSkill.id)}/config`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    })
    if (res.ok) {
      showToast('success', `已保存并热生效 ${editingSkill.name} 的触发规则与配置`)
      setEditingSkill(null)
      loadSkills()
    } else {
      const err = await res.json().catch(() => ({}))
      showToast('error', err.error ?? '保存失败')
    }
  }

  const saveDnd = async () => {
    const res = await fetch('/api/v1/system/dnd', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(dnd),
    })
    if (res.ok) {
      showToast('success', '全局静音时段策略已更新')
      loadSystem()
    }
  }

  const saveHttpApi = async () => {
    const res = await fetch('/api/v1/system/http-api', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        enabled: httpApi.enabled,
        token: httpApi.token.trim(),
        default_device_id: httpApi.default_device_id?.trim() || null,
      }),
    })
    if (res.ok) {
      setHttpApi(await res.json())
      showToast('success', 'HTTP 接口配置已保存')
    } else {
      const err = await res.json().catch(() => ({}))
      showToast('error', err.error ?? '保存失败')
    }
  }

  const generateHttpApiToken = () => {
    const bytes = new Uint8Array(18)
    crypto.getRandomValues(bytes)
    const token = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('')
    setHttpApi((prev) => ({ ...prev, token }))
  }

  const testHttpPush = async () => {
    const text = httpPushTestText.trim() || '你好，这是一条来自 HTTP 接口的测试播报'
    setHttpPushTesting(true)
    try {
      const headers: Record<string, string> = { 'Content-Type': 'application/json' }
      if (httpApi.token.trim()) {
        headers['Authorization'] = `Bearer ${httpApi.token.trim()}`
      }
      const res = await fetch('/api/v1/push', {
        method: 'POST',
        headers,
        body: JSON.stringify({
          text,
          device_id: httpApi.default_device_id || undefined,
          force: httpPushTestForce,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (res.ok) {
        if (data.accepted === false) {
          showToast('error', `请求已接收但未播报：${data.skipped_reason ?? '被静音策略拦截'}`)
        } else {
          showToast('success', `已向 ${data.device_id ?? '音箱'} 发送测试播报`)
        }
      } else {
        showToast('error', data.error ?? `HTTP ${res.status}`)
      }
    } finally {
      setHttpPushTesting(false)
    }
  }

  const saveVoiceEngine = async () => {
    const global_wake_words = voiceGlobalWakeText
      .split(/[,，\n]/)
      .map((s) => s.trim())
      .filter(Boolean)
    const asr_extra_hotwords = voiceExtraHotwordsText
      .split(/[,，\n]/)
      .map((s) => s.trim())
      .filter(Boolean)
    const payload: VoiceEngineSettings = {
      ...voiceEngineForm,
      token: voiceEngineForm.token?.trim() ? voiceEngineForm.token.trim() : null,
      asr_remote_api_key: voiceEngineForm.asr_remote_api_key?.trim()
        ? voiceEngineForm.asr_remote_api_key.trim()
        : null,
      global_wake_words,
      asr_extra_hotwords,
    }
    const res = await fetch('/api/v1/system/voice-engine', {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    })
    if (res.ok) {
      const snap: VoiceEngineSnapshot = await res.json()
      setVoiceEngineSnap(snap)
      setVoiceEngineForm(snap.settings)
      setVoiceGlobalWakeText((snap.settings.global_wake_words ?? []).join(', '))
      setVoiceExtraHotwordsText((snap.settings.asr_extra_hotwords ?? []).join(', '))
      showToast('success', '独立语音引擎 (xa-voice) 配置已保存')
    } else {
      const err = await res.json().catch(() => ({}))
      showToast('error', `保存失败: ${err.error ?? res.status}`)
    }
  }

  const onlineCount = devices.filter((d) => d.online).length
  const activeSkills = useMemo(() => skills.filter((s) => s.enabled), [skills])
  const catalogSkills = useMemo(() => skills.filter((s) => !s.enabled), [skills])
  const runningSkillsCount = skills.filter((s) => s.status === 'running').length
  const activePanelSkillId = tab.startsWith('panel:') ? tab.slice('panel:'.length) : null
  const activePanelSkill = activePanelSkillId
    ? skills.find((s) => s.id === activePanelSkillId && s.ui_mount) ?? null
    : null
  const parsedPreviewKeywords = triggerKeywordsText
    .split(/[,，\n]/)
    .map((s) => s.trim())
    .filter(Boolean)

  return (
    <div className="h-[100dvh] overflow-hidden flex flex-col bg-slate-50 text-slate-800">
      {import.meta.env.VITE_DEMO_MODE === 'true' && (
        <div className="shrink-0 px-4 py-1.5 text-xs bg-amber-50 text-amber-900 border-b border-amber-200/80 flex flex-wrap items-center justify-between gap-2 z-30">
          <span>当前为免服务器纯前端演示模式（本地模拟数据，可自由体验各项交互与技能面板）</span>
          <a
            href="https://github.com/lanx-x/xa-buddy"
            target="_blank"
            rel="noreferrer"
            className="font-semibold underline hover:opacity-80"
          >
            GitHub 仓库 →
          </a>
        </div>
      )}
      <div className="xa-shell flex-1 min-h-0 overflow-hidden flex flex-col md:flex-row">
        {toast && createPortal(
          <div className="xa-toast xa-toast-in" data-level={toast.level}
            role={toast.level === 'error' ? 'alert' : 'status'}>
            {toast.message}
          </div>,
          dialogHost ?? document.body,
        )}
        {/* Mobile Top Header */}
        <header className="xa-sidebar md:hidden shrink-0 flex items-center justify-between px-4 py-3 border-b border-slate-200/80 bg-white/90 backdrop-blur-md">
          <div className="flex items-center gap-2.5">
            <div className="xa-brand w-8 h-8 rounded-md bg-accent-600 flex items-center justify-center text-white font-semibold text-xs shadow-sm">
              XA
            </div>
            <span className="font-semibold text-sm text-slate-900">xa-buddy</span>
          </div>
          <div className="flex items-center gap-1 bg-slate-100/90 p-1 rounded-md">
            {THEMES.map((t) => (
              <button
                key={t.id}
                onClick={() => setTheme(t.id)}
                aria-pressed={theme === t.id}
                aria-label={`${t.label}主题`}
                title={`${t.label}主题`}
                className={`px-2 py-1 rounded-lg text-[11px] font-semibold transition cursor-pointer ${theme === t.id
                  ? 'xa-theme-active'
                  : 'text-slate-500'
                  }`}
              >
                {t.icon}<span className="sr-only sm:not-sr-only sm:ml-1">{t.label}</span>
              </button>
            ))}
          </div>
        </header>

        {/* Desktop Left Sidebar */}
        <aside className="xa-sidebar hidden md:flex w-56 shrink-0 overflow-y-auto border-r border-slate-200/80 bg-white p-2 flex-col gap-0">
          <div className="-mx-2 -mt-2 px-5 h-[52px] mb-2 flex items-center gap-2 border-b border-slate-200 shrink-0">
            <img src={`${import.meta.env.BASE_URL}favicon.svg`} width="22" height="22" alt="" />
            <h1 className="text-sm font-semibold leading-none">xa-buddy</h1>
            {import.meta.env.VITE_DEMO_MODE === 'true' && (
              <span className="ml-auto px-1.5 py-0.5 rounded text-[10px] font-semibold bg-amber-100 text-amber-800 border border-amber-200">
                DEMO
              </span>
            )}
          </div>

          {[
            { key: 'devices' as const, label: '设备中心', badge: `${onlineCount}/${devices.length}` },
            { key: 'skills' as const, label: '技能中心', badge: `${runningSkillsCount}` },
            { key: 'system' as const, label: '全局策略', badge: dnd.enabled ? '静音开' : undefined },
            { key: 'activity' as const, label: '实时事件流', badge: activities.length > 0 ? `${activities.length}` : undefined },
          ].map((item) => {
            const active = tab === item.key
            return (
              <button
                key={item.key}
                onClick={() => navigate(item.key)}
                aria-current={active ? 'page' : undefined}
                className={`flex items-center justify-between px-3.5 py-2.5 rounded-md text-sm font-semibold transition cursor-pointer ${active
                  ? 'xa-nav-active'
                  : 'text-slate-600 hover:bg-slate-100 hover:text-slate-900'
                  }`}
              >
                <span className="flex items-center gap-1.5"><NavIcon name={item.key} />{item.label}</span>
                {item.badge && (
                  <span
                    className={`text-[11px] px-2 py-0.5 rounded-full font-medium ${active ? 'text-accent-700' : 'text-slate-500'
                      }`}
                  >
                    {item.badge}
                  </span>
                )}
              </button>
            )
          })}

          {/* Standalone Skill Display Panel Pages (/panel/:id) */}
          {skills.some((s) => s.enabled && s.status === 'running' && s.ui_mount) && (
            <div className="xa-panel-links mt-2 pt-2 border-t border-slate-200/80">
              <div className="px-3 pb-1 text-xs leading-6 font-bold text-slate-500">
                技能面板
              </div>
              {skills
                .filter((s) => s.enabled && s.status === 'running' && s.ui_mount)
                .map((s) => {
                  const isPanelActive = tab === `panel:${s.id}`
                  return (
                    <button
                      key={s.id}
                      onClick={() => {
                        setDrawerSkill(null)
                        navigate(`panel:${s.id}`)
                      }}
                      aria-current={isPanelActive ? 'page' : undefined}
                      className={`w-full flex items-center justify-between px-3.5 py-2 rounded-md text-sm font-semibold transition cursor-pointer ${isPanelActive
                        ? 'xa-nav-active'
                        : 'text-slate-600 hover:bg-slate-100 hover:text-slate-900'
                        }`}
                    >
                      <NavIcon name={s.id} />
                      <span className="truncate">{s.name}</span>
                    </button>
                  )
                })}
            </div>
          )}

          {/* Guide link & Theme Switcher at bottom of sidebar */}
          <div className="mt-auto pt-3 border-t border-slate-200/80 space-y-2.5">
            <a
              href={`${import.meta.env.BASE_URL}skill-dev-guide.html`}
              target="_blank"
              rel="noopener noreferrer"
              className="flex items-center justify-between px-3 py-2 rounded-md text-xs font-semibold text-slate-600 hover:bg-slate-100 hover:text-slate-900 transition"
            >
              <span className="flex items-center gap-2">
                <svg className="w-4 h-4 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
                  <path d="M4 19.5v-15A2.5 2.5 0 0 1 6.5 2H20v20H6.5a2.5 2.5 0 0 1 0-5H20" />
                </svg>
                <span>技能开发指南</span>
              </span>
              <span className="text-[11px] text-slate-400">↗</span>
            </a>
            <div className="px-2 text-[11px] font-semibold uppercase tracking-wider text-slate-400">
              界面风格
            </div>
            <div className="grid grid-cols-3 gap-1.5 bg-slate-100/80 p-1 rounded-md">
              {THEMES.map((t) => (
                <button
                  key={t.id}
                  onClick={() => setTheme(t.id)}
                  aria-pressed={theme === t.id}
                  className={`py-1.5 px-1 rounded-lg text-xs font-semibold transition cursor-pointer flex items-center justify-center gap-1 ${theme === t.id
                    ? 'xa-theme-active'
                    : 'text-slate-500 hover:text-slate-800'
                    }`}
                >
                  <span>{t.icon}</span>
                  <span>{t.label}</span>
                </button>
              ))}
            </div>
          </div>
        </aside>

        {/* Workspace container (excludes left sidebar) so docked panel takes exact % of remaining width */}
        <div ref={workspaceRef} className="flex-1 min-w-0 min-h-0 flex overflow-hidden relative">
          {/* Main Content */}
          <main
            className={`xa-workspace flex-1 min-w-0 min-h-0 flex flex-col ${tab === 'activity' && activityView === 'server_logs'
              ? 'overflow-y-auto md:overflow-hidden'
              : 'overflow-y-auto'
              }`}
          >
            {!activePanelSkillId && (
              <div className="xa-toolbar">
                <h2 className="xa-toolbar-title">
                  <NavIcon name={tab} />
                  <span>{tab === 'devices' ? '设备中心' : tab === 'skills' ? '技能中心' : tab === 'system' ? '全局策略' : '日志与实时事件'}</span>
                </h2>
                <span className="xa-toolbar-status">在线设备 {onlineCount} / {devices.length}</span>
              </div>
            )}
            {activePanelSkillId ? (
              <div className="h-full flex flex-col pb-16 md:pb-0">
                {activePanelSkill && activePanelSkill.status === 'running' ? (
                  <>
                    <div className="xa-toolbar xa-skill-toolbar">
                      <h2 className="xa-toolbar-title min-w-0" title={activePanelSkill.description}>
                        <SkillIcon id={activePanelSkill.id} name={activePanelSkill.name} icon={activePanelSkill.icon} size="sm" />
                        <span className="truncate">{activePanelSkill.name}</span>
                      </h2>
                      <div className="flex items-center gap-2 shrink-0">
                        <button
                          onClick={() => openSkillConfig(activePanelSkill)}
                          className="xa-action secondary"
                        >
                          配置与关键词
                        </button>
                        <button
                          onClick={() => setPagePanelKey((k) => k + 1)}
                          className="xa-action secondary"
                        >
                          刷新
                        </button>
                      </div>
                    </div>
                    <SkillFrame
                      ref={pageIframeRef}
                      key={`${activePanelSkill.id}-${pagePanelKey}`}
                      src={activePanelSkill.ui_mount!}
                      title={activePanelSkill.name}
                      onLoad={() => {
                        const resolved =
                          theme === 'system'
                            ? window.matchMedia('(prefers-color-scheme: dark)').matches
                              ? 'dark'
                              : 'light'
                            : theme
                        pageIframeRef.current?.contentWindow?.postMessage(
                          { type: 'xa:context', theme: resolved },
                          '*',
                        )
                      }}
                      className="flex-1 w-full border-0 xa-skill-frame"
                    />
                  </>
                ) : (
                  <div className="p-8 text-center space-y-3">
                    <div className="text-base font-semibold text-slate-700">
                      展示面板「{activePanelSkillId}」暂不可用或未启用
                    </div>
                    <button
                      onClick={() => navigate('skills')}
                      className="xa-action"
                    >
                      前往技能中心
                    </button>
                  </div>
                )}
              </div>
            ) : (
              <div
                className={`xa-content px-4 pt-3 w-full ${tab === 'activity' && activityView === 'server_logs'
                  ? 'pb-20 md:px-4 md:pb-4 flex-1 min-h-0 flex flex-col'
                  : 'pb-24 md:px-5 md:pb-5 space-y-4'
                  }`}
              >
                {/* Devices Tab */}
                {tab === 'devices' && (
                  <>
                    <div className="flex flex-wrap items-center justify-between gap-4">
                      <div>
                        <p className="text-sm text-slate-500 mt-1">
                          管理已接入的小爱音箱，查看能力状态并随时下发语音播报
                        </p>
                      </div>
                      <div className="flex items-center gap-2.5">
                        <button
                          onClick={() => {
                            loadXiaomiCloud()
                            loadAgentInfo()
                            setAddModalTab('cloud')
                            setShowAddModal(true)
                          }}
                          className="xa-action"
                        >
                          + 添加音箱
                        </button>
                      </div>
                    </div>

                    <div className="xa-overview grid grid-cols-3 divide-x divide-slate-200 rounded-lg border border-slate-200 bg-white">
                      {[
                        { label: '在线设备', value: onlineCount, total: devices.length, icon: 'devices' },
                        { label: '运行技能', value: runningSkillsCount, total: skills.length, icon: 'skills' },
                        { label: '静音策略', value: dnd.enabled ? '已启用' : '未启用', icon: 'system' },
                      ].map((item) => (
                        <div key={item.label} className="px-3 py-2 sm:px-4">
                          <div className="flex items-center gap-2 text-xs text-slate-500">
                            <span className="hidden sm:inline-flex"><NavIcon name={item.icon} /></span>
                            {item.label}
                          </div>
                          <div className="mt-1 text-sm sm:text-base font-semibold tracking-tight text-slate-900 tabular-nums">
                            {item.value}
                            {item.total !== undefined && <span className="ml-1.5 text-xs font-normal text-slate-400">/ {item.total}</span>}
                          </div>
                        </div>
                      ))}
                    </div>

                    {/* Bound devices cards — always 1 per row to maximize vertical readability */}
                    {(() => {
                      const visibleDevices = devices.filter((d) => !d.hidden)
                      const hiddenDevices = devices.filter((d) => d.hidden)
                      return (
                        <section className="grid grid-cols-1 gap-5">
                          {visibleDevices.length === 0 ? (
                            <div className="rounded-lg border-2 border-dashed border-slate-200 bg-white/75 p-12 text-center space-y-3">
                              <div className="text-base font-semibold text-slate-700">
                                {hiddenDevices.length > 0 ? '所有已绑定音箱均已隐藏' : '暂未接入小爱音箱'}
                              </div>
                              <p className="text-sm text-slate-500">
                                {hiddenDevices.length > 0
                                  ? '可在下方「已隐藏音箱」中随时恢复显示。'
                                  : '点击右上角「+ 添加音箱」，通过云端添加或本地添加接入你的小爱音箱。'}
                              </p>
                            </div>
                          ) : (
                            visibleDevices.map((dev) => {
                              const modeLabel =
                                dev.mode === 'enhanced_lan'
                                  ? '固件增强模式'
                                  : dev.mode === 'enhanced_reverse'
                                    ? '远程回连增强模式'
                                    : '官方云端模式'
                              const playLabel =
                                dev.playback_status === 'playing'
                                  ? '正在播放'
                                  : dev.playback_status === 'paused'
                                    ? '已暂停'
                                    : '空闲待命'
                              const capNames: Record<string, string> = {
                                tts: '本地 TTS',
                                play_url: 'URL 推流',
                                pcm_stream: '实时 PCM 流',
                                wol: '代发 WoL',
                                mic_control: '麦克风控制',
                              }
                              const ttsVal = ttsInputs[dev.device_id] ?? ''
                              const agentUpToDate =
                                Boolean(dev.agent_version) &&
                                Boolean(agentInfo?.available) &&
                                dev.agent_version === agentInfo?.version

                              return (
                                <div
                                  key={dev.device_id}
                                  className="xa-card xa-fade-in rounded-lg border border-slate-200/80 bg-white p-4 sm:p-6 shadow-sm hover:border-slate-300 transition-all duration-200 space-y-5"
                                >
                                  {/* Card Header with Official Speaker Silhouette Illustration */}
                                  <div className="flex flex-wrap items-center justify-between gap-4">
                                    <div className="flex items-center gap-4">
                                      <div className="w-20 h-20 rounded-lg bg-slate-50 border border-slate-200/70 flex items-center justify-center p-1.5 shrink-0">
                                        <SpeakerArt model={dev.model} online={dev.online} className="w-full h-full" />
                                      </div>
                                      <div>
                                        <div className="text-lg font-semibold text-slate-900 flex flex-wrap items-center gap-2">
                                          <span>{dev.name}</span>
                                          <span
                                            className={`inline-flex items-center gap-1.5 text-xs px-2.5 py-0.5 rounded-full font-semibold ${dev.online
                                              ? 'bg-emerald-100 text-emerald-700'
                                              : 'bg-slate-100 text-slate-500'
                                              }`}
                                          >
                                            <span
                                              className={`w-2 h-2 rounded-full ${dev.online ? 'bg-emerald-500' : 'bg-slate-400'
                                                }`}
                                            />
                                            {dev.online ? '在线' : '离线'}
                                          </span>
                                        </div>
                                        <div className="text-xs font-medium text-accent-600 mt-0.5">
                                          {getSpeakerProductName(dev.model)}
                                        </div>
                                        <div className="text-xs text-slate-500 mt-1 flex flex-wrap items-center gap-2">
                                          <span className="font-mono bg-slate-100 px-2 py-0.5 rounded-md text-slate-600">
                                            {dev.device_id}
                                          </span>
                                          <span>·</span>
                                          <span>{modeLabel}</span>
                                          {dev.has_lan && dev.has_cloud && (
                                            <span className="inline-flex items-center rounded-lg bg-slate-100 p-0.5 ml-1">
                                              <button
                                                disabled={switchingModeDeviceId === dev.device_id}
                                                onClick={() => switchDeviceMode(dev, 'enhanced_lan')}
                                                aria-pressed={dev.mode !== 'cloud'}
                                                className="xa-option"
                                              >
                                                固件增强
                                              </button>
                                              <button
                                                disabled={switchingModeDeviceId === dev.device_id}
                                                onClick={() => switchDeviceMode(dev, 'cloud')}
                                                aria-pressed={dev.mode === 'cloud'}
                                                className="xa-option"
                                              >
                                                官方云端
                                              </button>
                                            </span>
                                          )}
                                        </div>
                                      </div>
                                    </div>

                                    <div className="flex flex-wrap items-center gap-2">
                                      <button
                                        onClick={() => controlDevice(dev.device_id, 'play')}
                                        className="xa-action secondary"
                                      >
                                        ▶ 播放
                                      </button>
                                      <button
                                        onClick={() => controlDevice(dev.device_id, 'pause')}
                                        className="xa-action secondary"
                                      >
                                        ⏸ 暂停
                                      </button>
                                      {dev.mode !== 'cloud' && !agentUpToDate && (
                                        <button
                                          onClick={() => updateDeviceAgent(dev)}
                                          disabled={!dev.online || updatingDeviceId === dev.device_id}
                                          title={
                                            agentInfo?.available
                                              ? `推送服务端托管的 xa-agent (v${agentInfo.version}) 并自动重启`
                                              : '服务端尚未就绪 xa-agent 二进制（请先执行 ./scripts/xa.sh build agent）'
                                          }
                                          className="xa-action secondary"
                                        >
                                          {updatingDeviceId === dev.device_id ? '更新中...' : '↑ 更新 Agent'}
                                        </button>
                                      )}
                                      <button
                                        onClick={() => toggleHideDevice(dev, true)}
                                        title="隐藏此音箱（云端模式下同时停止后台轮询）"
                                        className="xa-action secondary"
                                      >
                                        隐藏
                                      </button>
                                      <button
                                        onClick={() => unbindDevice(dev.device_id)}
                                        className="xa-action danger"
                                      >
                                        解绑
                                      </button>
                                    </div>
                                  </div>

                                  {/* Volume Slider Bar */}
                                  {(() => {
                                    const draftVol = volumeDrafts[dev.device_id]
                                    const hasKnownVol = draftVol !== undefined || typeof dev.volume === 'number'
                                    const displayVol = draftVol ?? dev.volume ?? 50
                                    const volIcon =
                                      hasKnownVol && displayVol === 0
                                        ? '🔇'
                                        : hasKnownVol && displayVol <= 50
                                          ? '🔉'
                                          : '🔊'
                                    return (
                                      <div className="rounded-lg bg-slate-50/90 border border-slate-100 px-3.5 py-2 flex items-center gap-3">
                                        <span className="text-xs font-semibold text-slate-600 flex items-center gap-1.5 shrink-0">
                                          <span aria-hidden="true">{volIcon}</span>
                                          <span>音量</span>
                                        </span>
                                        <input
                                          type="range"
                                          min={0}
                                          max={100}
                                          step={1}
                                          value={displayVol}
                                          disabled={!dev.online || volumeBusyId === dev.device_id}
                                          aria-label={`${dev.name} 音量`}
                                          onChange={(e) => {
                                            const v = Number(e.target.value)
                                            setVolumeDrafts((prev) => ({ ...prev, [dev.device_id]: v }))
                                          }}
                                          onPointerUp={(e) => {
                                            commitDeviceVolume(dev.device_id, Number(e.currentTarget.value))
                                          }}
                                          onKeyUp={(e) => {
                                            if (
                                              e.key === 'ArrowLeft' ||
                                              e.key === 'ArrowRight' ||
                                              e.key === 'ArrowUp' ||
                                              e.key === 'ArrowDown' ||
                                              e.key === 'Home' ||
                                              e.key === 'End' ||
                                              e.key === 'PageUp' ||
                                              e.key === 'PageDown'
                                            ) {
                                              commitDeviceVolume(dev.device_id, Number(e.currentTarget.value))
                                            }
                                          }}
                                          className="flex-1 cursor-pointer disabled:opacity-50"
                                        />
                                        <span className="text-xs font-mono font-semibold text-slate-700 w-10 text-right tabular-nums shrink-0">
                                          {hasKnownVol ? `${displayVol}%` : '--%'}
                                        </span>
                                      </div>
                                    )
                                  })()}

                                  {/* Command Recognition Scheme Switcher (1 per row, text left + animated diagram right) */}
                                  {dev.speaker_caps && dev.speaker_caps.inputs.length > 0 && (
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-200/70 p-4 space-y-2.5">
                                      <div className="flex flex-wrap items-center justify-between gap-2">
                                        <div className="text-xs font-semibold text-slate-700 flex items-center gap-2">
                                          <span>指令识别方案</span>
                                          {dev.input_provider_active && (
                                            <span className="inline-flex items-center px-2 py-0.5 rounded-full text-[11px] font-semibold bg-accent-100 text-accent-700">
                                              当前生效：
                                              {dev.speaker_caps.inputs.find(
                                                (i) => i.id === dev.input_provider_active,
                                              )?.label ?? dev.input_provider_active}
                                            </span>
                                          )}
                                        </div>
                                        {dev.input_provider_detail && (
                                          <span
                                            className="text-[11px] text-slate-500 truncate max-w-md"
                                            title={dev.input_provider_detail}
                                          >
                                            {dev.input_provider_detail}
                                          </span>
                                        )}
                                      </div>
                                      <div className="grid grid-cols-1 gap-2.5">
                                        {dev.speaker_caps.inputs.map((opt) => {
                                          const currentId =
                                            dev.input_provider_active ??
                                            dev.input_provider_id ??
                                            dev.speaker_caps?.inputs[0]?.id
                                          const selected = currentId === opt.id
                                          const busy = switchingVoiceDeviceId === dev.device_id
                                          return (
                                            <button
                                              key={opt.id}
                                              disabled={busy}
                                              onClick={() => switchDeviceInputProvider(dev, opt)}
                                              className={`w-full text-left px-4 py-3 rounded-md border transition cursor-pointer disabled:opacity-50 flex flex-col sm:flex-row sm:items-center justify-between gap-3 ${selected
                                                ? 'bg-accent-600 text-white border-accent-600 shadow-sm'
                                                : 'bg-white hover:bg-accent-50/60 text-slate-700 border-slate-200'
                                                }`}
                                            >
                                              <div className="min-w-0 flex-1 space-y-1">
                                                <div className="text-xs font-semibold flex items-center gap-2">
                                                  <span>{opt.label}</span>
                                                  <span
                                                    className={`text-[10px] px-1.5 py-0.5 rounded font-mono ${selected
                                                      ? 'bg-accent-500/70 text-accent-100'
                                                      : 'bg-slate-100 text-slate-500'
                                                      }`}
                                                  >
                                                    {opt.kind === 'audio_stream' ? 'PCM' : 'ASR'}
                                                  </span>
                                                </div>
                                                <div
                                                  className={`text-[11px] leading-relaxed ${selected ? 'text-accent-100' : 'text-slate-500'
                                                    }`}
                                                >
                                                  {opt.description}
                                                </div>
                                              </div>
                                              <SchemeDiagram provider={opt} selected={selected} />
                                            </button>
                                          )
                                        })}
                                      </div>
                                    </div>
                                  )}

                                  {/* Rich Telemetry / Info Grid (8 cells: IP, SN, Hostname, Model, Firmware, Agent Version, Mic, Playback) */}
                                  <div className="grid grid-cols-2 sm:grid-cols-4 gap-3">
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        IP 与端口
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-1 truncate">
                                        {dev.host ? `${dev.host}:${dev.ws_port ?? 9090}` : '反向回连'}
                                      </div>
                                    </div>
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        序列号 / SN
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-1 truncate">
                                        {dev.sn || dev.device_id}
                                      </div>
                                    </div>
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        主机名
                                      </div>
                                      <div className="text-sm font-semibold text-slate-800 mt-1 truncate">
                                        {dev.hostname || dev.name}
                                      </div>
                                    </div>
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        硬件型号
                                      </div>
                                      <div className="text-sm font-semibold text-slate-800 mt-1">
                                        {dev.model || '小爱音箱'}
                                      </div>
                                    </div>
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        固件版本
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-1 truncate">
                                        {dev.firmware_version || '待 Agent 上报'}
                                      </div>
                                    </div>
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        Agent 版本
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-1">
                                        {dev.agent_version ? `v${dev.agent_version}` : '未知'}
                                      </div>
                                    </div>
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        麦克风状态
                                      </div>
                                      <div
                                        className={`text-sm font-semibold mt-1 ${dev.mic_muted === true
                                          ? 'text-amber-600'
                                          : dev.mic_muted === false
                                            ? 'text-emerald-600'
                                            : 'text-slate-400'
                                          }`}
                                      >
                                        {dev.mic_muted === true
                                          ? '已静音'
                                          : dev.mic_muted === false
                                            ? '拾音开启'
                                            : '未上报'}
                                      </div>
                                    </div>
                                    <div className="rounded-lg bg-slate-50/90 border border-slate-100 p-3.5">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        当前播放状态
                                      </div>
                                      <div className="text-sm font-semibold text-accent-600 mt-1">{playLabel}</div>
                                    </div>
                                  </div>

                                  {/* Capabilities Strip */}
                                  <div className="flex flex-wrap items-center gap-2">
                                    <span className="text-xs font-semibold text-slate-400">支持能力:</span>
                                    {(dev.capabilities.length > 0
                                      ? dev.capabilities
                                      : ['tts', 'play_url']
                                    ).map((cap) => (
                                      <span
                                        key={cap}
                                        className="text-xs px-2.5 py-1 rounded-full bg-accent-50 text-accent-700 font-medium border border-accent-100"
                                      >
                                        {capNames[cap] ?? cap}
                                      </span>
                                    ))}
                                  </div>

                                  {/* Quick Speech Bar */}
                                  <div className="flex flex-wrap gap-2.5 pt-1">
                                    <input
                                      type="text"
                                      value={ttsVal}
                                      onChange={(e) =>
                                        setTtsInputs((prev) => ({ ...prev, [dev.device_id]: e.target.value }))
                                      }
                                      onKeyDown={(e) => {
                                        if (e.key === 'Enter') testTts(dev.device_id, ttsVal)
                                      }}
                                      placeholder="输入任意文字，回车或点击右侧让小爱立即播报..."
                                      className="flex-1 min-w-[200px]"
                                    />
                                    <button
                                      onClick={() => testTts(dev.device_id, ttsVal)}
                                      className="xa-action"
                                    >
                                      发送播报
                                    </button>
                                  </div>
                                </div>
                              )
                            })
                          )}

                          {hiddenDevices.length > 0 && (
                            <div className="rounded-lg border border-slate-200/80 bg-slate-50/80 p-4 space-y-3">
                              <button
                                type="button"
                                onClick={() => setShowHiddenDevices((v) => !v)}
                                className="w-full flex items-center justify-between text-xs font-semibold text-slate-600 cursor-pointer"
                              >
                                <span>已隐藏 {hiddenDevices.length} 台音箱（不显示在主列表，云端模式停止轮询）</span>
                                <span className="text-accent-600">{showHiddenDevices ? '收起 ▴' : '展开管理 ▾'}</span>
                              </button>
                              {showHiddenDevices && (
                                <div className="space-y-2 pt-1">
                                  {hiddenDevices.map((hd) => (
                                    <div
                                      key={hd.device_id}
                                      className="flex items-center justify-between gap-3 rounded-md bg-white border border-slate-200/70 px-3.5 py-2.5"
                                    >
                                      <div className="text-xs text-slate-700">
                                        <span className="font-semibold">{hd.name}</span>
                                        <span className="ml-2 font-mono text-slate-400">{hd.device_id}</span>
                                        <span className="ml-2 text-slate-400">({hd.model})</span>
                                      </div>
                                      <button
                                        onClick={() => toggleHideDevice(hd, false)}
                                        className="xa-action secondary"
                                      >
                                        恢复显示
                                      </button>
                                    </div>
                                  ))}
                                </div>
                              )}
                            </div>
                          )}
                        </section>
                      )
                    })()}
                  </>
                )}

                {/* Skills Hub Tab */}
                {tab === 'skills' && (
                  <div className="space-y-4">
                    <div className="flex flex-wrap items-center justify-between gap-4">
                      <div>
                        <p className="text-sm text-slate-500 mt-1">
                          管理当前启用的技能，或从下方技能库挑选并热启用新能力
                        </p>
                      </div>
                      <button
                        onClick={() => {
                          loadSkillPathsMeta()
                          setShowAddSkillModal(true)
                        }}
                        className="xa-action"
                      >
                        + 添加技能
                      </button>
                    </div>

                    {/* Section 1: 我的技能（使用中） */}
                    <section className="space-y-4">
                      <div className="flex items-center justify-between gap-3">
                        <div className="flex items-center gap-2.5">
                          <h3 className="text-base font-semibold text-slate-900">我的技能</h3>
                          <span className="text-xs px-2.5 py-0.5 rounded-full bg-accent-100 text-accent-700 font-semibold">
                            {activeSkills.length} 个使用中
                          </span>
                        </div>
                        <span className="text-xs text-slate-400 hidden sm:inline">
                          正在响应语音指令与定时任务
                        </span>
                      </div>

                      {activeSkills.length === 0 ? (
                        <div className="xa-card rounded-lg border border-dashed border-slate-300 bg-white/70 p-8 text-center space-y-3">
                          <div className="text-sm font-semibold text-slate-700">
                            当前还没有启用任何技能
                          </div>
                          <p className="text-xs text-slate-500">
                            从下方「技能库」中点击启用，即可让小爱音箱获得音乐、日程、大模型等扩展能力。
                          </p>
                          {!catalogOpen && (
                            <button
                              onClick={() => setCatalogOpen(true)}
                              className="xa-action secondary"
                            >
                              展开技能库 ↓
                            </button>
                          )}
                        </div>
                      ) : (
                        <div className="xa-skill-list">
                          {activeSkills.map((s) => (
                            <div
                              key={s.id}
                              className="xa-skill-card"
                            >
                              <div>
                                <div className="flex items-start justify-between gap-3">
                                  <div className="flex items-center gap-3">
                                    <SkillIcon id={s.id} name={s.name} icon={s.icon} />
                                    <div>
                                      <div className="font-semibold text-slate-900 flex items-center gap-2">
                                        <span>{s.name}</span>
                                        <span className="text-xs font-normal text-slate-400">
                                          v{s.version}
                                        </span>
                                      </div>
                                      <div className="flex items-center gap-1.5 mt-0.5">
                                        <span
                                          className={`text-[11px] px-2 py-0.5 rounded-full font-semibold ${s.status === 'running'
                                            ? 'bg-emerald-100 text-emerald-700'
                                            : s.status === 'error'
                                              ? 'bg-rose-100 text-rose-700'
                                              : 'bg-slate-100 text-slate-500'
                                            }`}
                                        >
                                          {s.status === 'running'
                                            ? '运行中'
                                            : s.status === 'error'
                                              ? '异常'
                                              : '启动中'}
                                        </span>
                                        {s.source === 'custom' && (
                                          <span className="text-[11px] px-2 py-0.5 rounded-full bg-violet-100 text-violet-700 font-medium">
                                            自定义
                                          </span>
                                        )}
                                        {s.triggers_customized && (
                                          <span className="text-[11px] px-2 py-0.5 rounded-full bg-accent-100 text-accent-700 font-medium">
                                            已自定义关键词
                                          </span>
                                        )}
                                      </div>
                                    </div>
                                  </div>
                                </div>

                                <p className="text-xs text-slate-500 mt-3 leading-relaxed">
                                  {s.description}
                                </p>

                                {s.triggers.keywords.length > 0 && (
                                  <div className="flex flex-wrap gap-1.5 mt-3">
                                    {s.triggers.keywords.slice(0, 6).map((kw) => (
                                      <span
                                        key={kw}
                                        className="text-[11px] px-2.5 py-0.5 rounded-full bg-slate-100 text-slate-600 font-medium"
                                      >
                                        {kw}
                                      </span>
                                    ))}
                                    {s.triggers.keywords.length > 6 && (
                                      <span className="text-[11px] px-2 py-0.5 text-slate-400">
                                        +{s.triggers.keywords.length - 6}
                                      </span>
                                    )}
                                  </div>
                                )}
                                {s.error && (
                                  <p className="text-xs text-rose-600 bg-rose-50 rounded-lg p-2 mt-2">
                                    {s.error}
                                  </p>
                                )}
                              </div>

                              <div className="flex flex-wrap gap-2 pt-3 border-t border-slate-100">
                                <button
                                  onClick={() => toggleSkill(s)}
                                  className="xa-action danger"
                                >
                                  停用
                                </button>
                                <button
                                  onClick={() => openSkillConfig(s)}
                                  className="xa-action secondary"
                                >
                                  配置与关键词
                                </button>
                                <button
                                  onClick={() => {
                                    setSkillLogsAutoRefresh(true)
                                    setLogModalSkill(s)
                                  }}
                                  className="xa-action secondary"
                                >
                                  日志
                                </button>
                                {s.ui_mount && s.status === 'running' && (
                                  <button
                                    onClick={() => {
                                      setDrawerSkill(s)
                                      setDrawerKey((k) => k + 1)
                                    }}
                                    className="xa-action ml-auto"
                                  >
                                    打开面板 ↗
                                  </button>
                                )}
                              </div>
                            </div>
                          ))}
                        </div>
                      )}
                    </section>

                    {/* Section 2: 技能库（可使用，可折叠/展开） */}
                    <section className="pt-6 border-t border-slate-200/80 space-y-4">
                      <button
                        type="button"
                        onClick={() => setCatalogOpen((prev) => !prev)}
                        className="w-full flex items-center justify-between gap-3 text-left group cursor-pointer"
                      >
                        <div className="flex items-center gap-2.5 min-w-0">
                          <span className="w-6 h-6 rounded-lg bg-slate-100 group-hover:bg-slate-200 text-slate-600 flex items-center justify-center text-xs font-semibold transition shrink-0">
                            {catalogOpen ? '▾' : '▸'}
                          </span>
                          <h3 className="text-base font-semibold text-slate-900">技能库</h3>
                          <span className="text-xs px-2.5 py-0.5 rounded-full bg-slate-100 text-slate-600 font-semibold">
                            {catalogSkills.length} 个可用
                          </span>
                          <span className="text-xs text-slate-400 hidden sm:inline truncate">
                            已安装但未启用的技能，点击启用即可加入「我的技能」
                          </span>
                        </div>
                        <span className="text-xs font-semibold text-slate-500 group-hover:text-accent-600 shrink-0 transition">
                          {catalogOpen ? '收起' : '展开'}
                        </span>
                      </button>

                      {catalogOpen && (
                        <div className="space-y-6">
                          {catalogSkills.length === 0 ? (
                            <div className="rounded-lg border border-slate-200/70 bg-slate-50/70 px-5 py-6 text-center text-xs text-slate-500">
                              当前已安装的技能均已启用，也可以点击右上角「+ 添加技能」挂载或上传自定义技能。
                            </div>
                          ) : (
                            <div className="xa-skill-list">
                              {catalogSkills.map((s) => (
                                <div
                                  key={s.id}
                                  className="xa-skill-card"
                                >
                                  <div>
                                    <div className="flex items-start justify-between gap-3">
                                      <div className="flex items-center gap-3">
                                        <SkillIcon id={s.id} name={s.name} icon={s.icon} muted />
                                        <div>
                                          <div className="font-semibold text-slate-800 flex items-center gap-2">
                                            <span>{s.name}</span>
                                            <span className="text-xs font-normal text-slate-400">
                                              v{s.version}
                                            </span>
                                          </div>
                                          <div className="flex items-center gap-1.5 mt-0.5">
                                            <span className="text-[11px] px-2 py-0.5 rounded-full font-semibold bg-slate-100 text-slate-500">
                                              可使用
                                            </span>
                                            {s.triggers_customized && (
                                              <span className="text-[11px] px-2 py-0.5 rounded-full bg-accent-50 text-accent-600 font-medium">
                                                已自定义关键词
                                              </span>
                                            )}
                                          </div>
                                        </div>
                                      </div>
                                    </div>

                                    <p className="text-xs text-slate-500 mt-3 leading-relaxed">
                                      {s.description}
                                    </p>

                                    {s.triggers.keywords.length > 0 && (
                                      <div className="flex flex-wrap gap-1.5 mt-3">
                                        {s.triggers.keywords.slice(0, 6).map((kw) => (
                                          <span
                                            key={kw}
                                            className="text-[11px] px-2.5 py-0.5 rounded-full bg-slate-100/90 text-slate-500 font-medium"
                                          >
                                            {kw}
                                          </span>
                                        ))}
                                        {s.triggers.keywords.length > 6 && (
                                          <span className="text-[11px] px-2 py-0.5 text-slate-400">
                                            +{s.triggers.keywords.length - 6}
                                          </span>
                                        )}
                                      </div>
                                    )}
                                  </div>

                                  <div className="flex flex-wrap gap-2 pt-3 border-t border-slate-100">
                                    <button
                                      onClick={() => toggleSkill(s)}
                                      className="xa-action"
                                    >
                                      + 启用
                                    </button>
                                    <button
                                      onClick={() => openSkillConfig(s)}
                                      className="xa-action secondary"
                                    >
                                      预先配置
                                    </button>
                                  </div>
                                </div>
                              ))}
                            </div>
                          )}

                          {/* Third-Party Skill Sources (hidden for now via ENABLE_SKILL_SOURCES) */}
                          {ENABLE_SKILL_SOURCES && (
                            <div className="rounded-lg border border-slate-200/80 bg-white/75 p-5 space-y-4">
                              <div className="flex flex-wrap items-center justify-between gap-3">
                                <div>
                                  <div className="flex items-center gap-2">
                                    <h4 className="text-sm font-semibold text-slate-900">第三方技能源</h4>
                                    <span className="text-[11px] px-2 py-0.5 rounded-full bg-violet-100 text-violet-700 font-semibold">
                                      {remoteSources.length} 个源
                                    </span>
                                  </div>
                                  <p className="text-xs text-slate-500 mt-0.5">
                                    添加社区或自建的技能源索引 URL（JSON），浏览并一键安装远程技能包
                                  </p>
                                </div>
                                <div className="flex items-center gap-2">
                                  <button
                                    onClick={() => loadRemoteCatalog()}
                                    disabled={loadingCatalog}
                                    className="xa-action secondary"
                                  >
                                    {loadingCatalog ? '刷新中...' : '刷新源'}
                                  </button>
                                  <button
                                    onClick={() => setShowAddSource((v) => !v)}
                                    className="xa-action"
                                  >
                                    {showAddSource ? '取消' : '+ 添加源地址'}
                                  </button>
                                </div>
                              </div>

                              {showAddSource && (
                                <div className="rounded-md border border-accent-200/80 bg-accent-50/40 p-4 space-y-3">
                                  <div className="grid sm:grid-cols-3 gap-2.5">
                                    <input
                                      type="text"
                                      value={sourceName}
                                      onChange={(e) => setSourceName(e.target.value)}
                                      placeholder="源名称（可选，如：社区技能源）"
                                      className="min-w-0"
                                    />
                                    <input
                                      type="url"
                                      value={sourceUrl}
                                      onChange={(e) => setSourceUrl(e.target.value)}
                                      onKeyDown={(e) => {
                                        if (e.key === 'Enter') addSkillSource()
                                      }}
                                      placeholder="源索引地址，如 https://example.com/xa-skills/index.json"
                                      className="sm:col-span-2"
                                    />
                                  </div>
                                  <div className="flex items-center justify-between gap-2">
                                    <span className="text-[11px] text-slate-500">
                                      索引需返回包含 <code className="font-mono">skills[]</code> 的 JSON 清单
                                    </span>
                                    <button
                                      onClick={addSkillSource}
                                      className="xa-action"
                                    >
                                      保存并拉取
                                    </button>
                                  </div>
                                </div>
                              )}

                              {remoteSources.length === 0 ? (
                                <div className="rounded-md border border-dashed border-slate-200 bg-slate-50/60 px-4 py-5 text-center text-xs text-slate-500">
                                  暂未添加第三方技能源，点击右上角「+ 添加源地址」即可接入远程技能列表。
                                </div>
                              ) : (
                                <div className="space-y-4">
                                  {/* Configured source chips */}
                                  <div className="flex flex-wrap gap-2">
                                    {remoteSources.map((src) => (
                                      <div
                                        key={src.id}
                                        className={`inline-flex items-center gap-2 px-3 py-1.5 rounded-md border text-xs ${src.ok
                                          ? 'bg-slate-50 border-slate-200 text-slate-700'
                                          : 'bg-rose-50 border-rose-200 text-rose-700'
                                          }`}
                                        title={src.error ? `${src.url} (${src.error})` : src.url}
                                      >
                                        <span
                                          className={`w-2 h-2 rounded-full ${src.ok ? 'bg-emerald-500' : 'bg-rose-500'
                                            }`}
                                        />
                                        <span className="font-semibold">{src.name}</span>
                                        <span className="text-[11px] opacity-70 max-w-[200px] truncate">
                                          {src.ok ? `${src.skills.length} 项` : src.error}
                                        </span>
                                        <button
                                          onClick={() => deleteSkillSource(src.id)}
                                          aria-label={`移除技能源 ${src.name}`}
                                          className="xa-action danger"
                                          title="移除此技能源"
                                        >
                                          ✕
                                        </button>
                                      </div>
                                    ))}
                                  </div>

                                  {/* Aggregated remote skills grid */}
                                  {remoteSources.some((s) => s.skills.length > 0) ? (
                                    <div className="xa-skill-list">
                                      {remoteSources.flatMap((src) =>
                                        src.skills.map((item) => {
                                          const busy = installingUrl === item.download_url
                                          return (
                                            <div
                                              key={`${src.id}:${item.id}:${item.version}`}
                                              className="xa-skill-card"
                                            >
                                              <div>
                                                <div className="flex items-start justify-between gap-3">
                                                  <div className="flex items-center gap-3 min-w-0">
                                                    <SkillIcon
                                                      id={item.id}
                                                      name={item.name}
                                                      icon={item.icon}
                                                    />
                                                    <div className="min-w-0">
                                                      <div className="font-semibold text-slate-900 flex items-center gap-2">
                                                        <span className="truncate">{item.name}</span>
                                                        <span className="text-xs font-normal text-slate-400 shrink-0">
                                                          v{item.version}
                                                        </span>
                                                      </div>
                                                      <div className="flex items-center gap-1.5 mt-0.5 flex-wrap">
                                                        <span className="text-[11px] px-2 py-0.5 rounded-full bg-violet-50 text-violet-700 font-medium">
                                                          {item.source_name}
                                                        </span>
                                                        {item.author && (
                                                          <span className="text-[11px] text-slate-400">
                                                            by {item.author}
                                                          </span>
                                                        )}
                                                      </div>
                                                    </div>
                                                  </div>
                                                </div>

                                                {item.description && (
                                                  <p className="text-xs text-slate-500 mt-2.5 leading-relaxed">
                                                    {item.description}
                                                  </p>
                                                )}

                                                {item.keywords.length > 0 && (
                                                  <div className="flex flex-wrap gap-1.5 mt-2.5">
                                                    {item.keywords.slice(0, 5).map((kw) => (
                                                      <span
                                                        key={kw}
                                                        className="text-[11px] px-2 py-0.5 rounded-full bg-slate-100 text-slate-600 font-medium"
                                                      >
                                                        {kw}
                                                      </span>
                                                    ))}
                                                  </div>
                                                )}
                                              </div>

                                              <div className="flex items-center justify-between gap-2 pt-3 border-t border-slate-100">
                                                {item.homepage ? (
                                                  <a
                                                    href={item.homepage}
                                                    target="_blank"
                                                    rel="noreferrer"
                                                    className="text-xs text-slate-500 hover:text-accent-600 font-medium"
                                                  >
                                                    详情 ↗
                                                  </a>
                                                ) : (
                                                  <span className="text-[11px] text-slate-400 font-mono">
                                                    {item.id}
                                                  </span>
                                                )}
                                                <button
                                                  onClick={() => installRemoteSkill(item)}
                                                  disabled={busy}
                                                  className={item.installed && !item.has_update ? 'xa-action secondary' : 'xa-action'}
                                                >
                                                  {busy
                                                    ? '安装中...'
                                                    : item.has_update
                                                      ? `更新至 v${item.version}`
                                                      : item.installed
                                                        ? `已安装 (v${item.installed_version}) · 重装`
                                                        : '安装'}
                                                </button>
                                              </div>
                                            </div>
                                          )
                                        }),
                                      )}
                                    </div>
                                  ) : (
                                    <div className="text-xs text-slate-400 text-center py-3">
                                      当前已配置的技能源中暂无可展示的技能条目。
                                    </div>
                                  )}
                                </div>
                              )}
                            </div>
                          )}
                        </div>
                      )}
                    </section>
                  </div>
                )}

                {/* System Policy Tab */}
                {tab === 'system' && (
                  <div className="xa-policy space-y-4">
                    <div>
                      <p className="text-sm text-slate-500 mt-1">
                        配置独立语音引擎（xa-voice）、入站 HTTP 接口、全局静音时段（DND）并监控实时播报队列
                      </p>
                    </div>

                    {/* Independent xa-voice Engine Card */}
                    <div className="xa-card border bg-white space-y-4">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div>
                          <h3 className="text-base font-semibold text-slate-900">
                            独立语音引擎（xa-voice · 多唤醒词 / 本地 ASR / 音色）
                          </h3>
                          <p className="text-xs text-slate-500 mt-0.5">
                            配合音箱端「独立识别」模式使用
                          </p>
                        </div>
                        <span
                          className={`inline-flex items-center gap-1.5 text-xs px-2.5 py-1 rounded-full font-semibold ${!voiceEngineForm.enabled
                            ? 'bg-slate-100 text-slate-500'
                            : voiceEngineSnap?.connected
                              ? 'bg-emerald-100 text-emerald-700'
                              : 'bg-amber-100 text-amber-700'
                            }`}
                        >
                          <span
                            className={`w-2 h-2 rounded-full ${!voiceEngineForm.enabled
                              ? 'bg-slate-400'
                              : voiceEngineSnap?.connected
                                ? 'bg-emerald-500'
                                : 'bg-amber-500'
                              }`}
                          />
                          {!voiceEngineForm.enabled
                            ? '未启用'
                            : voiceEngineSnap?.connected
                              ? '已连接'
                              : '等待连接'}
                        </span>
                      </div>

                      <label className="flex items-center gap-3 text-sm font-semibold text-slate-800 cursor-pointer">
                        <input
                          type="checkbox"
                          checked={voiceEngineForm.enabled}
                          onChange={(e) =>
                            setVoiceEngineForm({ ...voiceEngineForm, enabled: e.target.checked })
                          }
                          className="w-4 h-4 accent-accent-600"
                        />
                        启用 xa-voice 语音网关转发
                      </label>

                      <div className="grid sm:grid-cols-2 gap-4">
                        <div>
                          <label className="block text-xs font-semibold text-slate-600 mb-1.5">
                            xa-voice WebSocket 地址
                          </label>
                          <input
                            type="text"
                            value={voiceEngineForm.url}
                            onChange={(e) =>
                              setVoiceEngineForm({ ...voiceEngineForm, url: e.target.value })
                            }
                            placeholder="ws://127.0.0.1:37900/ws"
                            className="w-full font-mono"
                          />
                        </div>
                        <div>
                          <label className="block text-xs font-semibold text-slate-600 mb-1.5">
                            鉴权 Token（可选）
                          </label>
                          <input
                            type="password"
                            value={voiceEngineForm.token ?? ''}
                            onChange={(e) =>
                              setVoiceEngineForm({ ...voiceEngineForm, token: e.target.value })
                            }
                            placeholder="留空不鉴权"
                            className="w-full"
                          />
                        </div>
                      </div>

                      {/* Exclusive Wake-Word Mode Switcher: Custom vs Pre-trained */}
                      <div className="space-y-3">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <label className="text-xs font-semibold text-slate-700">唤醒词模式</label>
                          <div className="inline-flex rounded-md bg-slate-100 p-1">
                            <button
                              type="button"
                              onClick={() =>
                                setVoiceEngineForm({ ...voiceEngineForm, wake_mode: 'custom' })
                              }
                              aria-pressed={voiceEngineForm.wake_mode === 'custom'}
                              className="xa-option"
                            >
                              自定义唤醒词
                            </button>
                            <button
                              type="button"
                              onClick={() =>
                                setVoiceEngineForm({ ...voiceEngineForm, wake_mode: 'pretrained' })
                              }
                              aria-pressed={(voiceEngineForm.wake_mode ?? 'pretrained') === 'pretrained'}
                              className="xa-option"
                            >
                              预训练专词
                            </button>
                          </div>
                        </div>

                        {voiceEngineForm.wake_mode === 'custom' ? (
                          <div className="rounded-lg bg-slate-50/90 border border-slate-200/70 p-4 space-y-2">
                            <label className="block text-xs font-semibold text-slate-600">
                              全局自定义唤醒词（中/英文逗号分隔，如：豆包同学, 贾维斯）
                            </label>
                            <input
                              type="text"
                              value={voiceGlobalWakeText}
                              onChange={(e) => setVoiceGlobalWakeText(e.target.value)}
                              placeholder="豆包同学"
                              className="w-full"
                            />
                          </div>
                        ) : (
                          <div className="rounded-lg bg-slate-50/90 border border-slate-200/70 p-4 space-y-3">
                            <div className="flex flex-wrap items-center justify-between gap-2">
                              <div>
                                <div className="text-xs font-semibold text-slate-700">
                                  选择预训练专词模型（openWakeWord）
                                </div>
                                <div className="text-[11px] text-slate-500 mt-0.5">
                                  社区 `.onnx` 模型
                                </div>
                              </div>
                              <span className="text-[11px] font-mono text-accent-700 bg-accent-50 px-2 py-0.5 rounded-md">
                                已选 {(voiceEngineForm.oww_models ?? []).length} 个
                              </span>
                            </div>
                            <div className="flex flex-wrap gap-2">
                              {Array.from(
                                new Set([
                                  ...(voiceEngineSnap?.available_oww_models ?? []),
                                  'hey_jarvis',
                                  'alexa',
                                  ...(voiceEngineForm.oww_models ?? []),
                                ]),
                              ).map((m) => {
                                const active = (voiceEngineForm.oww_models ?? []).includes(m)
                                const pretty = m.replace(/_/g, ' ')
                                return (
                                  <button
                                    key={m}
                                    type="button"
                                    onClick={() => {
                                      const cur = voiceEngineForm.oww_models ?? []
                                      const next = active ? cur.filter((x) => x !== m) : [...cur, m]
                                      setVoiceEngineForm({ ...voiceEngineForm, oww_models: next })
                                    }}
                                    aria-pressed={active}
                                    className="xa-option xa-filter"
                                  >
                                    <span>{active ? '✓' : '+'}</span>
                                    <span>{pretty}</span>
                                  </button>
                                )
                              })}
                            </div>
                            <div className="flex items-center gap-3 pt-1">
                              <span className="text-xs font-semibold text-slate-600 shrink-0">
                                触发阈值：{(voiceEngineForm.oww_threshold ?? 0.5).toFixed(2)}
                              </span>
                              <input
                                type="range"
                                min={0.15}
                                max={0.85}
                                step={0.05}
                                value={voiceEngineForm.oww_threshold ?? 0.5}
                                onChange={(e) =>
                                  setVoiceEngineForm({
                                    ...voiceEngineForm,
                                    oww_threshold: Number(e.target.value),
                                  })
                                }
                                className="flex-1 accent-accent-600 cursor-pointer"
                              />
                              <span className="text-[11px] text-slate-400 shrink-0">
                                越低越灵敏（推荐 0.40~0.55）
                              </span>
                            </div>
                          </div>
                        )}
                      </div>

                      {voiceEngineSnap?.last_error && voiceEngineForm.enabled && (
                        <div className="text-xs text-amber-700 bg-amber-50 border border-amber-200/70 rounded-md px-3.5 py-2">
                          连接提示：{voiceEngineSnap.last_error}
                        </div>
                      )}

                      {voiceEngineSnap && voiceEngineSnap.active_uplinks.length > 0 && (
                        <div className="rounded-md bg-slate-50 border border-slate-200/70 p-3 space-y-1.5">
                          <div className="text-[11px] font-semibold text-slate-500">
                            活跃音频上行流（{voiceEngineSnap.active_uplinks.length}）
                          </div>
                          {voiceEngineSnap.active_uplinks.map((u) => (
                            <div
                              key={u.device_id}
                              className="flex items-center justify-between text-xs font-mono text-slate-700"
                            >
                              <span>
                                {u.device_id} · {u.sample_rate}Hz {u.channels}ch {u.format}
                              </span>
                              <span className="text-accent-600 font-semibold">
                                {u.frames_forwarded} frames
                              </span>
                            </div>
                          ))}
                        </div>
                      )}

                      {/* ASR Engine Selector: Local Hotwords vs SenseVoice FP32 vs Remote OpenAI-compatible API */}
                      <div className="space-y-3 pt-4 border-t border-slate-100">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <label className="text-xs font-semibold text-slate-700">语音转文字引擎 (ASR)</label>
                          <div className="inline-flex flex-wrap rounded-md bg-slate-100 p-1 gap-0.5">
                            {(
                              [
                                { id: 'local_hotwords', label: '本地热词增强 (Zipformer-zh)' },
                                { id: 'local_sensevoice', label: '本地 SenseVoice (FP32)' },
                                { id: 'remote', label: '远端 ASR API' },
                              ] as const
                            ).map((opt) => (
                              <button
                                key={opt.id}
                                type="button"
                                onClick={() =>
                                  setVoiceEngineForm({ ...voiceEngineForm, asr_mode: opt.id })
                                }
                                aria-pressed={(voiceEngineForm.asr_mode ?? 'local_hotwords') === opt.id}
                                className="xa-option"
                              >
                                {opt.label}
                              </button>
                            ))}
                          </div>
                        </div>

                        {(voiceEngineForm.asr_mode ?? 'local_hotwords') === 'remote' ? (
                          <div className="rounded-lg bg-slate-50/90 border border-slate-200/70 p-4 space-y-3">
                            <div className="text-[11px] text-slate-500">
                              兼容所有 OpenAI <code className="font-mono">/v1/audio/transcriptions</code> 接口（如 SiliconFlow、OpenAI Whisper、Groq 或自建 Faster-Whisper / FunASR 服务）；请求失败时自动回退本地 ASR。
                            </div>
                            <div className="grid sm:grid-cols-2 gap-3">
                              <div className="sm:col-span-2">
                                <label className="block text-xs font-semibold text-slate-600 mb-1">
                                  远端 ASR 接口地址
                                </label>
                                <input
                                  type="text"
                                  value={voiceEngineForm.asr_remote_url ?? ''}
                                  onChange={(e) =>
                                    setVoiceEngineForm({
                                      ...voiceEngineForm,
                                      asr_remote_url: e.target.value,
                                    })
                                  }
                                  placeholder="https://api.siliconflow.cn/v1/audio/transcriptions"
                                  className="w-full font-mono"
                                />
                              </div>
                              <div>
                                <label className="block text-xs font-semibold text-slate-600 mb-1">
                                  API Key（Bearer Token）
                                </label>
                                <input
                                  type="password"
                                  value={voiceEngineForm.asr_remote_api_key ?? ''}
                                  onChange={(e) =>
                                    setVoiceEngineForm({
                                      ...voiceEngineForm,
                                      asr_remote_api_key: e.target.value,
                                    })
                                  }
                                  placeholder="sk-..."
                                  className="w-full font-mono"
                                />
                              </div>
                              <div>
                                <label className="block text-xs font-semibold text-slate-600 mb-1">
                                  模型名称
                                </label>
                                <input
                                  type="text"
                                  value={voiceEngineForm.asr_remote_model ?? ''}
                                  onChange={(e) =>
                                    setVoiceEngineForm({
                                      ...voiceEngineForm,
                                      asr_remote_model: e.target.value,
                                    })
                                  }
                                  placeholder="FunAudioLLM/SenseVoiceSmall"
                                  className="w-full font-mono"
                                />
                              </div>
                            </div>
                          </div>
                        ) : (
                          <div className="rounded-lg bg-slate-50/90 border border-slate-200/70 p-4 space-y-2">
                            <label className="block text-xs font-semibold text-slate-600">
                              额外 ASR 热词（逗号分隔；已启用技能的关键词会自动同步加权，无需重复填写）
                            </label>
                            <input
                              type="text"
                              value={voiceExtraHotwordsText}
                              onChange={(e) => setVoiceExtraHotwordsText(e.target.value)}
                              placeholder="日程, 台式机, 播放, 哈基米"
                              className="w-full"
                            />
                          </div>
                        )}
                      </div>

                      <div className="xa-actions">
                        <button
                          onClick={saveVoiceEngine}
                          className="xa-action"
                        >
                          保存语音引擎配置
                        </button>
                      </div>
                    </div>

                    <div className="xa-card border bg-white space-y-4">
                      <label className="flex items-center gap-3 text-sm font-semibold text-slate-800 cursor-pointer">
                        <input
                          type="checkbox"
                          checked={dnd.enabled}
                          onChange={(e) => setDnd({ ...dnd, enabled: e.target.checked })}
                          className="w-4 h-4 accent-accent-600"
                        />
                        启用全局静音时段（主动提醒与非强制 Webhook 在窗口内自动静默）
                      </label>

                      <div className="space-y-2.5">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span className="text-xs text-slate-500">
                            周一至周日可分别开启/关闭并配置不同静音窗口（跨午夜窗口自动延续至次日凌晨）
                          </span>
                          <div className="flex flex-wrap items-center gap-1.5">
                            <input
                              type="time"
                              value={dndBatchStart}
                              onChange={(e) => setDndBatchStart(e.target.value)}
                              className="w-[108px]"
                            />
                            <span className="text-xs text-slate-400">–</span>
                            <input
                              type="time"
                              value={dndBatchEnd}
                              onChange={(e) => setDndBatchEnd(e.target.value)}
                              className="w-[108px]"
                            />
                            {[
                              { label: '套用工作日', days: ['1', '2', '3', '4', '5'] },
                              { label: '套用周末', days: ['6', '7'] },
                              { label: '套用全部', days: ['1', '2', '3', '4', '5', '6', '7'] },
                            ].map((preset) => (
                              <button
                                key={preset.label}
                                type="button"
                                onClick={() => {
                                  const nextSched = { ...(dnd.schedule ?? {}) }
                                  for (const k of preset.days) {
                                    const prev = nextSched[k] ?? {
                                      enabled: true,
                                      start_time: dnd.start_time,
                                      end_time: dnd.end_time,
                                    }
                                    nextSched[k] = {
                                      ...prev,
                                      start_time: dndBatchStart,
                                      end_time: dndBatchEnd,
                                    }
                                  }
                                  setDnd({
                                    ...dnd,
                                    start_time: nextSched['1']?.start_time ?? dnd.start_time,
                                    end_time: nextSched['1']?.end_time ?? dnd.end_time,
                                    schedule: nextSched,
                                  })
                                }}
                                className="xa-action secondary"
                              >
                                {preset.label}
                              </button>
                            ))}
                          </div>
                        </div>

                        <div className="grid grid-cols-1 lg:grid-cols-2 gap-2">
                          {[
                            { id: '1', label: '周一' },
                            { id: '2', label: '周二' },
                            { id: '3', label: '周三' },
                            { id: '4', label: '周四' },
                            { id: '5', label: '周五' },
                            { id: '6', label: '周六' },
                            { id: '7', label: '周日' },
                          ].map((day) => {
                            const slot = dnd.schedule?.[day.id] ?? {
                              enabled: true,
                              start_time: dnd.start_time,
                              end_time: dnd.end_time,
                            }
                            const active = dnd.enabled && slot.enabled
                            const updateSlot = (patch: Partial<typeof slot>) => {
                              const nextSched = {
                                ...(dnd.schedule ?? {}),
                                [day.id]: { ...slot, ...patch },
                              }
                              setDnd({
                                ...dnd,
                                start_time: nextSched['1']?.start_time ?? dnd.start_time,
                                end_time: nextSched['1']?.end_time ?? dnd.end_time,
                                schedule: nextSched,
                              })
                            }
                            return (
                              <div
                                key={day.id}
                                className={`flex items-center justify-between gap-2 px-3 py-2 rounded border border-slate-200 bg-slate-50 ${active ? '' : 'opacity-60'
                                  }`}
                              >
                                <label className="flex items-center gap-2 text-xs font-semibold text-slate-700 cursor-pointer shrink-0">
                                  <input
                                    type="checkbox"
                                    checked={slot.enabled}
                                    disabled={!dnd.enabled}
                                    onChange={(e) => updateSlot({ enabled: e.target.checked })}
                                  />
                                  {day.label}
                                </label>
                                <div className="flex items-center gap-1.5">
                                  <input
                                    type="time"
                                    value={slot.start_time}
                                    disabled={!active}
                                    onChange={(e) => updateSlot({ start_time: e.target.value })}
                                    className="w-[108px]"
                                  />
                                  <span className="text-xs text-slate-400">–</span>
                                  <input
                                    type="time"
                                    value={slot.end_time}
                                    disabled={!active}
                                    onChange={(e) => updateSlot({ end_time: e.target.value })}
                                    className="w-[108px]"
                                  />
                                </div>
                              </div>
                            )
                          })}
                        </div>
                      </div>

                      <label className="flex items-center gap-3 text-sm text-slate-700 cursor-pointer">
                        <input
                          type="checkbox"
                          checked={dnd.resume_music_after_interrupt}
                          onChange={(e) =>
                            setDnd({ ...dnd, resume_music_after_interrupt: e.target.checked })
                          }
                          className="w-4 h-4 accent-accent-600"
                        />
                        高优先级语音插播结束后自动恢复音乐播放
                      </label>

                      <div className="xa-actions">
                        <button onClick={saveDnd} className="xa-action">保存全局策略</button>
                      </div>
                    </div>

                    {/* Inbound HTTP API Card */}
                    <div className="xa-card border bg-white space-y-4">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div>
                          <h3 className="text-base font-semibold text-slate-900">
                            HTTP 接口（外部推送播报 / 播放音频）
                          </h3>
                          <p className="text-xs text-slate-500 mt-0.5">
                            供 Home Assistant、n8n、快捷指令或监控脚本调用{' '}
                            <code className="px-1 py-0.5 rounded bg-slate-100 font-mono text-[11px]">
                              POST /api/v1/push
                            </code>{' '}
                            主动推送文本或音频 URL（支持 <code className="font-mono">force: true</code> 突破静音时段）
                          </p>
                        </div>
                        <span
                          className={`inline-flex items-center gap-1.5 text-xs px-2.5 py-1 rounded-full font-semibold ${httpApi.enabled
                            ? 'bg-emerald-100 text-emerald-700'
                            : 'bg-slate-100 text-slate-500'
                            }`}
                        >
                          <span
                            className={`w-1.5 h-1.5 rounded-full ${httpApi.enabled ? 'bg-emerald-500' : 'bg-slate-400'
                              }`}
                          />
                          {httpApi.enabled ? '已启用' : '已关闭'}
                        </span>
                      </div>

                      <label className="flex items-center gap-3 text-sm font-semibold text-slate-800 cursor-pointer">
                        <input
                          type="checkbox"
                          checked={httpApi.enabled}
                          onChange={(e) => setHttpApi({ ...httpApi, enabled: e.target.checked })}
                          className="w-4 h-4 accent-accent-600"
                        />
                        启用入站 HTTP 推送接口
                      </label>

                      <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
                        <div>
                          <label className="block text-xs font-semibold text-slate-600 mb-1.5">
                            鉴权 Bearer Token（留空不校验）
                          </label>
                          <div className="flex gap-2">
                            <input
                              type="text"
                              value={httpApi.token}
                              onChange={(e) => setHttpApi({ ...httpApi, token: e.target.value })}
                              placeholder="留空免鉴权，或点击右侧随机生成"
                              className="flex-1 min-w-0 font-mono"
                            />
                            <button
                              type="button"
                              onClick={generateHttpApiToken}
                              className="xa-action secondary shrink-0"
                            >
                              随机生成
                            </button>
                          </div>
                        </div>
                        <div>
                          <label className="block text-xs font-semibold text-slate-600 mb-1.5">
                            默认播报音箱
                          </label>
                          <select
                            value={httpApi.default_device_id ?? ''}
                            onChange={(e) =>
                              setHttpApi({ ...httpApi, default_device_id: e.target.value || null })
                            }
                            className="w-full"
                          >
                            <option value="">自动选择首个在线音箱</option>
                            {devices
                              .filter((d) => !d.hidden)
                              .map((d) => (
                                <option key={d.device_id} value={d.device_id}>
                                  {d.name || d.device_id} ({d.device_id})
                                </option>
                              ))}
                          </select>
                        </div>
                      </div>

                      <div className="rounded-md bg-slate-900 text-slate-100 p-3.5 space-y-2">
                        <div className="flex items-center justify-between">
                          <span className="text-[11px] font-semibold text-slate-400">
                            调用示例（兼容 /api/v1/push、/api/v1/speak、/api/v1/play_url）
                          </span>
                          <button
                            type="button"
                            onClick={() => {
                              const authLine = httpApi.token.trim()
                                ? ` \\\n  -H "Authorization: Bearer ${httpApi.token.trim()}"`
                                : ''
                              const cmd = `curl -X POST ${window.location.origin}/api/v1/push \\\n  -H "Content-Type: application/json"${authLine} \\\n  -d '{"text":"门铃响了","force":false}'`
                              copyCommand(cmd, 'curl 调用命令')
                            }}
                            className="xa-action secondary shrink-0"
                          >
                            复制 curl
                          </button>
                        </div>
                        <pre className="text-[11px] font-mono text-emerald-300 overflow-x-auto whitespace-pre-wrap break-all leading-relaxed">
                          {`curl -X POST ${window.location.origin}/api/v1/push \\\n  -H "Content-Type: application/json"${httpApi.token.trim()
                            ? ` \\\n  -H "Authorization: Bearer ${httpApi.token.trim()}"`
                            : ''
                            } \\\n  -d '{"text":"门铃响了","force":false}'`}
                        </pre>
                      </div>

                      <div className="flex flex-wrap items-center gap-3 pt-1">
                        <div className="flex flex-1 min-w-[240px] items-center gap-2">
                          <input
                            type="text"
                            value={httpPushTestText}
                            onChange={(e) => setHttpPushTestText(e.target.value)}
                            placeholder="输入测试文本（保存后可立即测试推送）"
                            className="flex-1 min-w-0"
                          />
                          <label className="flex items-center gap-1 text-xs text-slate-600 shrink-0 cursor-pointer">
                            <input
                              type="checkbox"
                              checked={httpPushTestForce}
                              onChange={(e) => setHttpPushTestForce(e.target.checked)}
                              className="accent-accent-600"
                            />
                            强插
                          </label>
                          <button
                            type="button"
                            disabled={httpPushTesting}
                            onClick={testHttpPush}
                            className="xa-action secondary shrink-0"
                          >
                            {httpPushTesting ? '发送中...' : '测试推送'}
                          </button>
                        </div>
                        <button onClick={saveHttpApi} className="xa-action ml-auto">保存 HTTP 接口配置</button>
                      </div>
                    </div>

                    {queue && (
                      <div className="xa-card border bg-white space-y-4">
                        <div className="flex items-center justify-between">
                          <h3 className="text-sm font-semibold text-slate-800">播报仲裁队列状态</h3>
                          <span
                            className={`text-xs px-3 py-1 rounded-full font-semibold ${queue.dnd_active_now
                              ? 'bg-amber-100 text-amber-800'
                              : 'bg-emerald-100 text-emerald-700'
                              }`}
                          >
                            当前{queue.dnd_active_now ? '处于静音时段' : '允许主动播报'}
                          </span>
                        </div>
                        {queue.devices.length === 0 ? (
                          <p className="text-xs text-slate-500">当前无待播报队列任务</p>
                        ) : (
                          <div className="space-y-2">
                            {queue.devices.map((qd) => (
                              <div
                                key={qd.device_id}
                                className="text-xs text-slate-700 flex justify-between items-center p-3 rounded-md bg-slate-50 border border-slate-100"
                              >
                                <span className="font-semibold">{qd.device_id}</span>
                                <span>
                                  {qd.active ? '播报中' : '空闲'} · 排队 {qd.pending_count} 条
                                </span>
                              </div>
                            ))}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                )}

                {/* Activity & Server Logs Tab */}
                {tab === 'activity' && (
                  <div
                    className={
                      activityView === 'server_logs'
                        ? 'flex-1 min-h-0 flex flex-col gap-3'
                        : 'space-y-4'
                    }
                  >
                    <div className="flex flex-wrap items-center justify-between gap-3 shrink-0">
                      <div>
                        <p className="text-sm text-slate-500 mt-1">
                          按模块与级别筛选服务端日志（含云端轮询、播报与播放、技能子进程），或查看实时 SSE 事件流
                        </p>
                      </div>
                      <div className="inline-flex rounded-md bg-slate-100 p-1">
                        <button
                          onClick={() => setActivityView('server_logs')}
                          aria-pressed={activityView === 'server_logs'}
                          className="xa-option"
                        >
                          服务端日志
                        </button>
                        <button
                          onClick={() => setActivityView('events')}
                          aria-pressed={activityView === 'events'}
                          className="xa-option"
                        >
                          实时事件流 ({activities.length})
                        </button>
                      </div>
                    </div>

                    {activityView === 'server_logs' ? (
                      <div className="flex-1 min-h-0 flex flex-col gap-2.5">
                        {/* Filter bar */}
                        <div className="xa-card shrink-0 rounded-lg bg-white border border-slate-200/70 p-3 space-y-2.5 shadow-sm">
                          <div className="flex flex-wrap items-center gap-1.5">
                            {[
                              { id: 'all', label: '全部' },
                              { id: 'cloud', label: '云端轮询' },
                              { id: 'playback', label: '播报与播放' },
                              { id: 'skill', label: '技能' },
                              { id: 'voice', label: '语音识别' },
                              { id: 'device', label: '设备连接' },
                              { id: 'system', label: '系统' },
                            ].map((cat) => (
                              <button
                                key={cat.id}
                                onClick={() => setServerLogCategory(cat.id)}
                                aria-pressed={serverLogCategory === cat.id}
                                className="xa-option xa-filter"
                              >
                                {cat.label}
                              </button>
                            ))}
                          </div>

                          <div className="flex flex-wrap items-center gap-2">
                            <select
                              value={serverLogLevel}
                              onChange={(e) => setServerLogLevel(e.target.value)}
                              className="min-w-0"
                            >
                              <option value="DEBUG">DEBUG 及以上（含云端轮询）</option>
                              <option value="INFO">INFO 及以上</option>
                              <option value="WARN">WARN 及以上</option>
                              <option value="ERROR">仅 ERROR</option>
                            </select>
                            <input
                              type="text"
                              value={serverLogQuery}
                              onChange={(e) => setServerLogQuery(e.target.value)}
                              placeholder="关键词筛选（设备 ID、技能名、URL、关键词...）"
                              className="flex-1 min-w-[200px]"
                            />
                            <button
                              onClick={() => setServerLogsAutoRefresh((v) => !v)}
                              aria-pressed={serverLogsAutoRefresh}
                              className="xa-action secondary xa-toggle"
                            >
                              {serverLogsAutoRefresh ? '● 自动刷新' : '○ 已暂停'}
                            </button>
                            <button
                              onClick={fetchServerLogs}
                              disabled={loadingServerLogs}
                              className="xa-action secondary"
                            >
                              ↻ 刷新
                            </button>
                            <button
                              onClick={clearServerLogs}
                              className="xa-action danger"
                            >
                              清空
                            </button>
                          </div>
                        </div>

                        {/* Log console */}
                        <div className="flex-1 min-h-[320px] rounded-lg border border-slate-800 bg-slate-950 p-3.5 font-mono text-xs leading-relaxed space-y-1 overflow-y-auto">
                          {serverLogs.length === 0 ? (
                            <div className="text-slate-500 text-center py-12">
                              当前筛选条件下暂无服务端日志（可尝试切换分类为「全部」或级别为「DEBUG 及以上」）。
                            </div>
                          ) : (
                            serverLogs.map((entry) => {
                              const ts = new Date(entry.ts_ms).toLocaleTimeString('zh-CN', {
                                hour12: false,
                              })
                              const lvlColor =
                                entry.level === 'ERROR'
                                  ? 'text-rose-400 bg-rose-950/70'
                                  : entry.level === 'WARN'
                                    ? 'text-amber-300 bg-amber-950/70'
                                    : entry.level === 'DEBUG'
                                      ? 'text-slate-400 bg-slate-900'
                                      : 'text-emerald-300 bg-emerald-950/60'
                              return (
                                <div key={entry.id} className="flex items-start gap-2 break-all">
                                  <span className="text-slate-500 shrink-0 select-none">{ts}</span>
                                  <span
                                    className={`shrink-0 text-[10px] px-1.5 py-0.5 rounded font-semibold select-none ${lvlColor}`}
                                  >
                                    {entry.level}
                                  </span>
                                  <span className="shrink-0 text-[10px] px-1.5 py-0.5 rounded bg-slate-900 text-accent-300 select-none">
                                    {entry.category}
                                  </span>
                                  <span className="text-slate-400 shrink-0 hidden sm:inline">
                                    {entry.target}:
                                  </span>
                                  <span className="text-slate-200">{entry.message}</span>
                                </div>
                              )
                            })
                          )}
                        </div>
                      </div>
                    ) : (
                      <div className="space-y-3">
                        <div className="flex justify-end">
                          <button
                            onClick={() => setActivities([])}
                            className="xa-action danger"
                          >
                            清空记录
                          </button>
                        </div>
                        {activities.length === 0 ? (
                          <div className="rounded-lg border-2 border-dashed border-slate-200 bg-white/70 p-12 text-center text-sm text-slate-500">
                            已连接实时事件流，等待小爱音箱上报语音指令、技能播报或状态变更...
                          </div>
                        ) : (
                          <div className="space-y-3">
                            {activities.map((a) => {
                              const style = EVENT_STYLES[a.type] ?? {
                                border: 'border-l-slate-400',
                                badge: 'bg-slate-100 text-slate-600',
                                label: a.type,
                              }
                              return (
                                <div
                                  key={a.id}
                                  className={`xa-card xa-fade-in rounded-lg bg-white border border-slate-200/70 border-l-4 ${style.border} px-4 sm:px-5 py-3.5 shadow-sm hover:border-slate-300 transition-all duration-200 flex flex-wrap sm:flex-nowrap items-center gap-2 sm:gap-3.5`}
                                >
                                  <span
                                    className={`text-[11px] px-2.5 py-1 rounded-full font-semibold shrink-0 ${style.badge}`}
                                  >
                                    {style.label}
                                  </span>
                                  <span className="text-sm font-medium text-slate-800 flex-1 min-w-0 break-words sm:truncate">
                                    {a.summary}
                                  </span>
                                  <span className="text-xs font-mono text-slate-400 shrink-0 ml-auto">{a.ts}</span>
                                </div>
                              )
                            })}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                )}
              </div>
            )}
          </main>

          {/* Docked Right-Hand Skill Side Panel (desktop: 40% default + draggable resize; mobile: full-screen) */}
          {drawerSkill && (
            <div
              onMouseDown={startPanelDrag}
              onDoubleClick={() => setPanelPct(40)}
              title="拖拽调整侧栏宽度（双击恢复 40%）"
              className={`hidden md:flex w-1.5 shrink-0 cursor-col-resize items-center justify-center group transition-colors ${isDraggingPanel ? 'bg-accent-500' : 'bg-slate-200/70 hover:bg-accent-400'
                }`}
            >
              <span className="w-0.5 h-8 rounded-full bg-slate-400/70 group-hover:bg-white" />
            </div>
          )}
          <aside
            style={drawerSkill ? ({ '--panel-w': `${panelPct}%` } as React.CSSProperties) : undefined}
            className={`xa-panel shrink-0 bg-white shadow-lg flex flex-col overflow-hidden ${isDraggingPanel ? '' : 'transition-all duration-300 ease-[cubic-bezier(0.22,1,0.36,1)]'
              } ${drawerSkill
                ? 'fixed inset-0 z-40 w-full h-[100dvh] md:static md:z-auto md:h-full md:w-[var(--panel-w)] opacity-100'
                : 'hidden md:flex md:w-0 opacity-0 pointer-events-none'
              }`}
          >
            {drawerSkill && (
              <>
                <div className="xa-toolbar xa-skill-toolbar">
                  <h3 className="xa-toolbar-title min-w-0" title={`拖拽左边缘可调宽 (${Math.round(panelPct)}%)`}>
                    <SkillIcon id={drawerSkill.id} name={drawerSkill.name} icon={drawerSkill.icon} size="sm" />
                    <span className="truncate">{drawerSkill.name}</span>
                  </h3>
                  <div className="flex items-center gap-1.5 shrink-0">
                    <button
                      onClick={() => setDrawerKey((k) => k + 1)}
                      className="xa-action secondary"
                    >
                      刷新
                    </button>
                    <button
                      onClick={() => setDrawerSkill(null)}
                      className="xa-action secondary"
                    >
                      收起
                    </button>
                  </div>
                </div>
                <SkillFrame
                  ref={iframeRef}
                  key={`${drawerSkill.id}-${drawerKey}`}
                  src={drawerSkill.ui_mount!}
                  title={drawerSkill.name}
                  onLoad={() => {
                    const resolved =
                      theme === 'system'
                        ? window.matchMedia('(prefers-color-scheme: dark)').matches
                          ? 'dark'
                          : 'light'
                        : theme
                    iframeRef.current?.contentWindow?.postMessage(
                      { type: 'xa:context', theme: resolved },
                      '*',
                    )
                  }}
                  className={`flex-1 w-full border-0 xa-skill-frame ${isDraggingPanel ? 'pointer-events-none' : ''}`}
                />
              </>
            )}
          </aside>
        </div>

        {/* Mobile Bottom Navigation Bar */}
        <nav className="xa-sidebar md:hidden fixed bottom-0 inset-x-0 z-30 border-t border-slate-200/90 bg-white/95 backdrop-blur-md px-2 pt-1.5 pb-[max(0.5rem,env(safe-area-inset-bottom))] grid grid-cols-4 gap-1">
          {[
            { key: 'devices' as const, label: '设备', count: onlineCount },
            { key: 'skills' as const, label: '技能', count: runningSkillsCount },
            { key: 'system' as const, label: '策略', count: undefined },
            { key: 'activity' as const, label: '事件流', count: activities.length || undefined },
          ].map((item) => {
            const active = tab === item.key
            return (
              <button
                key={item.key}
                onClick={() => navigate(item.key)}
                aria-current={active ? 'page' : undefined}
                className={`py-2 px-1 rounded-md text-xs font-semibold transition flex flex-col items-center justify-center gap-0.5 cursor-pointer ${active
                  ? 'xa-nav-active'
                  : 'text-slate-600'
                  }`}
              >
                <NavIcon name={item.key} />
                <span>{item.label}</span>
                {item.count !== undefined && (
                  <span className={`text-[10px] ${active ? 'text-slate-600' : 'text-slate-400'}`}>
                    {item.count}
                  </span>
                )}
              </button>
            )
          })}
        </nav>

        {/* Add Speaker Modal (One-Line Agent Deploy + Manual Bind) */}
        {/* Add Speaker Modal (Cloud Multi-Account & Local Auto-Scan/Deploy) */}
        {showAddModal && (() => {
          const scriptUrl = buildInstallScriptUrl()
          const curlCmd = `curl -fsSL "${scriptUrl}" | sh`
          const wgetCmd = `wget -qO- "${scriptUrl}" | sh`
          const isLocalhost = /^https?:\/\/(127\.0\.0\.1|localhost)(:|\/|$)/i.test(agentServerUrl.trim())
          const cloudAccounts = xiaomiCloud?.accounts ?? []
          const closeAddModal = () => {
            stopQrPolling()
            setQrSession(null)
            setQrStatusText('')
            setShowAddModal(false)
          }
          return (
            <Modal size="device" onDismiss={closeAddModal} onHostChange={setDialogHost}>
              <div className="xa-dialog-header">
                <div>
                  <h3 id="title-device" className="font-semibold text-base text-slate-900">添加音箱</h3>
                  <p className="text-xs text-slate-500 mt-0.5">
                    选择云端或本地方式将小爱音箱接入 xa-buddy
                  </p>
                </div>
              </div>

              <div className="xa-dialog-tabs">
                <div className="grid grid-cols-2 gap-1.5 bg-slate-100 p-1 rounded-md">
                  <button
                    onClick={() => setAddModalTab('cloud')}
                    aria-pressed={addModalTab === 'cloud'}
                    className="xa-option"
                  >
                    云端添加
                  </button>
                  <button
                    onClick={() => setAddModalTab('local')}
                    aria-pressed={addModalTab === 'local'}
                    className="xa-option"
                  >
                    本地添加
                  </button>
                </div>
              </div>

              <div className="xa-dialog-body space-y-4">
                {addModalTab === 'cloud' ? (
                  <>
                    {/* Primary area: bound Xiaomi accounts list & QR bind */}
                    <div className="rounded-lg border border-slate-200/80 bg-white p-4 space-y-3">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div className="flex items-center gap-2">
                          <span className="text-xs font-semibold text-slate-800">已绑定小米账号</span>
                          <span
                            className={`text-[11px] px-2 py-0.5 rounded-full font-semibold ${cloudAccounts.length > 0
                              ? 'bg-emerald-100 text-emerald-700'
                              : 'bg-slate-100 text-slate-500'
                              }`}
                          >
                            {cloudAccounts.length > 0
                              ? `${cloudAccounts.length} 个账号`
                              : '未绑定'}
                          </span>
                        </div>
                        <button
                          onClick={startXiaomiQrLogin}
                          disabled={startingQr}
                          className="xa-action"
                        >
                          {startingQr
                            ? '获取二维码中...'
                            : qrSession
                              ? '↻ 刷新二维码'
                              : cloudAccounts.length > 0
                                ? '+ 添加小米账号'
                                : '扫码绑定小米账号'}
                        </button>
                      </div>

                      {cloudAccounts.length > 0 ? (
                        <div className="space-y-2">
                          {cloudAccounts.map((acct) => {
                            const isSyncing =
                              syncingAccountId === acct.user_id || syncingAccountId === '__all__'
                            return (
                              <div
                                key={acct.user_id}
                                className="rounded-md border border-slate-200/70 bg-slate-50/70 px-3.5 py-2.5 space-y-1.5"
                              >
                                <div className="flex flex-wrap items-center justify-between gap-2">
                                  <div className="min-w-0">
                                    <div className="text-xs font-semibold text-slate-800 flex items-center gap-2">
                                      <span className="w-2 h-2 rounded-full bg-emerald-500 shrink-0" />
                                      <span>UID {acct.user_id}</span>
                                      <span className="text-[11px] font-normal text-slate-500">
                                        · {acct.cloud_devices_count} 台云端音箱
                                      </span>
                                    </div>
                                  </div>
                                  <div className="flex items-center gap-1.5">
                                    <button
                                      onClick={() => syncXiaomiCloud(acct.user_id)}
                                      disabled={isSyncing}
                                      className="xa-action secondary"
                                    >
                                      {isSyncing ? '同步中...' : '↻ 同步'}
                                    </button>
                                    <button
                                      onClick={() => unbindXiaomiCloud(acct.user_id)}
                                      className="xa-action danger"
                                    >
                                      解绑
                                    </button>
                                  </div>
                                </div>
                                {acct.last_error && (
                                  <div className="text-[11px] text-rose-600 bg-rose-50 border border-rose-200/60 rounded-lg px-2.5 py-1.5">
                                    同步异常：{acct.last_error}
                                  </div>
                                )}
                              </div>
                            )
                          })}
                        </div>
                      ) : (
                        !qrSession && (
                          <div className="rounded-md border border-dashed border-slate-200 bg-slate-50/60 px-4 py-5 text-center text-xs text-slate-500">
                            暂未绑定小米账号，点击右上角「扫码绑定小米账号」即可同步账号下的小爱音箱。
                          </div>
                        )
                      )}

                      {qrSession && (
                        <div className="rounded-lg bg-slate-50 border border-slate-200/80 p-4 flex flex-col sm:flex-row items-center gap-4">
                          <div className="bg-white p-2 rounded-lg border border-slate-200 shadow-xs shrink-0">
                            <img
                              src={qrSession.qr_url}
                              alt="小米账号登录二维码"
                              referrerPolicy="no-referrer"
                              className="w-40 h-40 object-contain"
                            />
                          </div>
                          <div className="space-y-2 text-center sm:text-left">
                            <div className="text-sm font-semibold text-slate-800">使用小米手机扫码授权</div>
                            <p className="text-xs text-slate-600 leading-relaxed">{qrStatusText}</p>
                            <div className="flex flex-wrap items-center justify-center sm:justify-start gap-2 pt-1">
                              <button
                                onClick={startXiaomiQrLogin}
                                disabled={startingQr}
                                className="xa-action secondary"
                              >
                                刷新二维码
                              </button>
                              <button
                                onClick={() => {
                                  stopQrPolling()
                                  setQrSession(null)
                                  setQrStatusText('')
                                }}
                                className="xa-action secondary"
                              >
                                取消
                              </button>
                            </div>
                          </div>
                        </div>
                      )}
                    </div>

                    {/* Cloud Mode Explanation */}
                    <div className="rounded-lg border border-accent-100 bg-accent-50/50 px-4 py-3.5 space-y-1.5">
                      <div className="flex items-center gap-2">
                        <span className="text-xs font-semibold text-accent-950">云端添加说明</span>
                        <span className="text-[11px] px-2 py-0.5 rounded-full bg-accent-100 text-accent-700 font-semibold">
                          免 SSH · 绑定小米账号
                        </span>
                      </div>
                      <p className="text-xs text-slate-600 leading-relaxed">
                        扫码绑定小米账号后，将自动同步账号下的原厂小爱音箱，支持同时绑定多个小米账号。无需刷机或开启 SSH，即绑即用；通过小米云端接口通信，适合快速体验与基础播报控制。
                      </p>
                    </div>
                  </>
                ) : (
                  <>
                    {/* Primary area: waiting for reverse-connected speakers */}
                    {(() => {
                      const onlineReverseDevices = devices.filter(
                        (d) => d.mode === 'enhanced_reverse' && d.online,
                      )
                      return (
                        <div className="rounded-lg border border-sky-200/80 bg-slate-50 p-4 space-y-3">
                          <div className="flex items-center gap-2">
                            <span className="w-2.5 h-2.5 rounded-full bg-sky-500 animate-ping" />
                            <span className="text-xs font-semibold text-slate-800">
                              正在等待音箱接入...
                            </span>
                          </div>

                          {onlineReverseDevices.length > 0 ? (
                            <div className="space-y-2">
                              {onlineReverseDevices.map((d) => (
                                <div
                                  key={d.device_id}
                                  className="flex items-center justify-between gap-3 p-3 rounded-md bg-white border border-emerald-200/80 shadow-xs"
                                >
                                  <div className="min-w-0">
                                    <div className="font-semibold text-xs text-slate-900 flex items-center gap-1.5 flex-wrap">
                                      <span className="w-2 h-2 rounded-full bg-emerald-500 shrink-0" />
                                      <span className="truncate">{d.name || d.device_id}</span>
                                      {d.model && (
                                        <span className="text-[11px] px-2 py-0.5 rounded-full bg-slate-100 text-slate-700 font-medium">
                                          {d.model}
                                        </span>
                                      )}
                                    </div>
                                    <div className="text-[11px] text-slate-500 mt-0.5 font-mono truncate">
                                      反向回连 · ID: {d.device_id}
                                    </div>
                                  </div>
                                  <span className="px-2.5 py-1 rounded-lg bg-emerald-50 text-emerald-700 text-[11px] font-semibold shrink-0">
                                    已接入
                                  </span>
                                </div>
                              ))}
                            </div>
                          ) : (
                            <div className="rounded-md bg-white/80 border border-sky-100/80 px-3.5 py-3 text-xs text-slate-500">
                              在下方复制命令并在音箱 SSH 中执行，完成后音箱将自动接入并出现在设备列表中。
                            </div>
                          )}
                        </div>
                      )
                    })()}

                    {/* Local Mode Explanation + Flash Tutorial Link */}
                    <div className="rounded-lg border border-slate-200/80 bg-slate-50/70 px-4 py-3.5 space-y-1.5">
                      <div className="flex items-center gap-2">
                        <span className="text-xs font-semibold text-slate-800">本地添加说明</span>
                        <span className="text-[11px] px-2 py-0.5 rounded-full bg-slate-200/80 text-slate-700 font-semibold">
                          需 SSH · 反向回连 / 局域网直连
                        </span>
                      </div>
                      <p className="text-xs text-slate-600 leading-relaxed">
                        在已开启 SSH 的音箱上执行一行安装命令，部署 <code className="px-1 py-0.5 rounded bg-slate-200/70 text-[11px] font-mono">xa-agent</code> 后将自动通过反向 WebSocket 回连到本服务（兼容 Docker 容器部署与跨网段/域名访问），支持进程级指令劫持、本地音频流与完整增强能力。尚未开启 SSH？可参考{' '}
                        <a
                          href="https://github.com/idootop/open-xiaoai/blob/main/docs/flash.md"
                          target="_blank"
                          rel="noopener noreferrer"
                          className="text-accent-600 hover:text-accent-700 font-semibold underline underline-offset-2"
                        >
                          刷机与开启 SSH 教程 ↗
                        </a>
                        。
                      </p>
                    </div>

                    <div className="space-y-1.5">
                      <div className="flex items-center justify-between gap-2">
                        <label className="block text-xs font-semibold text-slate-700">
                          xa-server 访问地址（局域网 IP 或域名）
                        </label>
                        {devices.some((d) => d.mode !== 'cloud' && d.online) && (
                          <button
                            onClick={migrateOnlineAgentsServerUrl}
                            disabled={migratingServerUrl || isLocalhost}
                            title="服务从 IP 切换为域名或更换地址后，一键推送新地址到所有在线音箱并自动重连"
                            className="xa-action secondary"
                          >
                            {migratingServerUrl ? '推送中...' : '⇄ 推送新地址到在线音箱'}
                          </button>
                        )}
                      </div>
                      <input
                        value={agentServerUrl}
                        onChange={(e) => setAgentServerUrl(e.target.value)}
                        placeholder="如 http://192.168.1.10:37890 或 https://xa.example.com"
                        className="w-full font-mono"
                      />
                      {isLocalhost && (
                        <p className="text-[11px] text-amber-600">
                          当前为 localhost 地址，音箱无法直接访问，请替换为本机局域网 IP 或可访问域名（如 http://192.168.x.x:37890）。
                        </p>
                      )}
                    </div>

                    <div className="space-y-2">
                      <div className="flex items-center justify-between">
                        <label className="text-xs font-semibold text-slate-700">
                          在音箱 SSH 终端中执行以下命令
                        </label>
                        <div className="flex items-center gap-1.5">
                          <button
                            onClick={() => copyCommand(wgetCmd, 'wget 安装命令')}
                            className="xa-action secondary"
                          >
                            复制 wget 版
                          </button>
                          <button
                            onClick={() => copyCommand(curlCmd, '安装命令')}
                            className="xa-action"
                          >
                            复制命令
                          </button>
                        </div>
                      </div>
                      <pre className="p-3.5 rounded-lg bg-slate-900 text-emerald-300 text-xs font-mono whitespace-pre-wrap break-all select-all leading-relaxed">
                        {curlCmd}
                      </pre>
                      <p className="text-[11px] text-slate-500">
                        命令执行完成后，音箱会自动反向连接上线并出现在设备列表中；若处于同局域网且为旧版 Agent，也会在上方自动扫描区出现，点击「添加」即可。后续若服务从 IP 改为域名，填写新地址后点击「⇄ 推送新地址到在线音箱」即可平滑迁移。
                      </p>
                    </div>
                  </>
                )}
              </div>

              <div className="xa-dialog-footer">
                <button
                  onClick={closeAddModal}
                  className="xa-action secondary"
                >
                  关闭
                </button>
              </div>
            </Modal>
          )
        })()}

        {/* Skill Config & Editable Triggers Modal */}
        {editingSkill && (
          <Modal size="config" onDismiss={() => setEditingSkill(null)} onHostChange={setDialogHost}>
            <div className="xa-dialog-header">
              <div>
                <h3 id="title-config" className="font-semibold text-base text-slate-900">
                  配置与触发词：{editingSkill.name}
                </h3>
                <p className="text-xs text-slate-500 mt-0.5">{editingSkill.description}</p>
              </div>
              {(editingSkill.config_schema || !editingSkill.ui_mount) && (
                <div className="flex rounded-md bg-slate-200/70 p-1 text-xs shrink-0">
                  <button
                    type="button"
                    onClick={() => switchConfigMode('form')}
                    aria-pressed={configMode === 'form'}
                    className="xa-option"
                  >
                    可视化表单
                  </button>
                  <button
                    type="button"
                    onClick={() => switchConfigMode('json')}
                    aria-pressed={configMode === 'json'}
                    className="xa-option"
                  >
                    高级 JSON
                  </button>
                </div>
              )}
            </div>

            <div className="xa-dialog-body space-y-5">
              {/* Editable Voice Trigger Rules Card */}
              <div className="rounded-lg bg-accent-50/60 border border-accent-100 p-4 space-y-3">
                <div className="flex items-center justify-between">
                  <div>
                    <div className="text-sm font-semibold text-accent-950">自定义语音触发规则</div>
                    <div className="text-xs text-accent-700">
                      可自由增删监听关键词与正则，保存后立即热生效并持久化
                    </div>
                  </div>
                  {editingSkill.triggers_customized && (
                    <button
                      type="button"
                      onClick={resetSkillTriggers}
                      className="xa-action secondary"
                    >
                      恢复默认
                    </button>
                  )}
                </div>

                <div className="space-y-3">
                  <div>
                    <label className="block text-xs font-semibold text-slate-700 mb-1">
                      匹配优先级（数值越高越优先）
                    </label>
                    <input
                      type="number"
                      value={triggerPriority}
                      onChange={(e) => setTriggerPriority(Number(e.target.value))}
                      className="w-full"
                    />
                  </div>
                  <div>
                    <label className="block text-xs font-semibold text-slate-700 mb-1">
                      监听关键词（中/英文逗号分隔）
                    </label>
                    <input
                      type="text"
                      value={triggerKeywordsText}
                      onChange={(e) => setTriggerKeywordsText(e.target.value)}
                      placeholder="例如：播放歌曲, 下一首, 切歌"
                      className="w-full"
                    />
                  </div>
                </div>

                {parsedPreviewKeywords.length > 0 && (
                  <div className="flex flex-wrap gap-1.5">
                    {parsedPreviewKeywords.map((kw, i) => (
                      <span
                        key={`${kw}-${i}`}
                        className="text-[11px] px-2.5 py-0.5 rounded-full bg-white text-accent-700 border border-accent-200/70 font-medium"
                      >
                        {kw}
                      </span>
                    ))}
                  </div>
                )}

                <div>
                  <label className="block text-xs font-semibold text-slate-700 mb-1">
                    正则触发规则（每行一条，可选）
                  </label>
                  <textarea
                    value={triggerRegexText}
                    onChange={(e) => setTriggerRegexText(e.target.value)}
                    rows={2}
                    placeholder="^(请)?(帮我)?(播放)(.+)$"
                    className="w-full font-mono"
                  />
                </div>

                <div>
                  <label className="block text-xs font-semibold text-slate-700 mb-1">
                    专属唤醒词（中/英文逗号分隔，可选 · 仅 xa-voice 模式直达本技能）
                  </label>
                  <input
                    type="text"
                    value={triggerWakeWordsText}
                    onChange={(e) => setTriggerWakeWordsText(e.target.value)}
                    placeholder="例如：豆包同学, 点歌助手"
                    className="w-full"
                  />
                </div>
              </div>

              {/* Skill Business Config (hidden when migrated to standalone panel) */}
              {!editingSkill.config_schema && editingSkill.ui_mount ? (
                <div className="rounded-lg bg-slate-50 border border-slate-200/80 p-4 flex flex-wrap items-center justify-between gap-3">
                  <div>
                    <div className="text-xs font-semibold text-slate-700">
                      功能与参数配置已整合至独立展示面板
                    </div>
                    <div className="text-[11px] text-slate-500 mt-0.5">
                      本弹窗仅管理自定义语音触发规则，其余配置请前往左侧「展示面板」操作
                    </div>
                  </div>
                  {editingSkill.enabled && editingSkill.status === 'running' && (
                    <button
                      type="button"
                      onClick={() => {
                        const sid = editingSkill.id
                        setEditingSkill(null)
                        navigate(`panel:${sid}`)
                      }}
                      className="xa-action secondary shrink-0"
                    >
                      打开「{editingSkill.name}」面板 →
                    </button>
                  )}
                </div>
              ) : configMode === 'form' && editingSkill.config_schema ? (
                <SchemaForm
                  schema={editingSkill.config_schema as JsonSchemaProperty}
                  value={configObj}
                  onChange={(next) => {
                    setConfigObj(next)
                    setConfigText(JSON.stringify(next, null, 2))
                  }}
                  devices={devices}
                />
              ) : (
                <textarea
                  value={configText}
                  onChange={(e) => setConfigText(e.target.value)}
                  rows={14}
                  className="w-full font-mono"
                />
              )}
            </div>

            <div className="xa-dialog-footer">
              <button
                onClick={() => setEditingSkill(null)}
                className="xa-action secondary"
              >
                取消
              </button>
              <button
                onClick={saveSkillConfig}
                disabled={savingConfig}
                className="xa-action"
              >
                {savingConfig ? '保存中…' : '保存并热生效'}
              </button>
            </div>
          </Modal>
        )}

        {/* Add Custom Skill Modal (Single-page 3-section layout) */}
        {showAddSkillModal && (() => {
          const customDir = skillPathsMeta?.custom_skills_dir || 'data/custom-skills'
          const localGuideUrl = `${import.meta.env.BASE_URL}skill-dev-guide.html`
          const serverOrigin = window.location.origin
          const deployCurlSnippet = `# 1. 查询服务端运行平台与推荐编译目标（os / arch / libc / rust_target）
curl -s ${serverOrigin}/api/v1/skills/deploy/info

# 2. 首次部署 .zip 技能包（自动解压、校验架构并热启动）
curl -X POST ${serverOrigin}/api/v1/skills/deploy \\
  -H "Content-Type: application/zip" \\
  --data-binary @gua-skill.zip

# 3. 迭代更新：直接替换单个可执行二进制并热重启
curl -X PUT ${serverOrigin}/api/v1/skills/gua-skill/binary \\
  -H "Content-Type: application/octet-stream" \\
  --data-binary @gua-skill/bin/gua-skill`

          const dockerMountSnippet = `-v ./my-skills:/app/data/custom-skills`
          return (
            <Modal size="install" onDismiss={() => setShowAddSkillModal(false)} onHostChange={setDialogHost}>
              <div className="xa-dialog-header">
                <div>
                  <h3 id="title-install" className="font-semibold text-base text-slate-900">添加自定义技能</h3>
                  <p className="text-xs text-slate-500 mt-0.5">
                  </p>
                </div>
              </div>

              <div className="xa-dialog-body space-y-5">
                {/* Section 1: 简单介绍 */}
                <section className="rounded-lg border border-slate-200/80 bg-slate-50/70 p-4 space-y-2.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <span className="w-5 h-5 rounded-full bg-accent-600 text-white text-[11px] font-semibold flex items-center justify-center">
                        1
                      </span>
                      <h4 className="text-xs font-semibold text-slate-900">简单介绍</h4>
                    </div>
                    <a
                      href={localGuideUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="xa-action inline-flex items-center"
                    >
                      查看完整开发指南 ↗
                    </a>
                  </div>
                  <p className="text-xs text-slate-600 leading-relaxed">
                    每个自定义技能是一个独立子进程（支持 Rust / Go / C / C++ 等编译为原生二进制），包含 <code className="px-1 py-0.5 rounded bg-slate-200/70 font-mono text-[11px]">skill.toml</code> 与可执行入口，监听 <code className="px-1 py-0.5 rounded bg-slate-200/70 font-mono text-[11px]">XA_SKILL_LISTEN_ADDR</code> 并提供 <code className="px-1 py-0.5 rounded bg-slate-200/70 font-mono text-[11px]">/health</code> 与 <code className="px-1 py-0.5 rounded bg-slate-200/70 font-mono text-[11px]">/invoke/voice</code> 即可接入。本地直接运行按当前系统编译即可，仅使用官方 Alpine Docker 镜像时需编译为 Linux musl 二进制。
                  </p>
                </section>

                {/* Section 2: 上传部署 */}
                <section className="rounded-lg border border-slate-200/80 bg-white p-4 space-y-3.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <span className="w-5 h-5 rounded-full bg-emerald-600 text-white text-[11px] font-semibold flex items-center justify-center">
                        2
                      </span>
                      <h4 className="text-xs font-semibold text-slate-900">上传部署</h4>
                    </div>
                    <button
                      onClick={rescanMountedSkills}
                      disabled={rescanningSkills}
                      className="xa-action secondary"
                    >
                      {rescanningSkills ? '扫描中...' : '↻ 重新扫描目录'}
                    </button>
                  </div>

                  <label
                    onDragEnter={(e) => {
                      e.preventDefault()
                      e.stopPropagation()
                      if (!uploadingSkillZip) setDraggingSkillZip(true)
                    }}
                    onDragOver={(e) => {
                      e.preventDefault()
                      e.stopPropagation()
                      if (!uploadingSkillZip && !draggingSkillZip) setDraggingSkillZip(true)
                    }}
                    onDragLeave={(e) => {
                      e.preventDefault()
                      e.stopPropagation()
                      if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                        setDraggingSkillZip(false)
                      }
                    }}
                    onDrop={async (e) => {
                      e.preventDefault()
                      e.stopPropagation()
                      setDraggingSkillZip(false)
                      if (uploadingSkillZip) return
                      const f = e.dataTransfer.files?.[0]
                      if (f) await uploadSkillZip(f)
                    }}
                    className={`flex flex-col items-center justify-center gap-1.5 rounded-lg border-2 border-dashed px-4 py-5 text-center transition cursor-pointer ${
                      uploadingSkillZip
                        ? 'opacity-60 cursor-not-allowed border-slate-300 bg-slate-50/70'
                        : draggingSkillZip
                          ? 'border-accent-500 bg-accent-50 text-accent-700'
                          : 'border-slate-300 bg-slate-50/70 hover:border-accent-500 hover:bg-accent-50/50'
                    }`}
                  >
                    <input
                      type="file"
                      accept=".zip"
                      disabled={uploadingSkillZip}
                      className="sr-only"
                      onChange={async (e) => {
                        const f = e.target.files?.[0]
                        if (f) await uploadSkillZip(f)
                        e.target.value = ''
                      }}
                    />
                    <span className="text-xs font-semibold text-slate-800">
                      {uploadingSkillZip
                        ? '正在上传并热安装技能包...'
                        : draggingSkillZip
                          ? '松开鼠标即可上传安装 .zip 技能包'
                          : '将 .zip 技能包拖拽到此处，或点击选择文件'}
                    </span>
                    <span className="text-[11px] text-slate-500">
                      支持包含 skill.toml 与可执行文件的 .zip 压缩包，上传后自动解压并热启动
                    </span>
                  </label>

                  <div className="space-y-2 text-xs text-slate-600">
                    <div className="flex items-center justify-between gap-2 rounded-md bg-slate-50 border border-slate-200 px-3 py-2">
                      <div className="min-w-0">
                        <span className="text-[11px] text-slate-400 mr-2">自定义技能目录</span>
                        <code className="text-xs font-mono text-slate-800 break-all">{customDir}</code>
                      </div>
                      <button
                        onClick={() => copyCommand(customDir, '自定义技能目录路径')}
                        className="xa-action secondary shrink-0"
                      >
                        复制
                      </button>
                    </div>
                    <p className="text-[11px] text-slate-500 leading-relaxed">
                      也可直接将技能目录放入 <code className="font-mono">{customDir}</code>（Docker 挂载 <code className="px-1 py-0.5 rounded bg-slate-100 font-mono text-slate-700">{dockerMountSnippet}</code>），再点击「重新扫描目录」热加载；同 ID 自定义技能优先于内置版本。
                    </p>
                  </div>
                </section>

                {/* Section 3: 接口部署 */}
                <section className="rounded-lg border border-slate-200/80 bg-slate-50/70 p-4 space-y-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <span className="w-5 h-5 rounded-full bg-sky-600 text-white text-[11px] font-semibold flex items-center justify-center">
                        3
                      </span>
                      <h4 className="text-xs font-semibold text-slate-900">接口部署</h4>
                    </div>
                    <button
                      onClick={() => copyCommand(deployCurlSnippet, 'HTTP 部署命令')}
                      className="xa-action secondary"
                    >
                      复制部署命令
                    </button>
                  </div>

                  <p className="text-xs text-slate-600 leading-relaxed">
                    适合本地脚本、CI 或 AI Agent 自动化发布：先查询服务端目标平台（自动识别当前系统及是否为 Alpine/musl），再直接上传 <code className="px-1 py-0.5 rounded bg-slate-200/70 font-mono text-[11px]">.zip</code> 或替换单个可执行二进制并热重启。
                  </p>

                  <pre className="p-3.5 rounded-md bg-slate-900 text-slate-100 text-[11px] font-mono whitespace-pre-wrap leading-relaxed select-all">
                    {deployCurlSnippet}
                  </pre>
                </section>
              </div>

              <div className="xa-dialog-footer">
                <button
                  onClick={() => setShowAddSkillModal(false)}
                  className="xa-action secondary"
                >
                  关闭
                </button>
              </div>
            </Modal>
          )
        })()}

        {/* Live Skill Logs Modal */}
        {logModalSkill && (
          <Modal size="logs" onDismiss={() => setLogModalSkill(null)} onHostChange={setDialogHost}>
            <div className="xa-dialog-header">
              <div className="min-w-0">
                <div className="flex items-center gap-2">
                  <h3 id="title-logs" className="font-semibold text-base text-slate-900 truncate">
                    技能日志：{logModalSkill.name}
                  </h3>
                  <span className="text-[11px] font-mono px-2 py-0.5 rounded-full bg-slate-200/80 text-slate-700">
                    {logModalSkill.id}
                  </span>
                </div>
                <p className="text-xs text-slate-500 mt-0.5">
                  实时捕获该技能子进程的 stdout / stderr 与生命周期事件（保留最近 500 行）
                </p>
              </div>
            </div>
            <div className="xa-log-actions">
              <button
                onClick={() => setSkillLogsAutoRefresh((v) => !v)}
                aria-pressed={skillLogsAutoRefresh}
                className="xa-action secondary xa-toggle"
              >
                {skillLogsAutoRefresh ? '● 自动刷新中' : '○ 已暂停刷新'}
              </button>
              <button
                onClick={() => fetchSkillLogs(logModalSkill.id)}
                disabled={loadingSkillLogs}
                className="xa-action secondary"
              >
                ↻ 刷新
              </button>
              <button
                onClick={() => restartSkill(logModalSkill)}
                disabled={restartingSkillId === logModalSkill.id}
                className="xa-action secondary"
              >
                {restartingSkillId === logModalSkill.id ? '重启中...' : '重启技能'}
              </button>
              <button
                onClick={() =>
                  copyCommand(
                    skillLogs
                      .map(
                        (e) =>
                          `[${new Date(e.ts_ms).toLocaleTimeString('zh-CN', { hour12: false })}] [${e.stream}] ${e.line}`,
                      )
                      .join('\n'),
                    '技能日志',
                  )
                }
                className="xa-action secondary"
              >
                复制
              </button>
              <button
                onClick={() => clearSkillLogs(logModalSkill.id)}
                className="xa-action danger"
              >
                清空
              </button>
            </div>

            <div className="px-4 py-2.5 border-b border-slate-100 bg-white flex flex-wrap items-center gap-2 shrink-0">
              {(['all', 'stdout', 'stderr', 'system'] as const).map((st) => (
                <button
                  key={st}
                  onClick={() => setSkillLogStream(st)}
                  aria-pressed={skillLogStream === st}
                  className="xa-option xa-filter"
                >
                  {st === 'all' ? '全部' : st}
                </button>
              ))}
              <input
                type="text"
                value={skillLogQuery}
                onChange={(e) => setSkillLogQuery(e.target.value)}
                placeholder="筛选技能日志关键词..."
                className="flex-1 min-w-[160px]"
              />
            </div>

            <div className="p-4 bg-slate-950 flex-1 overflow-y-auto font-mono text-xs leading-relaxed space-y-1 min-h-0">
              {(() => {
                const q = skillLogQuery.trim().toLowerCase()
                const filtered = skillLogs.filter((e) => {
                  if (skillLogStream !== 'all' && e.stream !== skillLogStream) return false
                  if (q && !e.line.toLowerCase().includes(q)) return false
                  return true
                })
                if (filtered.length === 0) {
                  return (
                    <div className="text-slate-500 text-center py-12">
                      {skillLogs.length === 0
                        ? '暂无日志输出。触发该技能语音指令或点击上方「重启技能」即可在此查看实时输出。'
                        : '当前筛选条件下无匹配日志。'}
                    </div>
                  )
                }
                return filtered.map((entry, idx) => {
                  const ts = new Date(entry.ts_ms).toLocaleTimeString('zh-CN', { hour12: false })
                  const color =
                    entry.stream === 'stderr'
                      ? 'text-rose-400'
                      : entry.stream === 'system'
                        ? 'text-sky-400'
                        : 'text-slate-200'
                  return (
                    <div key={`${entry.ts_ms}-${idx}`} className="flex gap-2 break-all">
                      <span className="text-slate-500 shrink-0 select-none">{ts}</span>
                      <span
                        className={`shrink-0 uppercase text-[10px] px-1.5 py-0.5 rounded bg-slate-900 select-none ${color}`}
                      >
                        {entry.stream}
                      </span>
                      <span className={color}>{entry.line}</span>
                    </div>
                  )
                })
              })()}
            </div>
            <div className="xa-dialog-footer">
              <button className="xa-action secondary" onClick={() => setLogModalSkill(null)}>关闭</button>
            </div>
          </Modal>
        )}
      </div>
    </div>
  )
}
