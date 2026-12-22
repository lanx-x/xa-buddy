export type OutputCapability = 'pcm_stream' | 'media_url' | 'native_tts'
export type VoiceInputMode = 'local' | 'audio_stream'

export type VoiceInteractionState =
  | 'idle'
  | 'monitoring'
  | 'listening'
  | 'processing'
  | 'speaking'
  | 'recording'
  | 'muted'
  | 'unavailable'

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
  voice_interaction_state?: VoiceInteractionState | null
  voice_audio_uploading?: boolean | null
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

export type VoiceInputModeConfig = 'factory' | 'custom'
export type VadProviderConfig = 'xa_voice' | 'asr_builtin'
export type AsrProviderConfig = 'wyoming' | 'open_ai'
export type TtsProviderConfig = 'factory' | 'wyoming' | 'open_ai'

export interface KwsServiceConfig {
  endpoint: string
  enabled_wake_words: string[]
  wake_word_skills: Record<string, string>
}

export interface VadServiceConfig {
  provider: VadProviderConfig
  endpoint: string
  wait_speech_timeout_sec: number
  max_record_sec: number
}

export interface AsrServiceConfig {
  provider: AsrProviderConfig
  endpoint: string
  api_key?: string | null
  model: string
  language: string
  requires_external_vad: boolean
}

export interface TtsServiceConfig {
  provider: TtsProviderConfig
  endpoint: string
  api_key?: string | null
  model: string
  voice: string
  speaker?: string | null
  speed: number
  fallback_to_factory: boolean
  send_speed_extension: boolean
}

export interface XaVoiceAdminConfig {
  url: string
  token?: string | null
}

export interface VoiceInteractionConfig {
  wake_sound: boolean
  wake_reply: boolean
  wake_reply_text: string
  wake_led: boolean
  continuous_dialog: boolean
  allow_barge_in: boolean
}

export interface VoiceEngineSettings {
  schema_version: number
  input_mode: VoiceInputModeConfig
  kws: KwsServiceConfig
  vad: VadServiceConfig
  asr: AsrServiceConfig
  tts: TtsServiceConfig
  xa_voice_admin: XaVoiceAdminConfig
  interaction: VoiceInteractionConfig
}

export function defaultVoiceEngineSettings(): VoiceEngineSettings {
  return {
    schema_version: 2,
    input_mode: 'factory',
    kws: {
      endpoint: 'tcp://xa-voice:10400',
      enabled_wake_words: [],
      wake_word_skills: {},
    },
    vad: {
      provider: 'xa_voice',
      endpoint: 'tcp://xa-voice:10700',
      wait_speech_timeout_sec: 5,
      max_record_sec: 30,
    },
    asr: {
      provider: 'wyoming',
      endpoint: 'tcp://xa-voice:10300',
      api_key: null,
      model: 'asr-sensevoice-small',
      language: 'zh',
      requires_external_vad: true,
    },
    tts: {
      provider: 'factory',
      endpoint: 'tcp://xa-voice:10200',
      api_key: null,
      model: 'tts-1',
      voice: 'tts-vits-zh-aishell3',
      speaker: '0',
      speed: 1.0,
      fallback_to_factory: true,
      send_speed_extension: false,
    },
    xa_voice_admin: {
      url: 'http://xa-voice:37900',
      token: null,
    },
    interaction: {
      wake_sound: true,
      wake_reply: true,
      wake_reply_text: '我在',
      wake_led: true,
      continuous_dialog: false,
      allow_barge_in: true,
    },
  }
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

export interface WakeConflict {
  wake_word: string
  skills: string[]
}

export interface ActiveWakeTestSnapshot {
  device_id: string
  wake_words: string[]
  remaining_sec: number
}

export interface VoiceEngineSnapshot {
  settings: VoiceEngineSettings
  connected: boolean
  last_error?: string | null
  legacy_config_reset?: boolean
  active_uplinks: UplinkStreamInfo[]
  wake_conflicts?: WakeConflict[]
  wake_test?: ActiveWakeTestSnapshot | null
}

export interface WyomingWakeModel {
  name: string
  description?: string | null
  phrase?: string | null
  installed: boolean
  version?: string | null
  languages: string[]
}

export interface WyomingWakeProgram {
  name: string
  description?: string | null
  installed: boolean
  version?: string | null
  models: WyomingWakeModel[]
}

export interface WyomingAsrModel {
  name: string
  description?: string | null
  installed: boolean
  version?: string | null
  languages: string[]
}

export interface WyomingAsrProgram {
  name: string
  description?: string | null
  installed: boolean
  version?: string | null
  requires_external_vad: boolean
  supports_transcript_streaming: boolean
  models: WyomingAsrModel[]
}

export interface WyomingTtsVoice {
  name: string
  description?: string | null
  installed: boolean
  version?: string | null
  languages: string[]
  speakers?: { name: string }[] | null
}

export interface WyomingTtsProgram {
  name: string
  description?: string | null
  installed: boolean
  version?: string | null
  supports_synthesize_streaming: boolean
  voices: WyomingTtsVoice[]
}

export interface WyomingInfo {
  wake: WyomingWakeProgram[]
  asr: WyomingAsrProgram[]
  tts: WyomingTtsProgram[]
}

export interface XaVoiceStatus {
  version: string
  build_flavor: string
  status: string
  cpu_threads: number
  load_policy: 'on_demand' | 'manual' | 'resident'
  rss_mb: number
  loaded_models_count: number
  loaded_models: string[]
  active_models: Record<string, string>
  wyoming_ports?: Record<string, number>
  wake_words_count: number
  custom_oww_count: number
}

export interface XaVoiceModelItem {
  id: string
  kind: 'kws' | 'vad' | 'asr' | 'tts'
  name: string
  description: string
  catalog_version: string
  languages: string[]
  delivery: string
  download_bytes: number
  disk_bytes: number
  license: string
  commercial_use: string
  notice: string
  compatible: boolean
  recommended?: boolean
  disk_state: 'not_installed' | 'downloading' | 'installed' | 'update_available'
  download_progress?: {
    stage: 'downloading' | 'extracting' | 'verifying' | string
    downloaded_bytes: number
    total_bytes: number
    percent: number | null
  } | null
  runtime_state: 'unloaded' | 'loading' | 'ready' | 'unloading' | 'failed'
  error?: string | null
  installed: boolean
  active_version?: string | null
  active_source?: string | null
  previous_version?: string | null
  has_builtin: boolean
  latest_version: string
  update_available: boolean
  actual_disk_bytes: number
  is_active_for_kind: boolean
  ref_count: number
  occupants: string[]
}

export interface XaVoiceWakeWord {
  id: string
  phrase: string
  boosting_score: number
  trigger_threshold: number
  builtin?: boolean
}

export interface XaVoiceOwwModel {
  id: string
  name: string
  filename: string
  size_bytes: number
  sha256: string
  uploaded_at: number
  available: boolean
  source: string
}

export interface XaVoiceOnlineOwwModel {
  id: string
  slug: string
  name: string
  filename: string
  download_url: string
  size_bytes: number
  license: string
  installed: boolean
}

export interface XaVoiceHotwords {
  user_hotwords: string[]
  skill_hotwords: string[]
  effective_hotwords: string[]
  active_asr_model: string
  supported_by_active_asr: boolean
}

export interface WakeTestHitEvent {
  ts: string
  device_id: string
  wake_word: string
  timestamp_ms?: number | null
  score?: number | null
}
