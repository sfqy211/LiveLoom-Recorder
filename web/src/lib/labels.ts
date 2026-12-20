// 状态文案：把后端的英文枚举值映射成中文标签与徽章色调。
// 枚举值以 src/store.rs 的 account_source / room_source 与 AccountStatus 为准；
// 遇到不认识的值原样显示，后端新增状态时界面不至于出现空白。

import type { Tone } from '../components/Badge';

export interface LabelMeta {
  label: string;
  tone: Tone;
}

// ---------------------------------------------------------------------------
// B 站账号
// ---------------------------------------------------------------------------

export const ACCOUNT_STATUS: Readonly<Record<string, LabelMeta>> = {
  healthy: { label: '健康', tone: 'ok' },
  cooling: { label: '冷却中', tone: 'warn' },
  dead: { label: '已失效', tone: 'danger' },
  unverified: { label: '未校验', tone: 'info' },
};

export function accountStatusMeta(status: string): LabelMeta {
  return ACCOUNT_STATUS[status] ?? { label: status || '未知', tone: 'muted' };
}

export const ACCOUNT_SOURCE: Readonly<Record<string, string>> = {
  manual: '控制台添加',
  file: 'Cookie 文件',
  config: '配置文件',
  env: '环境变量',
  discovered: '自动发现',
};

export function accountSourceLabel(source: string): string {
  return ACCOUNT_SOURCE[source] ?? source;
}

/** 账号是否还能被分配房间。冷却到期时间已过的账号在界面上视同恢复中。 */
export function accountDisplayName(account: { uid: number; username: string }): string {
  const name = account.username.trim();
  return name || `UID ${account.uid}`;
}

// ---------------------------------------------------------------------------
// 采集房间
// ---------------------------------------------------------------------------

export const ROOM_SOURCE: Readonly<Record<string, LabelMeta>> = {
  hub: { label: '中心站默认', tone: 'info' },
  local: { label: '本地添加', tone: 'accent' },
  config: { label: '配置文件', tone: 'muted' },
};

export function roomSourceMeta(source: string): LabelMeta {
  return ROOM_SOURCE[source] ?? { label: source || '未知来源', tone: 'muted' };
}

export const ROOM_PHASE: Readonly<Record<string, LabelMeta>> = {
  connected: { label: '已连接', tone: 'ok' },
  waiting_for_live: { label: '等待开播', tone: 'info' },
  connecting: { label: '连接中', tone: 'info' },
  retrying: { label: '重试中', tone: 'warn' },
  waiting_slot: { label: '等待账号槽位', tone: 'warn' },
  paused: { label: '已暂停', tone: 'muted' },
  stopped: { label: '已停止', tone: 'warn' },
};

/** 状态还在变化的阶段：徽标上的状态点做呼吸闪烁。 */
const ACTIVE_PHASES: ReadonlySet<string> = new Set(['connected', 'connecting', 'retrying']);

export interface RoomPhaseMeta extends LabelMeta {
  active: boolean;
}

/**
 * 房间当前对外展示的阶段。已停用的房间一律按「已暂停」显示，
 * 不再去猜调度器最后留下的阶段值。
 */
export function roomPhaseMeta(room: { enabled: boolean; phase: string }): RoomPhaseMeta {
  const phase = room.enabled ? room.phase : 'paused';
  const meta = ROOM_PHASE[phase] ?? { label: phase || '未知', tone: 'muted' as Tone };
  return { ...meta, active: ACTIVE_PHASES.has(phase) };
}

/** 「采集中」筛选：处于启用状态且没有暂停的房间。 */
export function isCapturing(room: { enabled: boolean; phase: string }): boolean {
  return room.enabled && room.phase !== 'paused';
}

/**
 * 从「房间号」或直播间链接里取出房间 ID，取不到返回 null。
 *
 * 支持 `21452505`、`https://live.bilibili.com/21452505`、
 * `https://live.bilibili.com/h5/21452505?x=1` 这几种写法。
 */
export function parseRoomInput(raw: string): string | null {
  const text = raw.trim();
  if (!text) return null;
  if (/^\d{1,20}$/.test(text)) return text;
  const match = text.match(/live\.bilibili\.com\/(?:h5\/)?(\d+)/i);
  return match ? match[1] : null;
}

export function roomDisplayName(room: { room_id: number; remark: string | null; streamer_name: string | null }): string {
  return room.remark?.trim() || room.streamer_name?.trim() || `房间 ${room.room_id}`;
}
