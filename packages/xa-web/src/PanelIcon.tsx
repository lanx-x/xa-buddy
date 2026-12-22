import { useId } from 'react'

const artwork = {
  voice: <><rect x="7" y="1" width="10" height="15" rx="5"/><path d="M4 10v1a8 8 0 0 0 16 0v-1M12 19v3m-4 0h8" fill="none" stroke="#378ace" strokeWidth="2" strokeLinecap="round"/><path d="M8 6h3m2 0h3M8 9h3m2 0h3" stroke="#d9f5ff" strokeWidth="1.5"/></>,
  devices: <><rect x="5" y="1" width="14" height="22" rx="3"/><circle cx="12" cy="7" r="2" fill="#e2faff"/><circle cx="12" cy="15.5" r="5" fill="#164673"/><circle cx="12" cy="15.5" r="3.5" fill="#8bdfff"/><circle cx="12" cy="15.5" r="2" fill="#2963a0"/></>,
  skills: <><path d="M1 6 12 1l11 5v12l-11 5-11-5Z" fill="#ec9632"/><path d="M1 6 12 1l11 5-11 5Z" fill="#ffd776"/><path d="M12 11 23 6v12l-11 5Z" fill="#cd7125"/><path d="m6 3.7 11 5V14l3-1.4V7.2l-11-5Z" fill="#fff3cd"/></>,
  system: <><rect x="1" y="2" width="22" height="20" rx="3"/><path d="M5 7h14M5 12h14M5 17h14" stroke="#164679" strokeWidth="2"/><g fill="white"><circle cx="9" cy="7" r="2"/><circle cx="15" cy="12" r="2"/><circle cx="10" cy="17" r="2"/></g></>,
  activity: <><rect x="1" y="3" width="22" height="18" rx="3" fill="#36516b"/><path d="M3 5h18v14H3z" fill="#21364c"/><path d="M3 13h4l3-6 4 10 3-6h4" fill="none" stroke="#60edb3" strokeWidth="2"/></>,
}

function hasArtwork(name: string) {
  return Object.hasOwn(artwork, name)
}

export default function PanelIcon({ name, size = 22 }: { name: string; size?: number }) {
  const id = useId()
  return (
    <svg aria-hidden="true" width={size} height={size} viewBox="0 0 24 24" className="shrink-0" fill={`url(#${id})`}>
      <defs>
        <linearGradient id={id} x2="0" y2="1">
          <stop stopColor="#60c7ff"/><stop offset="1" stopColor="#176bc9"/>
        </linearGradient>
      </defs>
      {hasArtwork(name) ? artwork[name as keyof typeof artwork] : artwork.skills}
    </svg>
  )
}
