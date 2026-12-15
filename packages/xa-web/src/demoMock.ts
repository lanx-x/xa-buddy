import type {
  DeviceSummary,
  DndPolicy,
  ServerLogEntry,
  SkillSummary,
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
      this.dispatchEvent(ev)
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

  const devices: DeviceSummary[] = [
    {
      device_id: 'lx06-demo001',
      name: '客厅小爱音箱 Pro',
      model: 'LX06',
      online: true,
      mode: 'enhanced_lan',
      playback_status: 'playing',
      volume: 42,
      capabilities: ['tts', 'play_url', 'pcm_stream', 'wol'],
      host: '192.168.1.88',
      ws_port: 9090,
      hostname: 'mico-lx06-living',
      agent_version: '0.1.0-beta.0',
      firmware_version: '1.94.13',
      mic_muted: false,
      sn: 'DEMO/00001',
      vendor: 'xiaomi',
      has_lan: true,
      has_cloud: true,
      hidden: false,
      input_provider_id: 'xiaomi_aivs_hook',
      input_provider_active: 'xiaomi_aivs_hook',
      input_provider_detail: 'embedded xa-aivs-hook.so active in mico_aivs_lab',
      speaker_caps: {
        inputs: [
          {
            id: 'xiaomi_aivs_hook',
            label: '小米进程劫持（推荐）',
            description: '在音箱 JSON 解析层同步匹配触发词并零漏音丢弃官方回复',
            kind: 'transcript',
          },
          {
            id: 'xiaomi_log_poll',
            label: '小米日志监听（兜底）',
            description: '轮询原厂 ASR 识别日志并配合静音抑制',
            kind: 'transcript',
          },
          {
            id: 'xiaomi_aec_uplink',
            label: '原厂拾音 + 独立语音引擎',
            description: '将音箱原生 AEC 纯净音频上行至 xa-voice 进行自定义唤醒与识别',
            kind: 'audio_stream',
          },
        ],
        outputs: ['pcm_stream', 'media_url', 'native_tts'],
      },
    },
    {
      device_id: 'l05b-demo002',
      name: '卧室小爱 Play 增强版',
      model: 'L05B',
      online: true,
      mode: 'cloud',
      playback_status: 'idle',
      volume: 30,
      capabilities: ['tts', 'play_url'],
      host: null,
      ws_port: null,
      hostname: '小爱音箱 Play 增强版',
      agent_version: null,
      firmware_version: null,
      mic_muted: null,
      sn: 'DEMO/00002',
      vendor: 'xiaomi',
      has_lan: false,
      has_cloud: true,
      hidden: false,
      input_provider_id: 'xiaomi_cloud_poll',
      input_provider_active: 'xiaomi_cloud_poll',
      input_provider_detail: 'Xiaomi MiNA cloud conversation poller',
    },
  ]

  const skills: SkillSummary[] = [
    {
      id: 'music',
      name: '本地音乐库',
      version: '0.1.0',
      description: '对接 Jellyfin / Plex / Subsonic / 飞牛音乐，支持语音点歌、歌单连播与队列控制',
      icon: '🎵',
      source: 'builtin',
      enabled: true,
      status: 'running',
      ui_mount: `${base}skills/music/ui/index.html`,
      api_mount: '/skills/music/api',
      triggers: {
        priority: 40,
        keywords: ['本地播放', '本地歌单', '本地下一首', '本地上一首', '本地停止'],
        regex: [],
        events: ['playback_finished', 'playback_state_changed'],
      },
    },
    {
      id: 'radio',
      name: '网络电台',
      version: '0.1.0',
      description: '收听中国广播（云听 radio.cn）直播频道，支持收藏与语音点播',
      icon: '📻',
      source: 'builtin',
      enabled: true,
      status: 'running',
      ui_mount: `${base}skills/radio/ui/index.html`,
      api_mount: '/skills/radio/api',
      triggers: {
        priority: 45,
        keywords: ['播放电台', '听广播', '中国之声', '经济之声', '音乐之声'],
        regex: [],
        events: [],
      },
    },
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
        keywords: ['今天日程', '今天有什么日程', '明天日程', '本周日程'],
        regex: [],
        events: [],
      },
    },
    {
      id: 'llm',
      name: '大模型对话',
      version: '0.1.0',
      description: '接入 OpenAI / DeepSeek / 通义千问 / Ollama，支持多模型切换与网页对话',
      icon: '🤖',
      source: 'builtin',
      enabled: true,
      status: 'running',
      ui_mount: `${base}skills/llm/ui/index.html`,
      api_mount: '/skills/llm/api',
      triggers: {
        priority: 100,
        keywords: ['问一下', '请问', '帮我查'],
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
        keywords: ['打开书房灯', '播报室内温度'],
        regex: ['^(?:把)?(.+?)调到(\\d+)度$'],
        events: [],
      },
    },
    {
      id: 'wol',
      name: '局域网唤醒',
      version: '0.1.0',
      description: '通过语音或面板发送 Wake-on-LAN 魔术包一键唤醒局域网电脑',
      icon: '⚡',
      source: 'builtin',
      enabled: true,
      status: 'running',
      ui_mount: `${base}skills/wol/ui/index.html`,
      api_mount: '/skills/wol/api',
      triggers: {
        priority: 55,
        keywords: ['打开电脑', '唤醒主机', '打开台式机'],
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

  let httpApiCfg = { enabled: true, token: 'xa-demo-token-2026' }
  let voiceEngineCfg = {
    enabled: false,
    ws_url: 'ws://127.0.0.1:37900/ws/audio',
    wake_words: ['hey_jarvis'],
    wake_threshold: 0.5,
  }

  let nextLogId = 10
  const serverLogs: ServerLogEntry[] = [
    {
      id: 1,
      ts_ms: now - 180_000,
      level: 'INFO',
      target: 'xa_server',
      category: 'system',
      message: 'xa-server microkernel started (Demo 演示模式，所有操作仅在浏览器本地模拟)',
    },
    {
      id: 2,
      ts_ms: now - 150_000,
      level: 'INFO',
      target: 'xa_driver::enhanced',
      category: 'device',
      message: 'connected to xa-agent device_id=lx06-demo001 ws_url=ws://192.168.1.88:9090/ws',
    },
    {
      id: 3,
      ts_ms: now - 120_000,
      level: 'INFO',
      target: 'xa_driver::cloud',
      category: 'cloud',
      message: 'xiaomi cloud conversation poller started device_id=l05b-demo002 hardware=L05B interval_ms=1800',
    },
    {
      id: 4,
      ts_ms: now - 60_000,
      level: 'INFO',
      target: 'xa_server::voice',
      category: 'voice',
      message: 'matched voice trigger skill=music device_id=lx06-demo001 text="本地播放港乐经典"',
    },
    {
      id: 5,
      ts_ms: now - 58_000,
      level: 'INFO',
      target: 'xa_skill_music',
      category: 'playback',
      message: 'started music track playback device_id=lx06-demo001 title=相思风雨中 artist=张学友&汤宝如 duration_sec=252',
    },
  ]

  const pushLog = (category: string, target: string, message: string, level = 'INFO') => {
    serverLogs.push({
      id: nextLogId++,
      ts_ms: Date.now(),
      level,
      target,
      category,
      message,
    })
    if (serverLogs.length > 200) serverLogs.shift()
  }

  // ---- Skill-specific demo states ----
  const musicServers = [
    {
      id: 'lib-demo-nas',
      name: '家庭 NAS (Jellyfin)',
      kind: 'jellyfin',
      base_url: 'https://nas.example.local:8096',
      api_key_masked: 'demo****8899',
      username: 'lanx',
      user_id: 'demo-user-1',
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
    public_base_url: null as string | null,
    default_device_id: 'lx06-demo001' as string | null,
  }

  let radioConfig = {
    default_device_id: 'lx06-demo001',
    stream_mode: 'direct',
    public_base_url: null as string | null,
    favorites: [
      {
        id: '639',
        title: '中国之声',
        subtitle: '中央广播电视总台中国之声',
        image: '',
        play_url: 'https://example.invalid/cnr1.m3u8',
        aliases: ['央广中国之声'],
      },
      {
        id: '640',
        title: '经济之声',
        subtitle: '中央广播电视总台经济之声',
        image: '',
        play_url: 'https://example.invalid/cnr2.m3u8',
        aliases: [],
      },
      {
        id: '641',
        title: '音乐之声',
        subtitle: 'MusicRadio 音乐之声',
        image: '',
        play_url: 'https://example.invalid/cnr3.m3u8',
        aliases: [],
      },
    ],
  }
  let radioNowPlaying: Record<string, unknown> | null = null

  let scheduleConfig = {
    subscriptions: [
      {
        id: 'sub-demo-1',
        name: '家庭与工作日历',
        url: 'webcal://calendar.example.local/family.ics',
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
    remind_before_min: 15,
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
      api_key_masked: 'sk-****demo',
      is_default: true,
    },
    {
      id: 'ollama',
      name: '本地 Ollama (Qwen2.5)',
      base_url: 'http://192.168.1.10:11434/v1',
      model: 'qwen2.5:7b',
      api_key_masked: 'ollama',
      is_default: false,
    },
  ]
  let llmSettings = {
    system_prompt: '你是运行在小爱音箱上的家庭语音助手，请用简洁口语化的中文回答。',
    max_history: 10,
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
        id: 'wh-1',
        name: '打开书房灯',
        enabled: true,
        match_mode: 'keyword',
        pattern: '打开书房灯',
        method: 'POST',
        url: 'http://homeassistant.local:8123/api/webhook/study_light_on',
        headers: {},
        body_template: '{"text":"{{text}}","device":"{{device_id}}"}',
        timeout_sec: 8,
        ignore_response: true,
        fixed_reply: '好的，已为你打开书房灯',
      },
      {
        id: 'wh-2',
        name: '播报室内温度',
        enabled: true,
        match_mode: 'keyword',
        pattern: '播报室内温度',
        method: 'GET',
        url: 'http://homeassistant.local:8123/api/webhook/room_temp',
        headers: {},
        body_template: '',
        timeout_sec: 8,
        ignore_response: false,
        fixed_reply: '',
      },
    ],
  }

  let wolConfig = {
    hosts: [
      {
        name: '书房台式机',
        aliases: ['电脑', '主机', '台式机'],
        mac: 'AA:BB:CC:DD:EE:FF',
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
      return jsonResp({ devices })
    }
    if (path === '/api/v1/skills' && method === 'GET') {
      return jsonResp({ skills })
    }
    if (path === '/api/v1/skills/meta' && method === 'GET') {
      return jsonResp({
        skills_dir: 'packages/xa-server/xa-skill',
        custom_skills_dir: 'data/custom-skills',
      })
    }
    if (path === '/api/v1/skills/rescan' && method === 'POST') {
      return jsonResp({ ok: true, count: skills.length })
    }
    if (path === '/api/v1/agent/info' && method === 'GET') {
      return jsonResp({
        available: true,
        version: '0.1.0-beta.0',
        arches: ['aarch64', 'armv7'],
      })
    }
    if (path === '/api/v1/cloud/xiaomi/status' && method === 'GET') {
      return jsonResp({
        accounts: [
          {
            user_id: '19288**** (Demo)',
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
        pushLog('system', 'xa_server::arbiter', 'updated global DND policy (Demo)')
      }
      return jsonResp(dnd)
    }
    if (path === '/api/v1/system/queue' && method === 'GET') {
      return jsonResp({
        devices: devices.map((d) => ({
          device_id: d.device_id,
          pending: 0,
          active: d.playback_status === 'playing' ? 'music' : null,
        })),
      })
    }
    if (path === '/api/v1/system/voice-engine') {
      if (method === 'PUT') {
        const body = await readJsonBody(init)
        voiceEngineCfg = { ...voiceEngineCfg, ...(body as typeof voiceEngineCfg) }
      }
      return jsonResp(voiceEngineCfg)
    }
    if (path === '/api/v1/system/http-api') {
      if (method === 'PUT') {
        const body = await readJsonBody(init)
        httpApiCfg = { ...httpApiCfg, ...(body as typeof httpApiCfg) }
      }
      return jsonResp(httpApiCfg)
    }
    if (path === '/api/v1/push' && method === 'POST') {
      const body = await readJsonBody(init)
      pushLog('playback', 'xa_server::api', `demo push speak text=${String(body.text ?? '')}`)
      return jsonResp({ accepted: true, skipped_reason: null })
    }
    if (path === '/api/v1/logs') {
      if (method === 'DELETE') {
        serverLogs.length = 0
        return jsonResp({ ok: true })
      }
      const cat = parsed.searchParams.get('category') || ''
      const q = (parsed.searchParams.get('q') || '').toLowerCase()
      const filtered = serverLogs.filter(
        (l) =>
          (!cat || l.category === cat) &&
          (!q || l.message.toLowerCase().includes(q) || l.target.toLowerCase().includes(q)),
      )
      return jsonResp({ logs: filtered })
    }
    if (path === '/api/v1/skill-sources/catalog' && method === 'GET') {
      return jsonResp({ sources: [], items: [] })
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
        pushLog('playback', 'xa_driver', `set speaker volume device_id=${id} volume=${dev.volume}`)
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
      const body = await readJsonBody(init)
      pushLog('playback', 'xa_server::api', `test TTS device_id=${id} text="${String(body.text ?? '')}"`)
      return jsonResp({ accepted: true })
    }
    const devModeMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/mode$/)
    if (devModeMatch && method === 'PUT') {
      const id = decodeURIComponent(devModeMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (dev && (body.mode === 'cloud' || body.mode === 'enhanced_lan')) {
        dev.mode = body.mode
      }
      return jsonResp({ ok: true, device: dev })
    }
    const devInputMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/input-provider$/)
    if (devInputMatch && method === 'PUT') {
      const id = decodeURIComponent(devInputMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (dev && typeof body.provider_id === 'string') {
        dev.input_provider_id = body.provider_id
        dev.input_provider_active = body.provider_id
      }
      return jsonResp({ ok: true, device: dev })
    }
    const devHideMatch = path.match(/^\/api\/v1\/devices\/([^/]+)\/hidden$/)
    if (devHideMatch && method === 'PUT') {
      const id = decodeURIComponent(devHideMatch[1])
      const body = await readJsonBody(init)
      const dev = devices.find((d) => d.device_id === id)
      if (dev) dev.hidden = Boolean(body.hidden)
      return jsonResp({ ok: true, device: dev })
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
        if (method === 'DELETE') return jsonResp({ ok: true })
        return jsonResp({
          logs: [
            {
              ts_ms: Date.now() - 60_000,
              stream: 'stdout',
              line: `INFO xa_skill_${sid}: skill subprocess started (Demo 模式模拟日志)`,
            },
          ],
        })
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
        }
        return jsonResp(radioConfig)
      }
      if (sub === '/status') return jsonResp({ playing: radioNowPlaying })
      if (sub === '/devices') return jsonResp({ devices })
      if (sub === '/catalog/provinces') {
        return jsonResp({
          provinces: [
            { id: '0', name: '央广总台' },
            { id: '110000', name: '北京' },
            { id: '310000', name: '上海' },
            { id: '440000', name: '广东' },
          ],
        })
      }
      if (sub === '/catalog/categories') {
        return jsonResp({
          categories: [
            { id: '0', name: '全部' },
            { id: '1', name: '资讯' },
            { id: '2', name: '音乐' },
            { id: '3', name: '交通' },
          ],
        })
      }
      if (sub === '/catalog/stations') {
        return jsonResp({ stations: radioConfig.favorites })
      }
      if (sub === '/play' && method === 'POST') {
        const b = await readJsonBody(init)
        radioNowPlaying = { title: String(b.title || '中国之声'), device_id: String(b.device_id || 'lx06-demo001') }
        return jsonResp({ ok: true, playing: radioNowPlaying })
      }
      if (sub === '/stop' && method === 'POST') {
        radioNowPlaying = null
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
        }
        return jsonResp(scheduleConfig)
      }
      if (sub === '/today') {
        return jsonResp({
          events: [
            {
              summary: '产品设计周会',
              start_local: '10:30',
              end_local: '11:30',
              location: '会议室 A',
              all_day: false,
            },
            {
              summary: '傍晚取快递 & 买菜',
              start_local: '18:30',
              end_local: '19:00',
              location: '',
              all_day: false,
            },
          ],
        })
      }
      if (sub === '/ics/refresh' && method === 'POST') {
        return jsonResp({ ok: true, events: 2 })
      }
      if (sub === '/test-summary' && method === 'POST') {
        return jsonResp({ ok: true, text: '早上好，今天共有 2 个日程：10点30分产品设计周会，18点30分傍晚取快递。' })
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
            api_key_masked: 'sk-****',
            is_default: false,
          })
          return jsonResp({ ok: true })
        }
        return jsonResp({ providers: llmProviders, settings: llmSettings })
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
          webhookConfig = { ...webhookConfig, ...(b as typeof webhookConfig) }
        }
        return jsonResp(webhookConfig)
      }
      if (sub === '/test' && method === 'POST') {
        return jsonResp({ ok: true, status: 200, action: 'speak', reply: '（Demo）Webhook 测试请求已模拟触发成功' })
      }
      return jsonResp({ ok: true })
    }

    if (path.startsWith('/skills/wol/api')) {
      const sub = path.slice('/skills/wol/api'.length)
      if (sub === '/config') {
        if (method === 'PUT') {
          const b = await readJsonBody(init)
          wolConfig = { ...wolConfig, ...(b as typeof wolConfig) }
        }
        return jsonResp(wolConfig)
      }
      if (sub.startsWith('/wake/') && method === 'POST') {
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
