import { devicePlayback } from './devicePlayback'
import { voiceEngineApplicability } from './voiceEngineApplicability'
import { useUpdates, UpdateSettings, UpdateDialog } from './Updates'
import Notice from './Notice'
import { RuntimeLogs } from './RuntimeLogs'
import { createPortal } from 'react-dom'
import Modal from './Modal'
import SkillPermissions, { PermissionButton, PermissionStatus, missingPermissions } from './SkillPermissions'
import NavIcon from './PanelIcon'
import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import SkillFrame from './SkillFrame'
import SchemaForm, { type JsonSchemaProperty } from './SchemaForm'
import { SchemeDiagram } from './SchemeDiagram'
import SpeakerArt, { getSpeakerProductName } from './SpeakerArt'
import type {
  ActivityEntry,
  DeviceSummary,
  DndPolicy,
  HttpApiConfig,
  InputProviderDesc,
  QrStartResponse,
  QueueSnapshot,
  RemoteCatalogSkill,
  RemoteSourceCatalog,
  ServerLogEntry,
  SkillPathsMeta,
  SkillSummary,
  ServerSettings,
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

const activityLabels: Record<string, string> = {
  processing: '正在处理', answering: '正在回答', awaiting_follow_up: '等待你继续说话', announcing: '正在播报',
}
const capNames: Record<string, string> = {
  native_tts: '文字播报', media_url: '网络音频', pcm_stream: '实时音频', send_udp: '局域网发包', reopen_mic: '免唤醒连续对话',
}

const THEMES: { id: ThemeMode; label: string; icon: string }[] = [
  { id: 'light', label: '浅色', icon: '☀' },
  { id: 'dark', label: '暗色', icon: '☾' },
  { id: 'system', label: '系统', icon: '◐' },
]

const EVENT_STYLES: Record<string, { border: string; badge: string; label: string }> = {
  voice_received: {
    border: 'border-l-violet-500',
    badge: 'bg-violet-100 text-violet-700',
    label: '语音指令',
  },
  voice_activity: {
    border: 'border-l-indigo-500',
    badge: 'bg-indigo-100 text-indigo-700',
    label: '本轮结果',
  },
  mic_opened: {
    border: 'border-l-teal-500',
    badge: 'bg-teal-100 text-teal-700',
    label: '重新开麦',
  },
  playback_status: {
    border: 'border-l-sky-500',
    badge: 'bg-sky-100 text-sky-700',
    label: '播放状态',
  },
  device_online: {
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
    label: '语音输入方式',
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
  size?: 'xs' | 'sm' | 'md'
  muted?: boolean
}) {
  const compact = size === 'xs'
  if (isImageIcon(icon)) {
    return (
      <div
        className={`${compact ? 'w-[22px] h-[22px] rounded' : size === 'sm' ? 'w-8 h-8 rounded-md text-xs' : 'w-11 h-11 rounded-lg text-sm'} ${muted ? 'opacity-85' : ''} overflow-hidden ${compact ? '' : 'bg-slate-100 border border-slate-200/80 shadow-xs'} flex items-center justify-center shrink-0`}
      >
        <img src={icon!} alt={name} className="w-full h-full object-cover" />
      </div>
    )
  }
  const symbol = icon?.trim()
  if (compact) {
    return (
      <span className={`w-[22px] h-[22px] inline-flex items-center justify-center shrink-0 text-xl leading-none ${muted ? 'opacity-80' : ''}`}>
        {symbol || id.slice(0, 2).toUpperCase()}
      </span>
    )
  }
  const dim = size === 'sm' ? 'w-8 h-8 rounded-md text-xs' : 'w-11 h-11 rounded-lg text-sm'
  const symbolSize = size === 'sm' ? 'text-base' : 'text-xl'
  return (
    <div
      className={`${dim} bg-slate-100 border border-slate-200 text-slate-600 ${muted ? 'opacity-80' : ''} flex items-center justify-center font-semibold shrink-0`}
    >
      {symbol ? (
        <span className={`${symbolSize} leading-none`}>{symbol}</span>
      ) : (
        <span className={symbolSize}>{id.slice(0, 2).toUpperCase()}</span>
      )}
    </div>
  )
}

function formatBytes(bytes?: number | null): string | null {
  if (bytes == null || bytes <= 0) return null
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
}

function RuntimeBadge({ runtime }: { runtime?: string | null }) {
  if (runtime !== 'python') return null
  return <span className="text-[11px] px-2 py-0.5 rounded-full bg-accent-50 text-accent-700 font-medium">需要 Python</span>
}

function RuntimeHint({ message }: { message?: string | null }) {
  if (!message) return null
  return <p className="text-xs leading-relaxed mt-2 p-2 rounded-lg bg-amber-50 text-amber-800 dark:bg-amber-950/50 dark:text-amber-200 break-words">{message}</p>
}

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
  const [devicesLoaded, setDevicesLoaded] = useState(false)
  const voiceEngineDevices = voiceEngineApplicability(devices)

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
  const [switchingVoiceDeviceId, setSwitchingVoiceDeviceId] = useState<string | null>(null)
  const [switchingModeDeviceId, setSwitchingModeDeviceId] = useState<string | null>(null)
  const [showHiddenDevices, setShowHiddenDevices] = useState(false)
  const [xiaomiCloud, setXiaomiCloud] = useState<XiaomiCloudStatus | null>(null)
  const [qrSession, setQrSession] = useState<QrStartResponse | null>(null)
  const [qrStatusText, setQrStatusText] = useState<string>('')
  const [startingQr, setStartingQr] = useState(false)
  const [syncingAccountId, setSyncingAccountId] = useState<string | null>(null)
  const qrPollTimerRef = useRef<number | null>(null)
  const [ttsInputs, setTtsInputs] = useState<Record<string, string>>({})
  const [volumeDrafts, setVolumeDrafts] = useState<Record<string, number>>({})
  const [volumeBusyId, setVolumeBusyId] = useState<string | null>(null)
  const [playbackBusy, setPlaybackBusy] = useState<Record<string, boolean>>({})
  const devicesRequestRef = useRef(0)

  const [skillView, setSkillView] = useState<'installed' | 'registry'>('installed')
  // Keep the previous collapse preference for locally disabled skills.
  const [disabledOpen, setDisabledOpen] = useState<boolean>(() => {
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
  const [skillLogs, setSkillLogs] = useState<ServerLogEntry[]>([])
  const [skillLogsAutoRefresh, setSkillLogsAutoRefresh] = useState(true)
  const [loadingSkillLogs, setLoadingSkillLogs] = useState(false)
  const [skillLogStream, setSkillLogStream] = useState<'all' | 'stdout' | 'stderr' | 'system'>('all')
  const [skillLogQuery, setSkillLogQuery] = useState('')

  const [activityView, setActivityView] = useState<'dialogs' | 'server_logs' | 'events'>('dialogs')

  // Official skill registry catalog
  const [remoteSources, setRemoteSources] = useState<RemoteSourceCatalog[]>([])
  const [registryHostPlatform, setRegistryHostPlatform] = useState<string>('')
  const [loadingCatalog, setLoadingCatalog] = useState(false)
  const catalogRequestRef = useRef(0)
  const remoteSourcesRef = useRef<RemoteSourceCatalog[]>([])
  remoteSourcesRef.current = remoteSources
  const [installingUrl, setInstallingUrl] = useState<string | null>(null)
  const [deletingSkill, setDeletingSkill] = useState<SkillSummary | null>(null)
  const [deletingSkillBusy, setDeletingSkillBusy] = useState(false)

  useEffect(() => {
    localStorage.setItem('xa-skill-catalog-open', disabledOpen ? '1' : '0')
  }, [disabledOpen])

  // Skill config & trigger editor modal state
  const [permissionSkill, setPermissionSkill] = useState<SkillSummary | null>(null)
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
    url: 'ws://xa-voice:37900/ws',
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
  const [serverSettings, setServerSettings] = useState<ServerSettings>({ speaker_server_url: '' })
  const speakerServerUrl = serverSettings.speaker_server_url ?? ''
  const agentServerUrl = speakerServerUrl.trim() || window.location.origin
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
    const request = ++devicesRequestRef.current
    const res = await fetch('/api/v1/devices')
    if (res.ok) {
      const list = await res.json()
      if (request === devicesRequestRef.current) {
        setDevices(list)
        setDevicesLoaded(true)
      }
    }
  }, [])

  // Media ownership may change without a hardware playback-status transition.
  useEffect(() => {
    if (tab !== 'devices' && tab !== 'system') return
    const refresh = () => { void loadDevices().catch(() => { }) }
    refresh()
    if (tab !== 'devices') return
    const timer = window.setInterval(refresh, 2000)
    return () => window.clearInterval(timer)
  }, [tab, loadDevices])

  const loadSkills = useCallback(async () => {
    const res = await fetch('/api/v1/skills')
    if (res.ok) setSkills(await res.json())
  }, [])

  const loadSystem = useCallback(async () => {
    const [dRes, qRes, vRes, hRes, sRes] = await Promise.all([
      fetch('/api/v1/system/dnd'),
      fetch('/api/v1/system/queue'),
      fetch('/api/v1/system/voice-engine'),
      fetch('/api/v1/system/http-api'),
      fetch('/api/v1/system/server'),
    ])
    if (dRes.ok) setDnd(await dRes.json())
    if (qRes.ok) setQueue(await qRes.json())
    if (hRes.ok) setHttpApi(await hRes.json())
    if (sRes.ok) {
      const data = (await sRes.json()) as Partial<ServerSettings>
      setServerSettings({ speaker_server_url: typeof data.speaker_server_url === 'string' ? data.speaker_server_url : '' })
    }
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

  const updates = useUpdates(showToast)
  const { reload: reloadUpdates } = updates
  const loadRemoteCatalog = useCallback(async (refresh = false, silent = false): Promise<boolean> => {
    const request = ++catalogRequestRef.current
    if (!silent) setLoadingCatalog(true)
    let ok = false
    try {
      const res = await fetch('/api/v1/skill-sources/catalog' + (refresh ? '?refresh=true' : ''))
      if (res.ok) {
        const data = await res.json()
        if (request === catalogRequestRef.current) {
          setRemoteSources(data.sources ?? [])
          if (typeof data.host_platform === 'string') {
            setRegistryHostPlatform(data.host_platform)
          }
        }
        ok = true
      } else if (!silent) {
        showToast('error', (await res.json()).error || '无法读取技能集市')
      }
    } catch {
      if (!silent) showToast('error', '无法读取技能集市')
    } finally {
      if (!silent) setLoadingCatalog(false)
      if (request === catalogRequestRef.current) reloadUpdates()
    }
    return ok
  }, [reloadUpdates, showToast])

  useEffect(() => {
    if (tab !== 'skills' || skillView !== 'registry') return
    let cancelled = false
    const openCatalog = async () => {
      // Show the saved catalog first, then silently refresh and replace it.
      const cachedOk = await loadRemoteCatalog(false, remoteSourcesRef.current.length > 0)
      if (!cancelled && cachedOk) await loadRemoteCatalog(true, true)
    }
    void openCatalog()
    return () => {
      cancelled = true
    }
  }, [tab, skillView, loadRemoteCatalog])

  const loadXiaomiCloud = useCallback(async () => {
    const res = await fetch('/api/v1/cloud/xiaomi/status')
    if (res.ok) setXiaomiCloud(await res.json())
  }, [])

  useEffect(() => {
    loadDevices()
    loadSkills()
    loadSystem()
    reloadUpdates()
    loadXiaomiCloud()
  }, [loadDevices, loadSkills, loadSystem, reloadUpdates, loadXiaomiCloud])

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

    const playback = new Map<string, string>()
    es.addEventListener('open', () => { playback.clear(); reloadUpdates(); loadSkills(); loadDevices() })
    for (const type of ['update_checked', 'update_available', 'update_progress', 'update_completed', 'update_failed']) {
      es.addEventListener(type, e => {
        const event = JSON.parse((e as MessageEvent).data)
        reloadUpdates()
        if (type === 'update_completed' || type === 'update_failed') {
          showToast(type === 'update_completed' ? 'success' : 'error', event.id + ' · ' + event.message)
          loadSkills()
          loadDevices()
          if (event.kind === 'skill') loadRemoteCatalog()
        }
      })
    }
    es.addEventListener('device_status', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      const nextOnline = Boolean(data.online)
      const nextPlay = String(data.playback_status ?? 'idle')
      const playText: Record<string, string> = {
        playing: '开始播放',
        paused: '已暂停',
        idle: '播放空闲',
      }

      if (data.change !== 'playback') reloadUpdates()
      if (data.change === 'connection') {
        push(
          'device_online',
          `${data.device_id} · ${nextOnline ? '设备已上线' : '设备已离线'}`,
          data,
        )
      }
      if (data.change === 'playback' && playback.get(data.device_id) !== nextPlay) {
        push(
          'playback_status',
          `${data.device_id} · ${playText[nextPlay] ?? nextPlay}`,
          data,
        )
      }
      if (data.change !== 'refresh') playback.set(data.device_id, nextPlay)
      loadDevices()
    })

    es.addEventListener('voice_received', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      push('voice_received', `[${data.device_id}] 「${data.text}」`, data)
    })

    es.addEventListener('mic_opened', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      push('mic_opened', `[${data.device_id}] 等待你继续说话`, data)
    })

    es.addEventListener('voice_activity', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      const skill = data.matched_skill === 'core:quiet' ? '停止播放' : data.matched_skill
      const result = data.failed ? '处理失败' : !skill ? '未命中技能' : data.handled ? '已处理' : '未接管'
      push('voice_activity', `[${data.device_id}] ${skill ? skill + ' · ' : ''}${result} · 本轮用时 ${(data.elapsed_ms / 1000).toFixed(2)} 秒`, data)
      loadDevices()
    })

    es.addEventListener('skill_status', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      push('skill_status', `技能 ${data.skill_id} 状态变更：${data.status}`, data)
      loadSkills()
    })

    es.addEventListener('preempt_event', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      const label = data.stage === 'suppressed' ? '已接管小爱对话'
        : data.stage === 'hook_ready' ? '语音拦截已就绪'
          : data.stage === 'wake_detected' ? '检测到唤醒词'
            : '语音拦截异常'
      const detail = data.stage === 'wake_detected' && data.detail ? `（${data.detail}）` : ''
      push('preempt_event', `[${data.device_id}] ${label}${detail}`, data)
    })

    es.addEventListener('input_provider_status', (e) => {
      const data = JSON.parse((e as MessageEvent).data)
      push(
        'input_provider_status',
        `[${data.device_id}] 语音输入方式生效：${data.active}${data.detail ? `（${data.detail}）` : ''}`,
        data,
      )
      loadDevices()
    })

    return () => es.close()
  }, [loadDevices, loadSkills, reloadUpdates, loadRemoteCatalog, showToast])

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

  const unbindDevice = async (id: string) => {
    await fetch(`/api/v1/devices/${encodeURIComponent(id)}`, { method: 'DELETE' })
    showToast('info', `已移除音箱 ${id}`)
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
    const dev = devices.find(d => d.device_id === id)
    if (!dev || playbackBusy[id]) return
    const playback = devicePlayback(dev, skills)
    if (action === 'play' ? !playback.canResume : !playback.canPause) return
    setPlaybackBusy(prev => ({ ...prev, [id]: true }))
    try {
      const res = await fetch(`/api/v1/devices/${encodeURIComponent(id)}/control`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ action }),
      })
      if (!res.ok) {
        const err = await res.json().catch(() => ({}))
        showToast('error', err.error || '播放控制失败')
      } else {
        showToast('success', action === 'play' ? '已请求继续播放' : '已请求暂停')
      }
    } catch {
      showToast('error', '播放控制失败，请检查设备连接')
    } finally {
      await loadDevices().catch(() => { })
      setPlaybackBusy(prev => ({ ...prev, [id]: false }))
    }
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
        showToast('error', `切换语音输入方式失败：${err.error ?? res.statusText}`)
        return
      }
      showToast('success', `${dev.name} 已切换为「${opt.label}」`)
      await loadDevices()
    } catch {
      showToast('error', '切换语音输入方式请求失败')
    } finally {
      setSwitchingVoiceDeviceId(null)
    }
  }

  const switchDeviceMode = async (
    dev: DeviceSummary,
    targetMode: 'agent' | 'cloud',
  ) => {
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
        showToast('error', `切换接入方式失败：${err.error ?? res.statusText}`)
        return
      }
      showToast(
        'success',
        `${dev.name} 已切换至${targetMode === 'cloud' ? '小米云端' : '音箱助手'}`,
      )
      await loadDevices()
    } catch {
      showToast('error', '切换接入方式请求失败')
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
      showToast('success', `${s.name} 已${s.enabled ? '停用' : '启用'}`)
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
        showToast('success', `已安装技能包： ${file.name}`)
        const installed: SkillSummary[] = await res.json()
        setSkills(installed)
        const needsReview = installed.find(s => missingPermissions(s).length &&
          !skills.some(old => old.id === s.id && old.version === s.version &&
            missingPermissions(old).join() === missingPermissions(s).join()))
        if (needsReview) {
          setShowAddSkillModal(false)
          setSkillView('installed')
          setPermissionSkill(needsReview)
        }
        loadSkills()
        reloadUpdates()
      } else {
        const err = await res.json().catch(() => ({}))
        showToast('error', `安装失败: ${err.error ?? res.status}`)
      }
    } finally {
      setUploadingSkillZip(false)
    }
  }

  const confirmDeleteCustomSkill = async () => {
    if (!deletingSkill) return
    setDeletingSkillBusy(true)
    try {
      const target = deletingSkill
      const res = await fetch(
        `/api/v1/skills/${encodeURIComponent(target.id)}?purge_data=true`,
        { method: 'DELETE' },
      )
      if (res.ok) {
        showToast('success', `已删除技能「${target.name}」及其配置`)
        if (drawerSkill?.id === target.id) setDrawerSkill(null)
        if (editingSkill?.id === target.id) setEditingSkill(null)
        if (logModalSkill?.id === target.id) setLogModalSkill(null)
        setDeletingSkill(null)
        await loadSkills()
        await reloadUpdates()
      } else {
        const err = await res.json().catch(() => ({}))
        showToast('error', `删除失败: ${err.error ?? res.status}`)
      }
    } finally {
      setDeletingSkillBusy(false)
    }
  }

  const installRemoteSkill = async (item: RemoteCatalogSkill) => {
    if (!item.compatible || !item.download_url) {
      showToast('error', `该技能暂不支持当前服务端架构（${registryHostPlatform || 'unknown'}）`)
      return
    }
    setInstallingUrl(item.download_url)
    try {
      const res = await fetch('/api/v1/skill-sources/install', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          id: item.id, version: item.version,
        }),
      })
      if (res.ok) {
        showToast('success', `已安装技能：${item.name} (v${item.version})`)
        const result: { skills: SkillSummary[] } = await res.json()
        setSkills(result.skills)
        const installed = result.skills.find(s => s.id === item.id)
        if (installed && missingPermissions(installed).length) {
          setSkillView('installed')
          setPermissionSkill(installed)
        }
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
      showToast('success', '勿扰设置已更新')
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
          showToast('error', `请求已接收但未播报：${data.skipped_reason ?? '被勿扰模式拦截'}`)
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
      showToast('success', '系统配置已保存')
    } else {
      const err = await res.json().catch(() => ({}))
      showToast('error', `保存失败: ${err.error ?? res.status}`)
    }
  }

  const saveServerSettings = async () => {
    const res = await fetch('/api/v1/system/server', { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(serverSettings) })
    if (res.ok) { setServerSettings(await res.json()); showToast('success', '服务器设置已保存') }
    else { const err = await res.json().catch(() => ({})); showToast('error', `保存失败: ${err.error ?? res.status}`) }
  }

  const onlineCount = devices.filter((d) => d.online).length
  const enabledSkills = useMemo(() => skills.filter((s) => s.enabled), [skills])
  const disabledSkills = useMemo(() => skills.filter((s) => !s.enabled), [skills])
  const runningSkillsCount = skills.filter((s) => s.status === 'running').length
  const panelSkills = skills.filter(s => s.ui_mount)
  const activePanelSkillId = tab.startsWith('panel:') ? tab.slice('panel:'.length) : null
  const mobileTab = drawerSkill || activePanelSkillId ? 'skills' : tab
  const activePanelSkill = activePanelSkillId
    ? panelSkills.find((s) => s.id === activePanelSkillId) ?? null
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
            { key: 'devices' as const, label: '音箱管理', badge: `${onlineCount}/${devices.length}` },
            { key: 'skills' as const, label: '技能中心', badge: `${runningSkillsCount}` },
            { key: 'system' as const, label: '设置', badge: dnd.enabled ? '勿扰已启用' : undefined },
            { key: 'activity' as const, label: '运行日志' },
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
                <span className="flex items-center gap-1.5"><NavIcon name={item.key} />{item.label}{updates.dot(item.key)}</span>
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
          {panelSkills.length > 0 && (
            <div className="xa-panel-links mt-2 pt-2 border-t border-slate-200/80">
              <div className="px-3 pb-1 text-xs leading-6 font-bold text-slate-500">
                技能面板
              </div>
              {panelSkills.map((s) => {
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
                    <SkillIcon id={s.id} name={s.name} icon={s.icon} size="xs" />
                    <span className="truncate">{s.name}</span>
                    {(!s.enabled || s.status !== 'running') && (
                      <span className="ml-auto shrink-0 text-[11px] text-slate-500">
                        {!s.enabled ? '已停用' : s.status === 'error' ? '异常' : s.status === 'installing' ? '安装中' : '启动中'}
                      </span>
                    )}
                  </button>
                )
              })}
            </div>
          )}

          {/* Guide link & Theme Switcher at bottom of sidebar */}
          <div className="mt-auto pt-3 border-t border-slate-200/80 space-y-2.5">
            <a
              href={`${import.meta.env.BASE_URL}skill-dev-guide`}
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
            className={`xa-workspace flex-1 min-w-0 min-h-0 flex flex-col transition-[transform,opacity] duration-300 ease-[cubic-bezier(0.22,1,0.36,1)] ${drawerSkill
              ? '-translate-x-1/3 opacity-75 md:translate-x-0 md:opacity-100'
              : 'translate-x-0 opacity-100'
              } ${tab === 'activity' && activityView !== 'events'
                ? 'overflow-y-auto md:overflow-hidden'
                : 'overflow-y-auto'
              }`}
          >
            {!IS_DEMO_MODE && voiceEngineSnap && !speakerServerUrl.trim() && (
              <div
                role="status"
                className="mx-4 mt-3 flex flex-col items-start gap-2 rounded-md border px-3.5 py-2.5 text-xs leading-relaxed sm:flex-row sm:flex-wrap sm:items-center sm:justify-between bg-amber-50 border-amber-200 text-amber-800 dark:bg-amber-950/50 dark:border-amber-800 dark:text-amber-200"
              >
                <div className="min-w-0 w-full space-y-0.5 sm:w-auto sm:flex-1 sm:basis-56">
                  <div className="font-semibold">尚未设置音箱访问服务器地址</div>
                  <div>请在系统设置中填写音箱可以访问的服务器地址，否则音频中转和音箱助手安装功能无法使用。</div>
                </div>
                <button type="button" className="xa-action secondary shrink-0 w-full sm:w-auto" onClick={() => navigate('system')}>
                  前往系统设置
                </button>
              </div>
            )}
            {!activePanelSkillId && (
              <div className="xa-toolbar">
                <h2 className="xa-toolbar-title">
                  <NavIcon name={tab} />
                  <span>{tab === 'devices' ? '音箱管理' : tab === 'skills' ? '技能中心' : tab === 'system' ? '设置' : '运行日志'}</span>
                </h2>
                <span className="xa-toolbar-status">在线音箱 {onlineCount} / {devices.length}</span>
              </div>
            )}
            {activePanelSkillId ? (
              <div className="h-full flex flex-col pb-16 md:pb-0">
                {activePanelSkill?.enabled && activePanelSkill.status === 'running' ? (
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
                      「{activePanelSkill?.name || activePanelSkillId}」{activePanelSkill && !activePanelSkill.enabled ? '已停用' : '面板暂不可用'}
                    </div>
                    <RuntimeHint message={activePanelSkill?.runtime_error || activePanelSkill?.error} />
                    {activePanelSkill && !activePanelSkill.enabled && !activePanelSkill.runtime_error && (
                      <button className="xa-action mr-2" onClick={() => toggleSkill(activePanelSkill)}>启用技能</button>
                    )}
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
                className={`xa-content px-4 pt-3 w-full ${tab === 'activity' && activityView !== 'events'
                  ? 'pb-[calc(5.25rem+env(safe-area-inset-bottom))] md:px-4 md:pb-4 md:flex-1 md:min-h-0 flex flex-col'
                  : 'pb-[calc(5.25rem+env(safe-area-inset-bottom))] md:px-5 md:pb-5 space-y-4'
                  }`}
              >
                {/* Devices Tab */}
                {tab === 'devices' && (
                  <>
                    <div className="flex flex-wrap items-center justify-between gap-4">
                      <div>
                        <p className="text-sm text-slate-500 mt-1">
                          查看音箱状态、管理接入方式，或让音箱播报文字。
                        </p>
                      </div>
                      <div className="flex items-center gap-2.5">
                        <button
                          onClick={() => {
                            loadXiaomiCloud()
                            reloadUpdates()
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
                        { label: '在线音箱', value: onlineCount, total: devices.length, icon: 'devices' },
                        { label: '运行技能', value: runningSkillsCount, total: skills.length, icon: 'skills' },
                        { label: '勿扰模式', value: dnd.enabled ? '已启用' : '未启用', icon: 'system' },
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
                                {hiddenDevices.length > 0 ? '所有已添加音箱均已隐藏' : '还没有添加音箱'}
                              </div>
                              <p className="text-sm text-slate-500">
                                {hiddenDevices.length > 0
                                  ? '可在下方「已隐藏音箱」中随时恢复显示。'
                                  : '点击右上角「+ 添加音箱」，绑定小米账号或安装音箱助手。'}
                              </p>
                            </div>
                          ) : (
                            visibleDevices.map((dev) => {
                              const modeLabel = dev.mode === 'agent' ? '音箱助手' : '小米云端'
                              const playback = devicePlayback(dev, skills)
                              const media = playback.visibleMedia
                              const playLabel = dev.online ? activityLabels[dev.activity ?? ''] ?? playback.label : playback.label
                              const caps = dev.speaker_caps
                              const features = [...(caps?.outputs ?? []), ...(caps?.reopen_mic ? ['reopen_mic'] : []), ...(caps?.send_udp ? ['send_udp'] : [])]
                              const ttsVal = ttsInputs[dev.device_id] ?? ''
                              const agentApplicable = dev.mode === 'agent' && dev.has_agent !== false
                              const agentUpdate = agentApplicable
                                ? updates.data?.agents.find((a) => a.id === dev.device_id)
                                : undefined
                              const agentJob = agentApplicable
                                ? updates.data?.jobs.find((j) => j.kind === 'agent' && j.id === dev.device_id)
                                : undefined
                              const agentUpdating = agentJob?.status === 'pending'
                              return (
                                <div
                                  key={dev.device_id}
                                  className="xa-card xa-fade-in rounded-lg border border-slate-200/80 bg-white p-4 sm:p-6 shadow-sm hover:border-slate-300 transition-all duration-200 space-y-5"
                                >
                                  {(agentUpdate || agentUpdating) && (
                                    <Notice
                                      tone="warning"
                                      title={agentUpdating ? '正在更新音箱助手' : '音箱助手版本过旧，建议更新'}
                                      action={
                                        agentUpdate && !agentUpdating ? (
                                          <button
                                            type="button"
                                            className="xa-action secondary shrink-0 w-full sm:w-auto"
                                            onClick={() =>
                                              updates.open({
                                                agent: dev.device_id,
                                                name: dev.name,
                                                version: agentUpdate.version,
                                              })
                                            }
                                          >
                                            更新助手
                                          </button>
                                        ) : undefined
                                      }
                                    >
                                      {agentUpdating
                                        ? `${agentJob?.message ?? '正在升级'}…`
                                        : agentUpdate && (
                                          <>
                                            当前版本 v{agentUpdate.current}，最新版本 v{agentUpdate.version.split('+')[0]}。
                                            {agentJob?.status === 'failed' && ` 上次更新失败：${agentJob.message}`}
                                          </>
                                        )}
                                    </Notice>
                                  )}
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
                                            {dev.online ? '在线' : dev.connection === 'unknown' ? '状态未知' : '离线'}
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
                                          {dev.has_agent && dev.has_cloud && (
                                            <span className="inline-flex items-center rounded-lg bg-slate-100 p-0.5 ml-1">
                                              <button
                                                disabled={switchingModeDeviceId === dev.device_id}
                                                onClick={() =>
                                                  switchDeviceMode(
                                                    dev,
                                                    'agent',
                                                  )
                                                }
                                                aria-pressed={dev.mode !== 'cloud'}
                                                className="xa-option"
                                              >
                                                音箱助手
                                              </button>
                                              <button
                                                disabled={switchingModeDeviceId === dev.device_id}
                                                onClick={() => switchDeviceMode(dev, 'cloud')}
                                                aria-pressed={dev.mode === 'cloud'}
                                                className="xa-option"
                                              >
                                                小米云端
                                              </button>
                                            </span>
                                          )}
                                        </div>
                                      </div>
                                    </div>

                                    <div className="flex flex-wrap items-center gap-2">
                                      <button
                                        onClick={() => controlDevice(dev.device_id, 'play')}
                                        disabled={!playback.canResume || playbackBusy[dev.device_id]}
                                        title={playback.canResume ? '恢复上次暂停的媒体' : '没有可恢复的媒体'}
                                        className="xa-action secondary"
                                      >
                                        ▶ 继续播放
                                      </button>
                                      <button
                                        onClick={() => controlDevice(dev.device_id, 'pause')}
                                        disabled={!playback.canPause || playbackBusy[dev.device_id]}
                                        title={playback.canPause ? '暂停当前播放' : '当前没有可暂停的媒体'}
                                        className="xa-action secondary"
                                      >
                                        ⏸ 暂停
                                      </button>
                                      <button
                                        onClick={() => toggleHideDevice(dev, true)}
                                        title="隐藏此音箱（小米云端下同时停止后台轮询）"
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
                                      <div className="border-t border-slate-100 pt-3 flex items-center gap-3">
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
                                    <div className="border-t border-slate-100 pt-4 space-y-2.5">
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
                                            className="text-[11px] text-slate-500 truncate max-w-full sm:max-w-md"
                                            title={dev.input_provider_detail}
                                          >
                                            {dev.input_provider_detail}
                                          </span>
                                        )}
                                      </div>
                                      <div className="grid grid-cols-1 gap-2">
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
                                              className={`w-full text-left px-3.5 py-3 rounded-md border transition cursor-pointer disabled:opacity-50 flex flex-col sm:flex-row sm:items-center justify-between gap-3 ${selected
                                                ? 'bg-accent-600 text-white border-accent-600 shadow-sm'
                                                : 'bg-slate-50/70 hover:bg-accent-50/60 text-slate-700 border-slate-200/80'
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

                                  {/* Rich Telemetry / Info Grid (borderless spec grid separated by hairline) */}
                                  <div className="border-t border-slate-100 pt-4 grid grid-cols-2 sm:grid-cols-4 gap-x-4 gap-y-3">
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        音箱助手
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-0.5 truncate">
                                        {!dev.has_agent ? '未安装' : !dev.agent_connected ? '未连接' : dev.mode === 'cloud' ? '待机中' : '已连接'}
                                      </div>
                                    </div>
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        序列号 / SN
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-0.5 truncate">
                                        {dev.sn || dev.device_id}
                                      </div>
                                    </div>
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        主机名
                                      </div>
                                      <div className="text-sm font-semibold text-slate-800 mt-0.5 truncate">
                                        {dev.hostname || dev.name}
                                      </div>
                                    </div>
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        硬件型号
                                      </div>
                                      <div className="text-sm font-semibold text-slate-800 mt-0.5">
                                        {dev.model || '小爱音箱'}
                                      </div>
                                    </div>
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        固件版本
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-0.5 truncate">
                                        {dev.firmware_version || '等待连接'}
                                      </div>
                                    </div>
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        助手版本
                                      </div>
                                      <div className="text-sm font-semibold font-mono text-slate-800 mt-0.5">
                                        {dev.agent_version ? `v${dev.agent_version}` : '未知'}
                                      </div>
                                    </div>
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        麦克风状态
                                      </div>
                                      <div
                                        className={`text-sm font-semibold mt-0.5 ${dev.mic_muted === true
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
                                    <div className="min-w-0">
                                      <div className="text-[11px] font-semibold text-slate-400 uppercase tracking-wide">
                                        当前播放状态
                                      </div>
                                      <div className={`text-sm font-semibold mt-0.5 ${playback.canPause || dev.activity ? 'text-accent-600' : 'text-slate-600'}`}>{playLabel}</div>
                                      {media && (
                                        <div className="mt-1 text-xs leading-relaxed text-slate-500 break-words">
                                          {playLabel !== playback.mediaLabel ? `${playback.mediaLabel} · ` : ''}
                                          {media.owner_kind === 'factory' ? '音箱自主播放' : (skills.find(s => s.id === media.owner_id)?.name ?? media.owner_id ?? '技能')}
                                          {media.title ? ` · ${media.title}` : ''}
                                        </div>
                                      )}
                                    </div>
                                  </div>

                                  {/* Capabilities Strip */}
                                  <div className="flex flex-wrap items-center gap-2">
                                    <span className="text-xs font-semibold text-slate-400">支持的功能</span>
                                    {features.map((cap) => (
                                      <span
                                        key={cap}
                                        className="text-xs px-2.5 py-1 rounded-full bg-accent-50 text-accent-700 font-medium border border-accent-100"
                                      >
                                        {capNames[cap] ?? cap}
                                      </span>
                                    ))}
                                  </div>

                                  {/* Quick Speech Bar */}
                                  <div className="flex flex-col sm:flex-row sm:items-center gap-2.5 pt-1">
                                    <input
                                      type="text"
                                      value={ttsVal}
                                      onChange={(e) =>
                                        setTtsInputs((prev) => ({ ...prev, [dev.device_id]: e.target.value }))
                                      }
                                      onKeyDown={(e) => {
                                        if (e.key === 'Enter') testTts(dev.device_id, ttsVal)
                                      }}
                                      placeholder="输入任意文字，回车或点击右侧让音箱立即播报..."
                                      className="w-full sm:w-auto sm:flex-1 min-w-0"
                                    />
                                    <button
                                      onClick={() => testTts(dev.device_id, ttsVal)}
                                      className="xa-action w-full sm:w-auto shrink-0"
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
                                <span>已隐藏 {hiddenDevices.length} 台音箱（不显示在主列表，小米云端停止轮询）</span>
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
                    <div className="flex flex-wrap items-center justify-between gap-3">
                      <div className="inline-flex rounded-md bg-slate-100 p-1" role="group" aria-label="技能视图">
                        <button
                          className="xa-option"
                          aria-pressed={skillView === 'installed'}
                          onClick={() => setSkillView('installed')}
                        >
                          已安装 ({skills.length})
                        </button>
                        <button
                          className="xa-option"
                          aria-pressed={skillView === 'registry'}
                          onClick={() => setSkillView('registry')}
                        >
                          技能集市
                        </button>
                      </div>
                      {skillView === 'installed' ? (
                        <div className="flex flex-wrap gap-2">
                          {updates.ready.length > 0 && <button className="xa-action secondary" disabled={updates.busy} onClick={() => updates.open('all')}>全部更新 ({updates.ready.length})</button>}
                          <button
                            onClick={() => {
                              loadSkillPathsMeta()
                              setShowAddSkillModal(true)
                            }}
                            className="xa-action"
                          >
                            + 添加本地技能
                          </button>
                        </div>
                      ) : (
                        <button onClick={() => loadRemoteCatalog(true)} disabled={loadingCatalog} className="xa-action secondary">
                          {loadingCatalog ? '刷新中...' : '刷新集市'}
                        </button>
                      )}
                    </div>

                    {skillView === 'installed' ? (
                      <div className="space-y-6">
                        <section className="space-y-3">
                          <div className="flex items-center gap-2">
                            <h3>已启用</h3>
                            <span className="text-xs text-slate-500">{enabledSkills.length}</span>
                          </div>
                          {enabledSkills.length === 0 ? (
                            <div className="py-5 text-center text-sm text-slate-500 space-y-3">
                              {disabledSkills.length ? (
                                <p>暂无已启用的技能，可从下方「已停用」中选择启用。</p>
                              ) : (
                                <>
                                  <p>尚未安装技能，可从集市安装或添加本地技能。</p>
                                  <button className="xa-action secondary" onClick={() => setSkillView('registry')}>
                                    浏览技能集市
                                  </button>
                                </>
                              )}
                            </div>
                          ) : (
                            <div className="xa-skill-list">
                              {enabledSkills.map((s) => (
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
                                          <div className="flex items-center gap-1.5 mt-0.5 flex-wrap">
                                            <span
                                              className={`text-[11px] px-2 py-0.5 rounded-full font-semibold ${s.status === 'running'
                                                ? 'bg-emerald-100 text-emerald-700'
                                                : s.status === 'installing'
                                                  ? 'bg-amber-100 text-amber-700'
                                                  : s.status === 'error'
                                                    ? 'bg-rose-100 text-rose-700'
                                                    : 'bg-slate-100 text-slate-500'
                                                }`}
                                            >
                                              {s.status === 'running'
                                                ? '运行中'
                                                : s.status === 'installing'
                                                  ? '安装依赖中...'
                                                  : s.status === 'error'
                                                    ? '异常'
                                                    : '启动中'}
                                            </span>
                                            {s.source === 'builtin' && (
                                              <span className="text-[11px] px-2 py-0.5 rounded-full bg-slate-100 text-slate-600 font-medium">预置</span>
                                            )}
                                            <RuntimeBadge runtime={s.runtime} />
                                            <PermissionStatus skill={s} />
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
                                    {updates.action('skill', s.id, s.name)}
                                    <RuntimeHint message={s.runtime_error} />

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
                                    {s.error && s.error !== s.runtime_error && (
                                      <p className="text-xs text-rose-600 bg-rose-50 rounded-lg p-2 mt-2">
                                        {s.error}
                                      </p>
                                    )}
                                  </div>

                                  <div className="xa-skill-actions">
                                    <div className="xa-skill-actions-main">
                                      <button
                                        onClick={() => toggleSkill(s)}
                                        className="xa-action danger"
                                      >
                                        停用
                                      </button>
                                      <button
                                        onClick={() => openSkillConfig(s)}
                                        className="xa-action secondary"
                                        title="配置与关键词"
                                        aria-label="配置与关键词"
                                      >
                                        配置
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
                                      <PermissionButton skill={s} onClick={() => setPermissionSkill(s)} />
                                    </div>
                                    {s.ui_mount && s.status === 'running' && (
                                      <button
                                        aria-expanded={drawerSkill?.id === s.id}
                                        aria-controls="skill-side-panel"
                                        onClick={() => setDrawerSkill(current => current?.id === s.id ? null : s)}
                                        className="xa-action xa-skill-action-end"
                                      >
                                        {drawerSkill?.id === s.id ? '收起面板' : '打开面板'}
                                      </button>
                                    )}
                                  </div>
                                </div>
                              ))}
                            </div>
                          )}
                        </section>

                        {disabledSkills.length > 0 && (
                          <section className="space-y-3">
                            <h3>
                              <button
                                type="button"
                                className="flex items-center gap-2 w-full text-left cursor-pointer"
                                onClick={() => setDisabledOpen((prev) => !prev)}
                                aria-expanded={disabledOpen}
                              >
                                已停用
                                <span className="text-xs font-normal text-slate-500">{disabledSkills.length}</span>
                                <span className="ml-auto text-xs font-normal text-slate-500">
                                  {disabledOpen ? '收起 ▴' : '展开 ▾'}
                                </span>
                              </button>
                            </h3>
                            {disabledOpen && (
                              <div className="xa-skill-list">
                                {disabledSkills.map((s) => (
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
                                            <div className="flex items-center gap-1.5 mt-0.5 flex-wrap">
                                              <span className="text-[11px] px-2 py-0.5 rounded-full font-semibold bg-slate-100 text-slate-500">
                                                已停用
                                              </span>
                                              {s.source === 'builtin' && (
                                                <span className="text-[11px] px-2 py-0.5 rounded-full bg-slate-100 text-slate-600 font-medium">预置</span>
                                              )}
                                              <RuntimeBadge runtime={s.runtime} />
                                              <PermissionStatus skill={s} />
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
                                      {updates.action('skill', s.id, s.name)}
                                      <RuntimeHint message={s.runtime_error} />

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

                                    <div className="xa-skill-actions">
                                      <div className="xa-skill-actions-main">
                                        <button
                                          onClick={() => toggleSkill(s)}
                                          disabled={!!s.runtime_error}
                                          className="xa-action"
                                        >
                                          启用
                                        </button>
                                        <button
                                          onClick={() => openSkillConfig(s)}
                                          className="xa-action secondary"
                                        >
                                          配置
                                        </button>
                                        <PermissionButton skill={s} onClick={() => setPermissionSkill(s)} />
                                      </div>
                                      {s.source !== 'builtin' && (
                                        <button
                                          onClick={() => setDeletingSkill(s)}
                                          className="xa-action danger xa-skill-action-end"
                                        >
                                          删除
                                        </button>
                                      )}
                                    </div>
                                  </div>
                                ))}
                              </div>
                            )}
                          </section>
                        )}
                      </div>
                    ) : (
                      <section className="space-y-4" aria-label="技能集市">
                        {remoteSources.length === 0 ? (
                          <div className="px-4 py-5 text-center text-xs text-slate-500">
                            {loadingCatalog ? '正在拉取技能集市...' : '暂未获取到技能集市数据，请点击「刷新集市」重试。'}
                          </div>
                        ) : (
                          <div className="space-y-4">
                            <div className="flex flex-wrap items-center gap-2">
                              {remoteSources.map((src) => (
                                <div
                                  key={src.id}
                                  className={`inline-flex items-center gap-2 min-w-0 text-xs ${src.ok
                                    ? 'text-slate-700'
                                    : 'text-rose-700'
                                    }`}
                                  title={src.error ? `${src.url} (${src.error})` : src.url}
                                >
                                  <span
                                    className={`w-2 h-2 rounded-full shrink-0 ${src.ok ? 'bg-emerald-500' : 'bg-rose-500'
                                      }`}
                                  />
                                  <span className="font-semibold">{src.name}</span>
                                  <span className="text-[11px] opacity-75 max-w-[240px] truncate">
                                    {src.ok ? `${src.skills.length} 项` : src.error}
                                  </span>
                                </div>
                              ))}
                              {registryHostPlatform && (
                                <span className="text-xs font-mono text-slate-500 ml-auto">
                                  {registryHostPlatform}
                                </span>
                              )}
                            </div>

                            {/* Aggregated remote skills grid */}
                            {remoteSources.some((s) => s.skills.length > 0) ? (
                              <div className="xa-skill-list">
                                {remoteSources.flatMap((src) =>
                                  src.skills.map((item) => {
                                    const busy = Boolean(item.download_url && installingUrl === item.download_url)
                                    const sizeText = formatBytes(item.size)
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
                                                  {item.installed && (
                                                    <span className="text-xs text-slate-500">
                                                      已安装{item.installed_version && ` v${item.installed_version}`}
                                                      {item.has_update && item.compatible && ' · 可更新'}
                                                    </span>
                                                  )}
                                                  {item.compatible ? (
                                                    <span className="text-[11px] px-2 py-0.5 rounded-full bg-emerald-50 text-emerald-700 font-medium">
                                                      {item.matched_platform === 'any'
                                                        ? '跨平台'
                                                        : item.matched_platform || '可用'}
                                                    </span>
                                                  ) : (
                                                    <span className="text-[11px] px-2 py-0.5 rounded-full bg-amber-50 text-amber-700 font-medium">
                                                      不支持当前架构
                                                    </span>
                                                  )}
                                                  <RuntimeBadge runtime={item.runtime} />
                                                  {sizeText && (
                                                    <span className="text-[11px] text-slate-400 font-mono">
                                                      {sizeText}
                                                    </span>
                                                  )}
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

                                          <RuntimeHint message={item.blocked_reason || item.runtime_error} />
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
                                          {item.has_update && !item.blocked_reason ? updates.action('skill', item.id, item.name) :
                                            <button className={item.installed || item.blocked_reason ? 'xa-action secondary' : 'xa-action'}
                                              onClick={() => installRemoteSkill(item)}
                                              disabled={busy || item.installed || !!item.blocked_reason || !item.compatible || !item.download_url || !!item.runtime_error}>
                                              {busy ? '安装中…' : item.installed ? '已安装' : item.runtime_error ? '缺少运行环境' : item.blocked_reason || !item.compatible ? '暂不支持' : '安装'}
                                            </button>}
                                        </div>
                                      </div>
                                    )
                                  }),
                                )}
                              </div>
                            ) : (
                              <div className="px-4 py-5 text-center text-xs text-slate-500">
                                {remoteSources.some((src) => src.ok)
                                  ? '集市暂无可用技能。'
                                  : '无法连接技能集市，请稍后刷新重试。'}
                              </div>
                            )}
                          </div>
                        )}
                      </section>
                    )}
                  </div>
                )}

                {/* System Policy Tab */}
                {tab === 'system' && (
                  <div className="xa-policy space-y-4 min-w-0 overflow-x-hidden">
                    <div>
                      <p className="text-sm text-slate-500 mt-1">
                        配置独立语音引擎（xa-voice）、入站 HTTP 接口、勿扰模式并监控实时播报队列
                      </p>
                    </div>

                    <UpdateSettings model={updates} go={next => { setSkillView('installed'); navigate(next) }} />
                    <section className="xa-card border bg-white space-y-3">
                      <div>
                        <h3 className="text-base font-semibold text-slate-900">音箱访问服务器地址</h3>
                        <p className="text-xs text-slate-500 mt-1">用于音频中转和音箱助手安装。请填写音箱可以访问的服务器地址。</p>
                      </div>
                      <input type="url" value={speakerServerUrl} onChange={e => setServerSettings({ speaker_server_url: e.target.value })} placeholder="http://192.168.1.10:37890" className="w-full" />
                      <div className="flex justify-end">
                        <button type="button" className="xa-action primary" onClick={saveServerSettings}>保存地址</button>
                      </div>
                    </section>
                    {/* Independent xa-voice Engine Card */}
                    <div className="xa-card border bg-white space-y-4">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div>
                          <h3 className="text-base font-semibold text-slate-900">
                            独立语音引擎
                          </h3>
                          <p className="text-xs text-slate-500 mt-0.5">
                            仅适用于音箱助手模式下的独立语音识别方案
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

                      {devicesLoaded && (voiceEngineDevices.applicable !== voiceEngineDevices.total || voiceEngineDevices.total === 0) && (
                        <Notice
                          tone={voiceEngineDevices.applicable === 0 ? 'warning' : 'muted'}
                          title={
                            voiceEngineDevices.total === 0
                              ? '尚未添加音箱，配置暂不生效'
                              : voiceEngineDevices.applicable === 0
                                ? '当前没有在线音箱使用独立语音识别，配置暂不生效'
                                : `当前配置仅适用于 ${voiceEngineDevices.applicable} / ${voiceEngineDevices.total} 台音箱`
                          }
                          action={
                            <button type="button" className="xa-action secondary shrink-0 w-full sm:w-auto" onClick={() => navigate('devices')}>
                              前往设备
                            </button>
                          }
                        >
                          请确认音箱在线，在设备页选择「音箱助手」与「独立语音识别」。仍可提前保存配置。
                        </Notice>
                      )}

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
                            placeholder="ws://xa-voice:37900/ws"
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
                          <label className="text-xs font-semibold text-slate-700">唤醒词模式(唤醒成功率: 小爱同学&gt;预训练专词&gt;自定义唤醒词)</label>
                          <div className="inline-flex rounded-md bg-slate-100 p-1">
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
                          </div>
                        </div>

                        {voiceEngineForm.wake_mode === 'custom' ? (
                          <div className="rounded-lg bg-slate-50/90 border border-slate-200/70 p-4 space-y-2">
                            <label className="block text-xs font-semibold text-slate-600">
                              全局自定义唤醒词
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
                            <div className="space-y-1.5 pt-1">
                              <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5">
                                <span className="text-xs font-semibold text-slate-600">
                                  触发阈值：{(voiceEngineForm.oww_threshold ?? 0.5).toFixed(2)}
                                </span>
                                <span className="text-[11px] text-slate-400">
                                  越低越灵敏（推荐 0.40~0.55）
                                </span>
                              </div>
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
                                className="w-full min-w-0 accent-accent-600 cursor-pointer"
                              />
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
                              支持使用 OpenAI <code className="font-mono">/v1/audio/transcriptions</code> 格式的接口（如 SiliconFlow、OpenAI Whisper、Groq 或自建 Faster-Whisper / FunASR 服务）；请求失败时自动回退本地 ASR。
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
                        启用勿扰模式（主动提醒与非强制 Webhook 在窗口内自动静默）
                      </label>

                      <div className="space-y-2.5">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span className="text-xs text-slate-500">
                            周一至周日可分别开启/关闭并配置不同勿扰时段（跨午夜窗口自动延续至次日凌晨）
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
                                className={`flex flex-wrap items-center justify-between gap-2 px-3 py-2 rounded border border-slate-200 bg-slate-50 ${active ? '' : 'opacity-60'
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
                                <div className="flex items-center gap-1.5 min-w-0">
                                  <input
                                    type="time"
                                    value={slot.start_time}
                                    disabled={!active}
                                    onChange={(e) => updateSlot({ start_time: e.target.value })}
                                    className="w-[100px] sm:w-[108px]"
                                  />
                                  <span className="text-xs text-slate-400">–</span>
                                  <input
                                    type="time"
                                    value={slot.end_time}
                                    disabled={!active}
                                    onChange={(e) => updateSlot({ end_time: e.target.value })}
                                    className="w-[100px] sm:w-[108px]"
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
                        <button onClick={saveDnd} className="xa-action">保存勿扰设置</button>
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
                            主动推送文本或音频 URL（支持 <code className="font-mono">force: true</code> 突破勿扰时段）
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
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span className="text-[11px] font-semibold text-slate-400">
                            调用示例（适用于 /api/v1/push、/api/v1/speak、/api/v1/play_url）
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

                      <div className="flex flex-col sm:flex-row sm:items-center gap-2.5 pt-1">
                        <div className="flex flex-wrap sm:flex-nowrap flex-1 min-w-0 w-full sm:w-auto items-center gap-2">
                          <input
                            type="text"
                            value={httpPushTestText}
                            onChange={(e) => setHttpPushTestText(e.target.value)}
                            placeholder="输入测试文本（保存后可立即测试推送）"
                            className="w-full sm:w-auto sm:flex-1 min-w-0"
                          />
                          <div className="flex items-center gap-2 shrink-0">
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
                        </div>
                        <button onClick={saveHttpApi} className="xa-action w-full sm:w-auto sm:ml-auto shrink-0">
                          保存 HTTP 接口配置
                        </button>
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
                            当前{queue.dnd_active_now ? '处于勿扰时段' : '允许主动播报'}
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

                {tab === 'activity' && (
                  <div className={activityView === 'events' ? 'space-y-3' : 'flex-1 min-h-0 flex flex-col gap-3'}>
                    <div className="flex flex-wrap items-center justify-between gap-2">
                      <div className="inline-flex rounded-md bg-slate-100 p-1">
                        {([['dialogs', '对话记录'], ['server_logs', '系统日志'], ['events', '实时事件']] as const).map(([key, label]) =>
                          <button key={key} onClick={() => setActivityView(key)} aria-pressed={activityView === key} className="xa-option">{label}</button>
                        )}
                      </div>
                      <span className="text-xs text-slate-500">{activityView === 'dialogs' ? '展开对话可查看每一轮回复和播放过程' : activityView === 'server_logs' ? '保留最近 2,000 条记录，重启后清空' : '显示此页面打开后收到的事件'}</span>
                    </div>
                    {activityView !== 'events' ? (
                      <RuntimeLogs key={activityView} dialogs={activityView === 'dialogs'} devices={devices} skills={skills} />
                    ) : (
                      <div className="space-y-3">
                        <div className="flex justify-end">
                          <button
                            onClick={() => setActivities([])}
                            className="xa-action danger w-full sm:w-auto"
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
                                  <span className="text-sm font-medium text-slate-800 flex-1 min-w-0 break-all">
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
            {!IS_DEMO_MODE && !activePanelSkillId && (
              <footer className="mx-4 mt-auto mb-18 md:mb-0 border-t border-slate-200/80 py-3 text-center text-xs text-slate-500">
                <a
                  href="https://github.com/lanx-x/xa-buddy"
                  target="_blank"
                  rel="noopener noreferrer"
                  className="inline-flex items-center gap-1.5 font-medium hover:text-accent-700 hover:underline underline-offset-2"
                >
                  <svg className="h-4 w-4" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
                    <path d="M12 .5C5.65.5.5 5.74.5 12.22c0 5.19 3.44 9.59 8.2 11.14.6.11.82-.26.82-.58v-2.03c-3.34.75-4.04-1.44-4.04-1.44-.55-1.42-1.33-1.8-1.33-1.8-1.09-.77.08-.76.08-.76 1.2.09 1.83 1.26 1.83 1.26 1.07 1.88 2.8 1.34 3.49 1.02.11-.8.42-1.34.76-1.65-2.67-.31-5.47-1.37-5.47-6.11 0-1.35.48-2.45 1.26-3.31-.13-.31-.55-1.57.12-3.27 0 0 1.03-.33 3.38 1.26a11.7 11.7 0 0 1 6.15 0c2.35-1.59 3.38-1.26 3.38-1.26.67 1.7.25 2.96.12 3.27.78.86 1.26 1.96 1.26 3.31 0 4.75-2.8 5.8-5.48 6.1.43.38.81 1.12.81 2.26v3.35c0 .32.22.69.82.58 4.77-1.55 8.2-5.95 8.2-11.14C23.5 5.74 18.35.5 12 .5Z" />
                  </svg>
                  xa-buddy
                </a>
              </footer>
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
            id="skill-side-panel"
            style={drawerSkill ? ({ '--panel-w': `${panelPct}%` } as React.CSSProperties) : undefined}
            className={`xa-panel shrink-0 bg-white shadow-lg flex flex-col overflow-hidden absolute inset-0 z-20 w-full h-full pb-[calc(3.75rem+env(safe-area-inset-bottom))] md:static md:inset-auto md:z-auto md:pb-0 md:h-full ${isDraggingPanel ? '' : 'transition-all duration-300 ease-[cubic-bezier(0.22,1,0.36,1)]'
              } ${drawerSkill
                ? 'translate-x-0 opacity-100 md:w-[var(--panel-w)]'
                : 'translate-x-full opacity-0 pointer-events-none md:translate-x-0 md:w-0'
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
            { key: 'devices' as const, label: '设备' },
            { key: 'skills' as const, label: '技能' },
            { key: 'system' as const, label: '设置' },
            { key: 'activity' as const, label: '运行日志' },
          ].map((item) => {
            const active = mobileTab === item.key
            return (
              <button
                key={item.key}
                onClick={() => {
                  setDrawerSkill(null)
                  navigate(item.key)
                }}
                aria-current={active ? 'page' : undefined}
                className={`py-2 px-1 rounded-md text-xs font-semibold transition flex flex-col items-center justify-center gap-1 cursor-pointer ${active
                  ? 'xa-nav-active'
                  : 'text-slate-600'
                  }`}
              >
                <NavIcon name={item.key} />
                <span>{item.label}{updates.dot(item.key)}</span>
              </button>
            )
          })}
        </nav>

        {updates.prompt && <UpdateDialog model={updates} voice={!!voiceEngineSnap?.settings?.enabled} host={setDialogHost} copy={copyCommand} serverUrl={agentServerUrl} toast={showToast} />}
        {/* Add Speaker Modal (Cloud Accounts & Agent Setup) */}
        {showAddModal && (() => {
          const scriptUrl = buildInstallScriptUrl()
          const curlCmd = `curl -fsSL "${scriptUrl}" | sh`
          const wgetCmd = `wget -qO- "${scriptUrl}" | sh`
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
                    选择一种方式，将你的音箱接入小爱搭子。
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
                    小米云端
                  </button>
                  <button
                    onClick={() => setAddModalTab('local')}
                    aria-pressed={addModalTab === 'local'}
                    className="xa-option"
                  >
                    安装音箱助手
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
                        <span className="text-xs font-semibold text-accent-950">小米云端</span>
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
                        (d) => d.agent_connected,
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
                                      音箱助手 · {d.device_id}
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
                        <span className="text-xs font-semibold text-slate-800">安装音箱助手</span>
                        <span className="text-[11px] px-2 py-0.5 rounded-full bg-slate-200/80 text-slate-700 font-semibold">
                          需开启 SSH
                        </span>
                      </div>
                      <p className="text-xs text-slate-600 leading-relaxed">
                        安装脚本会自动识别音箱架构。每个版本和架构首次安装时，服务端会从 GitHub 下载并校验助手，之后复用本地缓存。音箱只需能访问服务端。切回小米云端后，助手会进入待机状态。尚未开启 SSH？可参考{' '}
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
                        每台音箱只连接一台服务器。若服务器设置了连接密钥，请按安装提示输入。更换服务器后需重新安装。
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

        {permissionSkill && (
          <SkillPermissions skill={permissionSkill} onDismiss={() => setPermissionSkill(null)}
            onHostChange={setDialogHost} onSaved={updated => {
              setSkills(previous => previous.map(s => s.id === updated.id ? updated : s))
              setPermissionSkill(null)
              showToast('success', updated.pending_permissions && !missingPermissions(updated).length
                ? '授权已保存，可重新发起技能更新' : '技能权限已保存')
              loadSkills()
            }} />
        )}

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
          const localGuideUrl = `${import.meta.env.BASE_URL}skill-dev-guide`
          const serverOrigin = window.location.origin
          const deployCurlSnippet = `# 1. 查询服务端运行平台与推荐编译目标（os / arch / libc / rust_target）
curl -s ${serverOrigin}/api/v1/skills/deploy/info

# 2. 首次部署 .zip 技能包（自动解压、校验架构并热启动）
curl -X POST ${serverOrigin}/api/v1/skills/deploy \\
  -H "Content-Type: application/zip" \\
  --data-binary @gua-rust.zip

# 3. 迭代更新：直接替换单个可执行二进制并热重启
curl -X PUT ${serverOrigin}/api/v1/skills/gua-rust/binary \\
  -H "Content-Type: application/octet-stream" \\
  --data-binary @gua-rust/bin/gua-rust`

          const dockerMountSnippet = `-v ./my-skills:/app/data/custom-skills`
          return (
            <Modal size="install" onDismiss={() => setShowAddSkillModal(false)} onHostChange={setDialogHost}>
              <div className="xa-dialog-header">
                <div>
                  <h3 id="title-install" className="font-semibold text-base text-slate-900">添加本地技能</h3>
                  <p className="text-xs text-slate-500 mt-0.5">
                  </p>
                </div>
              </div>

              <div className="xa-dialog-body space-y-5">
                {/* Section 1: 简单介绍 */}
                <section className="rounded-lg border border-slate-200/80 bg-slate-50/70 p-4 space-y-2.5">
                  <p className="text-xs text-slate-600 leading-relaxed">
                    上传包含 skill.toml 和入口文件的 ZIP 包。原生技能需匹配服务端架构，官方 Docker 镜像使用 Linux musl。使用 Python 技能时，在部署目录的 .env 中设置 XA_RUNTIME=python 后运行 docker compose pull &amp;&amp; docker compose up -d。
                    <a
                      href={localGuideUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="text-accent-600 inline-flex items-center">查看完整开发指南 ↗ </a>

                  </p>
                </section>

                {/* Section 2: 上传部署 */}
                <section className="rounded-lg border border-slate-200/80 bg-white p-4 space-y-3.5">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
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
                    className={`flex flex-col items-center justify-center gap-1.5 rounded-lg border-2 border-dashed px-4 py-5 text-center transition cursor-pointer ${uploadingSkillZip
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
                    skillLogs.map((e) => JSON.stringify(e)).join('\n'),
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
                  {{ all: '全部', stdout: '标准输出', stderr: '标准错误', system: '服务端' }[st]}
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
                  if (skillLogStream !== 'all' && (e.stream ?? 'system') !== skillLogStream) return false
                  if (q && !JSON.stringify(e).toLowerCase().includes(q)) return false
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
                    entry.level === 'ERROR' || entry.level === 'WARN'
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
                        {entry.level}
                      </span>
                      <span className={color}>{entry.message} {Object.keys(entry.fields).length > 0 && JSON.stringify(entry.fields)}</span>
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

        {deletingSkill && (
          <Modal
            size="config"
            onDismiss={() => {
              if (!deletingSkillBusy) setDeletingSkill(null)
            }}
            onHostChange={setDialogHost}
          >
            <div className="xa-dialog-header">
              <h3 className="text-base font-bold text-slate-900">删除技能</h3>
              <button
                className="xa-action secondary"
                disabled={deletingSkillBusy}
                onClick={() => setDeletingSkill(null)}
              >
                关闭
              </button>
            </div>
            <div className="p-5 space-y-2.5 text-sm text-slate-600">
              <p>
                确定要彻底删除技能{' '}
                <span className="font-semibold text-slate-900">{deletingSkill.name}</span>{' '}
                <code className="text-xs font-mono bg-slate-100 px-1.5 py-0.5 rounded text-slate-700">
                  {deletingSkill.id}
                </code>{' '}
                吗？
              </p>
              <p className="text-xs text-rose-600">
                该操作将同时删除磁盘上的技能程序文件以及对应的所有配置与数据，且无法恢复。
              </p>
            </div>
            <div className="xa-dialog-footer">
              <button
                className="xa-action secondary"
                disabled={deletingSkillBusy}
                onClick={() => setDeletingSkill(null)}
              >
                取消
              </button>
              <button
                className="xa-action danger"
                disabled={deletingSkillBusy}
                onClick={confirmDeleteCustomSkill}
              >
                {deletingSkillBusy ? '删除中...' : '确认删除'}
              </button>
            </div>
          </Modal>
        )}
      </div>
    </div>
  )
}
