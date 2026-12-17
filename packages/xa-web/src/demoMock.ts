import type {
  DeviceSummary,
  DndPolicy,
  HostedAgentInfo,
  HttpApiConfig,
  QueueSnapshot,
  ServerLogEntry,
  SkillSummary,
  VoiceEngineSnapshot,
} from './types'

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
    this.url = String(url)
    setTimeout(() => {
      const ev = new Event('open')
      this.onopen?.call(this as unknown as EventSource, ev)
      if (this.readyState === this.CLOSED) return
      this.dispatchEvent(ev)
      const device_id = 'lx06-demo001'
      const turn = { device_id, session_id: 'demo-chat', dialog_id: 'demo-turn-1', text: '这瓜保熟吗' }
      const emit = (event_type: string, data: object) =>
        this.dispatchEvent(new MessageEvent(event_type, { data: JSON.stringify({ event_type, ...data }) }))
      emit('voice_received', turn)
      for (const playback_status of ['playing', 'idle']) {
        emit('device_status', { device_id, change: 'playback', online: true, playback_status })
      }
      emit('mic_opened', { device_id, session_id: turn.session_id, dialog_id: turn.dialog_id })
      emit('voice_activity', { ...turn, matched_skill: 'webhook', failed: false, handled: true,
        elapsed_ms: 4001, reply: null, voiceprint_name: '' })
    }, 50)
  }

  close() {
    this.readyState = 2
  }
}

export function installDemoMock() {
  const realFetch = window.fetch.bind(window)
  const base = (import.meta.env.BASE_URL || '/').replace(/\/?$/, '/')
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
      agent_version: '0.1.3',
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

  const skills: SkillSummary[] = [
    {
      id: 'schedule',
      name: '日程管理',
      version: '0.1.0',
      description: '订阅 webcal:// / .ics 日历，支持按星期配置早间播报与临近日程提醒',
      icon: '📅',
      source: 'builtin',
      enabled: true,
      status: 'running',
      ui_mount: `${base}skills/schedule/ui/index.html`,
      api_mount: '/skills/schedule/api',
      triggers: {
        priority: 50,
        keywords: ['今天有什么日程', '今天有什么安排', '明天有什么日程', '明天有什么安排', '今日日程', '明日日程'],
        regex: [],
        events: [],
      },
    },
    {
      id: 'webhook',
      name: '出站 Webhook',
      version: '0.2.0',
      description: '语音关键词或正则触发外部 HTTP 接口，支持文本播报与音频流直推',
      icon: '🔗',
      source: 'builtin',
      enabled: true,
      status: 'running',
      ui_mount: `${base}skills/webhook/ui/index.html`,
      api_mount: '/skills/webhook/api',
      triggers: {
        priority: 60,
        keywords: ['打开书房灯', '播报室内温度', '显示器切换输入源'],
        regex: ['^显示器切(换)?到(.+)$'],
        events: [],
      },
    },
    {
      id: 'echo',
      name: '固定回复 (Echo)',
      version: '0.1.0',
      description: '添加多条自定义关键词规则，命中任意一条即回复预设的固定语音内容',
      icon: '💬',
      source: 'builtin',
      enabled: true,
      status: 'running',
      ui_mount: `${base}skills/echo/ui/index.html`,
      api_mount: '/skills/echo/api',
      triggers: {
        priority: 95,
        keywords: ['这瓜保熟吗', '家里WiFi密码是多少'],
        regex: [],
        events: [],
      },
    },
  ]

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
      device_id:'lx06-demo001',backend:'agent',skill_id:'webhook',fields,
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

  // ---- Skill-specific demo states ----
  const musicServers = [
    {
      id: 'lib-demo-nas',
      name: '家庭 NAS (Jellyfin)',
      kind: 'jellyfin',
      base_url: 'https://nas.example.local:8096',
      api_key_masked: 'xxxx****0000',
      username: 'demo',
      user_id: 'demo-user-0001',
      library_ids: ['music-lib-1'],
      enabled: true,
    },
  ]
  const musicTracks = [
    {
      server_id: 'lib-demo-nas',
      server_name: '家庭 NAS (Jellyfin)',
      item_id: 'trk-1',
      title: '相思风雨中',
      artist: '张学友 & 汤宝如',
      album: '真情流露',
      duration_sec: 252,
    },
    {
      server_id: 'lib-demo-nas',
      server_name: '家庭 NAS (Jellyfin)',
      item_id: 'trk-2',
      title: '晚秋',
      artist: '黄凯芹',
      album: '传闻',
      duration_sec: 248,
    },
    {
      server_id: 'lib-demo-nas',
      server_name: '家庭 NAS (Jellyfin)',
      item_id: 'trk-3',
      title: '摘星的晚上',
      artist: '李国祥',
      album: '余情未了',
      duration_sec: 244,
    },
  ]
  let musicQueueIdx = 0
  let musicLoopMode = 'list'
  let musicSettings = {
    stream_mode: 'direct',
    default_device_id: 'lx06-demo001' as string | null,
  }

  const radioCatalog = [
    {
      contentId: '639',
      title: '中国之声',
      subtitle: '中央广播电视总台 · 新闻综合频率',
      image: '',
      provinceCode: '0',
      categoryId: '1',
    },
    {
      contentId: '640',
      title: '经济之声',
      subtitle: '中央广播电视总台 · 财经资讯',
      image: '',
      provinceCode: '0',
      categoryId: '1',
    },
    {
      contentId: '641',
      title: '音乐之声',
      subtitle: 'MusicRadio · 流行金曲 24 小时',
      image: '',
      provinceCode: '0',
      categoryId: '2',
    },
    {
      contentId: '642',
      title: '经典音乐广播',
      subtitle: 'FM101.8 · 古典与轻音乐精选',
      image: '',
      provinceCode: '0',
      categoryId: '2',
    },
    {
      contentId: '643',
      title: '中国交通广播',
      subtitle: '全国路况与出行伴侣',
      image: '',
      provinceCode: '0',
      categoryId: '3',
    },
    {
      contentId: '1101',
      title: '北京新闻广播',
      subtitle: 'FM94.5 · 北京权威新闻资讯',
      image: '',
      provinceCode: '110000',
      categoryId: '1',
    },
    {
      contentId: '1102',
      title: '北京音乐广播',
      subtitle: 'FM97.4 · 流行音乐与榜单',
      image: '',
      provinceCode: '110000',
      categoryId: '2',
    },
    {
      contentId: '1103',
      title: '北京交通广播',
      subtitle: 'FM103.9 · 实时路况与一路畅通',
      image: '',
      provinceCode: '110000',
      categoryId: '3',
    },
    {
      contentId: '3101',
      title: '上海动感101',
      subtitle: 'FM101.7 · 华语与欧美流行热歌',
      image: '',
      provinceCode: '310000',
      categoryId: '2',
    },
    {
      contentId: '3102',
      title: '上海交通广播',
      subtitle: 'FM105.7 · 申城出行服务',
      image: '',
      provinceCode: '310000',
      categoryId: '3',
    },
    {
      contentId: '4401',
      title: '广东音乐之声',
      subtitle: 'FM99.3 · 粤语与华语流行经典',
      image: '',
      provinceCode: '440000',
      categoryId: '2',
    },
    {
      contentId: '4402',
      title: '羊城交通台',
      subtitle: 'FM105.2 · 广州实时交通广播',
      image: '',
      provinceCode: '440000',
      categoryId: '3',
    },
  ]

  let radioConfig = {
    default_device_id: 'lx06-demo001',
    default_station_id: '639' as string | null,
    proxy_stream: false,
    stations: [
      {
        content_id: '639',
        title: '中国之声',
        province_code: '0',
        province_name: '国家',
        image: '',
        aliases: ['央广中国之声'],
      },
      {
        content_id: '641',
        title: '音乐之声',
        province_code: '0',
        province_name: '国家',
        image: '',
        aliases: ['央广音乐之声'],
      },
      {
        content_id: '3101',
        title: '上海动感101',
        province_code: '310000',
        province_name: '上海',
        image: '',
        aliases: ['动感101'],
      },
    ],
  }
  let radioNowPlayingList: Array<{
    device_id: string
    content_id: string
    title: string
    subtitle: string
    image: string
    proxied: boolean
  }> = [
    {
      device_id: 'lx06-demo001',
      content_id: '639',
      title: '中国之声',
      subtitle: '中央广播电视总台 · 新闻综合频率',
      image: '',
      proxied: false,
    },
  ]

  let scheduleConfig = {
    ics_subscriptions: [
      {
        id: 'ics-demo-1',
        name: '家庭共享日历',
        url: 'webcal://calendar.example.local/family-demo.ics',
        enabled: true,
      },
      {
        id: 'ics-demo-2',
        name: '个人工作日历',
        url: 'https://calendar.example.local/work-demo.ics',
        enabled: true,
      },
    ],
    daily_summary_enabled: true,
    daily_summary_time: '08:00',
    daily_summary_schedule: {
      '1': { enabled: true, time: '08:00' },
      '2': { enabled: true, time: '08:00' },
      '3': { enabled: true, time: '08:00' },
      '4': { enabled: true, time: '08:00' },
      '5': { enabled: true, time: '08:00' },
      '6': { enabled: true, time: '09:30' },
      '7': { enabled: false, time: '09:30' },
    },
    remind_enabled: true,
    remind_before_minutes: 15,
    refresh_interval_min: 30,
    default_device_id: 'lx06-demo001',
    summary_prompt_prefix: '早上好，为你播报今天的日程安排：',
  }

  let llmProviders = [
    {
      id: 'deepseek',
      name: 'DeepSeek V3',
      base_url: 'https://api.deepseek.com/v1',
      model: 'deepseek-chat',
      api_key_masked: 'sk-xxxx****0000',
      is_default: true,
    },
    {
      id: 'ollama',
      name: '本地 Ollama (Qwen2.5)',
      base_url: 'http://192.168.1.10:11434/v1',
      model: 'qwen2.5:7b',
      api_key_masked: 'xxxx****0000',
      is_default: false,
    },
  ]
  let llmSettings = {
    system_prompt: '你是部署在小爱音箱上的中文语音助手。请用简洁、自然、口语化的中文回答，控制在120字以内，不要使用Markdown符号或列表标记。',
    max_history_turns: 6,
    multi_turn_enabled: true,
    session_timeout_secs: 60,
    default_device_id: 'lx06-demo001',
  }
  let llmHistory = [
    {
      id: 'msg-1',
      role: 'user',
      content: '帮我想一个 15 分钟能做完的晚餐',
      ts_ms: now - 300_000,
    },
    {
      id: 'msg-2',
      role: 'assistant',
      content: '推荐番茄滑蛋盖饭：先炒香番茄出汁，淋入蛋液小火滑熟，撒葱花拌米饭，全程只要十分钟。',
      ts_ms: now - 298_000,
    },
  ]

  let webhookConfig = {
    rules: [
      {
        id: 'wh-display-input',
        name: '显示器切换输入源',
        keywords: ['显示器切换输入源', '切换显示器输入源'],
        regex: ['^显示器切(换)?到(.+)$'],
        method: 'POST',
        url: 'http://192.168.1.50:8787/display/input',
        headers: {},
        body_template: '{"text":"{{text}}","target":"{{match.2}}"}',
        timeout_ms: 8000,
        allow_udp: false,
        ignore_response: true,
        fallback_reply: '好的，已为你切换显示器输入源',
      },
      {
        id: 'wh-study-light',
        name: '打开书房灯',
        keywords: ['打开书房灯'],
        regex: [],
        method: 'POST',
        url: 'http://homeassistant.example.local:8123/api/webhook/study_light_on',
        headers: {},
        body_template: '{"text":"{{text}}","device":"{{device_id}}"}',
        timeout_ms: 8000,
        allow_udp: false,
        ignore_response: true,
        fallback_reply: '好的，已为你打开书房灯',
      },
      {
        id: 'wh-room-temp',
        name: '播报室内温度',
        keywords: ['播报室内温度'],
        regex: [],
        method: 'GET',
        url: 'http://homeassistant.example.local:8123/api/webhook/room_temp',
        headers: {},
        body_template: '',
        timeout_ms: 8000,
        allow_udp: false,
        ignore_response: false,
        fallback_reply: '',
      },
    ],
  }

  let echoConfig = {
    items: [
      {
        id: 'echo-gua',
        name: '买瓜梗',
        keywords: ['这瓜保熟吗', '保熟吗'],
        reply: '我开水果摊的，能卖给你生瓜蛋子',
        enabled: true,
      },
      {
        id: 'echo-wifi',
        name: '访客 Wi-Fi 提示',
        keywords: ['家里WiFi密码是多少', '无线网密码'],
        reply: '访客无线网名称是 Guest，密码是 8 个 8',
        enabled: true,
      },
    ],
  }

  let wolConfig = {
    hosts: [
      {
        name: '书房台式机',
        aliases: ['电脑', '主机', '台式机'],
        mac: '00:11:22:33:44:55',
        broadcast: '192.168.1.255',
        port: 9,
        via_device_id: null as string | null,
      },
    ],
  }

  const demoFetch: typeof window.fetch = async (input, init) => {
    const rawUrl =
      typeof input === 'string'
        ? input
        : input instanceof URL
          ? input.toString()
          : input.url
    const parsed = new URL(rawUrl, window.location.origin)
    const path = parsed.pathname
    const method = (init?.method || (input instanceof Request ? input.method : 'GET')).toUpperCase()

    // Let non-API static assets pass through to real fetch
    if (!path.startsWith('/api/') && !path.startsWith('/skills/')) {
      return realFetch(input, init)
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
        skills_dir: 'packages/xa-server/xa-skill',
        custom_skills_dir: 'data/custom-skills',
      })
    }
    if (path === '/api/v1/skills/deploy/info' && method === 'GET') {
      return jsonResp({
        server_version: '0.1.3',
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
      if (!skills.some((s) => s.id === 'gua-skill')) {
        skills.push({
          id: 'gua-skill',
          name: '买瓜技能（示例）',
          version: '0.1.0',
          description: '通过拖拽上传安装的自定义演示技能',
          icon: '🍉',
          source: 'custom',
          enabled: true,
          status: 'running',
          ui_mount: null,
          api_mount: '/skills/gua-skill/api',
          triggers: {
            priority: 50,
            keywords: ['这瓜保熟吗'],
            regex: [],
            events: [],
          },
        })
      }
      pushLog('skill', 'xa_server::skills', 'installed custom skill zip gua-skill (Demo)')
      return jsonResp({ ok: true, id: 'gua-skill' })
    }
    if (path === '/api/v1/agent/info' && method === 'GET') {
      const info: HostedAgentInfo = {
        available: true,
        arch: 'aarch64',
        version: '0.1.3',
        sha256: null,
        size_bytes: 2_841_600,
        source: 'bundled',
      }
      return jsonResp(info)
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
    if (path === '/api/v1/skill-sources/catalog' && method === 'GET') {
      return jsonResp({
        host_platform: 'linux-x86_64-musl',
        sources: [
          {
            id: 'official',
            name: 'xa-buddy 官方技能仓库',
            url: 'https://lanx-x.github.io/xa-buddy-registry/index.json',
            enabled: true,
            builtin: true,
            ok: true,
            error: null,
            description: '面向 xa-buddy 的扩展与社区技能集合',
            updated_at: '2026-12-15T14:00:00Z',
            skills: [
              {
                id: 'wol',
                name: '局域网唤醒 (WoL)',
                version: '0.1.0',
                description: '语音或接口触发 Wake-on-LAN 魔术包唤醒局域网主机，支持服务端直发与音箱代发',
                author: 'lanx-x',
                icon: '⚡',
                download_url: 'https://github.com/lanx-x/xa-skill-wol/releases/download/v0.1.0/xa-skill-wol-linux-x86_64-musl.zip',
                sha256: '0000000000000000000000000000000000000000000000000000000000000000',
                size: 2457600,
                compatible: true,
                matched_platform: 'linux-x86_64-musl',
                supported_platforms: ['linux-x86_64-musl', 'linux-aarch64-musl'],
                min_server_version: '0.1.3',
                homepage: 'https://github.com/lanx-x/xa-skill-wol',
                keywords: ['唤醒', '开机', '打开电脑', '打开台式机'],
                source_id: 'official',
                source_name: 'xa-buddy 官方技能仓库',
                installed: false,
                installed_version: null,
                has_update: false,
              },
              {
                id: 'demo-podcast',
                name: '播客订阅播放',
                version: '0.2.0',
                description: '订阅 RSS 播客并按语音指令播放最新一期节目（Demo 演示条目）',
                author: 'xa-buddy',
                icon: '🎙️',
                download_url: 'https://example.local/registry/demo-podcast-linux-x86_64-musl.zip',
                sha256: '0000000000000000000000000000000000000000000000000000000000000000',
                size: 4404019,
                compatible: true,
                matched_platform: 'linux-x86_64-musl',
                supported_platforms: ['linux-x86_64-musl', 'linux-aarch64-musl'],
                min_server_version: '0.1.3',
                homepage: 'https://github.com/lanx-x/xa-buddy-registry',
                keywords: ['播放播客', '最新一期'],
                source_id: 'official',
                source_name: 'xa-buddy 官方技能仓库',
                installed: false,
                installed_version: null,
                has_update: false,
              },
              {
                id: 'demo-arm-only',
                name: 'ARM 专用音频工具',
                version: '0.1.0',
                description: '仅提供 ARM64 构建的示例扩展技能，用于展示架构不兼容提示',
                author: 'xa-buddy',
                icon: '🔧',
                download_url: null,
                sha256: null,
                size: null,
                compatible: false,
                matched_platform: null,
                supported_platforms: ['linux-aarch64-musl'],
                min_server_version: '0.1.3',
                homepage: 'https://github.com/lanx-x/xa-buddy-registry',
                keywords: ['音频工具'],
                source_id: 'official',
                source_name: 'xa-buddy 官方技能仓库',
                installed: false,
                installed_version: null,
                has_update: false,
              },
            ],
          },
        ],
      })
    }
    if (path === '/api/v1/skill-sources/install' && method === 'POST') {
      return jsonResp({ skills: [] }, 201)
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
        dev.playback_status = 'playing'
      } else if (body.action === 'pause') {
        dev.playback_status = 'paused'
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
    const skillActionMatch = path.match(/^\/api\/v1\/skills\/([^/]+)\/(enable|disable|restart|logs|triggers|config)$/)
    if (skillActionMatch) {
      const sid = decodeURIComponent(skillActionMatch[1])
      const op = skillActionMatch[2]
      const skill = skills.find((s) => s.id === sid)
      if (!skill) return jsonResp({ error: 'skill not found' }, 404)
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

    // ---- Skill Sub-Panel APIs ----
    if (path.startsWith('/skills/music/api')) {
      const sub = path.slice('/skills/music/api'.length)
      if (sub === '/servers' && method === 'GET') return jsonResp({ servers: musicServers })
      if (sub === '/settings') {
        if (method === 'PUT') {
          const b = await readJsonBody(init)
          musicSettings = { ...musicSettings, ...(b as typeof musicSettings) }
        }
        return jsonResp(musicSettings)
      }
      if (sub === '/playlists' && method === 'GET') {
        return jsonResp({
          playlists: [
            {
              server_id: 'lib-demo-nas',
              server_name: '家庭 NAS (Jellyfin)',
              server_kind: 'jellyfin',
              playlist_id: 'pl-cantopop',
              name: '经典港乐精选',
              track_count: musicTracks.length,
              duration_sec: musicTracks.reduce((a, b) => a + b.duration_sec, 0),
            },
          ],
          errors: [],
        })
      }
      if (sub.endsWith('/tracks') && method === 'GET') {
        return jsonResp({ tracks: musicTracks })
      }
      if (sub.endsWith('/play') && method === 'POST') {
        const b = await readJsonBody(init)
        musicQueueIdx = typeof b.start_index === 'number' ? b.start_index % musicTracks.length : 0
        const playing = musicTracks[musicQueueIdx]
        pushLog('playback', 'xa_skill_music', `demo playing track title=${playing.title}`)
        return jsonResp({ ok: true, playing, track_count: musicTracks.length })
      }
      if (sub === '/search' && method === 'GET') {
        const q = (parsed.searchParams.get('q') || '').toLowerCase()
        const matched = musicTracks.filter(
          (t) =>
            !q ||
            t.title.toLowerCase().includes(q) ||
            t.artist.toLowerCase().includes(q) ||
            t.album.toLowerCase().includes(q),
        )
        return jsonResp({ tracks: matched })
      }
      if (sub === '/queue' && method === 'GET') {
        return jsonResp({
          device_id: musicSettings.default_device_id || 'lx06-demo001',
          current: musicTracks[musicQueueIdx],
          current_index: musicQueueIdx,
          loop_mode: musicLoopMode,
          tracks: musicTracks,
        })
      }
      if (sub === '/queue/control' && method === 'POST') {
        const b = await readJsonBody(init)
        if (b.action === 'next') musicQueueIdx = (musicQueueIdx + 1) % musicTracks.length
        else if (b.action === 'prev')
          musicQueueIdx = (musicQueueIdx + musicTracks.length - 1) % musicTracks.length
        else if (b.action === 'jump' && typeof b.index === 'number')
          musicQueueIdx = b.index % musicTracks.length
        else if (b.action === 'loop_mode' && typeof b.loop_mode === 'string')
          musicLoopMode = b.loop_mode
        return jsonResp({ ok: true, playing: musicTracks[musicQueueIdx] })
      }
      return jsonResp({ ok: true })
    }

    if (path.startsWith('/skills/radio/api')) {
      const sub = path.slice('/skills/radio/api'.length)
      if (sub === '/config') {
        if (method === 'PUT') {
          const b = await readJsonBody(init)
          radioConfig = { ...radioConfig, ...(b as typeof radioConfig) }
          pushLog('skill', 'xa_skill_radio', 'updated radio config (Demo)')
        }
        return jsonResp(radioConfig)
      }
      if (sub === '/status') return jsonResp({ now_playing: radioNowPlayingList })
      if (sub === '/devices') return jsonResp({ devices })
      if (sub === '/catalog/provinces') {
        return jsonResp({
          provinces: [
            { provinceCode: '0', provinceName: '国家' },
            { provinceCode: '110000', provinceName: '北京' },
            { provinceCode: '310000', provinceName: '上海' },
            { provinceCode: '440000', provinceName: '广东' },
          ],
        })
      }
      if (sub === '/catalog/categories') {
        return jsonResp({
          categories: [
            { id: '0', categoryName: '全部' },
            { id: '1', categoryName: '资讯' },
            { id: '2', categoryName: '音乐' },
            { id: '3', categoryName: '交通' },
          ],
        })
      }
      if (sub === '/catalog/stations') {
        const prov = parsed.searchParams.get('province_code') || '0'
        const cat = parsed.searchParams.get('category_id') || '0'
        const matched = radioCatalog.filter(
          (s) =>
            (prov === '0' || s.provinceCode === prov) &&
            (cat === '0' || s.categoryId === cat),
        )
        return jsonResp({ stations: matched })
      }
      if (sub === '/play' && method === 'POST') {
        const b = await readJsonBody(init)
        const devId = String(b.device_id || radioConfig.default_device_id || 'lx06-demo001')
        const cid = String(b.content_id || '639')
        const found = radioCatalog.find((s) => s.contentId === cid)
        const item = {
          device_id: devId,
          content_id: cid,
          title: String(b.title || found?.title || '中国之声'),
          subtitle: found?.subtitle || '直播中',
          image: found?.image || '',
          proxied: !!radioConfig.proxy_stream,
        }
        radioNowPlayingList = [
          ...radioNowPlayingList.filter((x) => x.device_id !== devId),
          item,
        ]
        pushLog('playback', 'xa_skill_radio', `demo playing radio title=${item.title} device_id=${devId}`)
        return jsonResp({ ok: true, now_playing: item })
      }
      if (sub === '/stop' && method === 'POST') {
        const b = await readJsonBody(init)
        const devId = b.device_id ? String(b.device_id) : null
        radioNowPlayingList = devId
          ? radioNowPlayingList.filter((x) => x.device_id !== devId)
          : []
        pushLog('playback', 'xa_skill_radio', `demo stopped radio device_id=${devId ?? 'all'}`)
        return jsonResp({ ok: true })
      }
      return jsonResp({ ok: true })
    }

    if (path.startsWith('/skills/schedule/api')) {
      const sub = path.slice('/skills/schedule/api'.length)
      if (sub === '/config') {
        if (method === 'PUT') {
          const b = await readJsonBody(init)
          scheduleConfig = { ...scheduleConfig, ...(b as typeof scheduleConfig) }
          pushLog('skill', 'xa_skill_schedule', 'updated schedule config (Demo)')
        }
        return jsonResp(scheduleConfig)
      }
      if (sub === '/today') {
        const d0 = new Date()
        const d1 = new Date(d0.getTime() + 86_400_000)
        const fmt = (d: Date) =>
          `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
        return jsonResp({
          today: fmt(d0),
          tomorrow: fmt(d1),
          today_events: [
            {
              title: '产品设计周会',
              start_time: '10:30',
              all_day: false,
              source: '个人工作日历',
              location: '三楼会议室 A',
            },
            {
              title: '牙科复诊预约',
              start_time: '15:00',
              all_day: false,
              source: '家庭共享日历',
              location: '示例口腔诊所',
            },
            {
              title: '傍晚取快递 & 买菜',
              start_time: '18:30',
              all_day: false,
              source: '家庭共享日历',
              location: '',
            },
          ],
          tomorrow_events: [
            {
              title: '物业水电费缴纳截止',
              start_time: '',
              all_day: true,
              source: '家庭共享日历',
              location: '',
            },
            {
              title: '线上技术分享会',
              start_time: '14:00',
              all_day: false,
              source: '个人工作日历',
              location: '线上会议',
            },
          ],
        })
      }
      if (sub === '/ics/refresh' && method === 'POST') {
        pushLog(
          'skill',
          'xa_skill_schedule',
          'refreshed ICS subscriptions url=webcal://calendar.example.local/family-demo.ics events=5',
        )
        return jsonResp({ ok: true, count: 5 })
      }
      if (sub === '/test-summary' && method === 'POST') {
        pushLog('playback', 'xa_skill_schedule', 'demo spoke daily schedule summary')
        return jsonResp({
          ok: true,
          text: '早上好，今天共有 3 个日程：10点30分产品设计周会，15点牙科复诊预约，18点30分傍晚取快递。',
        })
      }
      return jsonResp({ ok: true })
    }

    if (path.startsWith('/skills/llm/api')) {
      const sub = path.slice('/skills/llm/api'.length)
      if (sub === '/providers') {
        if (method === 'POST') {
          const b = await readJsonBody(init)
          llmProviders.push({
            id: String(b.id || `p-${Date.now()}`),
            name: String(b.name || '新模型'),
            base_url: String(b.base_url || ''),
            model: String(b.model || ''),
            api_key_masked: 'sk-xxxx****0000',
            is_default: false,
          })
          return jsonResp({ ok: true })
        }
        return jsonResp({
          providers: llmProviders,
          system_prompt: llmSettings.system_prompt,
          max_history_turns: llmSettings.max_history_turns,
          multi_turn_enabled: llmSettings.multi_turn_enabled,
          session_timeout_secs: llmSettings.session_timeout_secs,
          settings: llmSettings,
        })
      }
      if (sub === '/settings' && method === 'PUT') {
        const b = await readJsonBody(init)
        llmSettings = { ...llmSettings, ...(b as typeof llmSettings) }
        return jsonResp({ ok: true })
      }
      if (sub === '/history') {
        if (method === 'DELETE') {
          llmHistory = []
          return jsonResp({ ok: true })
        }
        return jsonResp({ messages: llmHistory })
      }
      if (sub === '/chat' && method === 'POST') {
        const b = await readJsonBody(init)
        const prompt = String(b.message || b.prompt || '')
        const reply = `（Demo 模拟回复）收到你的提问「${prompt}」。部署真实 xa-server 后即可接入你配置的 DeepSeek / OpenAI / Ollama 模型并在音箱上播报。`
        llmHistory.push({ id: `u-${Date.now()}`, role: 'user', content: prompt, ts_ms: Date.now() })
        llmHistory.push({ id: `a-${Date.now() + 1}`, role: 'assistant', content: reply, ts_ms: Date.now() + 1 })
        return jsonResp({ ok: true, reply })
      }
      return jsonResp({ ok: true })
    }

    if (path.startsWith('/skills/webhook/api')) {
      const sub = path.slice('/skills/webhook/api'.length)
      if (sub === '/config') {
        if (method === 'PUT') {
          const b = await readJsonBody(init)
          webhookConfig = { rules: (b as typeof webhookConfig).rules ?? [] }
        }
        return jsonResp(webhookConfig)
      }
      if (sub === '/test' && method === 'POST') {
        return jsonResp({ matched: true, ok: true, status: 200, content_type: 'application/json',
          response_kind: 'json', actions: [{ type: 'speak', text: '模拟请求成功' }],
          reply: null, parse_error: null, raw_body: '[请查看解析结果，原始动作可能包含鉴权信息]' })
      }
      if (sub === '/status') {
        return jsonResp({ rule_count: webhookConfig.rules.length, active_streams: 0, rules: webhookConfig.rules })
      }
      return jsonResp({ error: '未找到接口' }, 404)
    }

    if (path.startsWith('/skills/echo/api')) {
      const sub = path.slice('/skills/echo/api'.length)
      if (sub === '/config') {
        if (method === 'PUT') {
          const b = await readJsonBody(init)
          echoConfig = { ...echoConfig, ...(b as typeof echoConfig) }
          pushLog('skill', 'xa_skill_echo', 'updated Echo reply rules (Demo)')
        }
        return jsonResp(echoConfig)
      }
      return jsonResp({ ok: true })
    }

    if (path.startsWith('/skills/wol/api')) {
      const sub = path.slice('/skills/wol/api'.length)
      if (sub === '/config') {
        if (method === 'PUT') {
          const b = await readJsonBody(init)
          wolConfig = { ...wolConfig, ...(b as typeof wolConfig) }
          pushLog('skill', 'xa_skill_wol', 'updated WoL host list (Demo)')
        }
        return jsonResp(wolConfig)
      }
      if (sub.startsWith('/wake/') && method === 'POST') {
        const hostName = decodeURIComponent(sub.slice('/wake/'.length))
        pushLog('skill', 'xa_skill_wol', `demo sent WoL magic packet host="${hostName}"`)
        return jsonResp({ ok: true, via: 'server (demo)' })
      }
      return jsonResp({ ok: true })
    }

    return jsonResp({ ok: true })
  }

  window.fetch = demoFetch
  window.__xaDemoFetch = demoFetch
  ;(window as unknown as { EventSource: typeof DemoEventSource }).EventSource = DemoEventSource
}
