import type { ReactNode } from 'react'

type NoticeTone = 'warning' | 'muted'

type NoticeProps = {
  tone?: NoticeTone
  title: ReactNode
  children?: ReactNode
  action?: ReactNode
}

export default function Notice({ tone = 'warning', title, children, action }: NoticeProps) {
  const colors =
    tone === 'warning'
      ? 'bg-amber-50 border-amber-200 text-amber-800 dark:bg-amber-950/50 dark:border-amber-800 dark:text-amber-200'
      : 'bg-slate-50 border-slate-200 text-slate-600 dark:bg-slate-900/50 dark:border-slate-700 dark:text-slate-300'

  return (
    <div
      role="status"
      className={`flex flex-col items-start gap-2 rounded-md border px-3.5 py-2.5 text-xs leading-relaxed sm:flex-row sm:flex-wrap sm:items-center sm:justify-between ${colors}`}
    >
      <div className="min-w-0 w-full space-y-0.5 sm:w-auto sm:flex-1 sm:basis-56">
        <div className="font-semibold">{title}</div>
        {children !== undefined && children !== null && children !== false && <div>{children}</div>}
      </div>
      {action}
    </div>
  )
}
