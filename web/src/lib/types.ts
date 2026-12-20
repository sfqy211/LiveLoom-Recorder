// 与后端 `/api/v1/*` 一一对应的类型定义。
// 字段保持 snake_case、不做映射，方便与 API 契约逐字对照。

export interface HealthResponse {
  ok: boolean;
  version: string;
  ffmpeg_available: boolean;
}

export interface AuthStatusResponse {
  auth_required: boolean;
  authenticated: boolean;
}

export interface HubStatus {
  mode: 'server' | 'socket' | 'none' | string;
  server_url: string | null;
  socket_path: string | null;
  token_configured: boolean;
  token_masked: string | null;
  connected: boolean;
  last_check_ms: number | null;
  last_error: string | null;
  default_rooms_sync_ms: number | null;
  default_rooms_count: number;
}

export interface QueueStatus {
  queued_observations: number;
  unresolved_observations: number;
  pending_batches: number;
  rejected_batches: number;
  sent_batches: number;
  dropped_events: number;
  last_upload_ms: number | null;
  upload_error: string | null;
}

export interface AccountsSummary {
  total: number;
  healthy: number;
  cooling: number;
  dead: number;
  capacity_total: number;
  capacity_used: number;
}

export interface RoomsSummary {
  total: number;
  enabled: number;
  connected: number;
  waiting_for_live: number;
  retrying: number;
  waiting_slot: number;
  paused: number;
}

export interface StatusResponse {
  running: boolean;
  pid: number;
  version: string;
  uptime_secs: number;
  state_dir: string;
  ffmpeg_available: boolean;
  hub: HubStatus;
  queue: QueueStatus;
  accounts_summary: AccountsSummary;
  rooms_summary: RoomsSummary;
}

export type AsrProvider = 'openai_compatible' | 'local_whisper' | string;

export interface AudioSubtitleSettings {
  enabled: boolean;
  provider: AsrProvider;
  base_url: string;
  api_key_configured: boolean;
  model: string;
  language: string;
  chunk_secs: number;
  skip_silence: boolean;
  max_asr_minutes_per_session: number;
  ffmpeg_path: string;
}

export interface AiAnalysisSettings {
  enabled: boolean;
  base_url: string;
  api_key_configured: boolean;
  model: string;
  include_danmaku_context: boolean;
  max_chat_tokens_per_session: number;
}

export interface SettingsResponse {
  server_url: string | null;
  socket_path: string | null;
  token_configured: boolean;
  token_masked: string | null;
  account_capacity: number;
  hub_default_rooms_enabled: boolean;
  sync_interval_secs: number;
  pipeline: {
    audio_subtitle: AudioSubtitleSettings;
    ai_analysis: AiAnalysisSettings;
  };
}

export interface SettingsUpdateRequest {
  server_url: string | null;
  socket_path: string | null;
  node_token?: string;
  clear_node_token?: boolean;
  account_capacity: number;
  hub_default_rooms_enabled: boolean;
  sync_interval_secs: number;
  pipeline: {
    audio_subtitle: Omit<AudioSubtitleSettings, 'api_key_configured'> & {
      api_key?: string;
      clear_api_key?: boolean;
    };
    ai_analysis: Omit<AiAnalysisSettings, 'api_key_configured'> & {
      api_key?: string;
      clear_api_key?: boolean;
    };
  };
}

export interface HubTestResponse {
  ok: boolean;
  message: string;
  latency_ms: number;
}

export interface HubSyncResponse {
  ok: boolean;
  message: string;
  synced_count: number;
}

export type AccountStatus = 'healthy' | 'cooling' | 'dead' | 'unverified' | string;

export interface AccountItem {
  uid: number;
  username: string;
  status: AccountStatus;
  status_reason: string | null;
  cooldown_until_ms: number | null;
  assigned_rooms: number[];
  cookie_file: string;
  source: string;
  updated_at_ms: number;
}

export interface AccountsResponse {
  capacity: number;
  accounts: AccountItem[];
}

export interface QrStartResponse {
  session_id: string;
  url: string;
  qr_data_url: string;
  expires_at_ms: number;
}

export type QrStatus = 'pending' | 'scanned' | 'success' | 'expired' | string;

export interface QrPollResponse {
  status: QrStatus;
  message: string;
  account: AccountItem | null;
}

export type RoomSource = 'hub' | 'local' | 'config' | string;

export type RoomPhase =
  | 'connecting'
  | 'waiting_for_live'
  | 'connected'
  | 'retrying'
  | 'stopped'
  | 'waiting_slot'
  | 'paused'
  | string;

export interface RoomItem {
  room_id: number;
  source: RoomSource;
  enabled: boolean;
  remark: string | null;
  streamer_uid: string | null;
  streamer_name: string | null;
  title: string | null;
  avatar_url: string | null;
  cover_url: string | null;
  guild: string | null;
  assigned_uid: number | null;
  phase: RoomPhase;
  last_heartbeat_ms: number | null;
  last_error: string | null;
  next_retry_at_ms: number | null;
  audio_subtitle_enabled: boolean | null;
  ai_analysis_enabled: boolean | null;
  created_at_ms: number;
}

export interface RoomsResponse {
  rooms: RoomItem[];
}

export interface RoomPatch {
  enabled?: boolean;
  remark?: string | null;
  audio_subtitle_enabled?: boolean | null;
  ai_analysis_enabled?: boolean | null;
}

export interface LogEntry {
  seq: number;
  timestamp_ms: number;
  level: string;
  target: string;
  message: string;
}

export interface LogsResponse {
  entries: LogEntry[];
}

export interface FlushResponse {
  ok: boolean;
  uploaded_batches: number;
  message: string;
}

export interface ErrorBody {
  error: string;
}
