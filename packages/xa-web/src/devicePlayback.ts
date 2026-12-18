import type { DeviceSummary, SkillSummary } from './types'

export function devicePlayback(dev: DeviceSummary, skills?: Pick<SkillSummary, 'id' | 'status'>[]) {
  const media = dev.active_media
  const ready = dev.online && !dev.activity
  const paused = media?.state === 'paused_by_user'
  const suspended = media?.state === 'suspended'
  const starting = media?.state === 'starting'
  const switching = media?.state === 'awaiting_next_track'
  const playing = dev.playback_status === 'playing' && (!media || media.state === 'playing')
  const canResume = Boolean(ready && media?.resumable && (paused || suspended)
    && (media.owner_kind === 'skill'
      ? (!skills || skills.some(s => s.id === media.owner_id && s.status === 'running'))
      : media.owner_kind === 'factory' && dev.playback_status === 'paused'))
  const canPause = ready && playing
  const label = !dev.online ? '暂不可用'
    : paused ? '已暂停'
    : suspended ? '暂时中断'
    : starting ? '正在启动播放'
    : switching ? '正在切换曲目'
    : playing ? '正在播放'
    : media && dev.playback_status === 'paused' ? '已暂停' : '空闲'
  // Keep recoverable media visible as paused/suspended, never as a playing track.
  const visibleMedia = dev.online && media && (
    (media.state === 'playing' && playing && !dev.activity)
    || paused || suspended
  ) ? media : null
  const mediaLabel = paused ? '已暂停' : suspended ? '暂时中断' : '正在播放'
  return { canResume, canPause, label, visibleMedia, mediaLabel }
}
