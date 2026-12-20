import { useState } from 'react'
import Modal from './Modal'
import type { SkillSummary } from './types'

const permissionInfo: Record<string, [string, string]> = {
  proactive: ['主动操作', '无需语音触发，允许技能在后台或通过面板主动操作音箱。'],
  play_media: ['媒体播放', '允许技能在音箱上播放音乐、电台等媒体。'],
  media_control: ['播放控制', '允许技能暂停、恢复或停止音箱播放。'],
  set_volume: ['音量控制', '允许技能修改音箱音量。'],
  send_udp: ['局域网发包', '允许通过服务器或音箱向局域网设备发送 UDP 数据。'],
  pcm_stream: ['实时音频', '允许技能建立实时 PCM 音频播放通道。'],
  realtime_audio: ['双向音频会话', '允许技能接收音箱麦克风音频并向音箱发送实时音频，实现连续实时语音对话。'],
  compose: ['组合调用', '允许技能在语音响应中调用其他已安装技能或发送 HTTP 步骤，并按各自授权执行动作。'],
}

export function requestedPermissions(skill: SkillSummary) {
  return [...new Set([...skill.permissions, ...(skill.pending_permissions?.permissions ?? [])])]
}

export function missingPermissions(skill: SkillSummary) {
  return requestedPermissions(skill).filter(p => !skill.granted_permissions.includes(p))
}

export function permissionLabel(permission: string) {
  return permissionInfo[permission]?.[0] ?? permission
}

export function PermissionStatus({ skill }: { skill: SkillSummary }) {
  const missing = missingPermissions(skill)
  if (!missing.length) return null
  const labels = missing.map(permissionLabel)
  const summary = missing.length <= 2
    ? labels.join('、')
    : `${labels.slice(0, 2).join('、')} 等 ${missing.length} 项`
  return (
    <span
      title={`未授权：${labels.join('、')}`}
      className="text-[11px] px-2 py-0.5 rounded-full bg-amber-100 text-amber-800 border border-amber-200 font-semibold"
    >
      未授权：{summary}
    </span>
  )
}

export function PermissionWarning({ skill, onAuthorize }: {
  skill: SkillSummary
  onAuthorize: () => void
}) {
  const missing = missingPermissions(skill)
  if (!missing.length) return null
  const labels = missing.map(permissionLabel).join('、')
  return (
    <div className="mt-2 flex flex-wrap items-center gap-2 rounded-md border border-amber-200 bg-amber-50 px-3 py-2 text-xs text-amber-800 dark:bg-amber-950/50 dark:border-amber-800 dark:text-amber-200">
      <span className="min-w-0 flex-1 leading-relaxed">
        该技能声明了权限但尚未授权：<strong>{labels}</strong>，相关功能会被拒绝。
      </span>
      <button type="button" className="xa-action secondary sm" onClick={onAuthorize}>去授权</button>
    </div>
  )
}

export function PermissionButton({ skill, onClick }: { skill: SkillSummary; onClick: () => void }) {
  if (!requestedPermissions(skill).length) return null
  return <button type="button" onClick={onClick} className="xa-action secondary"
    title="权限管理" aria-label="权限管理">权限</button>
}

export default function SkillPermissions({ skill, onDismiss, onHostChange, onSaved }: {
  skill: SkillSummary
  onDismiss: () => void
  onHostChange: (host: HTMLDialogElement | null) => void
  onSaved: (skill: SkillSummary) => void
}) {
  const permissions = requestedPermissions(skill)
  const [selected, setSelected] = useState(() => new Set(skill.granted_permissions))
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState('')
  const pending = skill.pending_permissions
  const dismiss = () => { if (!saving) onDismiss() }
  const save = async () => {
    setSaving(true)
    setError('')
    try {
      const res = await fetch(`/api/v1/skills/${encodeURIComponent(skill.id)}/permissions`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ version: skill.version, pending_version: pending?.version, permissions: [...selected] }),
      })
      const result = await res.json()
      if (!res.ok) throw new Error(result.error || '保存权限失败')
      onSaved(result as SkillSummary)
    } catch (err) {
      setError(err instanceof Error ? err.message : '保存权限失败')
    } finally {
      setSaving(false)
    }
  }

  return <Modal size="permissions" onDismiss={dismiss} onHostChange={onHostChange}>
    <header className="xa-dialog-header">
      <div>
        <h3 id="title-permissions" className="font-semibold text-base">技能权限</h3>
        <p className="mt-1 text-xs text-slate-500">{skill.name} · v{skill.version}</p>
      </div>
    </header>
    <div className="xa-dialog-body space-y-4">
      {pending && <div className="rounded-md bg-slate-50 border border-slate-200 p-3 text-sm">
        <p className="font-medium text-slate-800">新版 v{pending.version} 申请新增权限</p>
        <p className="mt-1 text-xs text-slate-500">当前版本保持不变。授权全部新增权限后，可重新发起更新。</p>
      </div>}
      <p className="text-sm text-slate-600">选择允许此技能通过服务端执行的操作。未授权的操作将被拒绝。</p>
      <div className="rounded-md border border-slate-200 divide-y divide-slate-200">
        {permissions.map(permission => {
          const [name, description] = permissionInfo[permission] ?? [permission, '此权限由技能清单声明，请确认其用途。']
          const added = pending?.permissions.includes(permission) && !skill.permissions.includes(permission)
          return <label key={permission} className="flex items-start gap-3 p-3 cursor-pointer">
            <input type="checkbox" className="mt-1 accent-accent-600 shrink-0" checked={selected.has(permission)}
              disabled={saving} onChange={e => setSelected(prev => {
                const next = new Set(prev)
                if (e.target.checked) next.add(permission)
                else next.delete(permission)
                return next
              })} />
            <div className="min-w-0 flex-1">
              <div className="flex items-center flex-wrap gap-2 font-medium text-slate-900">
                {name}
                {added && <span className="text-xs font-normal text-amber-700 dark:text-amber-300">新版新增</span>}
              </div>
              <p className="text-xs text-slate-500 mt-1 leading-relaxed">{description}</p>
            </div>
          </label>
        })}
      </div>
      <p className="text-xs text-slate-500">仅向可信技能授权。此设置不限制技能进程自身的系统文件及网络访问。</p>
      {error && <p role="alert" className="text-sm text-rose-600">{error}</p>}
    </div>
    <footer className="xa-dialog-footer">
      <span className="mr-auto text-xs text-slate-500">已选择 {selected.size} / {permissions.length} 项</span>
      <button className="xa-action secondary" onClick={dismiss} disabled={saving}>取消</button>
      <button className="xa-action" onClick={save} disabled={saving}>{saving ? '保存中…' : '保存授权'}</button>
    </footer>
  </Modal>
}
