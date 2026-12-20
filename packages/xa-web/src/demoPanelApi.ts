import type { DeviceSummary, SkillSummary } from './types'

type Data = Record<string, unknown>
const json = (data: unknown, status = 200) => new Response(JSON.stringify(data), {
  status, headers: { 'Content-Type': 'application/json' },
})

/** In-memory sample data for the real released skill panels. No network or device operations. */
export function createDemoPanelApi(
  devices: DeviceSummary[],
  emit: (id: string, event: string, data: Data) => void,
  skills: SkillSummary[],
) {
  const stations = [
    { contentId: 'demo-news', title: '新闻广播（示例）', subtitle: '新闻资讯' },
    { contentId: 'demo-music', title: '音乐广播（示例）', subtitle: '轻松音乐' },
  ]
  const configs: Record<string, Data> = {
    rules: { rules: [{ id: 'demo-rule', name: '问候语', enabled: true, keywords: ['你好'], regex: [],
      steps: [{ type: 'speak', text: '你好，欢迎使用 XA Buddy。' }] }] },
    wol: { hosts: [{ name: '示例电脑', aliases: ['电脑'], mac: '02:00:00:00:00:01',
      broadcast: '192.168.1.255', port: 9, via_device_id: 'server' }] },
    schedule: { daily_summary_enabled: true, daily_summary_time: '07:30', remind_enabled: true,
      remind_before_minutes: 30, ics_subscriptions: [{ id: 'demo-ics', name: '示例日历', url: 'https://example.local/calendar.ics', enabled: true }] },
    radio: { stations: [{ content_id: 'demo-news', province_code: '0', title: stations[0].title, aliases: ['新闻'] }],
      default_station_id: 'demo-news', proxy_stream: false },
  }
  const settings: Record<string, Data> = {
    llm: { max_history_turns: 6, multi_turn_enabled: true, session_timeout_secs: 10, system_prompt: '' },
    music: { stream_mode: 'direct', default_device_id: null },
  }
  const providers: Data[] = [{ id: 'demo-provider', name: '示例模型', aliases: ['助手'],
    base_url: 'https://example.local/v1', model: 'demo-model', api_key_masked: '****', enabled: true, is_default: true }]
  const servers: Data[] = [{ id: 'demo-library', name: '示例音乐库', kind: 'jellyfin',
    base_url: 'https://example.local', api_key_masked: '****', enabled: true }]
  let history: Data[] = []
  const radioPlaying = new Map<string, Data>()
  const queues = new Map<string, Data>()
  const demoTracks = [
    { id: 'demo-song-1', title: '清晨', artist: '示例艺术家', album: '示例专辑', duration_sec: 210, server_id: 'demo-library', server_name: '示例音乐库' },
    { id: 'demo-song-2', title: '微风', artist: '示例艺术家', album: '示例专辑', duration_sec: 185, server_id: 'demo-library', server_name: '示例音乐库' },
  ]
  const date = (offset: number) => {
    const d = new Date()
    d.setDate(d.getDate() + offset)
    return d.toLocaleDateString('sv-SE')
  }
  const unavailable = () => json({ error: 'Demo 仅模拟本地界面，不连接真实服务或音箱。' }, 501)

  return (id: string, path: string, method: string, query: URLSearchParams, body: Data): Response => {
    if (id === 'rules' && path === 'skills') {
      return json({
        skills: skills.map(s => ({
          id: s.id, name: s.name, version: s.version, description: s.description,
          enabled: s.enabled, running: s.enabled && s.status === 'running',
        })),
      })
    }
    if (path === 'config' && configs[id]) {
      if (method === 'PUT') configs[id] = body
      return json(configs[id])
    }
    if (path === 'settings' && settings[id]) {
      if (method === 'PUT') settings[id] = { ...settings[id], ...body }
      return json(settings[id])
    }
    if (id === 'llm' || id === 'music') {
      const collection = id === 'llm' ? 'providers' : 'servers'
      const list = id === 'llm' ? providers : servers
      if (path === collection) {
        if (method === 'POST') {
          const key = String(body.id || crypto.randomUUID())
          const existing = list.find(p => p.id === key)
          // Never retain a submitted credential in the Demo.
          const { api_key, ...fields } = body
          void api_key
          const next = { ...existing, ...fields, id: key, api_key_masked: '****',
            ...(id === 'llm' ? { is_default: existing?.is_default ?? !list.length } : {}) }
          if (existing) Object.assign(existing, next)
          else list.push(next)
        }
        return json({ ...settings[id], [collection]: list })
      }
      const match = path.match(new RegExp('^' + collection + '/([^/]+)(?:/(default|test))?$'))
      if (match) {
        const index = list.findIndex(s => s.id === decodeURIComponent(match[1]))
        if (index < 0) return json({ error: '配置不存在' }, 404)
        if (method === 'DELETE') {
          list.splice(index, 1)
          if (id === 'llm' && !list.some(p => p.is_default) && list[0]) list[0].is_default = true
          return json({ ok: true })
        }
        if (match[2] === 'default') {
          list.forEach((p, i) => p.is_default = i === index)
          return json({ ok: true })
        }
        return unavailable()
      }
    }
    if (id === 'llm') {
      if (path === 'history') {
        if (method === 'DELETE') history = []
        return json({ logs: history })
      }
      if (path === 'chat' && method === 'POST') {
        const provider = providers.find(p => p.id === body.provider_id) ?? providers.find(p => p.is_default)
        if (!provider) return json({ error: '请先添加 Provider' }, 400)
        const turn = { user: String(body.message ?? ''), assistant: '这是一条 Demo 模拟回复，未调用真实大模型。',
          provider_name: provider.name, model: provider.model, session_id: 'web' }
        history = [...history, turn].slice(-50)
        emit(id, 'chat_turn', turn)
        return json(turn)
      }
    }
    if (id === 'schedule' && path === 'today') {
      return json({ today: date(0), tomorrow: date(1),
        today_events: [{ title: '项目讨论', source: '示例日历', start_time: '10:00', location: '会议室' }],
        tomorrow_events: [{ title: '阅读计划', source: '示例日历', start_time: '19:30' }] })
    }
    if (id === 'radio') {
      if (path === 'devices') return json({ devices })
      if (path === 'status') return json({ now_playing: [...radioPlaying.values()] })
      if (path === 'catalog/provinces') return json({ provinces: [{ provinceCode: '0', provinceName: '国家' }] })
      if (path === 'catalog/categories') return json({ categories: [{ id: '0', categoryName: '全部' }] })
      if (path === 'catalog/stations') return json({ stations })
      if (path === 'play' && method === 'POST') {
        const now_playing = { ...body, subtitle: 'Demo 模拟播放' }
        radioPlaying.set(String(body.device_id), now_playing)
        return json({ now_playing })
      }
      if (path === 'stop' && method === 'POST') {
        radioPlaying.delete(String(body.device_id))
        return json({ ok: true })
      }
    }
    if (id === 'music') {
      if (path === 'playlists') return json({ playlists: [] })
      if (path === 'search') {
        const q = (query.get('q') || '').toLowerCase()
        return json({ tracks: demoTracks.filter(t => !q || (t.title + t.artist).toLowerCase().includes(q)) })
      }
      const device = String(body.device_id || query.get('device_id') || 'default')
      const queue = queues.get(device) ?? { tracks: [], current_index: 0, loop_mode: 'list' }
      if (path === 'queue') return json(queue)
      if (path === 'play' && method === 'POST') {
        const tracks = Array.isArray(body.tracks) ? body.tracks : []
        const current_index = Number(body.start_index ?? 0)
        queues.set(device, { ...queue, tracks, current_index })
        return json({ playing: tracks[current_index] })
      }
      if (path === 'queue/control' && method === 'POST') {
        const tracks = Array.isArray(queue.tracks) ? queue.tracks : []
        if (body.action === 'jump') queue.current_index = Number(body.index)
        else if (body.action === 'next' && tracks.length) queue.current_index = (Number(queue.current_index) + 1) % tracks.length
        else if (body.action === 'prev' && tracks.length) queue.current_index = (Number(queue.current_index) + tracks.length - 1) % tracks.length
        else if (body.action === 'loop_mode') queue.loop_mode = body.loop_mode
        queues.set(device, queue)
        return json({ playing: tracks[Number(queue.current_index)] })
      }
    }
    return unavailable()
  }
}
