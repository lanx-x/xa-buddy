import type { XaVoiceStatus } from './types'

export default function VoiceEngineSummary({ status, loading }: {
  status: XaVoiceStatus | null | undefined
  loading: boolean
}) {
  return (
    <div className="space-y-1.5">
      <div className="flex flex-wrap items-center gap-2">
        <h3 className="text-sm font-semibold text-slate-900">本地引擎 · xa-voice</h3>
        <span role="status" className={`rounded px-2 py-0.5 text-xs font-medium ${
          status ? 'bg-emerald-50 text-emerald-700' : 'bg-slate-100 text-slate-600'
        }`}>
          {status ? '已连接' : loading ? '连接中…' : '未连接'}
        </span>
        {status && <span className="text-xs text-slate-500">v{status.version}</span>}
      </div>
      {status && (
        <div className="flex flex-wrap gap-x-3 gap-y-1 text-xs text-slate-600 tabular-nums">
          <span>已加载 {status.loaded_models_count} 个模型</span>
          <span>内存 {status.rss_mb} MB</span>
          <span>CPU 线程 {status.cpu_threads}</span>
        </div>
      )}
    </div>
  )
}
