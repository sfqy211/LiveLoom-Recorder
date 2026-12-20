// 日志流：按 seq 增量拉取 /api/v1/logs，界面只管渲染。
//
// 后端的日志缓冲区是一个 500 条的环形队列（src/logs.rs），要点：
// - `after=<上一条 seq>` 返回序号更大的条目，按 seq 升序，每页最多 limit 条；
//   所以首次要从 0 开始连续翻页，一直翻到拿不满一页为止，才能追到尾部。
// - seq 是进程内的单调计数，节点重启后从 1 重新开始。旧游标会永远查不到新日志，
//   因此定期比对 pid / 运行时长，发现重启就把游标清零重来。

import { useCallback, useEffect, useRef, useState } from 'react';

import { api, errorMessage } from '../lib/api';
import type { LogEntry } from '../lib/types';

const POLL_MS = 3000;
const PAGE_LIMIT = 200;
/** 单次拉取最多翻几页，后端异常时不至于无限循环。 */
const MAX_PAGES = 10;
/** 界面上最多保留多少条。后端只留 500 条，这里留足余量。 */
const MAX_ENTRIES = 2000;
/** 每隔几轮拉取比对一次节点身份，用来发现进程重启。 */
const RESTART_CHECK_EVERY = 5;

export interface LogStream {
  entries: LogEntry[];
  error: string | null;
  /** 最近一次成功拉取的时刻。 */
  updatedAt: number | null;
  /** 检测到节点重启（日志序号归零）的时刻。 */
  resetAt: number | null;
  /** 立即拉取一次。 */
  refresh: () => Promise<void>;
  /** 清空界面上的日志；游标不动，之后的新日志照常追加。 */
  clear: () => void;
}

export function useLogStream(): LogStream {
  const [entries, setEntries] = useState<LogEntry[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [updatedAt, setUpdatedAt] = useState<number | null>(null);
  const [resetAt, setResetAt] = useState<number | null>(null);

  // 缓冲区与游标放在 ref 里：每 3 秒合并一次，只有真的有新条目才触发渲染。
  const buffer = useRef<LogEntry[]>([]);
  const cursor = useRef(0);
  const inFlight = useRef(false);
  const round = useRef(0);
  const identity = useRef<{ pid: number; uptime: number } | null>(null);

  /** 把新条目按 seq 合并进缓冲区，返回新增的条数。 */
  const merge = useCallback((incoming: readonly LogEntry[]): number => {
    const list = buffer.current;
    const known = new Set<number>();
    for (const entry of list) known.add(entry.seq);

    let appended = 0;
    for (const entry of incoming) {
      if (!entry || typeof entry.seq !== 'number' || !Number.isFinite(entry.seq)) continue;
      if (entry.seq > cursor.current) cursor.current = entry.seq;
      if (known.has(entry.seq)) continue;
      known.add(entry.seq);
      list.push(entry);
      appended += 1;
    }
    if (appended > 0) {
      list.sort((a, b) => a.seq - b.seq);
      if (list.length > MAX_ENTRIES) list.splice(0, list.length - MAX_ENTRIES);
      setEntries(list.slice());
    }
    return appended;
  }, []);

  const pull = useCallback(async (): Promise<void> => {
    try {
      // 拿满一页说明后面可能还有，继续翻到拿不满为止。
      for (let page = 0; page < MAX_PAGES; page += 1) {
        const result = await api.logs(cursor.current, PAGE_LIMIT);
        const got = Array.isArray(result?.entries) ? result.entries : [];
        merge(got);
        if (got.length < PAGE_LIMIT) break;
      }
      setError(null);
      setUpdatedAt(Date.now());
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [merge]);

  const checkRestart = useCallback(async (): Promise<void> => {
    try {
      const status = await api.status();
      const current = { pid: status.pid, uptime: status.uptime_secs };
      const previous = identity.current;
      identity.current = current;
      // pid 变了，或运行时长倒退：节点重启过。
      if (previous && (current.pid !== previous.pid || current.uptime < previous.uptime)) {
        buffer.current = [];
        cursor.current = 0;
        setEntries([]);
        setResetAt(Date.now());
      }
    } catch {
      // 状态接口暂时失败不影响日志拉取，下一轮再比对。
    }
  }, []);

  useEffect(() => {
    let cancelled = false;

    // 串行执行：重启检测与拉取不会交叉，重启清空缓冲区时不会有旧请求把过期条目写回来。
    const tick = async (): Promise<void> => {
      if (inFlight.current) return;
      inFlight.current = true;
      try {
        if (round.current % RESTART_CHECK_EVERY === 0) await checkRestart();
        if (!cancelled) await pull();
      } finally {
        round.current += 1;
        inFlight.current = false;
      }
    };

    void tick();
    const timer = window.setInterval(() => {
      if (document.visibilityState !== 'hidden') void tick();
    }, POLL_MS);
    // 页面切回前台立即补一次，后台错过的日志一次追平。
    const onVisible = (): void => {
      if (document.visibilityState === 'visible') void tick();
    };
    document.addEventListener('visibilitychange', onVisible);

    return () => {
      cancelled = true;
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [checkRestart, pull]);

  const clear = useCallback(() => {
    buffer.current = [];
    setEntries([]);
    setResetAt(null);
  }, []);

  return { entries, error, updatedAt, resetAt, refresh: pull, clear };
}
