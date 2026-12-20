import { cn } from '../lib/cn';
import { THEME_LABEL, type Theme } from '../lib/theme';
import { IconLogout, IconMoon, IconRefresh, IconSun } from './icons';

export interface HeaderProps {
  version: string | null;
  /** 节点 HTTP 接口当前是否可达。 */
  online: boolean;
  ffmpegAvailable: boolean | null;
  theme: Theme;
  onToggleTheme: () => void;
  onRefresh: () => void;
  refreshing: boolean;
  authRequired: boolean;
  onLogout: () => void;
  loggingOut: boolean;
}

export default function Header({
  version,
  online,
  ffmpegAvailable,
  theme,
  onToggleTheme,
  onRefresh,
  refreshing,
  authRequired,
  onLogout,
  loggingOut,
}: HeaderProps) {
  const nextTheme: Theme = theme === 'dark' ? 'light' : 'dark';
  const ffmpegTitle =
    ffmpegAvailable === null
      ? '正在检测 FFmpeg'
      : ffmpegAvailable
        ? '已检测到 FFmpeg：音频字幕识别可以用它从直播流里抽取音轨'
        : '未检测到 FFmpeg：弹幕与文本采集不受影响，但音频字幕识别需要它来抽取音轨';

  return (
    <header className="app-header">
      <div className="app-header__inner">
        <div className="brand">
          <span className="brand__logo" aria-hidden="true">
            <svg width="22" height="22" viewBox="0 0 64 64" fill="none">
              <path d="M18 40V24M27 44V20M36 38V26M45 42V22" stroke="currentColor" strokeWidth="6" strokeLinecap="round" />
            </svg>
          </span>
          <h1 className="brand__title">
            LiveLoom Recorder<span className="brand__subtitle">节点控制台</span>
          </h1>
          <span className="badge badge--outline badge--mono version-badge" title="节点版本">
            {version ? `v${version}` : '—'}
          </span>
        </div>

        <div className="app-header__actions">
          <span className={cn('conn', online ? 'conn--on' : 'conn--off')} title={online ? '节点服务可达' : '节点服务不可达，正在自动重试'}>
            <span className="conn__dot" aria-hidden="true" />
            <span className="conn__label">{online ? '已连接' : '连接中断'}</span>
          </span>

          <span className={cn('badge header-badge', ffmpegAvailable ? 'badge--ok' : ffmpegAvailable === false ? 'badge--warn' : 'badge--muted')} title={ffmpegTitle}>
            FFmpeg {ffmpegAvailable ? '就绪' : ffmpegAvailable === false ? '未就绪' : '检测中'}
          </span>

          <button
            type="button"
            className="btn btn--secondary btn--md theme-toggle"
            onClick={onToggleTheme}
            title={`切换到${THEME_LABEL[nextTheme]}模式`}
            aria-label={`当前为${THEME_LABEL[theme]}模式，切换到${THEME_LABEL[nextTheme]}模式`}
          >
            {theme === 'dark' ? <IconMoon size={16} /> : <IconSun size={16} />}
            <span className="theme-toggle__label">{THEME_LABEL[theme]}</span>
          </button>

          <button
            type="button"
            className="btn btn--secondary btn--md btn--icon"
            onClick={onRefresh}
            title="刷新当前页数据"
            aria-label="刷新"
            disabled={refreshing}
          >
            <IconRefresh size={16} className={refreshing ? 'spin' : undefined} />
          </button>

          {authRequired && (
            <button type="button" className="btn btn--secondary btn--md logout-btn" onClick={onLogout} disabled={loggingOut}>
              <IconLogout size={16} />
              <span className="logout-label">退出登录</span>
            </button>
          )}
        </div>
      </div>
    </header>
  );
}
