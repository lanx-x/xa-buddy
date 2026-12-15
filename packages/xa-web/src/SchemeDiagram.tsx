import React from 'react'
import type { InputProviderDesc } from './types'

interface SchemeDiagramProps {
  provider: InputProviderDesc
  selected: boolean
}

function isSafeSvg(svg: string | undefined): svg is string {
  if (!svg) return false
  const trimmed = svg.trim()
  if (!trimmed.startsWith('<svg') || !trimmed.endsWith('</svg>')) return false
  // Guard against script tags or inline JS event handlers
  if (/<script\b/i.test(trimmed) || /\son[a-z]+\s*=/i.test(trimmed)) return false
  return true
}

/**
 * Vendor-agnostic renderer for platform-provided animated SVG flow diagrams.
 * Injects theme CSS variables (`--sd-*`) so each platform/driver's `diagram_svg`
 * adapts automatically to selected/unselected card styles without any vendor
 * logic in the frontend.
 */
export const SchemeDiagram: React.FC<SchemeDiagramProps> = ({ provider, selected }) => {
  const themeVars = {
    '--sd-stroke': selected ? '#dcefee' : '#358987',
    '--sd-muted': selected ? 'rgba(220,239,238,0.5)' : '#94a3b8',
    '--sd-box-fill': selected ? 'rgba(255,255,255,0.14)' : '#f8fafc',
    '--sd-box-stroke': selected ? 'rgba(255,255,255,0.35)' : '#cbd5e1',
    '--sd-text': selected ? '#ffffff' : '#334155',
    '--sd-sub': selected ? 'rgba(220,239,238,0.85)' : '#64748b',
    '--sd-accent': selected ? '#fde047' : '#10b981',
    '--sd-warn': selected ? '#fca5a5' : '#f43f5e',
    '--sd-amber': selected ? '#fdba74' : '#f59e0b',
  } as React.CSSProperties

  if (isSafeSvg(provider.diagram_svg)) {
    return (
      <div
        style={themeVars}
        className="w-64 sm:w-72 h-[74px] shrink-0"
        aria-hidden="true"
        dangerouslySetInnerHTML={{ __html: provider.diagram_svg }}
      />
    )
  }

  // Generic fallback for older agents that do not supply `diagram_svg`
  const isAudio = provider.kind === 'audio_stream'
  return (
    <div style={themeVars} className="w-64 sm:w-72 h-[74px] shrink-0" aria-hidden="true">
      <svg viewBox="0 0 284 74" width="100%" height="100%">
        <rect x="4" y="15" width="66" height="38" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)" />
        <text x="37" y="38" textAnchor="middle" fontSize="9.5" fontWeight="700" fill="var(--sd-text)">
          {isAudio ? '音频输入' : '文本输入'}
        </text>
        <line x1="70" y1="34" x2="114" y2="34" stroke="var(--sd-stroke)" strokeWidth="1.6" strokeDasharray="3 2" />
        <circle r="3" cy="34" fill="var(--sd-stroke)">
          <animate attributeName="cx" values="73;111" dur="1.4s" repeatCount="indefinite" />
        </circle>
        <rect x="114" y="15" width="76" height="38" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)" />
        <text x="152" y="38" textAnchor="middle" fontSize="9.5" fontWeight="700" fill="var(--sd-text)">
          {isAudio ? '语音引擎' : '指令路由'}
        </text>
        <line x1="190" y1="34" x2="218" y2="34" stroke="var(--sd-accent)" strokeWidth="1.6" />
        <rect x="218" y="15" width="62" height="38" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)" />
        <text x="249" y="38" textAnchor="middle" fontSize="9.5" fontWeight="700" fill="var(--sd-text)">
          本地技能
        </text>
      </svg>
    </div>
  )
}
