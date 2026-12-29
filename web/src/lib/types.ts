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

export interface HubDevice {
  id: string;
  name: string;
  created_at_ms: number;
  account: { username: string; role: string } | null;
  batches: number;
  subtitle_batches: number;
  analysis_reports: number;
}

export interface HubStatus {
  device?: HubDevice | null;
  mode: 'server' | 'socket' | 'none' | string;
  server_url: string | null;
  socket_path: string | null;
  token_configured: boolean;
  token_masked: string | null;
  connected: boolean | null;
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
  // 阶段二新增：字幕批次与 AI 报告走同一条本地队列。旧版节点不下发这些字段，一律可选。
  pending_subtitle_batches?: number;
  rejected_subtitle_batches?: number;
  sent_subtitle_batches?: number;
  pending_ai_reports?: number;
  rejected_ai_reports?: number;
  sent_ai_reports?: number;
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

/**
 * 单个房间的管线运行态。`stage` 是整条管线当前所处的环节；
 * 各项计数是进程内的累计值，节点重启后归零。
 */
export interface PipelineRoomStatus {
  room_id: string;
  /** 这个房间的音频字幕识别当前是否生效（已折算全局开关与房间覆盖）。 */
  audio_subtitle_active: boolean;
  /** 这个房间的 AI 解析当前是否生效（已折算全局开关与房间覆盖）。 */
  ai_analysis_active: boolean;
  stage: 'idle' | 'capturing_audio' | 'transcribing' | 'analyzing' | 'error' | string;
  chunks_processed: number;
  chunks_skipped_silence: number;
  asr_minutes_used: number;
  subtitles_produced: number;
  chat_tokens_used: number;
  reports_produced: number;
  last_chunk_at_ms: number | null;
  last_analysis_at_ms: number | null;
  last_error: string | null;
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
  /** 阶段二新增：各房间的管线运行态。旧版节点不下发。 */
  pipeline_rooms?: PipelineRoomStatus[];
}

export type AsrProvider = 'openai_compatible' | 'local_whisper' | 'local_sherpa' | string;

export interface AudioSubtitleSettings {
  enabled: boolean;
  provider: AsrProvider;
  base_url: string;
  api_key_configured: boolean;
  model: string;
  local_model_dir: string;
  x_asr_hotwords?: string[];
  language: string;
  chunk_secs: number;
  skip_silence: boolean;
  detect_songs: boolean;
  bundled_model_dir?: string | null;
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
  /** 自动分析间隔（秒）：累计这段时间的字幕与弹幕后聚合调用一次模型。 */
  analysis_interval_secs: number;
  /** 按新增弹幕条数触发的阈值：达到即分析一次（0 表示关闭，只按时间间隔）。 */
  analysis_min_danmaku: number;
}

/** 通过中心站账号登录并绑定的设备信息。凭据本身只保留在后端，不回传浏览器。 */
export interface BoundDevice {
  id: string;
  name: string;
  account_username: string;
  bound_at_ms: number;
}

/** `POST /api/v1/hub/device-login`：用中心站账号登录并签发一台新设备凭据。 */
export interface HubDeviceLoginRequest {
  server_url: string;
  username: string;
  password: string;
  device_name: string;
  /** 首次注册新账号的邀请码（选填，已有账号留空）。 */
  invitation?: string;
}

export interface SettingsResponse {
  server_url: string | null;
  socket_path: string | null;
  token_configured: boolean;
  token_masked: string | null;
  account_capacity: number;
  hub_default_rooms_enabled: boolean;
  sync_interval_secs: number;
  /** 是否自动检查、下载并安装新版本。旧版节点不下发，按开启处理。 */
  auto_update_enabled?: boolean;
  pipeline: {
    audio_subtitle: AudioSubtitleSettings;
    ai_analysis: AiAnalysisSettings;
  };
  /** 账号绑定的设备元信息；手工填写令牌或未绑定时为 null。旧版节点不下发。 */
  device?: BoundDevice | null;
}

export type UpdatePhase = 'idle' | 'checking' | 'up_to_date' | 'available' | 'downloading' | 'installing' | 'error';

/** `GET /api/v1/update`：版本与自动更新状态。 */
export interface UpdateStatus {
  current_version: string;
  phase: UpdatePhase;
  latest_version: string | null;
  update_available: boolean;
  release_url: string | null;
  release_notes: string | null;
  published_at: string | null;
  asset_name: string | null;
  downloaded_bytes: number;
  total_bytes: number | null;
  checked_at_ms: number | null;
  message: string | null;
  /** 当前运行环境（非容器且平台受支持）是否能进程内自动更新。 */
  self_update_supported: boolean;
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
  device?: HubDevice | null;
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
  /** 三态：null = 跟随全局开关；true / false = 这个房间单独指定。 */
  audio_subtitle_enabled: boolean | null;
  ai_analysis_enabled: boolean | null;
  created_at_ms: number;
  /** 阶段二新增：这个房间的管线运行态；旧版节点或没有数据时为空。 */
  pipeline?: PipelineRoomStatus | null;
}

export interface RoomsResponse {
  rooms: RoomItem[];
}

export interface RoomPatch {
  enabled?: boolean;
  remark?: string | null;
  /** 省略 = 不动；null = 恢复为跟随全局；true / false = 房间单独指定。 */
  audio_subtitle_enabled?: boolean | null;
  ai_analysis_enabled?: boolean | null;
}

/** `POST /api/v1/rooms/{room_id}/analyze-now`：立即对这个房间当前场次的字幕与弹幕做一次 AI 解析。 */
export interface AnalyzeNowResponse {
  ok: boolean;
  message: string;
  report_summary?: string | null;
}

/** `POST /api/v1/pipeline/test-asr` / `test-ai` 的统一响应。 */
export interface PipelineTestResponse {
  ok: boolean;
  message: string;
  latency_ms: number;
}

/**
 * 连接测试的请求体：全部可省略，省略的字段用节点已保存的值。
 * 传入的是设置页里「还没保存」的表单值，所以可以先测再存。
 */
export interface PipelineTestAsrRequest {
  base_url?: string;
  /** 只在用户这次输入了密钥时才带；留空代表沿用已保存的密钥。 */
  api_key?: string;
  model?: string;
  provider?: string;
  local_model_dir?: string;
  ffmpeg_path?: string;
}

export interface PipelineTestAiRequest {
  base_url?: string;
  api_key?: string;
  model?: string;
}

/** `POST /api/v1/pipeline/ai-models` 的请求体与响应。 */
export interface PipelineAiModelsRequest {
  base_url?: string;
  api_key?: string;
  model?: string;
}

export interface PipelineAiModelsResponse {
  ok: boolean;
  models: string[];
  message: string;
  latency_ms: number;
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
