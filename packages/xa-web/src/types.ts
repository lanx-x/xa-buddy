export type OutputCapability = 'pcm_stream' | 'media_url' | 'native_tts'
export type VoiceInputMode = 'local' | 'audio_stream'

export interface NativeTtsVoice {
  id: string
  label: string
}

export interface NativeTtsCapability {
  per_request_voice: boolean
  voices: NativeTtsVoice[]
}

export type AudioDuplex = 'half' | 'full'

export interface AudioSessionCapability {
  duplex: AudioDuplex
  echo_reference: boolean
}

export interface SpeakerCapabilities {
  outputs: OutputCapability[]
  reopen_mic: boolean
  capture_all: boolean
  send_udp: boolean
  native_tts?: NativeTtsCapability | null
  audio_session?: AudioSessionCapability | null
}

export interface ActiveMediaSummary {
  owner_kind: 'skill' | 'factory' | string
  owner_id?: string | null
  resumable: boolean
  title?: string
  state: 'playing' | 'paused_by_user' | 'suspended' | 'idle' | string
}

export interface DeviceSummary {
  device_id: string
  name: string
  model: string
  online: boolean
  mode: 'agent' | 'cloud'
  playback_status: 'playing' | 'paused' | 'idle'
  volume?: number | null
  connection: 'online' | 'offline' | 'unknown'
  agent_connected: boolean
  activity?: string | null
  turn_id?: number
  hostname?: string | null
  agent_version?: string | null
  firmware_version?: string | null
  mic_muted?: boolean | null
  mic_recording?: boolean
  sn?: string | null
  mac?: string | null
  vendor?: string
  speaker_caps?: SpeakerCapabilities
  voice_input_mode?: VoiceInputMode | null
  tts_voice?: string | null
  has_agent?: boolean
  has_cloud?: boolean
  hidden?: boolean
  active_media?: ActiveMediaSummary | null
}

export interface XiaomiCloudAccountStatus {
  user_id: string
  cloud_devices_count: number
  last_sync_ms?: number | null
  last_error?: string | null
}

export interface XiaomiCloudStatus {
  accounts: XiaomiCloudAccountStatus[]
}

export interface QrStartResponse {
  session_id: string
  qr_url: string
  login_url: string
  timeout_sec: number
}

export interface SkillSummary {
  runtime?: string | null
  runtime_error?: string | null
  id: string
  name: string
  version: string
  description: string
  icon?: string | null
  source?: 'builtin' | 'registry' | 'custom' | string
  enabled: boolean
  status: 'installing' | 'running' | 'stopped' | 'error'
  error?: string | null
  ui_mount?: string | null
  api_mount: string
  triggers: {
    priority: number
    keywords: string[]
    regex: string[]
    events: string[]
    wake_words?: string[]
  }
  triggers_customized?: boolean
  config_schema?: Record<string, unknown> | null
  permissions: string[]
  granted_permissions: string[]
  pending_permissions?: { version: string; permissions: string[] } | null
}

export interface SkillPathsMeta {
  skills_dir: string
  custom_skills_dir: string
}

export interface ServerLogEntry {
  id: number
  ts_ms: number
  level: string
  target: string
  category: string
  event: string
  message: string
  fields: Record<string, unknown>
  device_id?: string
  backend?: string
  skill_id?: string
  session_id?: string
  dialog_id?: string
  playback_id?: string
  media_session_id?: string
  elapsed_ms?: number
  stream?: string
}

export interface DndDaySlot {
  enabled: boolean
  start_time: string
  end_time: string
}

export interface DndPolicy {
  enabled: boolean
  start_time: string
  end_time: string
  schedule: Record<string, DndDaySlot>
  resume_music_after_interrupt: boolean
}

export interface HttpApiConfig {
  enabled: boolean
  token: string
  default_device_id?: string | null
}

export interface QueueSnapshot {
  dnd: DndPolicy
  dnd_active_now: boolean
  devices: {
    device_id: string
    active: boolean
    pending_count: number
  }[]
}

export interface ActivityEntry {
  id: string
  ts: string
  type: string
  summary: string
  raw: unknown
}

export interface RemoteCatalogSkill {
  blocked_reason?: string | null
  runtime?: string | null
  runtime_error?: string | null
  id: string
  name: string
  version: string
  description: string
  author?: string | null
  icon?: string | null
  download_url?: string | null
  sha256?: string | null
  size?: number | null
  compatible: boolean
  matched_platform?: string | null
  supported_platforms?: string[]
  min_server_version?: string | null
  homepage?: string | null
  keywords: string[]
  source_id: string
  source_name: string
  installed: boolean
  installed_version?: string | null
  has_update: boolean
}

export interface RemoteSourceCatalog {
  id: string
  name: string
  url: string
  enabled: boolean
  builtin?: boolean
  ok: boolean
  error?: string | null
  description?: string | null
  updated_at?: string | null
  skills: RemoteCatalogSkill[]
}

export interface VoiceEngineSettings {
  enabled: boolean
  url: string
  token?: string | null
  wake_mode: 'custom' | 'pretrained'
  global_wake_words: string[]
  oww_models: string[]
  oww_threshold: number
  asr_mode: 'local_hotwords' | 'local_sensevoice' | 'remote'
  asr_extra_hotwords: string[]
  asr_remote_url: string
  asr_remote_api_key?: string | null
  asr_remote_model: string
  default_tts_voice: string
  default_tts_speed: number
}

export interface ServerSettings { speaker_server_url: string }

export interface UplinkStreamInfo {
  device_id: string
  stream_id: number
  sample_rate: number
  channels: number
  format: string
  s32_shift: number
  frames_forwarded: number
}

export interface VoiceEngineSnapshot {
  settings: VoiceEngineSettings
  connected: boolean
  last_error?: string | null
  active_uplinks: UplinkStreamInfo[]
  available_oww_models?: string[]
}
