// 时间与数字的中文格式化。全部输出等宽数字，避免轮询刷新时宽度跳动。

const pad = (value: number): string => String(value).padStart(2, '0');

export function formatUptime(totalSeconds: number): string {
  const s = Math.max(0, Math.floor(Number.isFinite(totalSeconds) ? totalSeconds : 0));
  const days = Math.floor(s / 86400);
  const hours = Math.floor((s % 86400) / 3600);
  const minutes = Math.floor((s % 3600) / 60);
  const seconds = s % 60;
  const clock = `${pad(hours)}:${pad(minutes)}:${pad(seconds)}`;
  return days > 0 ? `${days} 天 ${clock}` : clock;
}

const absolute = (value: number | null | undefined): number | null =>
  typeof value === 'number' && Number.isFinite(value) ? value : null;

/** 相对时间：「刚刚」「12 秒前」「5 分钟前」；超过一天显示完整日期。 */
export function formatRelative(ms: number | null | undefined, now: number = Date.now(), empty = '暂无'): string {
  const value = absolute(ms);
  if (value === null) return empty;
  const diff = now - value;
  const abs = Math.abs(diff);
  const suffix = diff >= 0 ? '前' : '后';
  if (abs < 10_000) return diff >= 0 ? '刚刚' : '即将';
  if (abs < 60_000) return `${Math.floor(abs / 1000)} 秒${suffix}`;
  if (abs < 3_600_000) return `${Math.floor(abs / 60_000)} 分钟${suffix}`;
  if (abs < 86_400_000) return `${Math.floor(abs / 3_600_000)} 小时${suffix}`;
  return formatDateTime(value);
}

/** 剩余时间：「2 分 30 秒」「1 小时 12 分」；已过期返回空串。 */
export function formatRemaining(ms: number | null | undefined, now: number = Date.now()): string {
  const value = absolute(ms);
  if (value === null) return '';
  const left = value - now;
  if (left <= 0) return '即将结束';
  const s = Math.floor(left / 1000);
  const days = Math.floor(s / 86400);
  const hours = Math.floor((s % 86400) / 3600);
  const minutes = Math.floor((s % 3600) / 60);
  const seconds = s % 60;
  if (days > 0) return `${days} 天 ${hours} 小时`;
  if (hours > 0) return `${hours} 小时 ${minutes} 分`;
  if (minutes > 0) return `${minutes} 分 ${seconds} 秒`;
  return `${seconds} 秒`;
}

export function formatClock(ms: number | null | undefined): string {
  const value = absolute(ms);
  if (value === null) return '--:--:--';
  const date = new Date(value);
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export function formatDateTime(ms: number | null | undefined, empty = '—'): string {
  const value = absolute(ms);
  if (value === null) return empty;
  const date = new Date(value);
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

const numberFormat = new Intl.NumberFormat('zh-CN');

export function formatNumber(value: number | null | undefined): string {
  return typeof value === 'number' && Number.isFinite(value) ? numberFormat.format(value) : '0';
}

const COMPACT_UNITS = ['k', 'M', 'G', 'T'] as const;

/** 大数的紧凑展示：「9,876」「12.3k」「1.25M」。用于 Token 用量这种跨度很大的计数。 */
export function formatCompact(value: number | null | undefined): string {
  const number = typeof value === 'number' && Number.isFinite(value) ? value : 0;
  if (number < 10_000) return formatNumber(number);
  let scaled = number;
  let unit = -1;
  while (scaled >= 1000 && unit < COMPACT_UNITS.length - 1) {
    scaled /= 1000;
    unit += 1;
  }
  const digits = scaled >= 100 ? 0 : scaled >= 10 ? 1 : 2;
  return `${scaled.toFixed(digits)}${COMPACT_UNITS[unit]}`;
}

/** 时长（分钟）的友好展示：「4.2 分钟」「38 分钟」「1.5 小时」。 */
export function formatMinutes(minutes: number | null | undefined): string {
  const value = typeof minutes === 'number' && Number.isFinite(minutes) ? minutes : 0;
  if (value <= 0) return '0 分钟';
  if (value < 60) {
    const rounded = Math.round(value * 10) / 10;
    return `${Number.isInteger(rounded) ? rounded : rounded.toFixed(1)} 分钟`;
  }
  const hours = Math.round((value / 60) * 10) / 10;
  return `${Number.isInteger(hours) ? hours : hours.toFixed(1)} 小时`;
}

/** 毫秒延迟的友好展示：「38 ms」「1.2 s」。 */
export function formatLatency(ms: number | null | undefined): string {
  const value = absolute(ms);
  if (value === null) return '—';
  return value < 1000 ? `${Math.round(value)} ms` : `${(value / 1000).toFixed(1)} s`;
}
