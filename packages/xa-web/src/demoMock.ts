import { devicePlayback } from './devicePlayback'
import { createDemoPanelApi } from './demoPanelApi'
import type {
  DeviceSummary,
  DndPolicy,
  HttpApiConfig,
  QueueSnapshot,
  ServerLogEntry,
  ServerSettings,
  SkillSummary,
  RemoteSourceCatalog,
  VoiceEngineSnapshot,
} from './types'

declare const __DEMO_REGISTRY__: RemoteSourceCatalog
declare const __DEMO_INSTALLED__: SkillSummary[]

declare global {
  interface Window {
    __xaDemoFetch?: typeof window.fetch
  }
}

function jsonResp(data: unknown, status = 200): Response {
  return new Response(JSON.stringify(data), {
    status,
    headers: { 'Content-Type': 'application/json; charset=utf-8' },
  })
}

async function readJsonBody(init?: RequestInit): Promise<Record<string, unknown>> {
  if (!init?.body) return {}
  if (typeof init.body === 'string') {
    try {
      return JSON.parse(init.body) as Record<string, unknown>
    } catch {
      return {}
    }
  }
  return {}
}

const streams = new Set<EventTarget>()
class DemoEventSource extends EventTarget {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSED = 2
  readonly CONNECTING = 0
  readonly OPEN = 1
  readonly CLOSED = 2
  readyState = 1
  url: string
  withCredentials = false
  onopen: ((this: EventSource, ev: Event) => unknown) | null = null
  onmessage: ((this: EventSource, ev: MessageEvent) => unknown) | null = null
  onerror: ((this: EventSource, ev: Event) => unknown) | null = null

  constructor(url: string | URL) {
    super()
    streams.add(this)
    this.url = String(url)
    setTimeout(() => {
      const ev = new Event('open')
      this.onopen?.call(this as unknown as EventSource, ev)
      if (this.readyState === this.CLOSED) return
      this.dispatchEvent(ev)
      if (this.url.includes('/skills/')) return
      const device_id = 'lx06-demo001'
      const turn = { device_id, session_id: 'demo-chat', dialog_id: 'demo-turn-1', text: '这瓜保熟吗' }
      const emit = (event_type: string, data: object) =>
        this.dispatchEvent(new MessageEvent(event_type, { data: JSON.stringify({ event_type, ...data }) }))
      emit('voice_received', turn)
      for (const playback_status of ['playing', 'idle']) {
        emit('device_status', { device_id, change: 'playback', online: true, playback_status })
      }
      emit('mic_opened', { device_id, session_id: turn.session_id, dialog_id: turn.dialog_id })
      emit('voice_activity', { ...turn, matched_skill: 'rules', failed: false, handled: true,
        elapsed_ms: 4001, reply: null, voiceprint_name: '' })
    }, 50)
  }

  close() {
    streams.delete(this)
    this.readyState = 2
  }
}

export function installDemoMock() {
  const realFetch = window.fetch.bind(window)
  const now = Date.now()

  const XIAOMI_AIVS_HOOK_SVG = `<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="14" width="60" height="36" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="34" y="30" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="34" y="42" text-anchor="middle" font-size="7.5" fill="var(--sd-sub)">+ 原厂识别</text>
  <line x1="64" y1="32" x2="96" y2="32" stroke="var(--sd-stroke)" stroke-width="1.6"/>
  <circle r="3" cy="32" fill="var(--sd-stroke)"><animate attributeName="cx" values="67;93" dur="1.3s" repeatCount="indefinite"/></circle>
  <rect x="96" y="10" width="68" height="44" rx="10" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.6"/>
  <text x="130" y="29" text-anchor="middle" font-size="9.5" font-weight="700" fill="var(--sd-text)">语音接管</text>
  <text x="130" y="43" text-anchor="middle" font-size="7.5" font-weight="600" fill="var(--sd-accent)">按规则过滤</text>
  <line x1="130" y1="54" x2="130" y2="65" stroke="var(--sd-warn)" stroke-width="1.4" stroke-dasharray="2 2"/>
  <circle cx="130" cy="64" r="5" fill="var(--sd-warn)" opacity="0.22"><animate attributeName="r" values="4;6.5;4" dur="1.6s" repeatCount="indefinite"/></circle>
  <path d="M127.5 61.5 L132.5 66.5 M132.5 61.5 L127.5 66.5" stroke="var(--sd-warn)" stroke-width="1.5" stroke-linecap="round"/>
  <text x="140" y="67.5" font-size="7.5" fill="var(--sd-warn)">丢弃官方响应</text>
  <line x1="164" y1="32" x2="212" y2="32" stroke="var(--sd-accent)" stroke-width="1.8"/>
  <circle r="3.2" cy="32" fill="var(--sd-accent)"><animate attributeName="cx" values="167;209" dur="1.1s" repeatCount="indefinite"/></circle>
  <rect x="212" y="14" width="68" height="36" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="246" y="30" text-anchor="middle" font-size="9.5" font-weight="700" fill="var(--sd-text)">本地技能</text>
  <text x="246" y="42" text-anchor="middle" font-size="7.5" fill="var(--sd-accent)">独占响应</text>
</svg>`

  const XIAOMI_LOG_POLL_SVG = `<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="18" width="60" height="38" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="34" y="34" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="34" y="46" text-anchor="middle" font-size="7.5" fill="var(--sd-sub)">+ 原厂识别</text>
  <path d="M64 26 L94 18 L192 18" fill="none" stroke="var(--sd-amber)" stroke-width="1.6"/>
  <circle r="2.8" fill="var(--sd-amber)">
    <animate attributeName="cx" values="66;94;190" keyTimes="0;0.24;1" dur="1.35s" repeatCount="indefinite"/>
    <animate attributeName="cy" values="26;18;18" keyTimes="0;0.24;1" dur="1.35s" repeatCount="indefinite"/>
  </circle>
  <text x="142" y="13" text-anchor="middle" font-size="7.5" fill="var(--sd-amber)">直接播报</text>
  <path d="M64 48 L92 52" fill="none" stroke="var(--sd-muted)" stroke-width="1.5"/>
  <rect x="92" y="34" width="62" height="34" rx="8" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <line x1="100" y1="43" x2="144" y2="43" stroke="var(--sd-muted)" stroke-width="1.8" stroke-linecap="round"/>
  <line x1="100" y1="51" x2="138" y2="51" stroke="var(--sd-muted)" stroke-width="1.8" stroke-linecap="round"/>
  <line x1="100" y1="59" x2="146" y2="59" stroke="var(--sd-muted)" stroke-width="1.8" stroke-linecap="round"/>
  <rect x="98" y="39" width="50" height="4.5" rx="2.2" fill="var(--sd-accent)" opacity="0.55"><animate attributeName="y" values="39;58;39" dur="1.6s" repeatCount="indefinite"/></rect>
  <text x="123" y="31" text-anchor="middle" font-size="7.2" fill="var(--sd-sub)">轮询日志</text>
  <line x1="154" y1="52" x2="192" y2="52" stroke="var(--sd-accent)" stroke-width="1.6"/>
  <circle r="2.8" cy="52" fill="var(--sd-accent)"><animate attributeName="cx" values="157;189" dur="1.35s" repeatCount="indefinite"/></circle>
  <rect x="192" y="6" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-amber)" stroke-width="1.3"/>
  <text x="236" y="21" text-anchor="middle" font-size="8.5" font-weight="600" fill="var(--sd-amber)">官方响应</text>
  <rect x="192" y="40" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.3"/>
  <text x="236" y="55" text-anchor="middle" font-size="8.5" font-weight="700" fill="var(--sd-text)">本地技能响应</text>
  <text x="236" y="37.5" text-anchor="middle" font-size="7.2" font-weight="700" fill="var(--sd-warn)">⇅ 两者抢答</text>
</svg>`

  const XIAOMI_AEC_UPLINK_SVG = `<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="12" width="64" height="42" rx="10" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.6"/>
  <text x="36" y="30" text-anchor="middle" font-size="9.5" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="36" y="44" text-anchor="middle" font-size="7.5" font-weight="600" fill="var(--sd-accent)">纯净 AEC</text>
  <rect x="78" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="8;24;8" dur="1.0s" repeatCount="indefinite"/><animate attributeName="y" values="29;21;29" dur="1.0s" repeatCount="indefinite"/></rect>
  <rect x="86" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="20;8;20" dur="1.12s" repeatCount="indefinite"/><animate attributeName="y" values="23;29;23" dur="1.12s" repeatCount="indefinite"/></rect>
  <rect x="94" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="8;24;8" dur="1.24s" repeatCount="indefinite"/><animate attributeName="y" values="29;21;29" dur="1.24s" repeatCount="indefinite"/></rect>
  <rect x="102" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="20;8;20" dur="1.36s" repeatCount="indefinite"/><animate attributeName="y" values="23;29;23" dur="1.36s" repeatCount="indefinite"/></rect>
  <rect x="110" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="8;24;8" dur="1.48s" repeatCount="indefinite"/><animate attributeName="y" values="29;21;29" dur="1.48s" repeatCount="indefinite"/></rect>
  <text x="96" y="65" text-anchor="middle" font-size="7.5" fill="var(--sd-accent)">纯净音频流</text>
  <rect x="124" y="12" width="82" height="42" rx="10" fill="var(--sd-box-fill)" stroke="var(--sd-stroke)" stroke-width="1.5"/>
  <text x="165" y="30" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">第三方引擎</text>
  <text x="165" y="44" text-anchor="middle" font-size="7.5" fill="var(--sd-accent)">独立唤醒+识别</text>
  <line x1="206" y1="33" x2="228" y2="33" stroke="var(--sd-accent)" stroke-width="1.8"/>
  <circle r="3" cy="33" fill="var(--sd-accent)"><animate attributeName="cx" values="209;225" dur="1.1s" repeatCount="indefinite"/></circle>
  <rect x="228" y="15" width="52" height="36" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="254" y="31" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">独立</text>
  <text x="254" y="43" text-anchor="middle" font-size="8" fill="var(--sd-accent)">响应链路</text>
</svg>`

  const XIAOMI_CLOUD_POLL_SVG = `<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="18" width="60" height="38" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="34" y="34" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="34" y="46" text-anchor="middle" font-size="7.5" fill="var(--sd-sub)">+ 原厂识别</text>
  <path d="M64 26 L94 18 L192 18" fill="none" stroke="var(--sd-amber)" stroke-width="1.6"/>
  <circle r="2.8" fill="var(--sd-amber)">
    <animate attributeName="cx" values="66;94;190" keyTimes="0;0.24;1" dur="1.4s" repeatCount="indefinite"/>
    <animate attributeName="cy" values="26;18;18" keyTimes="0;0.24;1" dur="1.4s" repeatCount="indefinite"/>
  </circle>
  <text x="142" y="13" text-anchor="middle" font-size="7.5" fill="var(--sd-amber)">直接播报</text>
  <path d="M64 48 L90 52" fill="none" stroke="var(--sd-muted)" stroke-width="1.5" stroke-dasharray="3 2"/>
  <rect x="90" y="34" width="68" height="34" rx="11" fill="var(--sd-box-fill)" stroke="var(--sd-stroke)" stroke-width="1.4"/>
  <text x="124" y="49" text-anchor="middle" font-size="8.5" font-weight="700" fill="var(--sd-text)">小米云端</text>
  <text x="124" y="61" text-anchor="middle" font-size="7.2" fill="var(--sd-accent)">轮询接口</text>
  <line x1="158" y1="52" x2="192" y2="52" stroke="var(--sd-accent)" stroke-width="1.5" stroke-dasharray="3 2"/>
  <circle r="2.8" cy="52" fill="var(--sd-accent)"><animate attributeName="cx" values="161;189" dur="1.5s" repeatCount="indefinite"/></circle>
  <rect x="192" y="6" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-amber)" stroke-width="1.3"/>
  <text x="236" y="21" text-anchor="middle" font-size="8.5" font-weight="600" fill="var(--sd-amber)">官方响应</text>
  <rect x="192" y="40" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.3"/>
  <text x="236" y="55" text-anchor="middle" font-size="8.5" font-weight="700" fill="var(--sd-text)">本地技能响应</text>
  <text x="236" y="37.5" text-anchor="middle" font-size="7.2" font-weight="700" fill="var(--sd-warn)">⇅ 两者抢答</text>
</svg>`

  const enhancedCaps: NonNullable<DeviceSummary['speaker_caps']> = {
    inputs: [
      {
        id: 'xiaomi_aivs_hook',
        label: '小爱语音接管',
        description: '使用小爱的语音识别，匹配的指令由技能优先回答。',
        kind: 'transcript',
        diagram_svg: XIAOMI_AIVS_HOOK_SVG,
      },
      {
        id: 'xiaomi_log_poll',
        label: '小爱语音监听',
        description: '从音箱记录中读取指令。小爱和技能可能同时回答。',
        kind: 'transcript',
        diagram_svg: XIAOMI_LOG_POLL_SVG,
      },
      {
        id: 'xiaomi_aec_uplink',
        label: '独立语音识别',
        description: '使用自建语音引擎，支持自定义唤醒词。',
        kind: 'audio_stream',
        diagram_svg: XIAOMI_AEC_UPLINK_SVG,
      },
    ],
    reopen_mic:true,capture_all:true,send_udp:true, outputs: ['pcm_stream', 'media_url', 'native_tts'],
  }

  const cloudCaps: NonNullable<DeviceSummary['speaker_caps']> = {
    inputs: [
      {
        id: 'xiaomi_cloud_poll',
        label: '小米云端识别',
        description: '从小米云端获取语音指令，小爱可能先于技能回答。',
        kind: 'transcript',
        diagram_svg: XIAOMI_CLOUD_POLL_SVG,
      },
    ],
    reopen_mic:false,capture_all:false,send_udp:false, outputs: ['native_tts', 'media_url'],
  }

  const devices: DeviceSummary[] = [
    {
      device_id: 'lx06-demo001',
      name: '客厅小爱音箱 Pro',
      model: 'LX06',
      online: true,
      mode: 'agent',connection:'online',agent_connected:true,
      playback_status: 'playing',
      volume: 42,
      hostname: 'mico-lx06-living',
      agent_version: '0.1.15',
      firmware_version: '1.94.13',
      mic_muted: false,
      sn: 'DEMO/00001',
      vendor: 'xiaomi',
      has_agent: true,
      has_cloud: true,
      hidden: false,
      input_provider_id: 'xiaomi_aivs_hook',
      input_provider_active: 'xiaomi_aivs_hook',
      input_provider_detail: 'embedded xa-aivs-hook.so active in mico_aivs_lab',
      speaker_caps: enhancedCaps,
      active_media: {
        owner_kind: 'skill',
        owner_id: 'music',
        title: '周杰伦 - 晴天',
        state: 'playing',
        resumable: true,
      },
    },
    {
      device_id: 'l05b-demo002',
      name: '卧室小爱 Play 增强版',
      model: 'L05B',
      online: true,
      mode: 'cloud',connection:'online',agent_connected:false,
      playback_status: 'idle',
      volume: 30,
      hostname: '小爱音箱 Play 增强版',
      agent_version: null,
      firmware_version: null,
      mic_muted: null,
      sn: 'DEMO/00002',
      vendor: 'xiaomi',
      has_agent: false,
      has_cloud: true,
      hidden: false,
      input_provider_id: 'xiaomi_cloud_poll',
      input_provider_active: 'xiaomi_cloud_poll',
      input_provider_detail: 'Xiaomi MiNA cloud conversation poller',
      speaker_caps: cloudCaps,
      active_media: null,
    },
  ]

  // Synthetic declarations for the demo's known skill types (not registry authorization).
  const demoPermissions = (id: string): string[] => ({
    schedule: ['proactive'], radio: ['proactive', 'play_media', 'media_control'],
    wol: ['proactive', 'send_udp'], rules: ['compose', 'media_control', 'set_volume', 'play_media', 'send_udp'],
    music: ['proactive', 'play_media', 'media_control'], llm: ['proactive'],
  } as Record<string, string[]>)[id] ?? []
  const presets = new Map(__DEMO_INSTALLED__.map(skill => [skill.id, skill]))
  const skills: SkillSummary[] = structuredClone(__DEMO_INSTALLED__)
  let autoCheck = true
  let checked = new Date(now - 3600000).toISOString()
  type DemoJob = { id: string; kind: string; version: string; status: string; message: string }
  const jobs: DemoJob[] = []
  const emitUpdate = (event_type: string, job: Partial<DemoJob>) => streams.forEach(stream =>
    stream.dispatchEvent(new MessageEvent(event_type, { data: JSON.stringify({ event_type, ...job }) })))
  const catalog = () => __DEMO_REGISTRY__.skills.map(entry => {
    const installed = skills.find(s => s.id === entry.id)
    return { ...entry, runtime_error: presets.has(entry.id) ? null : entry.runtime_error,
      installed: !!installed, installed_version: installed?.version,
      has_update: installed?.source === 'registry' && installed.version !== entry.version,
      blocked_reason: entry.blocked_reason || (!presets.has(entry.id) && entry.runtime_error) || (!entry.compatible ? '当前平台没有安装包' : null) }
  })
  const overview = () => ({
    current: '0.1.15', native_asset: null, auto_check: autoCheck, last_checked: checked, error: null, server_update: true,
    latest: { version: '0.1.16', published_at: new Date(now - 86400000).toISOString(),
      release_url: 'https://github.com/lanx-x/xa-buddy/releases', summary: ['演示版本 · 改进音箱连接稳定性和技能更新体验'] },
    agents: devices.filter(d => d.mode === 'agent' && d.online && d.agent_connected && d.agent_version && d.agent_version !== '0.1.15')
      .map(d => ({ id: d.device_id, current: d.agent_version, version: '0.1.15', arch: 'aarch64' })),
    skills: catalog().filter(s => s.has_update), jobs,
  })

  let dnd: DndPolicy = {
    enabled: true,
    start_time: '23:00',
    end_time: '07:30',
    resume_music_after_interrupt: true,
    schedule: {
      '1': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '2': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '3': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '4': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '5': { enabled: true, start_time: '23:00', end_time: '07:30' },
      '6': { enabled: true, start_time: '23:30', end_time: '09:00' },
      '7': { enabled: true, start_time: '23:30', end_time: '09:00' },
    },
  }

  let httpApiCfg: HttpApiConfig = {
    enabled: true,
    token: 'demo-example-token-0000',
    default_device_id: 'lx06-demo001',
  }
  let serverSettings: ServerSettings = { speaker_server_url: 'http://192.168.1.10:37890' }
  let voiceEngineSnap: VoiceEngineSnapshot = {
    settings: {
      enabled: false,
      url: 'ws://xa-voice:37900/ws',
      token: null,
      wake_mode: 'pretrained',
      global_wake_words: ['你好小伴'],
      oww_models: ['hey_jarvis'],
      oww_threshold: 0.5,
      asr_mode: 'local_sensevoice',
      asr_extra_hotwords: ['小爱搭子', '打开书房灯'],
      asr_remote_url: '',
      asr_remote_api_key: null,
      asr_remote_model: '',
      default_tts_voice: 'zh-CN-XiaoxiaoNeural',
      default_tts_speed: 1.0,
    },
    connected: false,
    last_error: null,
    active_uplinks: [],
    available_oww_models: ['alexa', 'hey_jarvis'],
  }

  let nextLogId = 1
  const serverLogs: ServerLogEntry[] = []
  const pushLog = (category: string, target: string, message: string, level = 'INFO', data: Partial<ServerLogEntry> = {}) => {
    serverLogs.push({ id: nextLogId++, ts_ms: Date.now(), level, target, category,
      event: 'log', fields: {}, message, ...data })
    if (serverLogs.length > 2000) serverLogs.shift()
  }
  pushLog('system', 'xa_server', '演示服务已启动', 'INFO', { ts_ms: now - 300000 })
  pushLog('connection', 'xa_backend::cloud', '音箱已连接', 'INFO', {
    event: 'speaker.connected', device_id: 'l05b-demo002', backend: 'cloud', ts_ms: now - 240000,
  })
  for (const skill of skills.filter(s=>s.enabled)) pushLog('skill','xa_server::skills','技能已启动','INFO',{
    event:'skill.lifecycle',skill_id:skill.id,stream:'system',ts_ms:now-200000,
  })
  const mediaTurn = { device_id:'lx06-demo001',backend:'agent',session_id:'demo-music',dialog_id:'demo-music-1' }
  const mediaTrack = { ...mediaTurn,skill_id:'music',playback_id:'demo-track',media_session_id:'demo-queue' }
  pushLog('conversation','xa_server','收到语音指令','INFO',{
    ...mediaTurn,event:'dialog.started',ts_ms:now-120000,fields:{text:'本地播放音乐'},
  })
  pushLog('playback','xa_server::playback','请求播放媒体','INFO',{
    ...mediaTrack,event:'media.requested',ts_ms:now-119900,fields:{title:'夏夜微风',duration_sec:218,url:'https://example.local/song.mp3'},
  })
  pushLog('playback','xa_server::playback','音箱已接受播放请求','INFO',{
    ...mediaTrack,event:'media.ack',ts_ms:now-119800,
  })
  pushLog('skill','xa_server::skills','技能已处理，无文字或音频回复','INFO',{
    ...mediaTurn,skill_id:'music',event:'skill.responded',ts_ms:now-119710,elapsed_ms:290,fields:{handled:true,response:{handled:true,reply:null}},
  })
  pushLog('conversation','xa_server','本轮处理结束','INFO',{
    ...mediaTurn,event:'dialog.finished',ts_ms:now-119700,fields:{handled:true},
  })
  pushLog('playback','xa_server::playback','启动阶段收到播放结束信号，暂不切歌','WARN',{
    ...mediaTrack,event:'media.early_finish',ts_ms:now-118800,elapsed_ms:1100,fields:{reported_playing:false},
  })
  const demoTurn = (turn: number, offset: number, category: string, event: string, message: string, fields = {}) =>
    pushLog(category,'xa_server',message,'INFO',{
      event, ts_ms:now-90000+offset,session_id:'demo-chat',dialog_id:'demo-turn-'+turn,
      device_id:'lx06-demo001',backend:'agent',skill_id:'rules',fields,
      playback_id: ['audio','playback'].includes(category) ? 'demo-clip-'+turn : undefined,
    })
  demoTurn(1,0,'conversation','dialog.started','收到语音指令',{text:'这瓜保熟吗'})
  demoTurn(1,25,'skill','skill.responded','技能返回了音频回复',{handled:true,actions:1,response:{handled:true,actions:[{type:'play_audio',expect_reply:{},source:{type:'file',path:'part1.mp3'}}]}})
  demoTurn(1,32,'audio','audio.registered','已创建音频中转地址')
  demoTurn(1,3800,'playback','playback.finished','回复音频播放完成')
  demoTurn(1,4000,'conversation','mic.opened','已重新开麦')
  demoTurn(1,4001,'conversation','dialog.finished','本轮处理结束',{awaiting_reply:true,handled:true})
  demoTurn(2,7000,'conversation','dialog.started','收到语音指令',{text:'我问你这瓜保熟吗'})
  demoTurn(2,7050,'skill','skill.responded','技能返回了音频回复',{handled:true,actions:1,response:{handled:true,actions:[{type:'play_audio',source:{type:'file',path:'part2.mp3'}}]}})
  demoTurn(2,9500,'playback','playback.finished','回复音频播放完成')
  demoTurn(2,9510,'conversation','dialog.finished','本轮处理结束',{handled:true})
  pushLog('connection','xa_backend::cloud','连接中断，正在重试','WARN',{device_id:'l05b-demo002',backend:'cloud',ts_ms:now-30000})

  const panelApi = createDemoPanelApi(devices, (id, event, data) => {
    for (const stream of streams) {
      if (stream instanceof DemoEventSource && stream.url === `/skills/${id}/api/events`) {
        stream.dispatchEvent(new MessageEvent(event, { data: JSON.stringify(data) }))
      }
    }
  }, skills)

  const demoFetch: typeof window.fetch = async (input, init) => {
    const rawUrl =
      typeof input === 'string'
        ? input
        : 'href' in input
          ? input.href
          : input.url
    const parsed = new URL(rawUrl, window.location.origin)
    const path = parsed.pathname
    const method = (init?.method || (typeof input !== 'string' && 'method' in input ? input.method : 'GET')).toUpperCase()

    // Let non-API static assets pass through to real fetch
    if (!path.startsWith('/api/') && !path.startsWith('/skills/')) {
      return realFetch(input, init)
    }

    const panel = path.match(/^\/skills\/([^/]+)\/api(?:\/(.*))?$/)
    if (panel) {
      const skill = skills.find(s => s.id === panel[1] && s.enabled && s.status === 'running')
      if (!skill) return jsonResp({ error: '技能未启用' }, 404)
      return panelApi(skill.id, panel[2] || '', method, parsed.searchParams, await readJsonBody(init))
    }

    // ---- Core API ----
    if (path === '/api/v1/devices' && method === 'GET') {
      return jsonResp(devices)
    }
    if (path === '/api/v1/skills' && method === 'GET') {
      return jsonResp(skills)
    }
    if (path === '/api/v1/skills/meta' && method === 'GET') {
      return jsonResp({
        skills_dir: '/app/skills',
        custom_skills_dir: 'data/custom-skills',
      })
    }
    if (path === '/api/v1/skills/deploy/info' && method === 'GET') {
      return jsonResp({
        server_version: '0.1.15',
        os: 'linux',
        arch: 'x86_64',
        libc: 'musl',
        in_docker: true,
        rust_target: 'x86_64-unknown-linux-musl',
        go_os: 'linux',
        go_arch: 'amd64',
        static_binary_required: true,
        custom_skills_dir: 'data/custom-skills',
        deploy_endpoint: '/api/v1/skills/deploy',
        binary_deploy_endpoint: '/api/v1/skills/{id}/binary',
      })
    }
    if (path === '/api/v1/skills/deploy' && method === 'POST') {
      pushLog('skill', 'xa_server::skills', 'deployed skill zip via /api/v1/skills/deploy (Demo)')
      return jsonResp({ ok: true, skills })
    }
    const skillBinaryMatch = path.match(/^\/api\/v1\/skills\/([^/]+)\/binary$/)
    if (skillBinaryMatch && method === 'PUT') {
      const sid = decodeURIComponent(skillBinaryMatch[1])
      const skill = skills.find((s) => s.id === sid)
      if (!skill) return jsonResp({ error: `custom skill \`${sid}\` not found` }, 400)
      skill.source = 'custom'
      pushLog('skill', 'xa_server::skills', `deployed custom skill binary skill=${sid} (Demo)`)
      return jsonResp({ ok: true, skill })
    }
    if (path === '/api/v1/skills/rescan' && method === 'POST') {
      return jsonResp({ ok: true, count: skills.length })
    }
    const skillDeleteMatch = path.match(/^\/api\/v1\/skills\/([^/]+)$/)
    if (skillDeleteMatch && method === 'DELETE') {
      const sid = decodeURIComponent(skillDeleteMatch[1])
      const idx = skills.findIndex((s) => s.id === sid)
      if (idx === -1) return jsonResp({ error: `skill \`${sid}\` not found` }, 404)
      if (skills[idx].source === 'builtin') {
        return jsonResp({ error: '内置技能不支持删除' }, 400)
      }
      if (skills[idx].enabled) {
        return jsonResp({ error: '请先停用该技能后再删除' }, 400)
      }
      skills.splice(idx, 1)
      pushLog('skill', 'xa_server::skills', `deleted custom skill and config skill=${sid} (Demo)`)
      return jsonResp({ deleted: true })
    }
    if (path === '/api/v1/skills/install' && method === 'POST') {
      if (!skills.some((s) => s.id === 'local-demo')) {
        skills.push({
          id: 'local-demo',
          name: '本地技能（示例）',
          version: '0.1.0',
          description: '通过本地上传安装的演示技能',
          icon: '🍉',
          source: 'custom',
          enabled: true,
          status: 'running',
          ui_mount: null,
          permissions: ['proactive', 'set_volume'], granted_permissions: [],
          api_mount: '/skills/local-demo/api',
          triggers: {
            priority: 50,
            keywords: ['测试本地技能'],
            regex: [],
            events: [],
          },
        })
      }
      pushLog('skill', 'xa_server::skills', 'installed custom skill zip local-demo (Demo)')
      return jsonResp(skills)
    }
    if (path === '/api/v1/cloud/xiaomi/status' && method === 'GET') {
      return jsonResp({
        accounts: [
          {
            user_id: '10000**** (Demo)',
            cloud_devices_count: 2,
            last_sync_ms: Date.now() - 30_000,
            last_error: null,
          },
        ],
      })
    }
    if (path === '/api/v1/system/dnd') {
      if (method === 'PUT') {
        const body = await readJsonBody(init)
        dnd = { ...dnd, ...(body as unknown as DndPolicy) }
        pushLog('system', 'xa_server::speaker', 'updated global DND policy (Demo)')
      }
      return jsonResp(dnd)
    }
    if (path === '/api/v1/system/queue' && method === 'GET') {
      const snap: QueueSnapshot = {
        dnd,
        dnd_active_now: false,
        devices: devices.map((d) => ({
          device_id: d.device_id,
          active: d.playback_status === 'playing',
          pending_count: 0,
        })),
      }
      return jsonResp(snap)
    }
    if (path === '/api/v1/system/voice-engine') {
      if (method === 'PUT') {
        const body = await readJsonBody(init)
        voiceEngineSnap = {
          ...voiceEngineSnap,
          settings: {
            ...voiceEngineSnap.settings,
            ...(body as Partial<VoiceEngineSnapshot['settings']>),
          },
        }
      }
      return jsonResp(voiceEngineSnap)
    }
    if (path === '/api/v1/system/http-api') {
      if (method === 'PUT') {
        const body = await readJsonBody(init)
        httpApiCfg = { ...httpApiCfg, ...(body as Partial<HttpApiConfig>) }
      }
      return jsonResp(httpApiCfg)
    }
    if (path === '/api/v1/system/server') {
      if (method === 'PUT') {
        const body = await readJsonBody(init)
        if (typeof body.speaker_server_url === 'string') {
          serverSettings = { speaker_server_url: body.speaker_server_url.trim().replace(/\/+$/, '') }
        }
      }
      return jsonResp(serverSettings)
    }
    if (path === '/api/v1/push' && method === 'POST') {
      pushLog('playback', 'xa_server::api', '请求文字播报')
      return jsonResp({ accepted: true, skipped_reason: null })
    }
    if (path === '/api/v1/logs') {
      if (method === 'DELETE') {
        serverLogs.length = 0
        return jsonResp({ ok: true })
      }
      const params = parsed.searchParams
      const q = (params.get('q') || '').toLowerCase()
      const levels = ['TRACE','DEBUG','INFO','WARN','ERROR']
      const keys = ['category','event','device_id','backend','skill_id','session_id','dialog_id','playback_id','media_session_id'] as const
      const filtered = serverLogs.filter(l =>
        keys.every(k => !params.get(k) || l[k] === params.get(k)) &&
        (params.get('conversations') !== 'true' || (l.session_id && l.dialog_id)) &&
        levels.indexOf(l.level) >= levels.indexOf(params.get('level') || '') &&
        (!q || JSON.stringify(l).toLowerCase().includes(q)))
      return jsonResp({ logs: filtered.slice(-Math.min(2000,Math.max(1,Number(params.get('tail') || 300)))) })
    }
    if (path === '/api/v1/updates' || path === '/api/v1/updates/check') {
      if (method === 'PUT') autoCheck = Boolean((await readJsonBody(init)).auto_check)
      if (method === 'POST') {
        checked = new Date().toISOString()
        emitUpdate('update_available', { kind: 'all' })
      }
      return jsonResp(overview())
    }
    const single = path.match(/^\/api\/v1\/skills\/([^/]+)\/update$/)
    const agent = path.match(/^\/api\/v1\/devices\/([^/]+)\/update-agent$/)
    if (method === 'POST' && (single || agent || path === '/api/v1/skills/update-all')) {
      const body = await readJsonBody(init)
      const targets = agent ? overview().agents.filter(a => a.id === agent[1]) :
        overview().skills.filter(s => !s.blocked_reason && (!single || (s.id === single[1] && s.version === body.version)))
      if (!targets.length || targets.some(t => jobs.some(j => j.id === t.id && j.status === 'pending'))) return jsonResp({ error: '没有可用更新' }, 409)
      targets.forEach(({ id, version }, i) => {
        const job = { id, version, kind: agent ? 'agent' : 'skill', status: 'pending', message: agent ? '正在准备并校验助手安装包' : '正在安装' }
        jobs.push(job)
        emitUpdate('update_progress', job)
        if (agent) setTimeout(() => {
          job.message = '等待助手重新连接'
          emitUpdate('update_progress', job)
        }, 450)
        setTimeout(() => {
          if (agent) devices.find(d => d.device_id === id)!.agent_version = version
          else {
            const skill = skills.find(s => s.id === id)
            if (skill) {
              const declared = presets.get(id)?.permissions ?? demoPermissions(id)
              const added = declared.filter(p => !skill.permissions.includes(p))
              if (added.some(p => !skill.granted_permissions.includes(p))) {
                skill.pending_permissions = { version, permissions: added }
                Object.assign(job, { status: 'failed', message: '新版需要新增权限，请在技能中心授权后重试更新' })
                emitUpdate('update_failed', job)
                return
              }
              skill.version = version
              skill.permissions = declared
              skill.pending_permissions = null
            }
          }
          Object.assign(job, { status: 'completed', message: '更新成功' })
          emitUpdate('update_completed', job)
        }, 900 * (i + 1))
      })
      return jsonResp({}, 202)
    }
    if (path === '/api/v1/skill-sources/catalog' && method === 'GET') {
      return jsonResp({ host_platform: 'linux-x86_64-musl', sources: [{ ...__DEMO_REGISTRY__, skills: catalog() }] })
    }
    if (path === '/api/v1/skill-sources/install' && method === 'POST') {
      const request = await readJsonBody(init)
      const entry = __DEMO_REGISTRY__.skills.find(s => s.id === request.id && s.version === request.version)
      if (!entry?.compatible || (!presets.has(entry.id) && entry.runtime_error) || entry.blocked_reason) {
        return jsonResp({ error: entry?.blocked_reason || entry?.runtime_error || '没有可用的安装包' }, 400)
      }
      const { id, name, version, icon, description, keywords } = entry
      const existing = skills.find(s => s.id === id)
      if (existing) {
        return jsonResp({ error: '技能已安装' }, 409)
      } else {
        const preset = presets.get(id)
        skills.push(preset ? { ...structuredClone(preset), granted_permissions: [] } : {
          id, name, version, icon, description, source: 'registry', enabled: true, status: 'running',
          permissions: demoPermissions(id), granted_permissions: [],
          api_mount: `/skills/${id}/api/`, triggers: { priority: 50, keywords, regex: [], events: [] },
        })
      }
      return jsonResp({ skills }, 201)
    }

    // Device actions
    const devControlMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/control$/)
    if (devControlMatch && method === 'POST') {
      const id = decodeURIComponent(devControlMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (!dev) return jsonResp({ error: 'device not found' }, 404)
      if (body.action === 'volume' && typeof body.value === 'number') {
        dev.volume = Math.max(0, Math.min(100, Math.round(body.value)))
        pushLog('playback', 'xa_server::api', `set speaker volume device_id=${id} volume=${dev.volume}`)
      } else if (body.action === 'play') {
        if (!devicePlayback(dev, skills).canResume) return jsonResp({ error: '没有可恢复的媒体' }, 409)
        dev.playback_status = 'playing'
        if (dev.active_media) dev.active_media.state = 'playing'
      } else if (body.action === 'pause') {
        if (!devicePlayback(dev, skills).canPause) return jsonResp({ error: '当前没有正在播放的媒体' }, 409)
        dev.playback_status = 'paused'
        if (dev.active_media) dev.active_media.state = 'paused_by_user'
        else dev.active_media = { owner_kind: 'factory', state: 'paused_by_user', resumable: true }
      }
      return jsonResp({ ok: true, volume: dev.volume })
    }
    const devTtsMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/test-tts$/)
    if (devTtsMatch && method === 'POST') {
      const id = decodeURIComponent(devTtsMatch[1])
      pushLog('playback','xa_server::api','测试播报','INFO',{device_id:id})
      return jsonResp({ accepted: true })
    }
    const devModeMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/mode$/)
    if (devModeMatch && method === 'PUT') {
      const id = decodeURIComponent(devModeMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (
        dev &&
        (body.mode === 'cloud' ||
          body.mode === 'agent')
      ) {
        dev.mode = body.mode
        if (body.mode === 'cloud') {
          dev.speaker_caps = cloudCaps
          dev.input_provider_id = 'xiaomi_cloud_poll'
          dev.input_provider_active = 'xiaomi_cloud_poll'
          dev.input_provider_detail = 'Xiaomi MiNA cloud conversation poller'
        } else {
          dev.speaker_caps = enhancedCaps
          dev.input_provider_id = 'xiaomi_aivs_hook'
          dev.input_provider_active = 'xiaomi_aivs_hook'
          dev.input_provider_detail = 'embedded xa-aivs-hook.so active in mico_aivs_lab'
        }
      }
      return jsonResp(dev)
    }
    const devInputMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/input-provider$/)
    if (devInputMatch && method === 'PUT') {
      const id = decodeURIComponent(devInputMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (dev && typeof body.provider_id === 'string') {
        dev.input_provider_id = body.provider_id
        dev.input_provider_active = body.provider_id
        dev.input_provider_detail =
          body.provider_id === 'xiaomi_aivs_hook'
            ? 'embedded xa-aivs-hook.so active in mico_aivs_lab'
            : body.provider_id === 'xiaomi_log_poll'
              ? 'polling /tmp/mico_aivs_lab/instruction.log (100ms)'
              : body.provider_id === 'xiaomi_aec_uplink'
                ? 'ALSA AEC PCM uplink -> xa-voice (16kHz)'
                : 'Xiaomi MiNA cloud conversation poller'
      }
      return jsonResp(dev)
    }
    const devHideMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/hidden$/)
    if (devHideMatch && method === 'PUT') {
      const id = decodeURIComponent(devHideMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (dev) dev.hidden = Boolean(body.hidden)
      return jsonResp(dev)
    }

    // Skill lifecycle & logs
    const skillActionMatch = path.match(/^\/api\/v1\/skills\/([^/]+)\/(enable|disable|restart|logs|triggers|config|permissions)$/)
    if (skillActionMatch) {
      const sid = decodeURIComponent(skillActionMatch[1])
      const op = skillActionMatch[2]
      const skill = skills.find((s) => s.id === sid)
      if (!skill) return jsonResp({ error: 'skill not found' }, 404)
      if (op === 'permissions' && method === 'PUT') {
        const body = await readJsonBody(init)
        const declared = [...skill.permissions, ...(skill.pending_permissions?.permissions ?? [])]
        if (body.version !== skill.version || body.pending_version !== skill.pending_permissions?.version ||
            !Array.isArray(body.permissions) || body.permissions.some((p: string) => !declared.includes(p))) {
          return jsonResp({ error: '权限或技能版本已变化，请刷新后重试' }, 400)
        }
        skill.granted_permissions = [...new Set<string>(body.permissions)]
        return jsonResp(skill)
      }
      if (op === 'enable') {
        skill.enabled = true
        skill.status = 'running'
        pushLog('skill', 'xa_server::skills', `enabled skill=${sid} (Demo)`)
        return jsonResp({ ok: true, skill })
      }
      if (op === 'disable') {
        skill.enabled = false
        skill.status = 'stopped'
        pushLog('skill', 'xa_server::skills', `disabled skill=${sid} (Demo)`)
        return jsonResp({ ok: true, skill })
      }
      if (op === 'restart') {
        skill.status = 'running'
        pushLog('skill', 'xa_server::skills', `restarted skill=${sid} (Demo)`)
        return jsonResp({ ok: true, skill })
      }
      if (op === 'logs') {
        if (method === 'DELETE') {
          for (let i=serverLogs.length-1; i>=0; i--) if (serverLogs[i].skill_id === sid) serverLogs.splice(i,1)
          return jsonResp({ok:true})
        }
        return jsonResp({skill_id:sid,logs:serverLogs.filter(e=>e.skill_id===sid).slice(-Number(parsed.searchParams.get('tail') || 200))})
      }
      if (op === 'triggers') {
        if (method === 'PUT') {
          const body = await readJsonBody(init)
          skill.triggers = { ...skill.triggers, ...(body as typeof skill.triggers) }
        }
        return jsonResp({ ok: true, triggers: skill.triggers })
      }
      if (op === 'config') {
        return jsonResp({ config: {} })
      }
    }

    return jsonResp({ ok: true })
  }

  window.fetch = demoFetch
  window.__xaDemoFetch = demoFetch
  ;(window as unknown as { EventSource: typeof DemoEventSource }).EventSource = DemoEventSource
}
