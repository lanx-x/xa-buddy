import { useEffect, useState } from 'react'
import type { DeviceSummary, ServerLogEntry as Entry, SkillSummary } from './types'

const reasons: Record<string, string> = {
  user_stop: '用户停止',
  preempted: '切换到其他技能',
  final_reply: '本轮为最终回复',
  unhandled: '技能未接管',
  delivery_failed: '回复失败',
  skill_stopped: '技能停止',
  offline: '音箱离线',
}
const categories: Record<string, string> = {
  connection: '音箱连接',
  conversation: '语音与对话',
  playback: '播报与播放',
  audio: '音频中转',
  skill: '技能',
  system: '系统',
}
const backends: Record<string, string> = { agent: '音箱助手', cloud: '小米云端' }
const levels = ['TRACE', 'DEBUG', 'INFO', 'WARN', 'ERROR']
const time = (e: Entry) => new Date(e.ts_ms).toLocaleTimeString('zh-CN', { hour12: false })
const seconds = (ms: number) => (ms < 1000 ? ms + ' 毫秒' : (ms / 1000).toFixed(1) + ' 秒')

function formatWakeWord(raw: unknown): string {
  const s = typeof raw === 'string' ? raw.trim() : ''
  if (!s) return ''
  return s.replace(/^(text|oww):/, '')
}

function groupBy(rows: Entry[], key: 'session_id' | 'dialog_id') {
  const groups = new Map<string, Entry[]>()
  for (const row of rows) {
    const id = row[key]
    if (!id) continue
    if (!groups.has(id)) groups.set(id, [])
    groups.get(id)!.push(row)
  }
  return Array.from(groups.entries())
}

function outcome(rows: Entry[]) {
  const current = [...rows].reverse()
  const media = current.find((e) => e.event.startsWith('media.'))
  if (media && !current.some((e) => e.event === 'dialog.cancelled' || e.fields.failed)) {
    if (media.event === 'media.early_finish') return '播放过早结束'
    if (media.event === 'media.failed' || media.event === 'media.command_failed') return '播放请求失败'
    if (media.event === 'media.rejected') return '未播放'
    if (media.event === 'media.ack' && !current.some((e) => e.event === 'media.started' && e.playback_id === media.playback_id)) {
      return '尚未确认播放'
    }
  }
  for (let i = rows.length - 1; i >= 0; i--) {
    const e = rows[i]
    switch (e.event) {
      case 'session.timeout':
        return '等待超时'
      case 'dialog.cancelled':
        return '已中断'
      case 'dialog.stopped':
        return '已停止'
      case 'session.ended':
        if (e.fields.reason === 'final_reply' || e.fields.reason === 'unhandled') continue
        return e.fields.reason === 'user_stop' ? '已停止' : '已结束'
      case 'dialog.finished':
        if (e.fields.failed) return '处理失败'
        if (!e.fields.handled) return '未接管'
        return e.fields.awaiting_reply ? '等待回答' : '已完成'
      case 'dialog.started':
        return '处理中'
    }
  }
  return '部分记录'
}

function exportLogs(rows: Entry[]) {
  const url = URL.createObjectURL(new Blob([JSON.stringify(rows, null, 2)], { type: 'application/json' }))
  const a = document.createElement('a')
  a.download = 'xa-logs-' + Date.now() + '.json'
  a.href = url
  a.click()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

function LogLine({ row }: { row: Entry }) {
  const alert = ['WARN', 'ERROR'].includes(row.level)
  return (
    <details className="text-xs py-2 border-b border-slate-100 last:border-0">
      <summary className="cursor-pointer flex flex-wrap items-baseline gap-x-2 gap-y-1">
        <time className="tabular-nums text-slate-500">
          {time(row)}.{String(row.ts_ms % 1000).padStart(3, '0')}
        </time>
        <span className={alert ? 'font-semibold text-rose-600 dark:text-rose-300' : 'text-slate-500'}>
          {row.level}
        </span>
        <span className="font-medium text-accent-700 dark:text-accent-300">
          {categories[row.category] || row.category}
        </span>
        <span className="break-all text-sm">
          {row.message}
          {row.event === 'media.requested' && !!row.fields.title && ' · ' + String(row.fields.title)}
          {row.event === 'media.requested' && !!row.fields.duration_sec && ' · ' + String(row.fields.duration_sec) + ' 秒'}
          {row.event === 'media.early_finish' && !row.fields.reported_playing && ' · 此前未收到播放确认'}
          {row.event === 'skill.responded' && !!row.fields.actions && ' · ' + String(row.fields.actions) + ' 个动作'}
          {row.event === 'session.ended' &&
            reasons[String(row.fields.reason)] &&
            ' · ' + reasons[String(row.fields.reason)]}
          {['dialog.started', 'dialog.stopped'].includes(row.event) &&
            !!row.fields.wake_word &&
            ' · 唤醒词: ' + formatWakeWord(row.fields.wake_word)}
          {['dialog.started', 'dialog.stopped'].includes(row.event) && !!row.fields.text && ' · ' + String(row.fields.text)}
          {row.event === 'skill.responded' && !!row.fields.reply && ' · ' + String(row.fields.reply)}
        </span>
        <span className="text-slate-500 break-all">
          {[
            row.device_id,
            row.skill_id,
            backends[row.backend || ''],
            row.elapsed_ms != null ? seconds(row.elapsed_ms) : '',
          ]
            .filter(Boolean)
            .join(' · ')}
        </span>
      </summary>
      <pre className="bg-slate-50 p-3 rounded-md mt-2 whitespace-pre-wrap break-all">
        {JSON.stringify(row, null, 2)}
      </pre>
    </details>
  )
}

interface Props {
  dialogs: boolean
  devices: DeviceSummary[]
  skills: SkillSummary[]
}
export function RuntimeLogs({ dialogs, devices, skills }: Props) {
  const [rows, setRows] = useState<Entry[]>([])
  const [device, setDevice] = useState('')
  const [skill, setSkill] = useState('')
  const [backend, setBackend] = useState('')
  const [category, setCategory] = useState('')
  const [level, setLevel] = useState('INFO')
  const [search, setSearch] = useState('')
  const [refresh, setRefresh] = useState(true)
  const [revision, reload] = useState(0)
  const [error, setError] = useState('')
  const [limit, setLimit] = useState(100)
  const params = new URLSearchParams({ tail: '2000' })
  if (dialogs) params.set('conversations', 'true')
  else
    for (const [key, value] of Object.entries({
      device_id: device,
      skill_id: skill,
      backend,
      category,
      level,
      q: search.trim(),
    })) {
      if (value) params.set(key, value)
    }
  const url = '/api/v1/logs?' + params
  useEffect(() => {
    const controller = new AbortController()
    let timer: number
    async function load() {
      try {
        const response = await fetch(url, { signal: controller.signal })
        if (!response.ok) throw Error(String(response.status))
        const data = await response.json()
        if (!controller.signal.aborted) {
          setRows(data.logs)
          setError('')
        }
      } catch {
        if (!controller.signal.aborted) setError('读取日志失败，请重试')
      } finally {
        if (refresh && !controller.signal.aborted) timer = window.setTimeout(load, 3000)
      }
    }
    timer = window.setTimeout(load, 150)
    return () => {
      controller.abort()
      clearTimeout(timer)
    }
  }, [url, revision, refresh])
  const names = new Map(devices.map((d) => [d.device_id, d.name || d.device_id]))
  const titles = new Map(skills.map((s) => [s.id, s.name]))
  const groups = dialogs
    ? groupBy(rows, 'session_id')
        .filter(
          ([, entries]) =>
            (!device || entries.some((e) => e.device_id === device)) &&
            (!backend || entries.some((e) => e.backend === backend)) &&
            (!skill || entries.some((e) => e.skill_id === skill)) &&
            (!search.trim() || JSON.stringify(entries).toLowerCase().includes(search.trim().toLowerCase())),
        )
        .reverse()
    : []
  const visible = dialogs ? groups.flatMap(([, entries]) => entries) : rows
  const count = dialogs ? groups.length : rows.length
  async function clear() {
    if (!window.confirm('清空所有系统日志和对话记录？此操作会同时清空技能日志。')) return
    try {
      const response = await fetch('/api/v1/logs', { method: 'DELETE' })
      if (!response.ok) throw Error()
      setRows([])
      reload((v) => v + 1)
    } catch {
      setError('清空失败，请重试')
    }
  }
  return (
    <div className="flex flex-col gap-3 flex-1 min-h-0">
      <div className="xa-card rounded-lg bg-white border border-slate-200 p-3 space-y-3">
        <div className="grid grid-cols-2 lg:grid-cols-4 gap-2 [&>*]:min-w-0 [&>*]:w-full">
          <select aria-label="音箱" value={device} onChange={(e) => setDevice(e.target.value)}>
            <option value="">全部音箱</option>
            {Array.from(names, ([id, name]) => (
              <option key={id} value={id}>
                {name}
              </option>
            ))}
          </select>
          <select aria-label="连接方式" value={backend} onChange={(e) => setBackend(e.target.value)}>
            <option value="">全部连接方式</option>
            {Object.entries(backends).map(([id, name]) => (
              <option key={id} value={id}>
                {name}
              </option>
            ))}
          </select>
          <select aria-label="技能" value={skill} onChange={(e) => setSkill(e.target.value)}>
            <option value="">全部技能</option>
            {Array.from(titles, ([id, name]) => (
              <option key={id} value={id}>
                {name}
              </option>
            ))}
          </select>
          <input
            type="search"
            aria-label="搜索日志"
            placeholder="搜索关键词或编号"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
          />
        </div>
        {!dialogs && (
          <div className="flex flex-wrap gap-1">
            {Object.entries({ '': '全部', ...categories }).map(([id, name]) => (
              <button
                key={id}
                className="xa-option xa-filter"
                aria-pressed={category === id}
                onClick={() => setCategory(id)}
              >
                {name}
              </button>
            ))}
          </div>
        )}
        <div className="flex flex-wrap items-center gap-2">
          {!dialogs && (
            <select aria-label="日志级别" value={level} onChange={(e) => setLevel(e.target.value)}>
              {levels.map((l) => (
                <option key={l} value={l}>
                  {l}
                  {l !== 'ERROR' && ' 及以上'}
                </option>
              ))}
            </select>
          )}
          <span className="text-xs text-slate-500 mr-auto">
            {count} {dialogs ? '次对话' : '条日志'}
          </span>
          <button className="xa-action secondary" aria-pressed={refresh} onClick={() => setRefresh(!refresh)}>
            {refresh ? '暂停刷新' : '继续刷新'}
          </button>
          <button className="xa-action secondary" onClick={() => reload((v) => v + 1)}>
            刷新
          </button>
          <button className="xa-action secondary" disabled={!count} onClick={() => exportLogs(visible)}>
            导出
          </button>
          {!dialogs && (
            <button className="xa-action danger" onClick={clear}>
              全部清空
            </button>
          )}
        </div>
      </div>
      {error && (
        <p role="alert" className="text-rose-600 dark:text-rose-300">
          {error}
        </p>
      )}
      <div className="min-h-0 md:overflow-y-auto space-y-2">
        {!count && !error && (
          <p className="text-center py-10 text-slate-500 text-sm">暂无匹配的{dialogs ? '对话' : '日志'}</p>
        )}
        {dialogs
          ? groups.slice(0, limit).map(([id, entries]) => {
              const turns = groupBy(entries, 'dialog_id')
              const first = entries[0],
                lastTurn = turns[turns.length - 1][1],
                last = lastTurn.find((e) => ['dialog.finished', 'dialog.cancelled', 'dialog.stopped'].includes(e.event)) ?? entries[entries.length - 1]
              const sid =
                entries.find((e) => e.event === 'skill.responded' && e.fields.handled)?.skill_id ||
                entries.find((e) => e.skill_id)?.skill_id ||
                ''
              const speaker = first.device_id || ''
              return (
                <details
                  key={id}
                  className="xa-card bg-white border border-slate-200 rounded-lg px-4 py-3 text-sm"
                >
                  <summary className="cursor-pointer break-words">
                    <span className="tabular-nums text-slate-500">{time(first)}</span>
                    <strong className="mx-2">{names.get(speaker) || speaker}</strong>
                    {titles.get(sid) || sid}
                    <span className="ml-2 text-slate-500">
                      {turns.length} 轮 · {seconds(last.ts_ms - first.ts_ms)} · {outcome(lastTurn)}
                    </span>
                    {turns.map(([dialog, lines]) => {
                      const entry = lines.find((e) => e.event === 'dialog.started' || e.event === 'dialog.stopped')
                      const text = entry?.fields.text
                      const wakeWord = formatWakeWord(
                        entry?.fields.wake_word ?? lines.find((e) => e.fields.wake_word)?.fields.wake_word,
                      )
                      return (typeof text === 'string' && text) || wakeWord ? (
                        <span key={dialog} className="block mt-1 whitespace-pre-wrap break-all">
                          {wakeWord && (
                            <span className="inline-block mr-1.5 px-1.5 py-0.5 rounded text-[11px] font-medium bg-accent-50 text-accent-700 dark:bg-accent-950/60 dark:text-accent-300">
                              {wakeWord}
                            </span>
                          )}
                          {typeof text === 'string' && text ? `「${text}」` : ''}
                        </span>
                      ) : null
                    })}
                  </summary>
                  {turns.map(([dialog, lines], i) => {
                    const wakeWord = formatWakeWord(lines.find((e) => e.fields.wake_word)?.fields.wake_word)
                    return (
                      <section key={dialog} className="mt-3 border-t border-slate-200 pt-3">
                        <h4 className="font-semibold">
                          第 {i + 1} 轮
                          {wakeWord && (
                            <span className="ml-2 text-xs font-normal text-slate-500">
                              唤醒词：{wakeWord}
                            </span>
                          )}
                        </h4>
                        {lines.map((row) => (
                          <LogLine key={row.id} row={row} />
                        ))}
                      </section>
                    )
                  })}
                </details>
              )
            })
          : count > 0 && (
              <div className="xa-card bg-white border border-slate-200 rounded-lg px-3">
                {rows
                  .slice(-limit)
                  .reverse()
                  .map((row) => (
                    <LogLine key={row.id} row={row} />
                  ))}
              </div>
            )}
        {count > limit && (
          <button className="xa-action secondary" onClick={() => setLimit((n) => n + 100)}>
            查看更多
          </button>
        )}
      </div>
    </div>
  )
}
