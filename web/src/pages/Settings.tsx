import { useCallback, useEffect, useId, useRef, useState, type ReactNode } from 'react';

import { Badge, type Tone } from '../components/Badge';
import { Button } from '../components/Button';
import { Card, CardHeader, InfoNotice, PageHeader } from '../components/Layout';
import { Skeleton } from '../components/Feedback';
import { Switch } from '../components/Switch';
import { IconAlert, IconArrowDown, IconCheck, IconChevronDown, IconExternal, IconInfo, IconKey, IconLink, IconMusic, IconRefresh, IconSliders, IconSparkles, IconUsers, IconZap } from '../components/icons';
import { useToast } from '../components/Toast';
import { useNow, useRefreshToken } from '../hooks/usePolling';
import { api, errorMessage } from '../lib/api';
import { cn } from '../lib/cn';
import { formatLatency, formatNumber, formatRelative } from '../lib/format';
import type { PageProps } from '../lib/page';
import type {
  AiAnalysisSettings,
  HubDevice,
  AudioSubtitleSettings,
  PipelineTestAsrRequest,
  PipelineTestAiRequest,
  PipelineTestResponse,
  SettingsResponse,
  SettingsUpdateRequest,
  UpdateStatus,
} from '../lib/types';

/** 更新阶段到界面文案 / 色调的映射。 */
function updateBadgeMeta(update: UpdateStatus | null): { label: string; tone: Tone; pulse?: boolean } {
  switch (update?.phase) {
    case 'checking':
      return { label: '检查中', tone: 'info', pulse: true };
    case 'up_to_date':
      return { label: '已是最新', tone: 'ok' };
    case 'available':
      return { label: '发现新版本', tone: update.self_update_supported ? 'warn' : 'info' };
    case 'downloading':
      return { label: '下载中', tone: 'info', pulse: true };
    case 'installing':
      return { label: '安装重启中', tone: 'info', pulse: true };
    case 'error':
      return { label: '更新失败', tone: 'danger' };
    default:
      return { label: '尚未检查', tone: 'muted' };
  }
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 B';
  const units = ['B', 'KB', 'MB', 'GB'];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value >= 100 || unit === 0 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

// 取值范围与后端校验保持一致（src/pipeline.rs 与 RuntimeSettings），界面上先拦一道，
// 省得提交后才被后端打回。
const LIMITS = {
  account_capacity: [1, 100],
  sync_interval_secs: [10, 86_400],
  chunk_secs: [10, 600],
  max_asr_minutes: [1, 10_080],
  max_chat_tokens: [1_000, 10_000_000],
  analysis_interval: [30, 3_600],
  analysis_min_danmaku: [0, 1_000],
} as const;

const PROVIDERS: ReadonlyArray<{ value: string; label: string; hint: string }> = [
  {
    value: 'openai_compatible',
    label: 'OpenAI 兼容接口',
    hint: '调用 OpenAI 兼容的转写接口（/audio/transcriptions），例如 https://api.openai.com/v1。',
  },
  {
    value: 'local_whisper',
    label: '本地 Whisper 服务（OpenAI 兼容）',
    hint: '连接本机部署的 Whisper 等服务，需要暴露 OpenAI 兼容接口；Base URL 填服务地址。',
  },
  {
    value: 'local_sherpa',
    label: '本地模型（sherpa-onnx）',
    hint: '进程内加载 DeskRadio 同款模型目录，无需外部服务或 API Key。流式模型与带 VAD 的 FunASR-Nano 均支持连续实时识别与唱歌切句，其余离线模型按分片识别。',
  },
];

/** 常见的音频语言提示，仅作为输入建议，仍可手填其它值。 */
const LANGUAGE_SUGGESTIONS: ReadonlyArray<{ value: string; label: string }> = [
  { value: 'zh', label: '中文' },
  { value: 'en', label: '英语' },
  { value: 'ja', label: '日语' },
  { value: 'ko', label: '韩语' },
  { value: 'yue', label: '粤语' },
];

/** 各字段的 DOM id，校验失败时按它聚焦到第一个出错的输入框。 */
const FIELD_ID = {
  server_url: 'set-server-url',
  socket_path: 'set-socket-path',
  node_token: 'set-node-token',
  account_capacity: 'set-account-capacity',
  sync_interval_secs: 'set-sync-interval',
  asr_base_url: 'set-asr-base-url',
  asr_api_key: 'set-asr-api-key',
  asr_model: 'set-asr-model',
  asr_local_model_dir: 'set-asr-local-model-dir',
  asr_x_asr_hotwords: 'set-asr-x-asr-hotwords',
  asr_language: 'set-asr-language',
  asr_chunk_secs: 'set-asr-chunk-secs',
  asr_max_minutes: 'set-asr-max-minutes',
  asr_ffmpeg: 'set-asr-ffmpeg',
  ai_base_url: 'set-ai-base-url',
  ai_api_key: 'set-ai-api-key',
  ai_model: 'set-ai-model',
  ai_max_tokens: 'set-ai-max-tokens',
  ai_interval: 'set-ai-interval',
  ai_min_danmaku: 'set-ai-min-danmaku',
} as const;

type FieldKey = keyof typeof FIELD_ID;
type FieldErrors = Partial<Record<FieldKey, string>>;

/**
 * 表单状态。数字字段先用字符串承载：输入过程中的空值、前导零、刚删掉一位的中间态
 * 都不该被强制改写，提交时再统一解析。
 */
interface AsrForm {
  enabled: boolean;
  provider: string;
  base_url: string;
  api_key: string;
  clear_api_key: boolean;
  model: string;
  local_model_dir: string;
  x_asr_hotwords: string;
  language: string;
  chunk_secs: string;
  skip_silence: boolean;
  detect_songs: boolean;
  bundled_model_dir?: string | null;
  max_asr_minutes_per_session: string;
  ffmpeg_path: string;
}

interface AiForm {
  enabled: boolean;
  base_url: string;
  api_key: string;
  clear_api_key: boolean;
  model: string;
  include_danmaku_context: boolean;
  max_chat_tokens_per_session: string;
  analysis_interval_secs: string;
  analysis_min_danmaku: string;
}

interface FormState {
  server_url: string;
  socket_path: string;
  node_token: string;
  clear_node_token: boolean;
  account_capacity: string;
  hub_default_rooms_enabled: boolean;
  sync_interval_secs: string;
  asr: AsrForm;
  ai: AiForm;
}

const DEFAULT_ASR: AudioSubtitleSettings = {
  enabled: false,
  provider: 'openai_compatible',
  base_url: '',
  api_key_configured: false,
  model: 'whisper-1',
  local_model_dir: '',
  x_asr_hotwords: [],
  language: 'zh',
  chunk_secs: 60,
  skip_silence: true,
  detect_songs: false,
  max_asr_minutes_per_session: 300,
  ffmpeg_path: 'ffmpeg',
};

const DEFAULT_AI: AiAnalysisSettings = {
  enabled: false,
  base_url: '',
  api_key_configured: false,
  model: '',
  include_danmaku_context: true,
  max_chat_tokens_per_session: 300_000,
  analysis_interval_secs: 300,
  analysis_min_danmaku: 100,
};

function parseHotwords(raw: string): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  for (const part of raw.split(/[\r\n,，]+/)) {
    const word = part.trim();
    if (word && !seen.has(word)) {
      seen.add(word);
      result.push(word);
    }
  }
  return result;
}

function toForm(settings: SettingsResponse): FormState {
  const asr = settings.pipeline?.audio_subtitle ?? DEFAULT_ASR;
  const ai = settings.pipeline?.ai_analysis ?? DEFAULT_AI;
  return {
    server_url: settings.server_url ?? '',
    socket_path: settings.socket_path ?? '',
    node_token: '',
    clear_node_token: false,
    account_capacity: String(settings.account_capacity ?? LIMITS.account_capacity[0]),
    hub_default_rooms_enabled: settings.hub_default_rooms_enabled,
    sync_interval_secs: String(settings.sync_interval_secs ?? LIMITS.sync_interval_secs[0]),
    asr: {
      enabled: asr.enabled,
      provider: asr.provider,
      base_url: asr.base_url,
      api_key: '',
      clear_api_key: false,
      model: asr.model,
      local_model_dir: asr.local_model_dir ?? '',
      x_asr_hotwords: (asr.x_asr_hotwords ?? []).join('\n'),
      language: asr.language,
      chunk_secs: String(asr.chunk_secs),
      skip_silence: asr.skip_silence,
      detect_songs: asr.detect_songs ?? false,
      bundled_model_dir: asr.bundled_model_dir,
      max_asr_minutes_per_session: String(asr.max_asr_minutes_per_session),
      ffmpeg_path: asr.ffmpeg_path,
    },
    ai: {
      enabled: ai.enabled,
      base_url: ai.base_url,
      api_key: '',
      clear_api_key: false,
      model: ai.model,
      include_danmaku_context: ai.include_danmaku_context,
      max_chat_tokens_per_session: String(ai.max_chat_tokens_per_session),
      analysis_interval_secs: String(ai.analysis_interval_secs ?? DEFAULT_AI.analysis_interval_secs),
      analysis_min_danmaku: String(ai.analysis_min_danmaku ?? DEFAULT_AI.analysis_min_danmaku),
    },
  };
}

/**
 * 用于比较「有没有改动」的快照：忽略首尾空白；密钥输入框只看「有没有填」，
 * 因为留空代表保持不变，而不是把已保存的值清掉。
 */
function snapshot(form: FormState): string {
  return JSON.stringify({
    server_url: form.server_url.trim(),
    socket_path: form.socket_path.trim(),
    node_token_set: form.node_token.trim() !== '',
    clear_node_token: form.clear_node_token,
    account_capacity: form.account_capacity.trim(),
    hub_default_rooms_enabled: form.hub_default_rooms_enabled,
    sync_interval_secs: form.sync_interval_secs.trim(),
    asr: {
      enabled: form.asr.enabled,
      provider: form.asr.provider,
      base_url: form.asr.base_url.trim(),
      api_key_set: form.asr.api_key.trim() !== '',
      clear_api_key: form.asr.clear_api_key,
      model: form.asr.model.trim(),
      local_model_dir: form.asr.local_model_dir.trim(),
      x_asr_hotwords: parseHotwords(form.asr.x_asr_hotwords),
      language: form.asr.language.trim(),
      chunk_secs: form.asr.chunk_secs.trim(),
      skip_silence: form.asr.skip_silence,
      detect_songs: form.asr.detect_songs,
      max_asr_minutes_per_session: form.asr.max_asr_minutes_per_session.trim(),
      ffmpeg_path: form.asr.ffmpeg_path.trim(),
    },
    ai: {
      enabled: form.ai.enabled,
      base_url: form.ai.base_url.trim(),
      api_key_set: form.ai.api_key.trim() !== '',
      clear_api_key: form.ai.clear_api_key,
      model: form.ai.model.trim(),
      include_danmaku_context: form.ai.include_danmaku_context,
      max_chat_tokens_per_session: form.ai.max_chat_tokens_per_session.trim(),
      analysis_interval_secs: form.ai.analysis_interval_secs.trim(),
      analysis_min_danmaku: form.ai.analysis_min_danmaku.trim(),
    },
  });
}

function isHttpUrl(value: string): boolean {
  try {
    const url = new URL(value);
    return url.protocol === 'http:' || url.protocol === 'https:';
  } catch {
    return false;
  }
}

/** 解析 [min, max] 内的整数；不合法返回 null。 */
function integer(value: string, range: readonly [number, number]): number | null {
  const text = value.trim();
  if (!/^\d+$/.test(text)) return null;
  const parsed = Number(text);
  return Number.isSafeInteger(parsed) && parsed >= range[0] && parsed <= range[1] ? parsed : null;
}

function rangeError(range: readonly [number, number], unit: string): string {
  return `必须是 ${range[0]}–${range[1]}${unit}之间的整数`;
}

interface Validated {
  errors: FieldErrors;
  request: SettingsUpdateRequest | null;
}

function validate(form: FormState): Validated {
  const errors: FieldErrors = {};

  const serverUrl = form.server_url.trim();
  const socketPath = form.socket_path.trim();
  if (serverUrl && !isHttpUrl(serverUrl)) errors.server_url = '中心站地址必须是 http:// 或 https:// 开头的完整地址';

  const accountCapacity = integer(form.account_capacity, LIMITS.account_capacity);
  if (accountCapacity === null) errors.account_capacity = rangeError(LIMITS.account_capacity, ' ');
  const syncInterval = integer(form.sync_interval_secs, LIMITS.sync_interval_secs);
  if (syncInterval === null) errors.sync_interval_secs = rangeError(LIMITS.sync_interval_secs, ' ');

  const asr = form.asr;
  const asrBaseUrl = asr.base_url.trim();
  const asrModel = asr.model.trim();
  const asrLocalModelDir = asr.local_model_dir.trim();
  const asrHotwords = parseHotwords(asr.x_asr_hotwords);
  const asrIsLocalModel = asr.provider === 'local_sherpa';
  const language = asr.language.trim();
  const ffmpegPath = asr.ffmpeg_path.trim();
  if (asr.enabled && asrIsLocalModel && !asrLocalModelDir) errors.asr_local_model_dir = '使用本地模型需要填写本地模型目录';
  if (asrHotwords.length > 200) errors.asr_x_asr_hotwords = '自定义热词最多支持 200 个';
  else if (asrHotwords.some((w) => [...w].length > 32)) errors.asr_x_asr_hotwords = '单个热词长度不能超过 32 个字符';
  if (asr.enabled && !asrIsLocalModel && !isHttpUrl(asrBaseUrl)) errors.asr_base_url = '启用音频字幕识别需要填写 http(s) 开头的 Base URL';
  if (asr.enabled && !asrIsLocalModel && !asrModel) errors.asr_model = '启用音频字幕识别需要填写模型名';
  if (!language || [...language].length > 16) errors.asr_language = '语言不能为空，且不能超过 16 个字符';
  const chunkSecs = integer(asr.chunk_secs, LIMITS.chunk_secs);
  if (chunkSecs === null) errors.asr_chunk_secs = rangeError(LIMITS.chunk_secs, ' 秒');
  const maxAsrMinutes = integer(asr.max_asr_minutes_per_session, LIMITS.max_asr_minutes);
  if (maxAsrMinutes === null) errors.asr_max_minutes = rangeError(LIMITS.max_asr_minutes, ' 分钟');
  if (!ffmpegPath) errors.asr_ffmpeg = 'FFmpeg 路径不能为空；从 PATH 查找请填 ffmpeg';

  const ai = form.ai;
  const aiBaseUrl = ai.base_url.trim();
  const aiModel = ai.model.trim();
  if (ai.enabled && !isHttpUrl(aiBaseUrl)) errors.ai_base_url = '启用 AI 解析需要填写 http(s) 开头的 Base URL';
  if (ai.enabled && !aiModel) errors.ai_model = '启用 AI 解析需要填写模型名';
  const maxChatTokens = integer(ai.max_chat_tokens_per_session, LIMITS.max_chat_tokens);
  if (maxChatTokens === null) errors.ai_max_tokens = rangeError(LIMITS.max_chat_tokens, ' ');
  const analysisInterval = integer(ai.analysis_interval_secs, LIMITS.analysis_interval);
  if (analysisInterval === null) errors.ai_interval = rangeError(LIMITS.analysis_interval, ' 秒');
  const minDanmaku = integer(ai.analysis_min_danmaku, LIMITS.analysis_min_danmaku);
  if (minDanmaku === null) errors.ai_min_danmaku = rangeError(LIMITS.analysis_min_danmaku, ' 条');

  const request: SettingsUpdateRequest | null =
    accountCapacity !== null &&
    syncInterval !== null &&
    chunkSecs !== null &&
    maxAsrMinutes !== null &&
    maxChatTokens !== null &&
    analysisInterval !== null &&
    minDanmaku !== null
      ? {
          server_url: serverUrl || null,
          socket_path: socketPath || null,
          ...(form.node_token.trim() ? { node_token: form.node_token.trim() } : {}),
          ...(form.clear_node_token && !form.node_token.trim() ? { clear_node_token: true } : {}),
          account_capacity: accountCapacity,
          hub_default_rooms_enabled: form.hub_default_rooms_enabled,
          sync_interval_secs: syncInterval,
          pipeline: {
            audio_subtitle: {
              enabled: asr.enabled,
              provider: asr.provider,
              base_url: asrBaseUrl,
              model: asrModel,
              local_model_dir: asrLocalModelDir,
              x_asr_hotwords: asrHotwords,
              language,
              chunk_secs: chunkSecs,
              skip_silence: asr.skip_silence,
              detect_songs: asr.detect_songs,
              max_asr_minutes_per_session: maxAsrMinutes,
              ffmpeg_path: ffmpegPath,
              ...(asr.api_key.trim() ? { api_key: asr.api_key.trim() } : {}),
              ...(asr.clear_api_key && !asr.api_key.trim() ? { clear_api_key: true } : {}),
            },
            ai_analysis: {
              enabled: ai.enabled,
              base_url: aiBaseUrl,
              model: aiModel,
              include_danmaku_context: ai.include_danmaku_context,
              max_chat_tokens_per_session: maxChatTokens,
              analysis_interval_secs: analysisInterval,
              analysis_min_danmaku: minDanmaku,
              ...(ai.api_key.trim() ? { api_key: ai.api_key.trim() } : {}),
              ...(ai.clear_api_key && !ai.api_key.trim() ? { clear_api_key: true } : {}),
            },
          },
        }
      : null;

  return { errors, request };
}

// ---------------------------------------------------------------------------
// 连接测试：直接拿表单里的现值去测，所以不必先保存
// ---------------------------------------------------------------------------

/** 只在填了内容时才带上；留空由节点沿用已保存的值。 */
function filled(value: string): string | undefined {
  const trimmed = value.trim();
  return trimmed || undefined;
}

function buildAsrTestBody(form: FormState): PipelineTestAsrRequest {
  return {
    base_url: filled(form.asr.base_url),
    api_key: filled(form.asr.api_key),
    provider: form.asr.provider,
    model: filled(form.asr.model),
    local_model_dir: filled(form.asr.local_model_dir),
    ffmpeg_path: filled(form.asr.ffmpeg_path),
  };
}

function buildAiTestBody(form: FormState): PipelineTestAiRequest {
  return {
    base_url: filled(form.ai.base_url),
    api_key: filled(form.ai.api_key),
    model: filled(form.ai.model),
  };
}

/**
 * 测试结果对应的参数快照。之后用户改了相关字段，旧结果就不再代表当前表单，
 * 界面上标成「参数已修改」而不是继续显示一个过期的「连接成功」。
 */
function asrSignature(form: FormState): string {
  const asr = form.asr;
  return JSON.stringify([asr.provider, asr.base_url.trim(), asr.model.trim(), asr.local_model_dir.trim(), asr.ffmpeg_path.trim(), asr.api_key.trim() !== '', asr.clear_api_key]);
}

function aiSignature(form: FormState): string {
  const ai = form.ai;
  return JSON.stringify([ai.base_url.trim(), ai.model.trim(), ai.api_key.trim() !== '', ai.clear_api_key]);
}

type TestKind = 'asr' | 'ai';

interface TestResultState {
  /** 每次新结果 +1，用作 key 让结果条重新淡入。 */
  seq: number;
  ok: boolean;
  text: string;
  latencyMs: number | null;
  /** 测试时的参数快照，用来判断结果是否已过期。 */
  signature: string;
}

export default function Settings({ refreshToken, health }: PageProps) {
  const toast = useToast();
  const now = useNow(30_000);

  const [saved, setSaved] = useState<SettingsResponse | null>(null);
  const [form, setForm] = useState<FormState | null>(null);
  const [errors, setErrors] = useState<FieldErrors>({});
  const [loadError, setLoadError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [savedAt, setSavedAt] = useState<number | null>(null);
  const [verifiedDevice, setVerifiedDevice] = useState<HubDevice | null>(null);
  const [hubBusy, setHubBusy] = useState<'test' | 'sync' | null>(null);
  const [hubResult, setHubResult] = useState<{ tone: 'ok' | 'danger'; text: string } | null>(null);
  // 中心站账号登录并绑定设备：密码与邀请码只留在本地状态，绑定成功后立即清空。
  const [bind, setBind] = useState({ username: '', password: '', device_name: '', invitation: '' });
  const [bindError, setBindError] = useState<string | null>(null);
  const [binding, setBinding] = useState(false);
  // 管线连接测试：同一时刻只跑一个，ASR 与 AI 各留一条内联结果。
  const [pipelineBusy, setPipelineBusy] = useState<TestKind | null>(null);
  const [testResults, setTestResults] = useState<Record<TestKind, TestResultState | null>>({ asr: null, ai: null });
  const testSeq = useRef(0);
  const languageListId = useId();
  const aiModelListId = useId();
  const [aiModels, setAiModels] = useState<string[]>([]);
  const [aiModelsBusy, setAiModelsBusy] = useState(false);
  const [aiModelsHint, setAiModelsHint] = useState<{ ok: boolean; text: string } | null>(null);
  // 版本与自动更新：状态从 /api/v1/update 轮询；自动更新开关单独保存，不影响表单里未保存的修改。
  const [updateInfo, setUpdateInfo] = useState<UpdateStatus | null>(null);
  const [updateBusy, setUpdateBusy] = useState<'check' | 'apply' | null>(null);
  const [updateError, setUpdateError] = useState<string | null>(null);
  const [updatePrefBusy, setUpdatePrefBusy] = useState(false);
  // 更新重启期间记录旧版本号，轮询健康检查直到新版本恢复响应再刷新页面。
  const [restartBaseVersion, setRestartBaseVersion] = useState<string | null>(null);

  const baseline = useRef<string | null>(null);
  const dirty = form !== null && baseline.current !== null && snapshot(form) !== baseline.current;
  // 轮询回调里要读最新的 dirty，用 ref 转一手。
  const dirtyRef = useRef(dirty);
  useEffect(() => {
    dirtyRef.current = dirty;
  }, [dirty]);

  /** 用后端返回的设置覆盖表单：密钥输入框清空、打码值与「已配置」标记以服务端为准。 */
  const applyLoaded = useCallback((next: SettingsResponse) => {
    const nextForm = toForm(next);
    baseline.current = snapshot(nextForm);
    setSaved(next);
    setVerifiedDevice(null);
    setHubResult(null);
    setForm(nextForm);
    setErrors({});
  }, []);

  const load = useCallback(
    async (silent: boolean): Promise<void> => {
      // 有未保存的修改时不覆盖用户正在编辑的表单。
      if (silent && dirtyRef.current) return;
      if (!silent) setLoadError(null);
      try {
        applyLoaded(await api.settings.get());
        setLoadError(null);
      } catch (error) {
        if (!silent) setLoadError(errorMessage(error));
      }
    },
    [applyLoaded],
  );

  useEffect(() => {
    void load(false);
  }, [load]);
  useRefreshToken(refreshToken, (silent) => load(silent ?? true));

  const refreshUpdate = useCallback(async (): Promise<void> => {
    try {
      const next = await api.update.status();
      setUpdateInfo(next);
      setUpdateError(null);
    } catch {
      // 更新状态读取失败不阻塞设置页；保留上一次状态，避免覆盖正在展示的进度。
    }
  }, []);

  useEffect(() => {
    void refreshUpdate();
  }, [refreshUpdate]);

  // 保存设置 / 刷新登录态时顺带取一次更新状态。
  useEffect(() => {
    void refreshUpdate();
  }, [refreshToken, refreshUpdate]);

  const updateActive = updateInfo?.phase === 'checking' || updateInfo?.phase === 'downloading' || updateInfo?.phase === 'installing';

  useEffect(() => {
    if (!updateBusy && !updateActive) return;
    const timer = window.setInterval(() => {
      void refreshUpdate();
    }, 1000);
    return () => window.clearInterval(timer);
  }, [updateBusy, updateActive, refreshUpdate]);

  useEffect(() => {
    if (!restartBaseVersion) return;
    let cancelled = false;
    let attempts = 0;
    let timer = 0;
    const check = async (): Promise<void> => {
      attempts += 1;
      if (cancelled) return;
      try {
        const latestHealth = await api.health();
        if (cancelled) return;
        if (latestHealth.version !== restartBaseVersion) {
          // 新版本已经接管端口：刷新页面拿到新版控制台资源。
          window.location.reload();
          return;
        }
        const next = await api.update.status();
        if (cancelled) return;
        setUpdateInfo(next);
        if (next.phase === 'error') {
          setRestartBaseVersion(null);
          setUpdateError(next.message ?? '自动更新失败');
          return;
        }
        if (next.phase !== 'installing' && next.phase !== 'downloading' && next.phase !== 'checking') {
          // 重启流程没有真正开始（例如下载前就已失败/取消），停止等待并允许重新操作。
          setRestartBaseVersion(null);
          return;
        }
      } catch {
        // 节点正在退出或重启，端口暂不可达，继续等待。
      }
      if (attempts >= 120) {
        if (!cancelled) {
          setRestartBaseVersion(null);
          setUpdateError('等待新版本启动超时，请手动刷新页面或查看节点日志');
        }
        return;
      }
      timer = window.setTimeout(() => {
        void check();
      }, 1500);
    };
    void check();
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [restartBaseVersion]);

  // 关闭 / 刷新页面前提醒还有没保存的修改。
  useEffect(() => {
    if (!dirty) return;
    const onBeforeUnload = (event: BeforeUnloadEvent): void => {
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', onBeforeUnload);
    return () => window.removeEventListener('beforeunload', onBeforeUnload);
  }, [dirty]);

  function update<K extends keyof FormState>(key: K, value: FormState[K]): void {
    setForm((prev) => (prev ? { ...prev, [key]: value } : prev));
  }

  function updateAsr<K extends keyof AsrForm>(key: K, value: AsrForm[K]): void {
    setForm((prev) => (prev ? { ...prev, asr: { ...prev.asr, [key]: value } } : prev));
  }

  function updateAi<K extends keyof AiForm>(key: K, value: AiForm[K]): void {
    setForm((prev) => (prev ? { ...prev, ai: { ...prev.ai, [key]: value } } : prev));
  }

  function clearError(key: FieldKey): void {
    setErrors((prev) => {
      if (prev[key] === undefined) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  }

  async function save(): Promise<void> {
    if (!form || saving) return;
    const { errors: found, request } = validate(form);
    const keys = Object.keys(found) as FieldKey[];
    if (!request || keys.length > 0) {
      setErrors(found);
      toast.error(keys.length > 0 ? `有 ${keys.length} 项填写有误，请检查标红的字段` : '请检查标红的字段');
      document.getElementById(FIELD_ID[keys[0]])?.focus();
      return;
    }
    setSaving(true);
    try {
      applyLoaded(await api.settings.update(request));
      setSavedAt(Date.now());
      toast.success('设置已保存');
    } catch (error) {
      // 后端的错误信息已经是中文，直接展示。
      toast.error(errorMessage(error));
    } finally {
      setSaving(false);
    }
  }

  /** 测试与同步都作用于「已保存」的配置，所以不走表单，直接调接口并把结果留在按钮下方。 */
  async function runHub(kind: 'test' | 'sync'): Promise<void> {
    if (hubBusy) return;
    setHubBusy(kind);
    setHubResult(null);
    try {
      if (kind === 'test') {
        const result = await api.hub.test();
        setVerifiedDevice(result.device ?? null);
        setHubResult({
          tone: result.ok ? 'ok' : 'danger',
          text: result.ok ? `${result.message || '连接成功'}（${formatLatency(result.latency_ms)}）` : result.message || '连接失败',
        });
      } else {
        const result = await api.hub.sync();
        const summary = `${result.message || (result.ok ? '同步完成' : '同步失败')}，共 ${formatNumber(result.synced_count)} 个房间`;
        if (!result.ok) setVerifiedDevice(null);
        setHubResult({ tone: result.ok ? 'ok' : 'danger', text: summary });
      }
    } catch (error) {
      setVerifiedDevice(null);
      setHubResult({ tone: 'danger', text: errorMessage(error) });
    } finally {
      setHubBusy(null);
    }
  }

  const hubConfigured = Boolean(saved && (saved.server_url || saved.socket_path));
  const bothTargets = Boolean(form?.server_url.trim() && form?.socket_path.trim());

  function updateBind<K extends keyof typeof bind>(key: K, value: string): void {
    setBind((prev) => ({ ...prev, [key]: value }));
    if (bindError) setBindError(null);
  }

  /**
   * 用中心站账号登录并绑定这台设备：后端调用 /api/v1/recorder/login，
   * 自动保存中心站地址和签发的设备凭据（node_token），页面用返回的完整设置刷新。
   */
  async function bindDevice(): Promise<void> {
    if (!form || binding) return;
    const serverUrl = form.server_url.trim();
    if (!serverUrl) {
      setBindError('请先在上方填写中心站地址（HTTPS 地址，或本机回环 HTTP 地址）');
      document.getElementById(FIELD_ID.server_url)?.focus();
      return;
    }
    if (!bind.username.trim()) {
      setBindError('请填写中心站账号');
      document.getElementById('set-bind-username')?.focus();
      return;
    }
    if (!bind.password) {
      setBindError('请填写中心站账号密码');
      document.getElementById('set-bind-password')?.focus();
      return;
    }
    if (!bind.device_name.trim()) {
      setBindError('请填写设备名称（用于在中心站「我的设备」里辨认这台机器）');
      document.getElementById('set-bind-device-name')?.focus();
      return;
    }
    setBinding(true);
    setBindError(null);
    try {
      const username = bind.username.trim();
      const deviceName = bind.device_name.trim();
      const result = await api.hub.deviceLogin({
        server_url: serverUrl,
        username,
        password: bind.password,
        device_name: deviceName,
        invitation: bind.invitation.trim() || undefined,
      });
      // 绑定成功后后端已保存中心站地址与设备令牌；拿返回的完整设置刷新表单（与「保存设置」一致）。
      applyLoaded(result);
      setBind({ username: '', password: '', device_name: '', invitation: '' });
      setSavedAt(Date.now());
      toast.success(
        `已绑定中心站账号 ${result.device?.account_username ?? username}（设备「${result.device?.name ?? deviceName}」）`,
      );
    } catch (error) {
      const text = errorMessage(error);
      setBindError(text);
      toast.error(text);
    } finally {
      setBinding(false);
    }
  }

  function setTestResult(kind: TestKind, next: Omit<TestResultState, 'seq'> | null): void {
    // 序号在 updater 外面算好，保持 updater 是纯函数。
    const seq = next ? ++testSeq.current : 0;
    setTestResults((prev) => ({ ...prev, [kind]: next ? { ...next, seq } : null }));
  }

  /**
   * 测 ASR / AI 接口能不能连上。与「测试连接」（中心站）不同，这里用的是表单里的现值，
   * 所以用户可以先填、先测、再保存；密钥框留空时由节点沿用已保存的密钥。
   */
  async function runPipelineTest(kind: TestKind): Promise<void> {
    if (!form || pipelineBusy) return;
    const name = kind === 'asr' ? 'ASR' : 'AI';
    const config = kind === 'asr' ? form.asr : form.ai;
    const signature = kind === 'asr' ? asrSignature(form) : aiSignature(form);

    // 明显写错的参数不必等节点打回，校验口径与保存时一致。
    const baseUrl = config.base_url.trim();
    if (kind === 'asr' && form.asr.provider === 'local_sherpa' && !form.asr.local_model_dir.trim()) {
      const text = '使用本地模型需要填写本地模型目录';
      setErrors((prev) => ({ ...prev, asr_local_model_dir: text }));
      document.getElementById(FIELD_ID.asr_local_model_dir)?.focus();
      setTestResult(kind, { ok: false, text, latencyMs: null, signature });
      toast.error(`${name} 连接失败：${text}`);
      return;
    }
    if ((kind !== 'asr' || form.asr.provider !== 'local_sherpa') && baseUrl && !isHttpUrl(baseUrl)) {
      const text = 'Base URL 必须是 http:// 或 https:// 开头的完整地址';
      setErrors((prev) => {
        const next = { ...prev };
        if (kind === 'asr') next.asr_base_url = text;
        else next.ai_base_url = text;
        return next;
      });
      document.getElementById(kind === 'asr' ? FIELD_ID.asr_base_url : FIELD_ID.ai_base_url)?.focus();
      setTestResult(kind, { ok: false, text, latencyMs: null, signature });
      toast.error(`${name} 连接失败：${text}`);
      return;
    }

    setPipelineBusy(kind);
    setTestResult(kind, null);
    try {
      const result: PipelineTestResponse = kind === 'asr' ? await api.pipeline.testAsr(buildAsrTestBody(form)) : await api.pipeline.testAi(buildAiTestBody(form));
      setTestResult(kind, {
        ok: result.ok,
        text: result.message || (result.ok ? '连接成功' : '连接失败'),
        latencyMs: typeof result.latency_ms === 'number' ? result.latency_ms : null,
        signature,
      });
      if (result.ok) toast.success(`${name} 连接成功（${formatLatency(result.latency_ms)}）`);
      else toast.error(`${name} 连接失败：${result.message || '请检查参数'}`);
    } catch (error) {
      // 网络不通、节点返回 4xx/5xx 都走这里；后端的错误信息已经是中文。
      const text = errorMessage(error);
      setTestResult(kind, { ok: false, text, latencyMs: null, signature });
      toast.error(`${name} 连接失败：${text}`);
    } finally {
      setPipelineBusy(null);
    }
  }

  async function loadAiModels(): Promise<void> {
    if (!form || aiModelsBusy) return;
    const baseUrl = form.ai.base_url.trim();
    if (baseUrl && !isHttpUrl(baseUrl)) {
      const text = 'Base URL 必须是 http:// 或 https:// 开头的完整地址';
      setErrors((prev) => ({ ...prev, ai_base_url: text }));
      document.getElementById(FIELD_ID.ai_base_url)?.focus();
      setAiModelsHint({ ok: false, text });
      toast.error(`拉取模型列表失败：${text}`);
      return;
    }
    setAiModelsBusy(true);
    setAiModelsHint(null);
    try {
      const result = await api.pipeline.fetchAiModels({
        base_url: filled(form.ai.base_url),
        api_key: filled(form.ai.api_key),
        model: filled(form.ai.model),
      });
      setAiModels(result.ok ? result.models : []);
      setAiModelsHint({ ok: result.ok, text: result.message });
      if (result.ok) toast.success(`${result.message}（${formatLatency(result.latency_ms)}）`);
      else toast.error(result.message || '拉取模型列表失败');
    } catch (error) {
      const text = errorMessage(error);
      setAiModels([]);
      setAiModelsHint({ ok: false, text });
      toast.error(`拉取模型列表失败：${text}`);
    } finally {
      setAiModelsBusy(false);
    }
  }

  function beginRestartWatch(baseVersion: string): void {
    if (baseVersion) setRestartBaseVersion(baseVersion);
  }

  /** 更新请求在下载/安装期间可能因节点重启而断线：读取最新状态，必要时进入重启等待。 */
  async function recoverUpdateFailure(error: unknown, baseVersion: string): Promise<void> {
    let recovered: UpdateStatus | null = null;
    try {
      recovered = await api.update.status();
    } catch {
      // 节点已经退出准备重启。
    }
    if (recovered) {
      setUpdateInfo(recovered);
      if (recovered.phase === 'installing') {
        beginRestartWatch(baseVersion);
        return;
      }
      if (recovered.phase === 'downloading' || recovered.phase === 'checking') {
        return;
      }
      const text = recovered.message ?? errorMessage(error);
      setUpdateError(text);
      toast.error(text);
      return;
    }
    if (baseVersion) {
      beginRestartWatch(baseVersion);
      setUpdateError('节点正在重启以应用更新，请稍候…');
      return;
    }
    const text = errorMessage(error);
    setUpdateError(text);
    toast.error(text);
  }

  async function checkForUpdate(): Promise<void> {
    if (updateBusy || restartBaseVersion) return;
    const baseVersion = updateInfo?.current_version ?? health?.version ?? '';
    setUpdateBusy('check');
    setUpdateError(null);
    try {
      const next = await api.update.check();
      setUpdateInfo(next);
      if (next.phase === 'installing') {
        beginRestartWatch(baseVersion);
      } else if (next.phase === 'error') {
        const text = next.message ?? '检查更新失败';
        setUpdateError(text);
        toast.error(text);
      } else if (next.phase === 'up_to_date') {
        toast.success(next.message ?? '当前已是最新版本');
      } else if (next.update_available) {
        toast.success(next.message ?? `发现新版本 v${next.latest_version ?? ''}`);
      }
    } catch (error) {
      await recoverUpdateFailure(error, baseVersion);
    } finally {
      setUpdateBusy(null);
    }
  }

  async function applyUpdateNow(): Promise<void> {
    if (updateBusy || restartBaseVersion) return;
    const baseVersion = updateInfo?.current_version ?? health?.version ?? '';
    setUpdateBusy('apply');
    setUpdateError(null);
    try {
      const next = await api.update.apply();
      setUpdateInfo(next);
      if (next.phase === 'installing') {
        beginRestartWatch(baseVersion);
        toast.info('更新包已下载并校验，正在重启应用新版本');
      } else if (next.phase === 'error') {
        const text = next.message ?? '更新失败';
        setUpdateError(text);
        toast.error(text);
      } else if (next.update_available) {
        if (next.message) toast.info(next.message);
      } else if (next.phase === 'up_to_date') {
        toast.success(next.message ?? '当前已是最新版本');
      }
    } catch (error) {
      await recoverUpdateFailure(error, baseVersion);
    } finally {
      setUpdateBusy(null);
    }
  }

  async function toggleAutoUpdate(next: boolean): Promise<void> {
    if (!saved || updatePrefBusy) return;
    setUpdatePrefBusy(true);
    try {
      const result = await api.settings.setAutoUpdate(next);
      setSaved(result);
      toast.success(next ? '已开启自动检查并安装更新' : '已关闭自动更新');
      if (next) {
        // 后端保存后会立刻唤醒后台检查；先把状态切到「检查中」以便卡片开始轮询。
        setUpdateInfo((prev) => (prev ? { ...prev, phase: 'checking', message: '已开启自动更新，正在检查新版本…' } : prev));
      }
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setUpdatePrefBusy(false);
    }
  }

  const updateMeta = updateBadgeMeta(updateInfo);
  const updateRestarting = restartBaseVersion !== null;
  const updateProgressPct =
    updateInfo && updateInfo.total_bytes && updateInfo.total_bytes > 0
      ? Math.min(100, Math.max(0, Math.round((updateInfo.downloaded_bytes / updateInfo.total_bytes) * 100)))
      : 0;
  const updateNoticeTone: 'ok' | 'warn' | 'danger' | 'info' | null = updateError
    ? 'danger'
    : updateInfo?.phase === 'error'
      ? 'danger'
      : updateInfo?.phase === 'up_to_date'
        ? 'ok'
        : updateInfo?.phase === 'available'
          ? 'warn'
          : updateInfo?.phase === 'checking'
            ? 'info'
            : null;
  const updateNoticeText = updateError ?? (updateInfo?.phase === 'downloading' ? null : (updateInfo?.message ?? null));
  const autoUpdateEnabled = saved?.auto_update_enabled ?? true;

  const asrResult = testResults.asr;
  const aiResult = testResults.ai;

  return (
    <>
      <PageHeader
        title="节点与管线设置"
        description="中心站连接参数决定采集到的批次往哪里上传；音频字幕识别与 AI 解析在这里设全局开关和参数，单个房间可以在「采集房间」页单独覆盖。"
        actions={savedAt ? <span className="updated-at">最近保存于 {formatRelative(savedAt, now)}</span> : undefined}
      />

      {form === null ? (
        loadError ? (
          <div className="notice notice--warn" role="alert">
            <IconAlert size={16} />
            <span className="notice__text">
              无法读取节点设置。
              <span className="notice__detail">{loadError}</span>
            </span>
            <button type="button" className="link-btn" onClick={() => void load(false)}>
              重试
            </button>
          </div>
        ) : (
          <Card>
            <div className="settings-loading">
              <Skeleton width={160} height={16} />
              <Skeleton width="100%" height={36} />
              <Skeleton width={240} height={36} />
              <Skeleton width={160} height={16} />
            </div>
          </Card>
        )
      ) : (
        <>
          <Card className="settings-section">
            <CardHeader
              title={
                <span className="section-title">
                  <span className="section-title__icon" aria-hidden="true">
                    <IconLink size={16} />
                  </span>
                  中心站连接设置
                </span>
              }
              description="节点把采集到的批次上传到 LiveLoom Web（中心站）。HTTPS 地址与 Unix Socket 二选一；都没填时节点只采集、不上传。"
              actions={
                <>
                  <Button size="sm" icon={<IconZap size={14} />} loading={hubBusy === 'test'} disabled={hubBusy !== null || !hubConfigured} onClick={() => void runHub('test')}>
                    测试连接
                  </Button>
                  <Button size="sm" icon={<IconRefresh size={14} />} loading={hubBusy === 'sync'} disabled={hubBusy !== null || !hubConfigured} onClick={() => void runHub('sync')}>
                    立即同步
                  </Button>
                </>
              }
            />
            {hubResult && (
              <div className={cn('notice', `notice--${hubResult.tone}`)} role="status">
                {hubResult.tone === 'ok' ? <IconCheck size={16} /> : <IconAlert size={16} />}
                <span className="notice__text">{hubResult.text}</span>
              </div>
            )}
            {dirty && hubConfigured && (
              <p className="section-note">有未保存的修改：「测试连接」与「立即同步」用的是已保存的配置。</p>
            )}

            <div className="form-grid form-grid--wide">
              <TextField
                id={FIELD_ID.server_url}
                label="中心站 HTTPS 地址"
                mono
                value={form.server_url}
                onChange={(value) => {
                  update('server_url', value);
                  clearError('server_url');
                }}
                placeholder="https://liveloom.example.com"
                autoComplete="url"
                error={errors.server_url}
                hint="HTTPS 地址；回环地址（127.0.0.1 / localhost）也允许 HTTP。"
              />
              <TextField
                id={FIELD_ID.socket_path}
                label="Unix Socket 路径"
                mono
                value={form.socket_path}
                onChange={(value) => {
                  update('socket_path', value);
                  clearError('socket_path');
                }}
                placeholder="/run/liveloom/ingest.sock"
                error={errors.socket_path}
                hint={
                  bothTargets ? (
                    <span className="text-warn">与 HTTPS 地址同时填写时，以 HTTPS 地址为准。</span>
                  ) : (
                    '与 LiveLoom Web 的 API 容器共享卷时使用；Windows 下请留空。'
                  )
                }
              />
            </div>

            <SecretField
              id={FIELD_ID.node_token}
              label="节点令牌"
              configured={Boolean(saved?.token_configured)}
              masked={saved?.token_masked ?? null}
              value={form.node_token}
              clearing={form.clear_node_token}
              onChange={(value) => {
                update('node_token', value);
                if (value) update('clear_node_token', false);
              }}
              onClear={() => update('clear_node_token', true)}
              onUndoClear={() => update('clear_node_token', false)}
              placeholder={saved?.token_configured ? '留空保持不变' : 'lln_…'}
              hint="由 LiveLoom Web 管理员在「采集节点」里签发，等价于环境变量 LIVELOOM_NODE_TOKEN。"
            />

            <div className="form-grid form-grid--wide">
              <TextField
                id={FIELD_ID.account_capacity}
                label="单账号最大房间数"
                inputMode="numeric"
                value={form.account_capacity}
                onChange={(value) => {
                  update('account_capacity', value);
                  clearError('account_capacity');
                }}
                error={errors.account_capacity}
                hint={`每个 B 站账号同时连接的房间上限（${LIMITS.account_capacity[0]}–${LIMITS.account_capacity[1]}）。B 站未公开阈值，社区同类工具常取 2–5。`}
              />
              <TextField
                id={FIELD_ID.sync_interval_secs}
                label="同步间隔（秒）"
                inputMode="numeric"
                value={form.sync_interval_secs}
                onChange={(value) => {
                  update('sync_interval_secs', value);
                  clearError('sync_interval_secs');
                }}
                error={errors.sync_interval_secs}
                hint={`向中心站拉取默认房间的间隔（${LIMITS.sync_interval_secs[0]}–${LIMITS.sync_interval_secs[1]} 秒），默认 60。`}
              />
            </div>

            <SwitchRow
              label="接收中心站默认房间"
              description="开启后，节点按同步间隔拉取中心站下发的默认房间；在这里删掉的默认房间不会再被同步回来。"
              checked={form.hub_default_rooms_enabled}
              onChange={(next) => update('hub_default_rooms_enabled', next)}
            />
          </Card>

          <Card className="settings-section">
            <CardHeader
              title={
                <span className="section-title">
                  <span className="section-title__icon" aria-hidden="true">
                    <IconUsers size={16} />
                  </span>
                  中心站账号与设备绑定
                </span>
              }
              description="用万象台账号登录并自动为这台机器签发设备凭据。绑定后无需手工复制节点令牌，采集到的弹幕、字幕与 AI 报告都会归到该账号名下。"
              actions={
                verifiedDevice ? (
                  <Badge tone="ok" dot>已验证</Badge>
                ) : saved?.device ? (
                  <Badge tone="muted" outline>
                    已保存
                  </Badge>
                ) : (
                  <Badge tone="muted" outline>
                    {saved?.token_configured ? '待验证' : '未绑定'}
                  </Badge>
                )
              }
            />
            {verifiedDevice ? (
              <div className="notice notice--ok" role="status">
                <IconCheck size={16} />
                <span className="notice__text">
                  <strong>{verifiedDevice.account?.username ?? '独立节点'}</strong> · 设备「{verifiedDevice.name}」 · <code>{verifiedDevice.id}</code>
                  <br />
                  中心站已接收弹幕 {formatNumber(verifiedDevice.batches)} 批 · 字幕 {formatNumber(verifiedDevice.subtitle_batches)} 批 · AI 报告 {formatNumber(verifiedDevice.analysis_reports)} 份
                </span>
              </div>
            ) : saved?.device ? (
              <div className="notice notice--info" role="status">
                <IconCheck size={16} />
                <span className="notice__text">
                  本地绑定记录 <strong>{saved.device.account_username}</strong> · 设备「{saved.device.name}」 · 设备 ID{' '}
                  <code>{saved.device.id}</code> · 绑定于 {formatRelative(saved.device.bound_at_ms, now)}
                </span>
              </div>
            ) : (
              <p className="section-note">
                {saved?.token_configured ? '点击上方「测试连接」查看设备归属和中心站已接收的数量。' : '可在上方手动填写节点令牌，或在下方用万象台账号绑定。'}
              </p>
            )}
            <InfoNotice tone="info">
              使用上方当前填写的<strong>中心站地址</strong>。首次注册贡献者账号需要超级管理员生成的邀请码（24 小时内限用一次）；
              已有账号请清空邀请码直接登录。每次绑定都会在中心站「我的设备」里新增一台设备，旧设备可随时撤销。
            </InfoNotice>

            <div className="form-grid form-grid--wide">
              <TextField
                id="set-bind-username"
                label="中心站账号"
                value={bind.username}
                onChange={(value) => updateBind('username', value)}
                placeholder="例如 helper"
                autoComplete="username"
                hint="万象台网页登录使用的用户名（2–40 个字符，字母、数字、-、_ 或 .）。"
              />
              <TextField
                id="set-bind-password"
                label="中心站密码"
                type="password"
                value={bind.password}
                onChange={(value) => updateBind('password', value)}
                placeholder="至少 12 位"
                autoComplete="current-password"
              />
            </div>
            <div className="form-grid form-grid--wide">
              <TextField
                id="set-bind-device-name"
                label="设备名称"
                value={bind.device_name}
                onChange={(value) => updateBind('device_name', value)}
                placeholder="例如：家里的 Windows 主机"
                hint="1–80 个字符，用于在中心站「我的设备」里辨认这台机器。"
              />
              <TextField
                id="set-bind-invitation"
                label="邀请码（选填）"
                mono
                value={bind.invitation}
                onChange={(value) => updateBind('invitation', value)}
                placeholder="首次注册新账号时填写"
                hint="仅首次注册贡献者账号需要，由中心站超级管理员生成；已有账号留空。"
              />
            </div>
            {bindError && (
              <div className="notice notice--danger" role="alert">
                <IconAlert size={16} />
                <span className="notice__text">{bindError}</span>
              </div>
            )}
            {dirty && (
              <p className="section-note">绑定成功后会立即保存中心站地址与设备凭据；当前未保存的其他修改会被已保存值覆盖。</p>
            )}
            <div className="settings-bind-actions">
              <Button
                variant="primary"
                icon={<IconKey size={16} />}
                loading={binding}
                disabled={binding}
                onClick={() => void bindDevice()}
              >
                {saved?.device ? '重新登录并绑定设备' : '登录并绑定设备'}
              </Button>
              <span className="field__hint">密码只用于这一次登录，不会保存到本地。</span>
            </div>
          </Card>

          <Card className="settings-section">
            <CardHeader
              title={
                <span className="section-title">
                  <span className="section-title__icon" aria-hidden="true">
                    <IconSliders size={16} />
                  </span>
                  扩展采集管线
                </span>
              }
              description="直播音轨 → 静音跳过 + ASR 字幕 → 字幕与弹幕联合 AI 解析，产物随弹幕批次走同一条本地队列上传。"
              actions={<Badge tone="violet" outline>阶段二 · 已上线</Badge>}
            />
            <InfoNotice tone="info">
              <strong>音频字幕识别与 AI 解析已经可用。</strong>
              房间采集弹幕时同步提取音轨。本地流式模型可以同时识别字幕和演唱片段，其他引擎分片转写。开启 AI 后，字幕与弹幕可用于
              生成解析报告。这里的开关是全局默认值，每个房间都可以在「采集房间」页选择跟随全局、强制开启或关闭。
            </InfoNotice>

            <div className="pipeline-grid">
              <PipelineBlock
                id="asr"
                icon={<IconMusic size={16} />}
                title="音频抽取与字幕识别"
                tag="ASR"
                stageNote={form.asr.enabled ? '全局已开启' : '全局已关闭'}
                enabled={form.asr.enabled}
                onToggle={(next) => updateAsr('enabled', next)}
                toolbar={
                  <div className="pipeline-test">
                    <Button
                      size="sm"
                      icon={<IconZap size={14} />}
                      loading={pipelineBusy === 'asr'}
                      disabled={pipelineBusy !== null}
                      onClick={() => void runPipelineTest('asr')}
                      title="用当前填写的参数测试转写接口，不必先保存；API Key 留空时用已保存的密钥"
                    >
                      测试 ASR 连接
                    </Button>
                    <TestResult
                      result={asrResult}
                      stale={asrResult !== null && asrResult.signature !== asrSignature(form)}
                      testing={pipelineBusy === 'asr'}
                      idle="用当前填写的参数测试，不必先保存"
                    />
                  </div>
                }
              >
                <div className="field">
                  <label className="field__label" htmlFor="set-asr-provider">
                    识别引擎
                  </label>
                  <div className="select-wrap">
                    <select
                      id="set-asr-provider"
                      className="input select"
                      value={form.asr.provider}
                      onChange={(event) => updateAsr('provider', event.target.value)}
                    >
                      {PROVIDERS.map((provider) => (
                        <option key={provider.value} value={provider.value}>
                          {provider.label}
                        </option>
                      ))}
                      {!PROVIDERS.some((provider) => provider.value === form.asr.provider) && (
                        <option value={form.asr.provider}>{form.asr.provider}</option>
                      )}
                    </select>
                    <IconChevronDown size={14} className="select-wrap__arrow" />
                  </div>
                  <p className="field__hint">{PROVIDERS.find((provider) => provider.value === form.asr.provider)?.hint}</p>
                </div>

                {form.asr.provider === 'local_sherpa' ? (
                  <>
                  {form.asr.bundled_model_dir && (
                    <>
                      <Button onClick={() => {
                        updateAsr('local_model_dir', form.asr.bundled_model_dir ?? '');
                        clearError('asr_local_model_dir');
                      }}>使用内置中文流式模型</Button>
                      <SwitchRow
                        label="识别演唱片段"
                        description="随本地流式字幕识别运行，合并间奏后保留至少 60 秒的片段，自动上传到场次时间轴。"
                        checked={form.asr.detect_songs}
                        onChange={(next) => updateAsr('detect_songs', next)}
                        compact
                      />
                    </>
                  )}
                  <TextField
                    id={FIELD_ID.asr_local_model_dir}
                    label="本地模型目录"
                    mono
                    value={form.asr.local_model_dir}
                    onChange={(value) => {
                      updateAsr('local_model_dir', value);
                      clearError('asr_local_model_dir');
                    }}
                    placeholder="...\\models\\stt\\sherpa-onnx-streaming-zipformer-zh-int8-2025-06-30"
                    autoComplete="off"
                    error={errors.asr_local_model_dir}
                    hint="内置模型可直接使用，也可以选择其他 sherpa-onnx 模型目录。流式模型与带 VAD 的 FunASR-Nano 支持连续识别与歌曲切句。"
                  />
                  <div className="field">
                    <label className="field__label" htmlFor={FIELD_ID.asr_x_asr_hotwords}>
                      X-ASR 自定义热词（可选）
                    </label>
                    <textarea
                      id={FIELD_ID.asr_x_asr_hotwords}
                      className="textarea"
                      rows={3}
                      value={form.asr.x_asr_hotwords}
                      onChange={(event) => {
                        updateAsr('x_asr_hotwords', event.target.value);
                        clearError('asr_x_asr_hotwords');
                      }}
                      placeholder={'例如：\n歌回\n新衣回'}
                      aria-invalid={errors.asr_x_asr_hotwords ? 'true' : undefined}
                    />
                    {errors.asr_x_asr_hotwords ? (
                      <p className="field__error">{errors.asr_x_asr_hotwords}</p>
                    ) : (
                      <p className="field__hint">每行或逗号分隔一个 2–10 字中文词，仅对 X-ASR 模型生效；内置直播词与主播昵称会自动加载。</p>
                    )}
                  </div>
                  </>
                ) : (
                  <>
                    <TextField
                      id={FIELD_ID.asr_base_url}
                      label="Base URL"
                      mono
                      value={form.asr.base_url}
                      onChange={(value) => {
                        updateAsr('base_url', value);
                        clearError('asr_base_url');
                      }}
                      placeholder="https://api.openai.com/v1"
                      autoComplete="url"
                      error={errors.asr_base_url}
                    />
                    <SecretField
                      id={FIELD_ID.asr_api_key}
                      label="API Key"
                      configured={Boolean(saved?.pipeline.audio_subtitle.api_key_configured)}
                      masked={null}
                      value={form.asr.api_key}
                      clearing={form.asr.clear_api_key}
                      onChange={(value) => {
                        updateAsr('api_key', value);
                        if (value) updateAsr('clear_api_key', false);
                      }}
                      onClear={() => updateAsr('clear_api_key', true)}
                      onUndoClear={() => updateAsr('clear_api_key', false)}
                      placeholder={saved?.pipeline.audio_subtitle.api_key_configured ? '留空保持不变' : 'sk-…'}
                    />
                  </>
                )}
                <div className="form-grid">
                  {form.asr.provider !== 'local_sherpa' && (
                    <TextField
                      id={FIELD_ID.asr_model}
                      label="模型名"
                      mono
                      value={form.asr.model}
                      onChange={(value) => {
                        updateAsr('model', value);
                        clearError('asr_model');
                      }}
                      placeholder="whisper-1"
                      error={errors.asr_model}
                    />
                  )}
                  <TextField
                    id={FIELD_ID.asr_language}
                    label="语言"
                    mono
                    value={form.asr.language}
                    onChange={(value) => {
                      updateAsr('language', value);
                      clearError('asr_language');
                    }}
                    placeholder="zh"
                    list={languageListId}
                    error={errors.asr_language}
                    hint="音频语言提示，如 zh、en、ja。"
                    datalist={
                      <datalist id={languageListId}>
                        {LANGUAGE_SUGGESTIONS.map((item) => (
                          <option key={item.value} value={item.value}>
                            {item.label}
                          </option>
                        ))}
                      </datalist>
                    }
                  />
                </div>
                <div className="form-grid">
                  <TextField
                    id={FIELD_ID.asr_chunk_secs}
                    label="分片时长（秒）"
                    inputMode="numeric"
                    value={form.asr.chunk_secs}
                    onChange={(value) => {
                      updateAsr('chunk_secs', value);
                      clearError('asr_chunk_secs');
                    }}
                    error={errors.asr_chunk_secs}
                    hint={`送转写的每段音频长度（${LIMITS.chunk_secs[0]}–${LIMITS.chunk_secs[1]} 秒）。`}
                  />
                  <TextField
                    id={FIELD_ID.asr_max_minutes}
                    label="单场最大转写分钟数"
                    inputMode="numeric"
                    value={form.asr.max_asr_minutes_per_session}
                    onChange={(value) => {
                      updateAsr('max_asr_minutes_per_session', value);
                      clearError('asr_max_minutes');
                    }}
                    error={errors.asr_max_minutes}
                    hint={`防止忘关的直播把额度烧光（${LIMITS.max_asr_minutes[0]}–${LIMITS.max_asr_minutes[1]}）。`}
                  />
                </div>
                <SwitchRow
                  label="跳过静音片段"
                  description="静音分片不送转写，省额度也省时间。"
                  checked={form.asr.skip_silence}
                  onChange={(next) => updateAsr('skip_silence', next)}
                  compact
                />
                <TextField
                  id={FIELD_ID.asr_ffmpeg}
                  label={
                    <>
                      FFmpeg 路径
                      <FfmpegBadge available={health ? health.ffmpeg_available : null} />
                    </>
                  }
                  mono
                  value={form.asr.ffmpeg_path}
                  onChange={(value) => {
                    updateAsr('ffmpeg_path', value);
                    clearError('asr_ffmpeg');
                  }}
                  placeholder="ffmpeg"
                  autoComplete="off"
                  error={errors.asr_ffmpeg}
                  hint="用于从直播流里抽出音轨。填 ffmpeg 表示从 PATH 查找，也可以填可执行文件的完整路径。"
                />
              </PipelineBlock>

              <PipelineBlock
                id="ai"
                icon={<IconSparkles size={16} />}
                title="AI 自动解析"
                tag="结合字幕与弹幕"
                stageNote={form.ai.enabled ? '全局已开启' : '全局已关闭'}
                enabled={form.ai.enabled}
                onToggle={(next) => updateAi('enabled', next)}
                toolbar={
                  <div className="pipeline-test">
                    <Button
                      size="sm"
                      icon={<IconZap size={14} />}
                      loading={pipelineBusy === 'ai'}
                      disabled={pipelineBusy !== null}
                      onClick={() => void runPipelineTest('ai')}
                      title="用当前填写的参数测试对话补全接口，不必先保存；API Key 留空时用已保存的密钥"
                    >
                      测试 AI 连接
                    </Button>
                    <TestResult
                      result={aiResult}
                      stale={aiResult !== null && aiResult.signature !== aiSignature(form)}
                      testing={pipelineBusy === 'ai'}
                      idle="用当前填写的参数测试，不必先保存"
                    />
                  </div>
                }
              >
                <p className="field__hint">AI 总结默认关闭。启用后，字幕和选中的弹幕上下文会发送到你配置的对话 API。</p>
                <TextField
                  id={FIELD_ID.ai_base_url}
                  label="Base URL"
                  mono
                  value={form.ai.base_url}
                  onChange={(value) => {
                    updateAi('base_url', value);
                    clearError('ai_base_url');
                  }}
                  placeholder="https://api.openai.com/v1"
                  autoComplete="url"
                  error={errors.ai_base_url}
                  hint="OpenAI 兼容的对话补全接口，支持填 /v1 基地址或完整 /chat/completions 地址。"
                />
                <SecretField
                  id={FIELD_ID.ai_api_key}
                  label="API Key"
                  configured={Boolean(saved?.pipeline.ai_analysis.api_key_configured)}
                  masked={null}
                  value={form.ai.api_key}
                  clearing={form.ai.clear_api_key}
                  onChange={(value) => {
                    updateAi('api_key', value);
                    if (value) updateAi('clear_api_key', false);
                  }}
                  onClear={() => updateAi('clear_api_key', true)}
                  onUndoClear={() => updateAi('clear_api_key', false)}
                  placeholder={saved?.pipeline.ai_analysis.api_key_configured ? '留空保持不变' : 'sk-…'}
                />
                <TextField
                  id={FIELD_ID.ai_model}
                  label="模型名"
                  mono
                  value={form.ai.model}
                  onChange={(value) => {
                    updateAi('model', value);
                    clearError('ai_model');
                  }}
                  placeholder="gpt-4o-mini"
                  list={aiModels.length > 0 ? aiModelListId : undefined}
                  error={errors.ai_model}
                  datalist={
                    aiModels.length > 0 ? (
                      <datalist id={aiModelListId}>
                        {aiModels.map((id) => (
                          <option key={id} value={id} />
                        ))}
                      </datalist>
                    ) : undefined
                  }
                />
                <div className="pipeline-test">
                  <Button
                    size="sm"
                    icon={<IconRefresh size={14} />}
                    loading={aiModelsBusy}
                    disabled={aiModelsBusy}
                    onClick={() => void loadAiModels()}
                    title="用当前填写的 Base URL 与 API Key 拉取服务支持的对话模型列表"
                  >
                    拉取模型列表
                  </Button>
                  {aiModelsHint && (
                    <span className={cn('field__hint', !aiModelsHint.ok && 'text-danger')}>
                      {aiModelsHint.text}
                    </span>
                  )}
                </div>
                {aiModels.length > 0 && (
                  <div className="field">
                    <label className="field__label" htmlFor="set-ai-model-picker">
                      快速选择已拉取的模型（{aiModels.length}）
                    </label>
                    <div className="select-wrap">
                      <select
                        id="set-ai-model-picker"
                        className="input select"
                        value={aiModels.includes(form.ai.model.trim()) ? form.ai.model.trim() : ''}
                        onChange={(event) => {
                          if (event.target.value) {
                            updateAi('model', event.target.value);
                            clearError('ai_model');
                          }
                        }}
                      >
                        <option value="">请选择或直接在上方输入…</option>
                        {aiModels.map((id) => (
                          <option key={id} value={id}>
                            {id}
                          </option>
                        ))}
                      </select>
                      <IconChevronDown size={14} className="select-wrap__arrow" />
                    </div>
                  </div>
                )}
                <SwitchRow
                  label="联合弹幕上下文"
                  description="把弹幕作为上下文连同字幕一起送给模型，总结更贴近现场气氛，Token 消耗更高。"
                  checked={form.ai.include_danmaku_context}
                  onChange={(next) => updateAi('include_danmaku_context', next)}
                  compact
                />
                <TextField
                  id={FIELD_ID.ai_max_tokens}
                  label="单场最大 Token 上限"
                  inputMode="numeric"
                  value={form.ai.max_chat_tokens_per_session}
                  onChange={(value) => {
                    updateAi('max_chat_tokens_per_session', value);
                    clearError('ai_max_tokens');
                  }}
                  error={errors.ai_max_tokens}
                  hint={`单场直播最多送给模型的对话量，超出部分截断（${formatNumber(LIMITS.max_chat_tokens[0])}–${formatNumber(LIMITS.max_chat_tokens[1])}）。`}
                />
                <TextField
                  id={FIELD_ID.ai_interval}
                  label="AI 分析间隔（秒）"
                  inputMode="numeric"
                  value={form.ai.analysis_interval_secs}
                  onChange={(value) => {
                    updateAi('analysis_interval_secs', value);
                    clearError('ai_interval');
                  }}
                  error={errors.ai_interval}
                  hint={`距上次分析满这么多秒就做一次聚合分析（${LIMITS.analysis_interval[0]}–${LIMITS.analysis_interval[1]} 秒，默认 300 秒/5 分钟）。与下方弹幕条数阈值任一满足即触发；下播时会把尾段补做一次分析。`}
                />
                <TextField
                  id={FIELD_ID.ai_min_danmaku}
                  label="弹幕条数触发阈值"
                  inputMode="numeric"
                  value={form.ai.analysis_min_danmaku}
                  onChange={(value) => {
                    updateAi('analysis_min_danmaku', value);
                    clearError('ai_min_danmaku');
                  }}
                  error={errors.ai_min_danmaku}
                  hint={`自上次分析后累计新增弹幕达到这么多条就立即总结一次（${LIMITS.analysis_min_danmaku[0]}–${LIMITS.analysis_min_danmaku[1]} 条，默认 100；0 表示关闭，只按时间间隔）。与上方时间间隔任一满足即触发。`}
                />
              </PipelineBlock>
            </div>
          </Card>

          <Card className="settings-section">
            <CardHeader
              title={
                <span className="section-title">
                  <span className="section-title__icon" aria-hidden="true">
                    <IconArrowDown size={16} />
                  </span>
                  版本与自动更新
                </span>
              }
              description="自动检查 GitHub Releases。发现新版本后下载当前平台安装包、校验 SHA-256，下载完成后替换程序并自动重启节点。"
              actions={
                <Badge tone={updateMeta.tone} dot pulse={updateMeta.pulse} outline>
                  {updateMeta.label}
                </Badge>
              }
            />

            <div className="update-overview">
              <div className="update-overview__item">
                <span className="update-overview__label">当前版本</span>
                <code className="update-overview__value">v{updateInfo?.current_version ?? health?.version ?? '—'}</code>
              </div>
              <div className="update-overview__item">
                <span className="update-overview__label">最新版本</span>
                <code className="update-overview__value">{updateInfo?.latest_version ? `v${updateInfo.latest_version}` : '—'}</code>
              </div>
              <div className="update-overview__item">
                <span className="update-overview__label">最近检查</span>
                <span className="update-overview__value update-overview__value--plain">
                  {updateInfo?.checked_at_ms ? formatRelative(updateInfo.checked_at_ms, Math.max(now, Date.now())) : '尚未检查'}
                </span>
              </div>
            </div>

            {updateInfo?.phase === 'downloading' && (
              <>
                <div
                  className="update-progress"
                  role="progressbar"
                  aria-label="更新包下载进度"
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={updateProgressPct}
                >
                  <div className="update-progress__bar" style={{ width: `${updateProgressPct}%` }} />
                </div>
                <p className="section-note update-download-note">
                  正在下载 {updateInfo.asset_name ?? '更新包'}：{formatBytes(updateInfo.downloaded_bytes)}
                  {updateInfo.total_bytes ? ` / ${formatBytes(updateInfo.total_bytes)}` : ''}
                </p>
              </>
            )}

            {updateRestarting ? (
              <div className="notice notice--info" role="status">
                <span className="spinner" aria-hidden="true" />
                <span className="notice__text">新版本正在安装并重启节点，服务恢复后页面会自动刷新，请稍候…</span>
              </div>
            ) : (
              updateNoticeTone &&
              updateNoticeText && (
                <div className={cn('notice', `notice--${updateNoticeTone}`)} role={updateNoticeTone === 'danger' ? 'alert' : 'status'}>
                  {updateNoticeTone === 'danger' ? <IconAlert size={16} /> : updateNoticeTone === 'ok' ? <IconCheck size={16} /> : <IconInfo size={16} />}
                  <span className="notice__text">{updateNoticeText}</span>
                </div>
              )
            )}

            {updateInfo && !updateInfo.self_update_supported && (
              <InfoNotice tone="warn">
                当前运行环境不支持进程内自动更新（Docker 容器或暂未提供对应架构的发布包）。仍可检查版本并前往发布页手动下载；容器部署请更新镜像后重新创建容器。
              </InfoNotice>
            )}

            {updateInfo?.release_notes && (
              <details className="update-notes" open={updateInfo.update_available}>
                <summary className="update-notes__summary">
                  发布说明{updateInfo.latest_version ? ` · v${updateInfo.latest_version}` : ''}
                </summary>
                <pre className="update-notes__body">{updateInfo.release_notes}</pre>
              </details>
            )}

            <div className="update-actions">
              <Button
                icon={<IconRefresh size={16} />}
                loading={updateBusy === 'check'}
                disabled={updateBusy !== null || updateRestarting}
                onClick={() => void checkForUpdate()}
              >
                检查更新
              </Button>
              {updateInfo?.update_available && updateInfo.self_update_supported && (
                <Button
                  variant="primary"
                  icon={<IconArrowDown size={16} />}
                  loading={updateBusy === 'apply' || (updateInfo.phase === 'downloading' && updateBusy === null)}
                  disabled={updateBusy !== null || updateRestarting || updateInfo.phase === 'installing'}
                  onClick={() => void applyUpdateNow()}
                >
                  {updateInfo.phase === 'downloading' ? '正在下载更新…' : `立即下载并更新到 v${updateInfo.latest_version ?? ''}`}
                </Button>
              )}
              {updateInfo?.release_url && (
                <a className="btn btn--ghost btn--sm update-actions__link" href={updateInfo.release_url} target="_blank" rel="noreferrer">
                  <IconExternal size={14} />
                  打开发布页
                </a>
              )}
            </div>

            <SwitchRow
              label="自动检查并安装更新"
              description="开启后，节点启动约 20 秒后会检查一次，之后每 6 小时检查 GitHub Releases；发现新版本自动下载、校验并替换程序重启，无需手动操作。Windows 与 Linux 原生运行均支持。"
              checked={autoUpdateEnabled}
              busy={updatePrefBusy}
              onChange={(next) => void toggleAutoUpdate(next)}
            />
          </Card>

          <div className={cn('save-bar', dirty && 'save-bar--dirty')} role="region" aria-label="保存设置">
            <span className="save-bar__status">
              {dirty ? (
                <>
                  <IconAlert size={14} />
                  有未保存的修改
                </>
              ) : savedAt ? (
                <>
                  <IconCheck size={14} />
                  已保存 · {formatRelative(savedAt, now)}
                </>
              ) : (
                '与节点当前配置一致'
              )}
            </span>
            <div className="save-bar__actions">
              <Button variant="ghost" disabled={!dirty || saving} onClick={() => saved && applyLoaded(saved)} icon={<IconRefresh size={16} />}>
                放弃修改
              </Button>
              <Button variant="primary" loading={saving} disabled={!dirty} onClick={() => void save()} icon={<IconCheck size={16} />}>
                保存设置
              </Button>
            </div>
          </div>
        </>
      )}
    </>
  );
}

// ---------------------------------------------------------------------------
// 表单零件
// ---------------------------------------------------------------------------

interface TextFieldProps {
  id: string;
  label: ReactNode;
  value: string;
  onChange: (value: string) => void;
  placeholder?: string;
  hint?: ReactNode;
  error?: string;
  type?: string;
  inputMode?: 'text' | 'url' | 'numeric';
  mono?: boolean;
  autoComplete?: string;
  /** 输入建议列表的 id，配合 datalist 使用。 */
  list?: string;
  /** 渲染在输入框后面的附属节点（目前只有 datalist）。 */
  datalist?: ReactNode;
}

function TextField({ id, label, value, onChange, placeholder, hint, error, type = 'text', inputMode, mono, autoComplete, list, datalist }: TextFieldProps) {
  const hintId = `${id}-hint`;
  const errorId = `${id}-error`;
  return (
    <div className="field">
      <label className="field__label" htmlFor={id}>
        {label}
      </label>
      <input
        id={id}
        type={type}
        inputMode={inputMode}
        className={cn('input', mono && 'input--mono', error && 'input--invalid')}
        value={value}
        placeholder={placeholder}
        autoComplete={autoComplete ?? 'off'}
        spellCheck={false}
        list={list}
        onChange={(event) => onChange(event.target.value)}
        aria-invalid={error ? true : undefined}
        aria-describedby={error ? errorId : hint ? hintId : undefined}
      />
      {datalist}
      {error ? (
        <p className="field__error" id={errorId} role="alert">
          {error}
        </p>
      ) : hint ? (
        <p className="field__hint" id={hintId}>
          {hint}
        </p>
      ) : null}
    </div>
  );
}

/**
 * 密钥输入：后端只返回「是否已配置」和打码值，明文永不回传。
 * 留空提交 = 保持不变；点「清除」后提交 = 删除；两者互斥。
 */
function SecretField({
  id,
  label,
  configured,
  masked,
  value,
  clearing,
  onChange,
  onClear,
  onUndoClear,
  placeholder,
  hint,
}: {
  id: string;
  label: string;
  configured: boolean;
  masked: string | null;
  value: string;
  clearing: boolean;
  onChange: (value: string) => void;
  onClear: () => void;
  onUndoClear: () => void;
  placeholder?: string;
  hint?: ReactNode;
}) {
  const hintId = `${id}-hint`;
  const typing = value.trim() !== '';
  return (
    <div className={cn('field', 'secret', clearing && !typing && 'secret--clearing')}>
      <span className="field__label secret__label">
        <label htmlFor={id}>{label}</label>
        <Badge tone={clearing && !typing ? 'warn' : configured ? 'ok' : 'muted'} dot>
          {clearing && !typing ? '保存后清除' : configured ? '已配置' : '未配置'}
        </Badge>
        {configured && !clearing && masked && (
          <code className="code secret__masked" title="已保存值的打码形式">
            {masked}
          </code>
        )}
      </span>
      <input
        id={id}
        type="password"
        autoComplete="new-password"
        spellCheck={false}
        className="input input--mono"
        value={value}
        placeholder={placeholder}
        onChange={(event) => onChange(event.target.value)}
        aria-describedby={hintId}
      />
      <div className="secret__footer">
        {hint && (
          <p className="field__hint" id={hintId}>
            {hint}
          </p>
        )}
        {configured && !clearing && !typing && (
          <button type="button" className="link-btn link-btn--danger" onClick={onClear}>
            清除
          </button>
        )}
        {clearing && !typing && (
          <button type="button" className="link-btn" onClick={onUndoClear}>
            撤销清除
          </button>
        )}
      </div>
    </div>
  );
}

function SwitchRow({
  label,
  description,
  checked,
  onChange,
  compact = false,
  busy = false,
}: {
  label: string;
  description?: ReactNode;
  checked: boolean;
  onChange: (next: boolean) => void;
  compact?: boolean;
  busy?: boolean;
}) {
  return (
    <div className={cn('switch-row', compact && 'switch-row--compact')}>
      <span className="switch-row__text">
        <span className="switch-row__label">{label}</span>
        {description && <span className="switch-row__description">{description}</span>}
      </span>
      <Switch checked={checked} onChange={onChange} label={label} busy={busy} />
    </div>
  );
}

function FfmpegBadge({ available }: { available: boolean | null }) {
  return (
    <Badge
      tone={available ? 'ok' : available === false ? 'warn' : 'muted'}
      outline
      title="按节点当前生效的 FFmpeg 路径探测；修改路径并保存后以新路径为准。音频字幕识别靠它从直播流里抽出音轨，弹幕与文本采集不受影响。"
    >
      {available ? '本机已检测到' : available === false ? '本机未检测到' : '检测中'}
    </Badge>
  );
}

/** 管线子模块：标题 + 总开关，下面依次是工具条（测试连接）和各自的参数。 */
function PipelineBlock({
  id,
  icon,
  title,
  tag,
  stageNote,
  enabled,
  onToggle,
  toolbar,
  children,
}: {
  /** 用于 aria 关联的稳定标识。 */
  id: string;
  icon: ReactNode;
  title: string;
  /** 标题旁边的简短说明，例如 ASR。 */
  tag: string;
  stageNote: string;
  enabled: boolean;
  onToggle: (next: boolean) => void;
  /** 放在参数最上方的工具条，目前是「测试连接」。 */
  toolbar?: ReactNode;
  children: ReactNode;
}) {
  const titleId = `pipeline-${id}`;
  return (
    <section className={cn('pipeline-block', enabled && 'pipeline-block--on')} aria-labelledby={titleId}>
      <header className="pipeline-block__header">
        <span className="pipeline-block__icon" aria-hidden="true">
          {icon}
        </span>
        <div className="pipeline-block__heading">
          <h4 className="pipeline-block__title" id={titleId}>
            {title}
            <span className="pipeline-block__tag">{tag}</span>
          </h4>
          <span className={cn('pipeline-block__note', enabled && 'pipeline-block__note--on')}>{stageNote}</span>
        </div>
        <Switch checked={enabled} onChange={onToggle} label={`启用${title}`} />
      </header>
      <div className="pipeline-block__body">
        {toolbar}
        {children}
      </div>
    </section>
  );
}

/**
 * 「测试连接」的内联结果条：还没测时是一句灰字提示，测完变成带色调的结果，
 * 参数改动之后标成已过期。`result.seq` 当 key，每来一条新结果都重新淡入。
 */
function TestResult({
  result,
  stale,
  testing,
  idle,
}: {
  result: TestResultState | null;
  /** 测完之后用户又改了相关参数，这条结果已经过期。 */
  stale: boolean;
  testing: boolean;
  /** 还没有结果时显示的提示。 */
  idle: string;
}) {
  if (!result) {
    return (
      <span className="test-result test-result--idle" role="status">
        {testing ? '正在连接…' : idle}
      </span>
    );
  }
  const tone = stale ? 'stale' : result.ok ? 'ok' : 'danger';
  return (
    <span key={result.seq} className={cn('test-result', `test-result--${tone}`)} role="status">
      {stale ? <IconInfo size={14} /> : result.ok ? <IconCheck size={14} /> : <IconAlert size={14} />}
      <span className="test-result__title">
        {result.ok ? '连接成功' : '连接失败'}
        {stale && <span className="test-result__stale">参数已修改，请重新测试</span>}
      </span>
      {result.latencyMs !== null && <span className="test-result__latency mono">{formatLatency(result.latencyMs)}</span>}
      {result.text && <span className="test-result__message">{result.text}</span>}
    </span>
  );
}
