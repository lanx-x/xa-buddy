import { useEffect, useRef, useState } from 'react'
import type { XaVoiceModelItem as Model } from './types'

type Action = 'install' | 'load' | 'unload' | 'update' | 'rollback' | 'restore-builtin' | 'delete'
type Props = {
  models: Model[]
  kindLabels: Record<Model['kind'], string>
  fmtBytes: (bytes: number) => string
  busyId: string | null
  checkUpdates: () => Promise<void>
  runModelAction: (model: Model, action: Action) => Promise<void>
  uploadOfflineArchive: (model: Model, file: File) => Promise<void>
}

const kinds = ['kws', 'vad', 'asr', 'tts'] as const
const badge = 'rounded px-1.5 py-0.5 text-[11px] font-medium'

export default function VoiceModelList(props: Props) {
  const { models, kindLabels, busyId, checkUpdates } = props
  const [category, setCategory] = useState('')
  const [query, setQuery] = useState('')
  const [installedOnly, setInstalledOnly] = useState(false)
  const list = useRef<HTMLDivElement>(null)
  useEffect(() => {
    function dismissMenu(event: PointerEvent) {
      const menu = list.current?.querySelector<HTMLDetailsElement>('details[open]')
      if (menu && event.target instanceof Node && !menu.contains(event.target)) menu.open = false
    }
    document.addEventListener('pointerdown', dismissMenu)
    return () => document.removeEventListener('pointerdown', dismissMenu)
  }, [])
  const search = query.trim().toLowerCase()
  const filtered = models.filter((m) =>
    (!category || m.kind === category) &&
    (!installedOnly || m.installed) &&
    [m.name, m.id, m.description, kindLabels[m.kind], ...m.languages]
      .some((value) => value.toLowerCase().includes(search)),
  )

  return (
    <div ref={list} className="space-y-4">
      <div className="space-y-2">
        <div className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-2 sm:flex sm:flex-wrap">
          <select aria-label="模型分类" value={category} onChange={(e) => setCategory(e.target.value)}>
            <option value="">全部分类</option>
            {kinds.map((kind) => <option key={kind} value={kind}>{kindLabels[kind]}</option>)}
          </select>
          <input
            type="search"
            className="col-span-2 row-start-1 flex-[1_1_12rem]"
            aria-label="搜索模型"
            placeholder="搜索名称、ID 或语言"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
          />
          <label className="flex min-h-8 cursor-pointer items-center gap-1.5 text-xs text-slate-700">
            <input type="checkbox" checked={installedOnly} onChange={(e) => setInstalledOnly(e.target.checked)} />
            只看已安装
          </label>
          <button type="button" className="xa-action secondary ml-auto col-start-2 row-start-2" onClick={checkUpdates} disabled={busyId !== null}>
            {busyId === 'check-updates' ? '检查中…' : '检查更新'}
          </button>
        </div>
        <p className="text-xs leading-5 text-slate-500">
          模型操作立即生效。卸载可释放内存，已下载的文件会保留。
        </p>
      </div>
      {!filtered.length && (
        <div role="status" className="flex flex-wrap items-center justify-center gap-3 py-6 text-sm text-slate-500">
          {models.length ? '没有符合条件的模型' : '暂无模型'}
          {models.length > 0 && (
            <button type="button" className="xa-action secondary sm" onClick={() => {
              setQuery('')
              setCategory('')
              setInstalledOnly(false)
            }}>清除筛选</button>
          )}
        </div>
      )}
      {kinds.map((kind) => {
        const group = filtered
          .filter((m) => m.kind === kind)
          .sort((a, b) => Number(!!b.recommended) - Number(!!a.recommended))
        if (!group.length) return null
        return (
          <section key={kind} className="space-y-2">
            <h4 className="text-sm font-semibold text-slate-700">
              {kindLabels[kind]} <span className="font-normal text-slate-500">{group.length}</span>
            </h4>
            <div className="divide-y divide-[var(--divider)] rounded-[3px] border border-slate-200 bg-white">
              {group.map((model) => <ModelRow key={model.id} {...props} model={model} />)}
            </div>
          </section>
        )
      })}
    </div>
  )
}

function ModelRow({ model: m, busyId, fmtBytes, runModelAction, uploadOfflineArchive }: Props & { model: Model }) {
  const file = useRef<HTMLInputElement>(null)
  const more = useRef<HTMLDetailsElement>(null)
  const ready = m.runtime_state === 'ready'
  const failed = m.runtime_state === 'failed'
  const progress = m.download_progress
  const downloading = m.disk_state === 'downloading' || !!progress
  const percent = progress?.percent == null ? null : Math.min(100, Math.max(0, progress.percent))
  const stage = progress?.stage === 'extracting' ? '解压中…'
    : progress?.stage === 'verifying' ? '校验中…'
    : percent == null ? '下载中…' : `下载中 ${percent.toFixed(1)}%`
  const changing = m.runtime_state === 'loading' || m.runtime_state === 'unloading'
  const disabled = busyId !== null || downloading || changing
  const primary = !m.installed ? 'install' : ready ? 'unload' : 'load'
  const labels = { install: '下载', unload: '卸载', load: failed ? '重试' : '加载' }
  const pending = { install: '下载中…', unload: '卸载中…', load: '加载中…' }
  const state = {
    ready: '已加载', loading: '加载中', unloading: '卸载中', failed: '加载失败',
    unloaded: m.installed ? '已安装 · 未加载' : '未安装',
  }
  const actions: { action: Action | 'upload'; label: string }[] = []
  if (!m.installed) {
    actions.push({ action: 'upload', label: '导入离线包' })
  } else {
    if (m.update_available) actions.push({ action: 'update', label: `更新至 ${m.latest_version}` })
    if (m.previous_version) actions.push({ action: 'rollback', label: `回退至 ${m.previous_version}` })
    if (m.active_source !== 'builtin') {
      if (m.has_builtin) actions.push({ action: 'restore-builtin', label: '恢复预置' })
      actions.push({ action: 'delete', label: '删除' })
    }
  }

  return (
    <article
      className={`flex flex-col gap-2 p-3 sm:flex-row sm:items-start sm:gap-3 ${downloading ? 'xa-model-downloading' : ''}`}
      style={downloading ? { backgroundSize: `${percent ?? 100}% 100%` } : undefined}
    >
      <div className="min-w-0 flex-1 space-y-1 text-xs leading-5 text-slate-500 [overflow-wrap:anywhere]">
        <div className="flex flex-wrap items-center gap-1.5 leading-4">
          <h5 className="text-sm font-semibold text-slate-900">{m.name}</h5>
          {m.recommended && <span className={`${badge} bg-accent-100 text-accent-800 dark:bg-accent-900/50 dark:text-accent-200`}>推荐</span>}
          <span className="text-xs">{m.active_version ?? m.catalog_version}</span>
          <span className={`${badge} ${downloading ? 'bg-accent-100 text-accent-800 dark:text-accent-200 tabular-nums' : ready ? 'bg-emerald-100 text-emerald-700' : failed
            ? 'bg-[var(--danger-bg)] text-[var(--danger-text)]' : 'bg-slate-100 text-slate-600'}`}>
            {downloading ? stage : state[m.runtime_state]}
          </span>
          {m.has_builtin && <span className={`${badge} bg-accent-50 text-accent-700`}>镜像预置</span>}
          {m.update_available && <span className={`${badge} bg-accent-50 text-accent-700`}>可更新</span>}
          {m.commercial_use === 'prohibited' && <span className={`${badge} bg-amber-100 text-amber-800`}>仅非商用</span>}
        </div>
        <p>{m.description}</p>
        <div className="flex flex-wrap gap-x-3 leading-5">
          <code>ID: {m.id}</code>
          <span>语言：{m.languages.join('/')}</span>
          <span className="tabular-nums">{progress && progress.total_bytes > 0
            ? `${fmtBytes(progress.downloaded_bytes)} / ${fmtBytes(progress.total_bytes)}`
            : m.installed ? `占用 ${fmtBytes(m.actual_disk_bytes || m.disk_bytes)}` : `下载约 ${fmtBytes(m.download_bytes)}`}</span>
          {m.license && <span>许可：{m.license}</span>}
        </div>
        {m.notice && m.notice !== m.license && <p>{m.notice}</p>}
        {m.occupants.length > 0 && <p className="text-accent-700">占用中：{m.occupants.join(', ')}</p>}
        {m.error && <p className="text-[var(--danger-text)]">错误：{m.error}</p>}
      </div>
      <div className="flex items-start justify-end gap-1.5">
        <button
          type="button"
          className={`xa-action ${ready ? 'danger' : ''}`}
          disabled={disabled || (primary === 'unload' && m.ref_count > 0)}
          onClick={() => runModelAction(m, primary)}
        >
          {busyId === `${m.id}:${primary}` ? pending[primary] : labels[primary]}
        </button>
        {actions.length > 0 && (
          <details
            ref={more}
            name="voice-model-actions"
            className="relative"
            onKeyDown={(e) => {
              if (e.key !== 'Escape' || !e.currentTarget.open) return
              e.preventDefault()
              e.currentTarget.open = false
              e.currentTarget.querySelector('summary')?.focus()
            }}
            onBlur={(e) => {
              if (e.relatedTarget && !e.currentTarget.contains(e.relatedTarget)) e.currentTarget.open = false
            }}
          >
            <summary className="flex h-8 cursor-pointer list-none items-center rounded-[3px] border border-[var(--field-border)] bg-[var(--button-bg)] px-2 text-xs text-[var(--button-text)] hover:bg-[var(--button-hover)]">
              更多<span className="sr-only">操作：{m.name}</span>
            </summary>
            <div className="absolute right-0 z-10 mt-1 grid w-max min-w-32 max-w-[60vw] gap-1 rounded-lg border border-slate-200 bg-white p-1 shadow-lg">
              {actions.map(({ action, label }) => (
                <button
                  type="button"
                  key={action}
                  className={`xa-action ${action === 'delete' ? 'danger' : 'secondary'}`}
                  disabled={disabled || (action === 'delete' && m.ref_count > 0)}
                  onClick={() => {
                    if (more.current) {
                      more.current.open = false
                      more.current.querySelector('summary')?.focus()
                    }
                    if (action === 'upload') file.current?.click()
                    else void runModelAction(m, action)
                  }}
                >{label}</button>
              ))}
            </div>
          </details>
        )}
        {!m.installed && (
          <input
            ref={file}
            type="file"
            hidden
            accept=".tar.bz2,.tar.gz,.zip,.onnx"
            onChange={(e) => {
              const archive = e.target.files?.[0]
              if (archive) void uploadOfflineArchive(m, archive)
              e.target.value = ''
            }}
          />
        )}
      </div>
    </article>
  )
}
