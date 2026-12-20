import { useCallback, useEffect, useMemo, useState, type ReactNode } from 'react';

import ErrorBoundary from './components/ErrorBoundary';
import Header from './components/Header';
import { IconAlert, IconRefresh, IconServer } from './components/icons';
import { ToastProvider, useToast } from './components/Toast';
import { usePolling, useRefreshToken } from './hooks/usePolling';
import { api, errorMessage, onUnauthorized } from './lib/api';
import { cn } from './lib/cn';
import { buildHash, TABS, useEnsureDefaultHash, useHashRoute } from './lib/router';
import type { PageProps } from './lib/page';
import { applyTheme, getInitialTheme, storeTheme, type Theme } from './lib/theme';
import type { AuthStatusResponse } from './lib/types';
import Accounts from './pages/Accounts';
import Login from './pages/Login';
import Logs from './pages/Logs';
import Overview from './pages/Overview';
import Rooms from './pages/Rooms';
import Settings from './pages/Settings';

/** 顶栏刷新按钮最短旋转时长，避免请求太快时只闪一下。 */
const MIN_REFRESH_SPIN_MS = 350;
/** 登录态复查间隔：密码被改或会话被吊销后，最多这么久回到登录页。 */
const AUTH_RECHECK_MS = 30_000;
const HEALTH_POLL_MS = 10_000;

export default function App() {
  return (
    <ErrorBoundary>
      <ToastProvider>
        <Root />
      </ToastProvider>
    </ErrorBoundary>
  );
}

function Root() {
  const toast = useToast();
  const [theme, setTheme] = useState<Theme>(() => getInitialTheme());
  useEffect(() => {
    applyTheme(theme);
    storeTheme(theme);
  }, [theme]);

  const [auth, setAuth] = useState<AuthStatusResponse | null>(null);
  const [bootError, setBootError] = useState<string | null>(null);
  const [booting, setBooting] = useState(true);
  const [loggingOut, setLoggingOut] = useState(false);

  const loadAuth = useCallback(async (silent: boolean): Promise<AuthStatusResponse | null> => {
    if (!silent) {
      setBooting(true);
      setBootError(null);
    }
    try {
      const next = await api.authStatus();
      setAuth(next);
      setBootError(null);
      return next;
    } catch (error) {
      if (!silent) setBootError(errorMessage(error));
      return null;
    } finally {
      if (!silent) setBooting(false);
    }
  }, []);

  useEffect(() => {
    void loadAuth(false);
  }, [loadAuth]);

  // 任一接口返回 401：复查登录态，确实失效则回到登录页。
  useEffect(() => {
    onUnauthorized(() => {
      void loadAuth(true).then((next) => {
        if (next && next.auth_required && !next.authenticated) toast.info('登录已过期，请重新登录');
      });
    });
    return () => onUnauthorized(null);
  }, [loadAuth, toast]);

  // 定期复查登录态（密码变更 / 其它浏览器退出）。
  useEffect(() => {
    const timer = window.setInterval(() => void loadAuth(true), AUTH_RECHECK_MS);
    return () => window.clearInterval(timer);
  }, [loadAuth]);

  const healthPoll = usePolling(api.health, HEALTH_POLL_MS, { enabled: auth !== null });
  const [refreshToken, setRefreshToken] = useState(0);
  const [refreshing, setRefreshing] = useState(false);
  useRefreshToken(refreshToken, healthPoll.refresh);

  // 令牌 +1：外壳与当前页面各自的 useRefreshToken 监听到后静默刷新一次。
  const handleRefresh = useCallback(() => {
    setRefreshing(true);
    setRefreshToken((token) => token + 1);
    window.setTimeout(() => setRefreshing(false), MIN_REFRESH_SPIN_MS);
  }, []);

  const handleLogout = useCallback(async () => {
    setLoggingOut(true);
    try {
      await api.authLogout();
      await loadAuth(true);
      toast.info('已退出登录');
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setLoggingOut(false);
    }
  }, [loadAuth, toast]);

  // 网络层失败（status 0）才算断连；HTTP 错误说明服务本身可达。
  const apiOnline = !healthPoll.error || healthPoll.error.status !== 0;

  if (booting && auth === null) {
    return <CenteredMessage title="正在连接节点…" />;
  }

  if (auth === null) {
    return (
      <CenteredMessage
        icon={<IconAlert size={22} />}
        tone="danger"
        title="无法连接节点服务"
        message={bootError ?? '未知错误'}
        action={
          <button type="button" className="btn btn--primary btn--md" onClick={() => void loadAuth(false)}>
            <IconRefresh size={16} />
            重试
          </button>
        }
      />
    );
  }

  if (auth.auth_required && !auth.authenticated) {
    return (
      <Login
        version={healthPoll.data?.version ?? null}
        onSuccess={() => {
          void loadAuth(true);
          handleRefresh();
        }}
      />
    );
  }

  return (
    <Console
      authRequired={auth.auth_required}
      version={healthPoll.data?.version ?? null}
      online={apiOnline}
      ffmpegAvailable={healthPoll.data ? healthPoll.data.ffmpeg_available : null}
      theme={theme}
      onToggleTheme={() => setTheme((current) => (current === 'dark' ? 'light' : 'dark'))}
      onRefresh={handleRefresh}
      refreshing={refreshing}
      onLogout={() => void handleLogout()}
      loggingOut={loggingOut}
      refreshToken={refreshToken}
      health={healthPoll.data}
    />
  );
}

function Console(props: {
  authRequired: boolean;
  version: string | null;
  online: boolean;
  ffmpegAvailable: boolean | null;
  theme: Theme;
  onToggleTheme: () => void;
  onRefresh: () => void;
  refreshing: boolean;
  onLogout: () => void;
  loggingOut: boolean;
  refreshToken: number;
  health: PageProps['health'];
}) {
  const route = useHashRoute();
  useEnsureDefaultHash();

  const current = useMemo(() => TABS.find((tab) => tab.id === route.tab) ?? TABS[0], [route.tab]);
  const pageProps = useMemo(() => ({ refreshToken: props.refreshToken, health: props.health }), [props.refreshToken, props.health]);

  let page: ReactNode;
  switch (current.id) {
    case 'accounts':
      page = <Accounts {...pageProps} />;
      break;
    case 'rooms':
      page = <Rooms {...pageProps} />;
      break;
    case 'settings':
      page = <Settings {...pageProps} />;
      break;
    case 'logs':
      page = <Logs {...pageProps} />;
      break;
    default:
      page = <Overview {...pageProps} />;
  }

  return (
    <div className="app">
      <Header
        version={props.version}
        online={props.online}
        ffmpegAvailable={props.ffmpegAvailable}
        theme={props.theme}
        onToggleTheme={props.onToggleTheme}
        onRefresh={props.onRefresh}
        refreshing={props.refreshing}
        authRequired={props.authRequired}
        onLogout={props.onLogout}
        loggingOut={props.loggingOut}
      />
      <nav className="tabs" aria-label="主导航">
        <div className="tabs__inner">
          {TABS.map((tab) => {
            const active = tab.id === current.id;
            return (
              <a
                key={tab.id}
                className={cn('tab', active && 'tab--active')}
                href={buildHash(tab.id)}
                aria-current={active ? 'page' : undefined}
                title={tab.description}
              >
                {tab.label}
              </a>
            );
          })}
        </div>
      </nav>
      {/* key 绑定页签：切换时整页重挂载，旧页面的轮询随之停止。 */}
      <main id="main" className="page" tabIndex={-1} key={current.id}>
        <ErrorBoundary>{page}</ErrorBoundary>
      </main>
    </div>
  );
}

function CenteredMessage({
  icon,
  tone = 'muted',
  title,
  message,
  action,
}: {
  icon?: ReactNode;
  tone?: 'muted' | 'danger';
  title: string;
  message?: string | null;
  action?: ReactNode;
}) {
  return (
    <div className="centered">
      <div className="centered__card">
        <span className={cn('centered__icon', tone === 'danger' && 'centered__icon--danger')} aria-hidden="true">
          {icon ?? <IconServer size={22} />}
        </span>
        <h1 className="centered__title">{title}</h1>
        {message && <p className="centered__message">{message}</p>}
        {action && <div className="centered__actions">{action}</div>}
      </div>
    </div>
  );
}
