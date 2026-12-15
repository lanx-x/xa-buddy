import { useId } from 'react'

const artwork = {
  devices: <><rect x="5" y="1" width="14" height="22" rx="3"/><circle cx="12" cy="7" r="2" fill="#e2faff"/><circle cx="12" cy="15.5" r="5" fill="#164673"/><circle cx="12" cy="15.5" r="3.5" fill="#8bdfff"/><circle cx="12" cy="15.5" r="2" fill="#2963a0"/></>,
  skills: <><path d="M1 6 12 1l11 5v12l-11 5-11-5Z" fill="#ec9632"/><path d="M1 6 12 1l11 5-11 5Z" fill="#ffd776"/><path d="M12 11 23 6v12l-11 5Z" fill="#cd7125"/><path d="m6 3.7 11 5V14l3-1.4V7.2l-11-5Z" fill="#fff3cd"/></>,
  system: <><rect x="1" y="2" width="22" height="20" rx="3"/><path d="M5 7h14M5 12h14M5 17h14" stroke="#164679" strokeWidth="2"/><g fill="white"><circle cx="9" cy="7" r="2"/><circle cx="15" cy="12" r="2"/><circle cx="10" cy="17" r="2"/></g></>,
  activity: <><rect x="1" y="3" width="22" height="18" rx="3" fill="#36516b"/><path d="M3 5h18v14H3z" fill="#21364c"/><path d="M3 13h4l3-6 4 10 3-6h4" fill="none" stroke="#60edb3" strokeWidth="2"/></>,
  schedule: <><rect x="2" y="3" width="20" height="19" rx="3" fill="#dae5ef"/><path d="M2 9V5q0-2 2-2h16q2 0 2 2v4" fill="#ee5e50"/><path d="M7 1v5m10-5v5M6 13h12M6 17h8" stroke="#506982" strokeWidth="2"/></>,
  echo: <>
    <path d="M5 2h14a4 4 0 0 1 4 4v9a4 4 0 0 1-4 4h-8l-6 4v-4a4 4 0 0 1-4-4V6a4 4 0 0 1 4-4Z"/>
    <path fill="white" d="M6 7h5v4c0 2-1.5 3.5-4.5 4.5V14Q9 13 9 11.5H6Zm7 0h5v4c0 2-1.5 3.5-4.5 4.5V14q2.5-1 2.5-2.5h-3Z"/>
  </>,
  llm: <><path d="M12 2v5" stroke="#566580" strokeWidth="2"/><rect x="1" y="5" width="22" height="16" rx="6"/><rect x="4" y="8" width="16" height="9" rx="4" fill="#183a64"/><path d="M9 11v3m6-3v3" stroke="#9ff" strokeWidth="2"/></>,
  music: <path d="M8 6v10a4 3.5 0 1 0 2 3V9l10-3v7a4 3.5 0 1 0 2 3V1Z" fill="#ac65dc"/>,
  radio: <><path d="m4 8 15-7" stroke="#8294a5" strokeWidth="2"/><rect x="1" y="7" width="22" height="15" rx="3" fill="#ef9943"/><circle cx="8" cy="14.5" r="5" fill="#495569"/><path d="M15 12h6m-6 4h4" stroke="white" strokeWidth="2"/></>,
  wol: <><rect x="1" y="3" width="22" height="18" rx="3"/><path d="M13 1 5 14h6l-1 9 9-14h-6Z" fill="#ffe477"/></>,
  webhook: <path d="M10 8 14 4a5 5 0 0 1 7 7l-4 4M14 16l-4 4a5 5 0 0 1-7-7l4-4m1 7 8-8" fill="none" stroke="#24b79c" strokeWidth="3"/>,
}

export function hasArtwork(name: string) {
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
