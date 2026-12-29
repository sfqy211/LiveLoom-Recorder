// 所有请求同源访问 /api/v1/*，携带 Cookie。错误统一收敛为 ApiError，UI 只需要展示 message。

import type {
  AccountItem,
  AccountsResponse,
  AnalyzeNowResponse,
  AuthStatusResponse,
  FlushResponse,
  HealthResponse,
  HubDeviceLoginRequest,
  HubSyncResponse,
  HubTestResponse,
  LogsResponse,
  PipelineAiModelsRequest,
  PipelineAiModelsResponse,
  PipelineTestAiRequest,
  PipelineTestAsrRequest,
  PipelineTestResponse,
  QrPollResponse,
  QrStartResponse,
  RoomItem,
  RoomPatch,
  RoomsResponse,
  SettingsResponse,
  SettingsUpdateRequest,
  StatusResponse,
  UpdateStatus,
} from './types';

const PREFIX = '/api/v1';

/** status 为 0 表示网络层失败（服务不可达）；其余为 HTTP 状态码。 */
export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

export const NETWORK_ERROR_MESSAGE = '无法连接到节点服务，请确认 liveloom-recorder serve 正在运行';

type UnauthorizedHandler = () => void;
let unauthorizedHandler: UnauthorizedHandler | null = null;

/** 注册 401 处理器（用于登录态过期时回到登录页）。传 null 取消注册。 */
export function onUnauthorized(handler: UnauthorizedHandler | null): void {
  unauthorizedHandler = handler;
}

async function extractError(res: Response): Promise<string> {
  try {
    const text = await res.text();
    if (!text) return `请求失败（HTTP ${res.status}）`;
    try {
      const body = JSON.parse(text) as { error?: unknown; message?: unknown };
      if (typeof body.error === 'string' && body.error) return body.error;
      if (typeof body.message === 'string' && body.message) return body.message;
    } catch {
      // 非 JSON 响应，按纯文本处理
    }
    const trimmed = text.length > 200 ? `${text.slice(0, 200)}…` : text;
    return `请求失败（HTTP ${res.status}）：${trimmed}`;
  } catch {
    return `请求失败（HTTP ${res.status}）`;
  }
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  let res: Response;
  try {
    res = await fetch(`${PREFIX}${path}`, {
      credentials: 'include',
      cache: 'no-store',
      ...init,
      headers: {
        Accept: 'application/json',
        ...(init.body ? { 'Content-Type': 'application/json' } : {}),
        ...(init.headers ?? {}),
      },
    });
  } catch {
    throw new ApiError(0, NETWORK_ERROR_MESSAGE);
  }

  if (res.status === 401 && !path.startsWith('/auth/') && unauthorizedHandler) {
    unauthorizedHandler();
  }

  if (!res.ok) {
    throw new ApiError(res.status, await extractError(res));
  }

  if (res.status === 204) {
    return undefined as T;
  }
  const text = await res.text();
  return (text ? JSON.parse(text) : undefined) as T;
}

/** POST 请求的 RequestInit：body 为空时不带请求体。 */
const post = (body?: unknown): RequestInit => ({
  method: 'POST',
  body: body === undefined ? undefined : JSON.stringify(body),
});

export const api = {
  health: () => request<HealthResponse>('/health'),
  authStatus: () => request<AuthStatusResponse>('/auth/status'),
  authLogin: (password: string) => request<{ ok: true }>('/auth/login', post({ password })),
  authLogout: () => request<{ ok: true }>('/auth/logout', { method: 'POST' }),

  status: () => request<StatusResponse>('/status'),

  settings: {
    get: () => request<SettingsResponse>('/settings'),
    update: (body: SettingsUpdateRequest) =>
      request<SettingsResponse>('/settings', { method: 'PUT', body: JSON.stringify(body) }),
    /** 单独切换自动更新开关：只提交 auto_update_enabled，不影响其他未保存的表单修改。 */
    setAutoUpdate: (enabled: boolean) =>
      request<SettingsResponse>('/settings', {
        method: 'PUT',
        body: JSON.stringify({ auto_update_enabled: enabled }),
      }),
  },

  update: {
    status: () => request<UpdateStatus>('/update'),
    /** 检查更新；开启自动更新时后端会在发现新版本后继续下载并重启。 */
    check: () => request<UpdateStatus>('/update/check', { method: 'POST' }),
    /** 立即下载并安装已发现的新版本（开启自动更新时无需手动点击）。 */
    apply: () => request<UpdateStatus>('/update/apply', { method: 'POST' }),
  },

  hub: {
    test: () => request<HubTestResponse>('/hub/test', { method: 'POST' }),
    sync: () => request<HubSyncResponse>('/hub/sync', { method: 'POST' }),
    /** 用中心站账号登录并绑定一台设备；返回保存后的完整设置（含 device 元信息）。 */
    deviceLogin: (body: HubDeviceLoginRequest) =>
      request<SettingsResponse>('/hub/device-login', { method: 'POST', body: JSON.stringify(body) }),
  },

  pipeline: {
    /** 用设置页里的表单值测 ASR 接口；不传 body 时测已保存的配置。 */
    testAsr: (body?: PipelineTestAsrRequest) => request<PipelineTestResponse>('/pipeline/test-asr', post(body)),
    /** 用设置页里的表单值测 AI 对话接口；不传 body 时测已保存的配置。 */
    testAi: (body?: PipelineTestAiRequest) => request<PipelineTestResponse>('/pipeline/test-ai', post(body)),
    /** 用设置页里的表单值拉取 AI 模型列表；不传 body 时用已保存的配置。 */
    fetchAiModels: (body?: PipelineAiModelsRequest) =>
      request<PipelineAiModelsResponse>('/pipeline/ai-models', post(body)),
  },

  accounts: {
    list: () => request<AccountsResponse>('/accounts'),
    qrStart: () => request<QrStartResponse>('/accounts/qr/start', { method: 'POST' }),
    qrPoll: (sessionId: string) => request<QrPollResponse>(`/accounts/qr/${encodeURIComponent(sessionId)}`),
    importCookie: (cookie: string) => request<{ account: AccountItem }>('/accounts/cookie', post({ cookie })),
    recheck: (uid: number) => request<{ account: AccountItem }>(`/accounts/${uid}/recheck`, { method: 'POST' }),
    remove: (uid: number) => request<{ ok: true }>(`/accounts/${uid}`, { method: 'DELETE' }),
  },

  rooms: {
    list: () => request<RoomsResponse>('/rooms'),
    add: (room: string, remark?: string | null) => request<{ room: RoomItem }>('/rooms', post({ room, remark: remark ?? null })),
    update: (roomId: number, patch: RoomPatch) =>
      request<{ room: RoomItem }>(`/rooms/${roomId}`, { method: 'PATCH', body: JSON.stringify(patch) }),
    analyzeNow: (roomId: number) => request<AnalyzeNowResponse>(`/rooms/${roomId}/analyze-now`, { method: 'POST' }),
    remove: (roomId: number) => request<{ ok: true }>(`/rooms/${roomId}`, { method: 'DELETE' }),
  },

  logs: (after = 0, limit = 200) =>
    request<LogsResponse>(`/logs?after=${encodeURIComponent(after)}&limit=${encodeURIComponent(limit)}`),

  uploadFlush: () => request<FlushResponse>('/upload/flush', { method: 'POST' }),
};

/** 把任意异常转成适合直接展示的中文文案。 */
export function errorMessage(error: unknown): string {
  if (error instanceof ApiError || error instanceof Error) return error.message;
  if (typeof error === 'string') return error;
  return '发生未知错误';
}
