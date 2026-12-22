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

  const enhancedCaps: NonNullable<DeviceSummary['speaker_caps']> = {
    reopen_mic:true,capture_all:true,send_udp:true, outputs: ['pcm_stream', 'media_url', 'native_tts'],
    native_tts: {
      per_request_voice: true,
      voices: [
        { id: 'XiaoMi_M88', label: '青葱' },
        { id: 'XiaoMi', label: '茉莉' },
        { id: 'AiNiRobot', label: '蜜糖' },
        { id: 'XiaoMi_xinran', label: '泡芙' },
      ],
    },
    audio_session: { duplex: 'full', echo_reference: true },
  }

  const cloudCaps: NonNullable<DeviceSummary['speaker_caps']> = {
    reopen_mic:false,capture_all:false,send_udp:false, outputs: ['native_tts', 'media_url'],
    native_tts: null,
    audio_session: null,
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
      mic_recording: false,
      voice_interaction_state: 'idle',
      voice_audio_uploading: false,
      sn: 'DEMO/00001',
      vendor: 'xiaomi',
      has_agent: true,
      has_cloud: true,
      hidden: false,
      voice_input_mode: 'local',
      tts_voice: null,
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
      mic_recording: false,
      sn: 'DEMO/00002',
      vendor: 'xiaomi',
      has_agent: false,
      has_cloud: true,
      hidden: false,
      voice_input_mode: null,
      tts_voice: null,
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
  let wakeTestEndsAt = 0
  let wakeHitTimer: number | undefined
  const demoSpeakerCounts: Record<string, number> = {
    'tts-vits-zh-aishell3': 174,
    'tts-kokoro-multi-lang-v1_1': 103,
    'tts-vits-zh-hf-fanchen-c': 187,
    'tts-vits-zh-ll': 5,
  }
  let voiceEngineSnap: VoiceEngineSnapshot = {
    settings: {
      schema_version: 2,
      input_mode: 'factory',
      kws: {
        endpoint: 'tcp://xa-voice:10400',
        enabled_wake_words: ['text:demo0001'],
        wake_word_skills: {},
      },
      vad: {
        provider: 'xa_voice',
        endpoint: 'tcp://xa-voice:10700',
        wait_speech_timeout_sec: 5,
        max_record_sec: 30,
      },
      asr: {
        provider: 'wyoming',
        endpoint: 'tcp://xa-voice:10300',
        api_key: null,
        model: 'asr-sensevoice-small',
        language: 'zh',
        requires_external_vad: true,
      },
      tts: {
        provider: 'factory',
        endpoint: 'tcp://xa-voice:10200',
        api_key: null,
        model: 'tts-1',
        voice: 'tts-vits-zh-aishell3',
        speaker: '0',
        speed: 1.0,
        fallback_to_factory: true,
        send_speed_extension: false,
      },
      xa_voice_admin: {
        url: 'http://xa-voice:37900',
        token: null,
      },
      interaction: {
        wake_sound: true,
        wake_reply: true,
        wake_reply_text: '我在',
        wake_led: true,
        continuous_dialog: false,
        allow_barge_in: true,
      },
    },
    connected: false,
    last_error: null,
    legacy_config_reset: false,
    active_uplinks: [],
    wake_conflicts: [],
    wake_test: null,
  }

  let demoXaVoiceModels = [
    {
      id: 'kws-wenetspeech-3.3m',
      kind: 'kws',
      name: 'Sherpa-ONNX WenetSpeech 3.3M',
      description: '中文自定义文本唤醒词（INT8，CPU 实时推理）',
      catalog_version: '2024-01-01',
      languages: ['zh'],
      delivery: 'builtin_oss_only',
      download_bytes: 16500000,
      disk_bytes: 5025604,
      license: 'Apache-2.0 (model metadata)',
      commercial_use: 'gated',
      notice: '镜像唯一预置模型，默认不加载。',
      compatible: true,
      disk_state: 'update_available',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: true,
      active_version: '2024-01-01',
      active_source: 'builtin',
      previous_version: null as string | null,
      has_builtin: true,
      latest_version: '2025-03-15',
      update_available: true,
      actual_disk_bytes: 5025604,
      is_active_for_kind: true,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'kws-zh-en-3m',
      kind: 'kws',
      name: 'Sherpa-ONNX Zipformer zh-en 3M',
      description: '中英双语自定义文本唤醒词（chunk-16 INT8）',
      catalog_version: '2025-12-20',
      languages: ['zh', 'en'],
      delivery: 'on_demand',
      download_bytes: 32885699,
      disk_bytes: 8900000,
      license: 'Upstream unspecified',
      commercial_use: 'gated',
      notice: '按需下载',
      compatible: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '2025-12-20',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: false,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'vad-silero',
      kind: 'vad',
      name: 'Silero VAD',
      description: '轻量级 CPU 语音活动检测模型',
      catalog_version: '5.0',
      languages: ['mul'],
      delivery: 'on_demand',
      download_bytes: 643854,
      disk_bytes: 643854,
      license: 'MIT',
      commercial_use: 'allowed',
      notice: 'MIT',
      compatible: true,
      disk_state: 'installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: true,
      active_version: '5.0',
      active_source: 'downloaded',
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '5.0',
      update_available: false,
      actual_disk_bytes: 643854,
      is_active_for_kind: true,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'asr-sensevoice-small',
      kind: 'asr',
      name: 'SenseVoice Small INT8',
      description: '中英日韩粤多语言离线语音识别',
      catalog_version: '2024-07-17',
      languages: ['zh', 'en'],
      delivery: 'on_demand',
      download_bytes: 240000000,
      disk_bytes: 239549735,
      license: 'FunASR v1.1',
      commercial_use: 'conditional_attribution',
      notice: 'FunASR v1.1',
      compatible: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '2024-07-17',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: true,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'asr-zipformer-zh',
      kind: 'asr',
      name: 'Zipformer-zh INT8（支持热词）',
      description: '中文离线语音识别，支持动态热词增强',
      catalog_version: '2023-06-15',
      languages: ['zh'],
      delivery: 'on_demand',
      download_bytes: 120000000,
      disk_bytes: 116146425,
      license: 'Apache-2.0 code',
      commercial_use: 'gated',
      notice: '支持热词增强',
      compatible: true,
      recommended: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '2023-06-15',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: false,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'tts-vits-zh-aishell3',
      kind: 'tts',
      name: 'VITS AISHELL-3（轻量多音色中文）',
      description: '174 说话人轻量中文 CPU TTS',
      catalog_version: '2024-04-08',
      languages: ['zh'],
      delivery: 'on_demand',
      download_bytes: 31559701,
      disk_bytes: 32500000,
      license: 'AISHELL-3 Apache-2.0',
      commercial_use: 'gated_pending_package_license',
      notice: '按需下载',
      compatible: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '2024-04-08',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: true,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'tts-matcha-zh-baker',
      kind: 'tts',
      name: 'Matcha zh-baker（仅非商用个人）',
      description: '自然女声中文 CPU TTS（仅非商用）',
      catalog_version: '2024-05-02',
      languages: ['zh'],
      delivery: 'on_demand_non_commercial',
      download_bytes: 129331988,
      disk_bytes: 155000000,
      license: 'DataBaker Non-Commercial',
      commercial_use: 'prohibited',
      notice: '仅限非商用个人使用',
      compatible: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '2024-05-02',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: false,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'tts-kokoro-multi-lang-v1_1',
      kind: 'tts',
      name: 'Kokoro v1.1-zh (INT8 · 103 音色)',
      description: '高质量中英双语多音色 CPU TTS（103 个说话人，24kHz 自然音质）',
      catalog_version: '1.1',
      languages: ['zh', 'en'],
      delivery: 'on_demand',
      download_bytes: 147052523,
      disk_bytes: 220000000,
      license: 'Apache-2.0',
      commercial_use: 'allowed',
      notice: '103 个中英双语说话人（sid 0..102），INT8 量化版适合 CPU 实时合成。',
      compatible: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '1.1',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: false,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'tts-vits-zh-hf-fanchen-c',
      kind: 'tts',
      name: 'VITS-ZH-HF-Fanchen-C (187 音色)',
      description: '超多中文音色 VITS CPU TTS（187 个说话人，推理极快）',
      catalog_version: '2024-05-02',
      languages: ['zh'],
      delivery: 'on_demand',
      download_bytes: 119326431,
      disk_bytes: 165000000,
      license: 'Apache-2.0',
      commercial_use: 'allowed',
      notice: '187 个中文说话人（sid 0..186），兼顾音质与低 CPU 延迟。',
      compatible: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '2024-05-02',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: false,
      ref_count: 0,
      occupants: [] as string[],
    },
    {
      id: 'tts-vits-zh-ll',
      kind: 'tts',
      name: 'VITS-ZH-LL (5 音色)',
      description: '精选 5 音色中文 VITS CPU TTS（音质稳定）',
      catalog_version: '2024-05-02',
      languages: ['zh'],
      delivery: 'on_demand',
      download_bytes: 118810709,
      disk_bytes: 165000000,
      license: 'Apache-2.0',
      commercial_use: 'allowed',
      notice: '5 个精选中文说话人（sid 0..4）。',
      compatible: true,
      recommended: true,
      disk_state: 'not_installed',
      runtime_state: 'unloaded',
      error: null as string | null,
      installed: false,
      active_version: null as string | null,
      active_source: null as string | null,
      previous_version: null as string | null,
      has_builtin: false,
      latest_version: '2024-05-02',
      update_available: false,
      actual_disk_bytes: 0,
      is_active_for_kind: false,
      ref_count: 0,
      occupants: [] as string[],
    },
  ]
  let demoWakeWords: Array<{
    id: string
    phrase: string
    boosting_score: number
    trigger_threshold: number
    builtin?: boolean
  }> = [
    { id: 'text:demo0001', phrase: '小爱搭子', boosting_score: 1.5, trigger_threshold: 0.25, builtin: true },
    { id: 'text:demo0002', phrase: '你好小智', boosting_score: 1.5, trigger_threshold: 0.25, builtin: true },
  ]
  let demoOwwModels: Array<{
    id: string
    name: string
    filename: string
    size_bytes: number
    sha256: string
    uploaded_at: number
    available: boolean
    source: string
  }> = []
  let demoHotwords = {
    user_hotwords: ['小爱搭子', '客厅灯'],
    skill_hotwords: ['播放音乐', '早安播报'],
    effective_hotwords: ['小爱搭子', '客厅灯', '播放音乐', '早安播报'],
    active_asr_model: 'asr-sensevoice-small',
    supported_by_active_asr: false,
  }
  let demoLoadPolicy: 'on_demand' | 'manual' | 'resident' = 'on_demand'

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
    ...mediaTurn,event:'dialog.started',ts_ms:now-120000,fields:{text:'本地播放音乐',wake_word:'text:小智小智'},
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
    if (path === '/api/v1/system/voice-engine' || path === '/api/v1/voice/config') {
      if (voiceEngineSnap.wake_test) {
        const seconds = Math.ceil((wakeTestEndsAt - Date.now()) / 1000)
        if (seconds > 0) voiceEngineSnap.wake_test.remaining_sec = seconds
        else voiceEngineSnap.wake_test = null
      }
      if (method === 'PUT') {
        const body = (await readJsonBody(init)) as Partial<VoiceEngineSnapshot['settings']>
        voiceEngineSnap = {
          ...voiceEngineSnap,
          connected: body.input_mode === 'custom',
          legacy_config_reset: false,
          settings: {
            ...voiceEngineSnap.settings,
            ...body,
          },
        }
        const customMode = voiceEngineSnap.settings.input_mode === 'custom'
        for (const dev of devices) {
          if (dev.mode === 'agent' && dev.online) {
            dev.voice_input_mode = customMode ? 'audio_stream' : 'local'
            dev.mic_recording = customMode && dev.mic_muted !== true
            dev.voice_audio_uploading = dev.mic_recording
            dev.voice_interaction_state =
              dev.mic_muted === true ? 'muted' : customMode ? 'monitoring' : 'idle'
          }
        }
      }
      return jsonResp(voiceEngineSnap)
    }
    if (path === '/api/v1/voice/probe' && method === 'POST') {
      const body = await readJsonBody(init)
      if (body.provider === 'openai') {
        return jsonResp({ ok: true, provider: 'openai', models: ['whisper-1', 'FunAudioLLM/SenseVoiceSmall'] })
      }
      return jsonResp({
        ok: true,
        provider: 'wyoming',
        info: {
          wake: [
            {
              name: 'xa-voice-kws',
              installed: true,
              version: '0.3.0',
              models: [
                ...demoWakeWords.map((w) => ({
                  name: w.id,
                  description: w.phrase,
                  phrase: w.phrase,
                  installed: true,
                  version: '2024-01-01',
                  languages: ['zh'],
                })),
                ...demoOwwModels.map((o) => ({
                  name: o.id,
                  description: o.name,
                  phrase: o.name,
                  installed: true,
                  version: '0.5.1',
                  languages: ['mul'],
                })),
              ],
            },
          ],
          asr: [
            {
              name: 'xa-voice-asr',
              installed: true,
              version: '0.3.0',
              requires_external_vad: true,
              supports_transcript_streaming: false,
              models: demoXaVoiceModels
                .filter((m) => m.kind === 'asr')
                .map((m) => ({
                  name: m.id,
                  description: m.description,
                  installed: m.installed,
                  version: m.active_version ?? m.catalog_version,
                  languages: m.languages,
                })),
            },
          ],
          tts: [
            {
              name: 'xa-voice-tts',
              installed: true,
              version: '0.3.0',
              supports_synthesize_streaming: false,
              voices: demoXaVoiceModels
                .filter((m) => m.kind === 'tts')
                .map((m) => ({
                  name: m.id,
                  description: m.description,
                  installed: m.installed,
                  version: m.active_version ?? m.catalog_version,
                  languages: m.languages,
                  speakers: Array.from({ length: demoSpeakerCounts[m.id] ?? 0 }, (_, id) => ({ name: String(id) })),
                })),
            },
          ],
        },
      })
    }
    if (path === '/api/v1/voice/tts/preview' && method === 'POST') {
      return jsonResp({ ok: true })
    }
    if (path === '/api/v1/voice/wake-test/start' && method === 'POST') {
      const body = await readJsonBody(init)
      const test = {
        device_id: String(body.device_id ?? 'lx06-demo001'),
        wake_words: Array.isArray(body.wake_words) ? body.wake_words.map(String) : [],
        remaining_sec: 30,
      }
      if (!test.wake_words.length) return jsonResp({ error: '请选择至少一个测试唤醒词' }, 400)
      voiceEngineSnap.wake_test = test
      wakeTestEndsAt = Date.now() + test.remaining_sec * 1000
      window.clearTimeout(wakeHitTimer)
      wakeHitTimer = window.setTimeout(() => {
        if (Date.now() >= wakeTestEndsAt) return
        const id = test.wake_words[0]
        const phrase = demoWakeWords.find(w => w.id === id)?.phrase ?? demoOwwModels.find(m => m.id === id)?.name
        if (!phrase) return
        const data = JSON.stringify({ device_id: test.device_id, wake_word: phrase, score: 0.95, timestamp_ms: 1500 })
        for (const stream of streams) {
          if (stream instanceof DemoEventSource && stream.url === '/api/v1/events') {
            stream.dispatchEvent(new MessageEvent('wake_test_hit', { data }))
          }
        }
      }, 1500)
      return jsonResp({ ok: true, wake_test: test })
    }
    if (path === '/api/v1/voice/wake-test/stop' && method === 'POST') {
      window.clearTimeout(wakeHitTimer)
      voiceEngineSnap.wake_test = null
      return jsonResp({ ok: true })
    }
    if (path.startsWith('/api/v1/voice/admin/')) {
      const sub = path.slice('/api/v1/voice/admin/'.length)
      if (sub === 'status' && method === 'GET') {
        const loaded = demoXaVoiceModels.filter((m) => m.runtime_state === 'ready').map((m) => m.id)
        return jsonResp({
          version: '0.3.0',
          build_flavor: 'oss',
          status: 'ok',
          cpu_threads: 2,
          load_policy: demoLoadPolicy,
          rss_mb: 28.4 + loaded.length * 48,
          loaded_models_count: loaded.length,
          loaded_models: loaded,
          active_models: { kws: 'kws-wenetspeech-3.3m', vad: 'vad-silero', asr: 'asr-sensevoice-small', tts: 'tts-vits-zh-aishell3' },
          wake_words_count: demoWakeWords.length,
          custom_oww_count: demoOwwModels.length,
        })
      }
      if (sub === 'settings' && method === 'PUT') {
        const body = await readJsonBody(init)
        if (body.load_policy === 'on_demand' || body.load_policy === 'manual' || body.load_policy === 'resident') {
          demoLoadPolicy = body.load_policy
        }
        return jsonResp({ load_policy: demoLoadPolicy })
      }
      if (sub === 'models' && method === 'GET') {
        return jsonResp({ models: demoXaVoiceModels })
      }
      if (sub === 'models/check-updates' && method === 'POST') {
        return jsonResp({ models: demoXaVoiceModels })
      }
      if (sub.startsWith('models/')) {
        const parts = sub.slice('models/'.length).split('/')
        const mid = decodeURIComponent(parts[0])
        const act = parts[1] ?? ''
        const m = demoXaVoiceModels.find((x) => x.id === mid)
        if (!m) return jsonResp({ error: 'model not found' }, 404)
        if (method === 'DELETE') {
          m.installed = false
          m.disk_state = 'not_installed'
          m.runtime_state = 'unloaded'
          m.active_version = null
          m.active_source = null
          return jsonResp(m)
        }
        if (act === 'install' || act === 'update') {
          if (m.active_version) m.previous_version = m.active_version
          m.installed = true
          m.active_version = m.latest_version
          m.active_source = 'downloaded'
          m.disk_state = 'installed'
          m.update_available = false
          m.actual_disk_bytes = m.disk_bytes
          return jsonResp(m)
        }
        if (act === 'load') {
          // Unload other models of same kind
          for (const other of demoXaVoiceModels) {
            if (other.kind === m.kind && other.id !== m.id) other.runtime_state = 'unloaded'
          }
          m.runtime_state = 'ready'
          return jsonResp(m)
        }
        if (act === 'unload') {
          m.runtime_state = 'unloaded'
          return jsonResp(m)
        }
        if (act === 'rollback' && m.previous_version) {
          const cur = m.active_version
          m.active_version = m.previous_version
          m.previous_version = cur
          return jsonResp(m)
        }
        if (act === 'restore-builtin' && m.has_builtin) {
          m.active_version = m.catalog_version
          m.active_source = 'builtin'
          return jsonResp(m)
        }
      }
      if (sub === 'wake-words') {
        if (method === 'GET') return jsonResp({ wake_words: demoWakeWords })
        if (method === 'POST') {
          const body = await readJsonBody(init)
          const phrase = String(body.phrase ?? '').trim()
          const item = {
            id: `text:demo${Date.now().toString(16).slice(-4)}`,
            phrase,
            boosting_score: Number(body.boosting_score ?? 1.5),
            trigger_threshold: Number(body.trigger_threshold ?? (phrase.length <= 2 ? 0.35 : 0.25)),
          }
          demoWakeWords = [...demoWakeWords, item]
          return jsonResp(item, 201)
        }
      }
      if (sub.startsWith('wake-words/') && method === 'DELETE') {
        const wid = decodeURIComponent(sub.slice('wake-words/'.length))
        if (demoWakeWords.some((w) => w.id === wid && w.builtin)) {
          return jsonResp({ error: '内置默认唤醒词不可删除', code: 'builtin_wake_word_protected' }, 400)
        }
        demoWakeWords = demoWakeWords.filter((w) => w.id !== wid)
        return jsonResp({ deleted: wid })
      }
      if (sub === 'wake-models/online' && method === 'GET') {
        const installedIds = new Set(demoOwwModels.map((o) => o.id))
        const catalog = [
          { slug: 'hey_jarvis', name: 'Hey Jarvis', filename: 'hey_jarvis_v0.1.onnx', size_bytes: 203667 },
          { slug: 'alexa', name: 'Alexa', filename: 'alexa_v0.1.onnx', size_bytes: 203667 },
          { slug: 'hey_mycroft', name: 'Hey Mycroft', filename: 'hey_mycroft_v0.1.onnx', size_bytes: 203667 },
          { slug: 'hey_rhasspy', name: 'Hey Rhasspy', filename: 'hey_rhasspy_v0.1.onnx', size_bytes: 203667 },
        ]
        return jsonResp({
          source: 'builtin_fallback',
          wake_models: catalog.map((c) => ({
            ...c,
            id: `oww:${c.slug}`,
            download_url: `https://example.local/openWakeWord/${c.filename}`,
            license: 'CC BY-NC-SA 4.0（仅非商用个人）',
            installed: installedIds.has(`oww:${c.slug}`),
          })),
        })
      }
      if (sub === 'wake-models/install' && method === 'POST') {
        const body = await readJsonBody(init)
        const slug = String(body.slug || 'hey_jarvis').replace(/^oww:/, '')
        const oid = `oww:${slug}`
        if (demoOwwModels.some((o) => o.id === oid)) {
          return jsonResp({ error: `专词模型 ${oid} 已存在` }, 409)
        }
        const item = {
          id: oid,
          name: String(body.display_name || slug),
          filename: `${slug}.onnx`,
          size_bytes: 203667,
          sha256: '0000demo',
          uploaded_at: Math.floor(Date.now() / 1000),
          available: true,
          source: 'online',
        }
        demoOwwModels = [...demoOwwModels, item]
        return jsonResp(item, 201)
      }
      if (sub === 'wake-models') {
        if (method === 'GET') return jsonResp({ wake_models: demoOwwModels })
        if (method === 'POST') {
          const filename = parsed.searchParams.get('filename') || 'custom.onnx'
          const name = filename.replace(/\.onnx$/i, '')
          if (demoOwwModels.some(o => o.id === `oww:${name}`)) return jsonResp({ error: '专词模型已存在' }, 409)
          const item = {
            id: `oww:${name}`,
            name,
            filename,
            size_bytes: init?.body instanceof Blob ? init.body.size : 0,
            sha256: '0000demo',
            uploaded_at: Math.floor(Date.now() / 1000),
            available: true,
            source: 'uploaded',
          }
          demoOwwModels = [...demoOwwModels, item]
          return jsonResp(item, 201)
        }
      }
      if (sub.startsWith('wake-models/') && method === 'DELETE') {
        const oid = decodeURIComponent(sub.slice('wake-models/'.length))
        demoOwwModels = demoOwwModels.filter((o) => o.id !== oid)
        return jsonResp({ deleted: oid })
      }
      if (sub === 'asr-hotwords') {
        if (method === 'GET') return jsonResp(demoHotwords)
        if (method === 'PUT') {
          const body = await readJsonBody(init)
          const user = Array.isArray(body.user_hotwords) ? body.user_hotwords.map(String) : demoHotwords.user_hotwords
          demoHotwords = {
            ...demoHotwords,
            user_hotwords: user,
            effective_hotwords: Array.from(new Set([...user, ...demoHotwords.skill_hotwords])),
          }
          return jsonResp(demoHotwords)
        }
      }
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
    const devTtsVoiceMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/tts-voice$/)
    if (devTtsVoiceMatch && method === 'PUT') {
      const id = decodeURIComponent(devTtsVoiceMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (dev) {
        dev.tts_voice =
          typeof body.voice === 'string' && body.voice.trim() ? body.voice.trim() : null
      }
      return jsonResp(dev)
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
          dev.tts_voice = null
          dev.voice_input_mode = null
        } else {
          dev.speaker_caps = enhancedCaps
          dev.voice_input_mode = 'local'
        }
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
