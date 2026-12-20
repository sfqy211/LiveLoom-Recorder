import { useCallback, useEffect, useRef, useState } from 'react';

import { ApiError } from '../lib/api';

export interface PollError {
  message: string;
  /** 0 表示网络层失败（服务不可达）；其余为 HTTP 状态码。 */
  status: number;
}

export interface UsePollingOptions {
  /** 为 false 时不发起请求也不轮询。 */
  enabled?: boolean;
}

/**
 * 轮询一个只读接口。
 *
 * - 同一时刻只有一个在途请求；期间触发的刷新会合并到下一次。
 * - 页面不可见时跳过轮询，回到前台立即刷新一次。
 * - `silent` 刷新不翻转 loading，用于定时轮询和写操作后的回读，避免界面闪烁。
 */
export function usePolling<T>(loader: () => Promise<T>, intervalMs: number, options: UsePollingOptions = {}) {
  const { enabled = true } = options;
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<PollError | null>(null);
  const [loading, setLoading] = useState(true);
  const [updatedAt, setUpdatedAt] = useState<number | null>(null);

  const loaderRef = useRef(loader);
  useEffect(() => {
    loaderRef.current = loader;
  }, [loader]);

  const inFlight = useRef(false);
  const rerun = useRef(false);
  const mounted = useRef(false);

  const refresh = useCallback(async (silent = false): Promise<void> => {
    if (inFlight.current) {
      rerun.current = true;
      return;
    }
    inFlight.current = true;
    if (!silent && mounted.current) setLoading(true);
    try {
      const result = await loaderRef.current();
      if (!mounted.current) return;
      setData(result);
      setError(null);
      setUpdatedAt(Date.now());
    } catch (err) {
      if (!mounted.current) return;
      setError({
        message: err instanceof Error ? err.message : String(err),
        status: err instanceof ApiError ? err.status : 0,
      });
    } finally {
      inFlight.current = false;
      if (mounted.current) {
        setLoading(false);
        if (rerun.current) {
          rerun.current = false;
          void refresh(true);
        }
      } else {
        rerun.current = false;
      }
    }
  }, []);

  useEffect(() => {
    mounted.current = true;
    if (!enabled) {
      setLoading(false);
      return () => {
        mounted.current = false;
      };
    }
    void refresh();
    const onVisible = (): void => {
      if (document.visibilityState === 'visible') void refresh(true);
    };
    document.addEventListener('visibilitychange', onVisible);
    const timer = window.setInterval(() => {
      if (document.visibilityState !== 'hidden') void refresh(true);
    }, intervalMs);
    return () => {
      mounted.current = false;
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [refresh, intervalMs, enabled]);

  return { data, setData, error, loading, updatedAt, refresh };
}

/** 每隔 intervalMs 更新一次的「当前时间」，用于倒计时 / 相对时间的重渲染。 */
export function useNow(intervalMs = 10_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(timer);
  }, [intervalMs]);
  return now;
}

/**
 * 响应顶栏「刷新」：token 变化（且大于 0）时立即静默刷新一次。
 * 首次挂载不触发，避免与轮询的首次请求重复。
 */
export function useRefreshToken(token: number, refresh: (silent?: boolean) => Promise<void>): void {
  const lastToken = useRef(token);
  useEffect(() => {
    if (token !== lastToken.current && token > 0) {
      lastToken.current = token;
      void refresh(true);
    }
  }, [token, refresh]);
}
