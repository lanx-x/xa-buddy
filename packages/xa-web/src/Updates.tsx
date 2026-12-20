import { useCallback, useEffect, useRef, useState } from 'react'
import Modal from './Modal'
import type { RemoteCatalogSkill } from './types'

type Job = { kind: 'skill' | 'agent'; id: string; version: string; status: 'pending' | 'failed' | 'completed'; message: string }
type Overview = {
  auto_check: boolean
  last_checked?: string
  error?: string
  current: string
  native_asset: string | null
  latest?: { version: string; published_at: string; release_url: string; summary: string[] }
  server_update: boolean
  skills: RemoteCatalogSkill[]
  agents: { id: string; current: string; version: string; arch: string }[]
  jobs: Job[]
}
type Prompt = 'server' | 'all' | RemoteCatalogSkill | { agent: string; name: string; version: string; current?: string }

export function sameAgentBase(current?: string, target?: string) {
  return !!current && !!target && current.split('+')[0] === target.split('+')[0]
}

export function formatAgentVersion(version: string) {
  const [base, ...rest] = version.split('+')
  const build = rest.join('+')
  return build ? `v${base} · ${build}` : `v${base}`
}

export function useUpdates(toast: (level: string, message: string) => void) {
  const [data, setData] = useState<Overview>()
  const [checking, setChecking] = useState(false)
  const [prompt, open] = useState<Prompt>()
  const serial = useRef(0)
  const reload = useCallback(async (method: 'GET' | 'PUT' | 'POST' = 'GET', auto?: boolean) => {
    const id = ++serial.current
    if (method === 'POST') setChecking(true)
    try {
      const res = await fetch('/api/v1/updates' + (method === 'POST' ? '/check' : ''), {
        method, headers: { 'Content-Type': 'application/json' },
        body: method === 'PUT' ? JSON.stringify({ auto_check: auto }) : undefined,
      })
      if (!res.ok) throw Error('读取更新信息失败')
      const result = await res.json()
      if (id === serial.current) setData(result)
    } catch {
      if (method !== 'GET') toast('error', '更新服务暂时不可用')
    } finally {
      if (method === 'POST') setChecking(false)
    }
  }, [toast])
  const pending = data?.jobs.some(j => j.status === 'pending')
  useEffect(() => {
    if (!pending) return
    const timer = window.setInterval(() => reload(), 4000)
    return () => window.clearInterval(timer)
  }, [pending, reload])
  const ready = data?.skills.filter(s => !s.blocked_reason) ?? []
  const busy = data?.jobs.some(j => j.kind === 'skill' && j.status === 'pending')
  const dot = (key: string) => {
    const show = key === 'devices' ? data?.agents.length : key === 'skills' ? data?.skills.length : key === 'system' && data?.server_update
    return show ? <span aria-label="有更新" className="inline-block align-middle ml-1.5 rounded-full w-1.5 h-1.5 bg-blue-500" /> : null
  }
  const action = (kind: Job['kind'], id: string, name: string) => {
    const job = data?.jobs.find(j => j.kind === kind && j.id === id)
    const skill = kind === 'skill' && data?.skills.find(s => s.id === id)
    const agent = kind === 'agent' && data?.agents.find(a => a.id === id)
    if (job?.status === 'pending') return <span className="text-xs text-blue-600 dark:text-blue-300">{job.message}…</span>
    if (!skill && !agent && job?.status !== 'failed') return null
    return <div className="flex flex-wrap items-center gap-2 text-xs my-1">
      {skill && (skill.blocked_reason
        ? <span className="text-amber-700 dark:text-amber-300">v{skill.version} · {skill.blocked_reason}</span>
        : <button className="xa-action secondary" disabled={busy} onClick={() => open(skill)}>更新至 v{skill.version}</button>)}
      {agent && <button className="xa-action secondary" onClick={() => open({ agent: id, name, version: agent.version, current: agent.current })}>{sameAgentBase(agent.current, agent.version) ? '更新音箱助手至本地构建' : `更新音箱助手至 v${agent.version.split('+')[0]}`}</button>}
      {job?.status === 'failed' && <span className="break-all text-red-600 dark:text-red-300">{job.message}</span>}
    </div>
  }
  return { data, ready, busy, checking, reload, prompt, open, action, dot }
}

type Model = ReturnType<typeof useUpdates>
export function UpdateSettings({ model, go }: { model: Model; go: (tab: 'devices' | 'skills') => void }) {
  const { data, reload, checking, open } = model
  return <section className="xa-card border bg-white space-y-3 text-sm">
    <div className="flex flex-wrap gap-3 justify-between items-center">
      <h3 className="font-semibold text-base">更新</h3>
      <div className="flex items-center flex-wrap gap-3">
        <label className="inline-flex items-center gap-2"><input type="checkbox" checked={!!data?.auto_check} disabled={!data} onChange={e => reload('PUT', e.target.checked)} />每天自动检查</label>
        <button className="xa-action secondary" disabled={checking} onClick={() => reload('POST')}>{checking ? '检查中…' : '检查更新'}</button>
      </div>
    </div>
    {data && <div className="flex flex-wrap items-center gap-3">
      <span>服务端 v{data.current}</span>
      {data.server_update && <button className="xa-action" onClick={() => open('server')}>查看新版 v{data.latest?.version}</button>}
      {!!data.skills.length && <button className="xa-action secondary" onClick={() => go('skills')}>{data.skills.length} 个技能有新版</button>}
      {!!data.agents.length && <button className="xa-action secondary" onClick={() => go('devices')}>{data.agents.length} 台音箱可更新助手</button>}
      {!data.error && data.last_checked && !data.server_update && !data.skills.length && !data.agents.length && <span>暂无可用更新</span>}
    </div>}
    <p className="text-xs text-slate-500">{data?.last_checked ? '上次检查成功 ' + new Date(data.last_checked).toLocaleString() : '尚未完成检查'} · 仅检查版本，更新需手动确认</p>
    {data?.error && <p className="break-all text-xs text-amber-700 dark:text-amber-300">{data.error}。保留上次成功获取的结果。</p>}
  </section>
}

export function UpdateDialog({ model, voice, host, copy, serverUrl, toast }: {
  model: Model; voice: boolean; host: (el: HTMLDialogElement | null) => void
  copy: (s: string, label: string) => void; serverUrl: string; toast: (level: string, message: string) => void
}) {
  const [all, setAll] = useState(voice)
  const [sending, setSending] = useState(false)
  const { prompt, data, open, ready, reload } = model
  if (!prompt || !data) return null
  const latest = data.latest
  const compose = all ? 'docker compose --profile all' : 'docker compose'
  const command = compose + ' pull && ' + compose + ' up -d'
  const close = () => open(undefined)
  const agent = typeof prompt === 'object' && 'agent' in prompt ? prompt : null
  const items = prompt === 'all' ? ready : typeof prompt === 'object' && 'id' in prompt ? [prompt] : []
  const submit = async () => {
    setSending(true)
    try {
      const url = agent ? '/devices/' + encodeURIComponent(agent.agent) + '/update-agent' :
        prompt === 'all' ? '/skills/update-all' : '/skills/' + encodeURIComponent(items[0].id) + '/update'
      const res = await fetch('/api/v1' + url, { method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(agent ? { server_url: serverUrl.trim().replace(/\/+$/, '') || undefined } : prompt === 'all' ? {} : { version: items[0].version }) })
      if (!res.ok) throw Error((await res.json()).error)
      close()
      await reload()
    } catch (e) { toast('error', e instanceof Error ? e.message : '更新失败') }
    finally { setSending(false) }
  }
  return <Modal size="device" onDismiss={close} onHostChange={host}>
    <header className="xa-dialog-header"><h3 id="title-device" className="font-semibold">{prompt === 'server' ? '更新服务端' : agent ? '更新音箱助手' : '更新技能'}</h3></header>
    <div className="xa-dialog-body space-y-4 text-sm p-5">
      {prompt === 'server' && latest ? <>
        <p>v{data.current} → v{latest.version} · {new Date(latest.published_at).toLocaleDateString()}</p>
        <ul className="list-disc ml-5 break-words">{latest.summary.map((s,i) => <li key={i}>{s}</li>)}</ul>
        <a className="underline" href={latest.release_url} target="_blank" rel="noopener noreferrer">查看发布说明 ↗</a>
        {data.native_asset ? <>
          <p>从发布附件下载 <code className="break-all">{data.native_asset}</code>，按 checksums.txt 核对文件。停止服务，替换程序并恢复执行权限，再用原配置和数据目录启动。</p>
        </> : <>
        <p>在部署目录执行以下命令。保留原有 XA_RUNTIME 设置。若固定了版本，请先将 .env 中的 XA_VERSION 改为 {latest.version}。</p>
        <label className="inline-flex items-center gap-2"><input type="checkbox" checked={all} onChange={e => setAll(e.target.checked)} />同时更新独立语音引擎</label>
        <pre className="whitespace-pre-wrap break-all p-3 bg-slate-100 dark:bg-slate-800 rounded">{command}</pre>
        <button className="xa-action" onClick={() => copy(command, '更新命令')}>复制更新命令</button>
        </>}
      </> : <>
        {agent ? <p>{sameAgentBase(agent.current, agent.version)
          ? `「${agent.name}」将更新到新的本地助手构建：${agent.current ? formatAgentVersion(agent.current) : '当前版本'} → ${formatAgentVersion(agent.version)}。助手重启时语音服务会短暂中断，重新连接后确认版本。`
          : `「${agent.name}」的助手将更新至 v${agent.version.split('+')[0]}。服务端会优先使用已校验的缓存，缺少安装包时从 GitHub 下载。助手重启时语音服务会短暂中断，重新连接后确认版本。`}</p> : <>
          {items.map(s => <p key={s.id}>{s.name} · v{s.installed_version} → v{s.version}{s.size ? ' · ' + (s.size / 1048576).toFixed(1) + ' MB' : ''}</p>)}
          <p>启用中的技能将依次重启，停用的技能保持停用。配置和数据会保留。启动失败时恢复原程序，数据不会回退。</p>
        </>}
        <button disabled={sending} className="xa-action" onClick={submit}>确认更新</button>
      </>}
    </div>
  </Modal>
}
