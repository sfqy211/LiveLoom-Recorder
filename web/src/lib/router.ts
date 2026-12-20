// 极简 hash 路由：#/overview、#/accounts?add=qr …
// 用 hash 而不是 history 路径，后端就不需要为深层链接回退到 index.html。

import { useEffect, useState } from 'react';

export type TabId = 'overview' | 'accounts' | 'rooms' | 'settings' | 'logs';

export interface TabDefinition {
  id: TabId;
  label: string;
  description: string;
}

export const TABS: readonly TabDefinition[] = [
  { id: 'overview', label: '运行概览', description: '节点、中心站、账号、房间与上传队列的整体状态' },
  { id: 'accounts', label: 'B 站账号池', description: '用于连接直播间的 B 站账号，按槽位分配给各房间' },
  { id: 'rooms', label: '采集房间', description: '要采集的直播间：来源、运行阶段与负责账号' },
  { id: 'settings', label: '节点与管线设置', description: '中心站连接参数与扩展采集管线配置' },
  { id: 'logs', label: '实时日志', description: '节点运行日志，每 3 秒增量拉取' },
];

export interface Route {
  tab: TabId;
  params: URLSearchParams;
}

export function isTabId(value: string): value is TabId {
  return TABS.some((tab) => tab.id === value);
}

export function parseHash(hash: string = window.location.hash): Route {
  const raw = hash.replace(/^#\/?/, '');
  const [pathPart, queryPart] = raw.split('?');
  const tab = isTabId(pathPart) ? pathPart : 'overview';
  return { tab, params: new URLSearchParams(queryPart ?? '') };
}

export function buildHash(tab: TabId, params?: Record<string, string | null | undefined>): string {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params ?? {})) {
    if (value !== null && value !== undefined && value !== '') search.set(key, value);
  }
  const query = search.toString();
  return `#/${tab}${query ? `?${query}` : ''}`;
}

export function navigate(tab: TabId, params?: Record<string, string | null | undefined>): void {
  window.location.hash = buildHash(tab, params);
}

export function useHashRoute(): Route {
  const [route, setRoute] = useState<Route>(() => parseHash());

  useEffect(() => {
    const onChange = (): void => setRoute(parseHash());
    window.addEventListener('hashchange', onChange);
    return () => window.removeEventListener('hashchange', onChange);
  }, []);

  return route;
}

/**
 * 路由为空（首次打开）时补写默认 hash，让地址栏与当前页一致、刷新后不丢页签。
 */
export function useEnsureDefaultHash(): void {
  useEffect(() => {
    if (!window.location.hash) {
      window.history.replaceState(null, '', buildHash('overview'));
    }
  }, []);
}

/**
 * 读取一次性的跳转意图：概览页「去登录」跳到 `#/accounts?add=qr`、
 * 账号页的房间号跳到 `#/rooms?room=123` 之类。
 *
 * 只在页面挂载时读一次；读到后立刻把参数从地址栏抹掉，刷新页面不会再次触发。
 * 返回参数值，没有则为 null。
 */
export function useIntent(name: string): string | null {
  const [intent] = useState<string | null>(() => parseHash().params.get(name));

  useEffect(() => {
    const route = parseHash();
    if (intent === null || !route.params.has(name)) return;
    route.params.delete(name);
    window.history.replaceState(null, '', buildHash(route.tab, Object.fromEntries(route.params)));
  }, [intent, name]);

  return intent;
}
