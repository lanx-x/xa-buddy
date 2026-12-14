interface Props {
  model?: string
  online?: boolean
  className?: string
}

export function getSpeakerProductName(model?: string): string {
  const m = (model || '').trim().toUpperCase()
  if (m.includes('LX06')) return '小米小爱音箱 Pro'
  if (m.includes('L06A')) return '小米小爱音箱'
  if (m.includes('L05C')) return '小米小爱音箱 Play 增强版'
  if (m.includes('L05B') || m.includes('L05G')) return '小米小爱音箱 Play'
  if (m.includes('LX04')) return '小米小爱触屏音箱'
  if (m.includes('X08')) return '小米小爱触屏音箱 Pro 8'
  if (m.includes('L09A') || m.includes('L09B')) return '小米小爱音箱 Art'
  if (m.includes('L15A') || m.includes('OH2')) return 'Xiaomi Sound'
  if (m.includes('LX01') || m.includes('S12')) return '小米 AI 音箱'
  return model ? `小爱音箱 (${model})` : '小米小爱音箱'
}

type Silhouette = 'lx06' | 'l06a' | 'l05c' | 'lx04' | 'l09a'

function resolveSilhouette(model?: string): Silhouette {
  const m = (model || '').trim().toUpperCase()
  if (m.includes('LX06')) return 'lx06'
  if (m.includes('L05C') || m.includes('L05B') || m.includes('L05G')) return 'l05c'
  if (m.includes('LX04') || m.includes('X08')) return 'lx04'
  if (m.includes('L09') || m.includes('L15A') || m.includes('OH2')) return 'l09a'
  return 'l06a'
}

export default function SpeakerArt({ model, online = true, className = 'w-20 h-20' }: Props) {
  const kind = resolveSilhouette(model)
  const glow = online ? '#38bdf8' : '#94a3b8'
  const glow2 = online ? '#818cf8' : '#cbd5e1'

  if (kind === 'lx06') {
    // 小米小爱音箱 Pro (LX06): 深空黑方柱 + 顶部环形蓝紫光带 + 下半部音孔阵列
    return (
      <svg viewBox="0 0 120 120" className={className} aria-label="小米小爱音箱 Pro (LX06)">
        <defs>
          <linearGradient id="lx06Body" x1="0" y1="0" x2="1" y2="0">
            <stop offset="0%" stopColor="#1e222b" />
            <stop offset="45%" stopColor="#2f3542" />
            <stop offset="100%" stopColor="#151820" />
          </linearGradient>
          <linearGradient id="lx06Ring" x1="0" y1="0" x2="1" y2="0">
            <stop offset="0%" stopColor={glow} />
            <stop offset="100%" stopColor={glow2} />
          </linearGradient>
        </defs>
        <ellipse cx="60" cy="109" rx="30" ry="6" fill="rgba(15,23,42,0.16)" />
        {/* Main dark tower */}
        <rect x="33" y="16" width="54" height="90" rx="10" fill="url(#lx06Body)" stroke="#111318" strokeWidth="1.5" />
        {/* Top glowing halo */}
        <rect x="34.5" y="18" width="51" height="4" rx="2" fill="url(#lx06Ring)" opacity={online ? 0.95 : 0.35} />
        {/* Top touch button dots */}
        <circle cx="48" cy="28" r="1.6" fill="#64748b" />
        <circle cx="56" cy="28" r="1.6" fill="#64748b" />
        <circle cx="64" cy="28" r="1.6" fill="#64748b" />
        <circle cx="72" cy="28" r="1.6" fill="#64748b" />
        {/* Acoustic perforation grille */}
        {[46, 54, 62, 70, 78, 86, 94].map((y) =>
          [42, 48, 54, 60, 66, 72, 78].map((x) => (
            <circle key={`${x}-${y}`} cx={x} cy={y} r="1.3" fill="#0d1016" opacity="0.85" />
          )),
        )}
        {/* Subtle top highlight */}
        <rect x="37" y="22" width="6" height="80" rx="3" fill="#ffffff" opacity="0.06" />
      </svg>
    )
  }

  if (kind === 'l05c') {
    // 小米小爱音箱 Play 增强版 (L05C): 黑灰圆润机身 + 正面白色 LED 时钟点阵
    return (
      <svg viewBox="0 0 120 120" className={className} aria-label="小米小爱音箱 Play 增强版">
        <defs>
          <linearGradient id="l05cBody" x1="0" y1="0" x2="1" y2="1">
            <stop offset="0%" stopColor="#333945" />
            <stop offset="100%" stopColor="#1b1f27" />
          </linearGradient>
        </defs>
        <ellipse cx="60" cy="106" rx="36" ry="6" fill="rgba(15,23,42,0.16)" />
        <rect x="24" y="28" width="72" height="75" rx="14" fill="url(#l05cBody)" stroke="#111318" strokeWidth="1.5" />
        {/* Top subtle button bar */}
        <rect x="44" y="34" width="32" height="3" rx="1.5" fill="#4b5563" />
        {/* LED Clock Matrix */}
        <text
          x="60"
          y="72"
          textAnchor="middle"
          fill={online ? '#f8fafc' : '#64748b'}
          fontSize="20"
          fontWeight="700"
          fontFamily="ui-monospace, monospace"
          letterSpacing="1"
        >
          09:30
        </text>
        {/* Bottom fabric mesh dots */}
        {[85, 91, 96].map((y) =>
          [34, 42, 50, 58, 66, 74, 82].map((x) => (
            <circle key={`${x}-${y}`} cx={x} cy={y} r="1.1" fill="#0f172a" opacity="0.7" />
          )),
        )}
      </svg>
    )
  }

  if (kind === 'lx04') {
    // 小米小爱触屏音箱 (LX04): 白色外壳 + 黑色触控屏
    return (
      <svg viewBox="0 0 120 120" className={className} aria-label="小米小爱触屏音箱">
        <ellipse cx="60" cy="105" rx="40" ry="6" fill="rgba(15,23,42,0.14)" />
        <rect x="16" y="28" width="88" height="72" rx="14" fill="#f8fafc" stroke="#cbd5e1" strokeWidth="2" />
        <rect x="23" y="35" width="74" height="46" rx="7" fill="#0f172a" />
        <text
          x="60"
          y="63"
          textAnchor="middle"
          fill={online ? '#38bdf8' : '#64748b'}
          fontSize="18"
          fontWeight="700"
          fontFamily="ui-monospace, monospace"
        >
          12:00
        </text>
        <text x="60" y="75" textAnchor="middle" fill="#94a3b8" fontSize="8">
          晴 24°C
        </text>
        {/* Bottom speaker grille */}
        {[88, 93].map((y) =>
          [32, 40, 48, 56, 64, 72, 80, 88].map((x) => (
            <circle key={`${x}-${y}`} cx={x} cy={y} r="1.2" fill="#94a3b8" />
          )),
        )}
      </svg>
    )
  }

  if (kind === 'l09a') {
    // 小米小爱音箱 Art / Sound (L09A): 银灰金属圆柱 + 顶部极光流光灯带
    return (
      <svg viewBox="0 0 120 120" className={className} aria-label="小米小爱音箱 Art">
        <defs>
          <linearGradient id="l09Body" x1="0" y1="0" x2="1" y2="0">
            <stop offset="0%" stopColor="#94a3b8" />
            <stop offset="45%" stopColor="#e2e8f0" />
            <stop offset="100%" stopColor="#64748b" />
          </linearGradient>
          <linearGradient id="aurora" x1="0" y1="0" x2="1" y2="0">
            <stop offset="0%" stopColor="#38bdf8" />
            <stop offset="50%" stopColor="#a855f7" />
            <stop offset="100%" stopColor="#ec4899" />
          </linearGradient>
        </defs>
        <ellipse cx="60" cy="108" rx="32" ry="6" fill="rgba(15,23,42,0.14)" />
        <rect x="28" y="20" width="64" height="86" rx="18" fill="url(#l09Body)" stroke="#94a3b8" strokeWidth="1.5" />
        <ellipse cx="60" cy="24" rx="28" ry="6" fill={online ? 'url(#aurora)' : '#cbd5e1'} opacity="0.9" />
        {[44, 52, 60, 68, 76, 84, 92].map((y) =>
          [38, 45, 52, 59, 66, 73, 80].map((x) => (
            <circle key={`${x}-${y}`} cx={x} cy={y} r="1.2" fill="#475569" opacity="0.45" />
          )),
        )}
      </svg>
    )
  }

  // L06A / LX01: 经典纯白方柱小爱音箱
  return (
    <svg viewBox="0 0 120 120" className={className} aria-label="小米小爱音箱">
      <defs>
        <linearGradient id="whiteBody" x1="0" y1="0" x2="1" y2="0">
          <stop offset="0%" stopColor="#e2e8f0" />
          <stop offset="40%" stopColor="#ffffff" />
          <stop offset="100%" stopColor="#cbd5e1" />
        </linearGradient>
        <linearGradient id="whiteRing" x1="0" y1="0" x2="1" y2="0">
          <stop offset="0%" stopColor={glow} />
          <stop offset="100%" stopColor={glow2} />
        </linearGradient>
      </defs>
      <ellipse cx="60" cy="109" rx="30" ry="6" fill="rgba(15,23,42,0.14)" />
      <rect x="33" y="16" width="54" height="90" rx="10" fill="url(#whiteBody)" stroke="#cbd5e1" strokeWidth="1.5" />
      <rect x="34.5" y="18" width="51" height="4" rx="2" fill="url(#whiteRing)" opacity={online ? 0.95 : 0.35} />
      {[48, 56, 64, 72, 80, 88, 96].map((y) =>
        [42, 48, 54, 60, 66, 72, 78].map((x) => (
          <circle key={`${x}-${y}`} cx={x} cy={y} r="1.2" fill="#94a3b8" opacity="0.6" />
        )),
      )}
    </svg>
  )
}
