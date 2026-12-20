import type { ReactNode } from 'react';

import type { PollError } from '../hooks/usePolling';
import { cn } from '../lib/cn';
import { formatRelative } from '../lib/format';
import { IconActivity, IconAlert, IconInfo } from './icons';
import { Kv } from './Data';
import { Skeleton } from './Feedback';

/** 页头右侧的「更新于 N 秒前」：随 now 定时重渲染，宽度固定不跳动。 */
export function UpdatedAt({ at, now, loading }: { at: number | null; now: number; loading?: boolean }) {
  return (
    <span className="updated-at" title={at ? '当前页最近一次成功刷新的时间' : undefined}>
      <IconActivity size={14} />
      {at ? `更新于 ${formatRelative(at, now, '')}` : loading ? '加载中…' : '—'}
    </span>
  );
}

/** 已有数据但最近一次刷新失败：保留旧数据并给出提示，而不是清空界面。 */
export function StaleNotice({ error, hasData, onRetry }: { error: PollError | null; hasData: boolean; onRetry: () => void }) {
  if (!error || !hasData) return null;
  return (
    <div className="notice notice--warn" role="status">
      <IconAlert size={16} />
      <span className="notice__text">
        刷新失败，当前显示的是上一次的数据。<span className="notice__detail">{error.message}</span>
      </span>
      <button type="button" className="link-btn" onClick={onRetry}>
        重试
      </button>
    </div>
  );
}

export function InfoNotice({ children, tone = 'info' }: { children: ReactNode; tone?: 'info' | 'warn' | 'ok' }) {
  return (
    <div className={cn('notice', `notice--${tone}`)} role="note">
      {tone === 'warn' ? <IconAlert size={16} /> : <IconInfo size={16} />}
      <span className="notice__text">{children}</span>
    </div>
  );
}

export function PageHeader({
  title,
  description,
  actions,
  meta,
}: {
  title: string;
  description?: ReactNode;
  actions?: ReactNode;
  meta?: ReactNode;
}) {
  return (
    <div className="page-header">
      <div className="page-header__text">
        <h2 className="page-header__title">{title}</h2>
        {description && <p className="page-header__description">{description}</p>}
      </div>
      {(actions || meta) && (
        <div className="page-header__side">
          {meta}
          {actions}
        </div>
      )}
    </div>
  );
}

export function Card({ children, className, padded = true }: { children: ReactNode; className?: string; padded?: boolean }) {
  return <section className={cn('card', !padded && 'card--flush', className)}>{children}</section>;
}

export function CardHeader({ title, description, actions }: { title: ReactNode; description?: ReactNode; actions?: ReactNode }) {
  return (
    <header className="card__header">
      <div className="card__heading">
        <h3 className="card__title">{title}</h3>
        {description && <p className="card__description">{description}</p>}
      </div>
      {actions && <div className="card__actions">{actions}</div>}
    </header>
  );
}

export function StatStrip({ items }: { items: Array<{ label: string; value: ReactNode; tone?: 'default' | 'ok' | 'warn' | 'danger' }> }) {
  return (
    <div className="stat-strip">
      {items.map((item) => (
        <div className={cn('stat', item.tone && item.tone !== 'default' && `stat--${item.tone}`)} key={item.label}>
          <span className="stat__value">{item.value}</span>
          <span className="stat__label">{item.label}</span>
        </div>
      ))}
    </div>
  );
}

/** 值是整句话（如「中心站（HTTPS）」）而不是数字时，字号降一档。 */
function isTextValue(value: ReactNode): boolean {
  return typeof value === 'string' && /[\u3400-\u9fff（）()]/.test(value);
}

export function KpiCard({
  icon,
  tone = 'accent',
  title,
  badge,
  value,
  caption,
  rows,
  actions,
}: {
  icon: ReactNode;
  tone?: 'accent' | 'ok' | 'info' | 'warn' | 'violet';
  title: string;
  badge?: ReactNode;
  value: ReactNode;
  caption?: ReactNode;
  rows?: ReactNode;
  actions?: ReactNode;
}) {
  return (
    <section className={cn('kpi', `kpi--${tone}`)}>
      <header className="kpi__header">
        <span className="kpi__icon" aria-hidden="true">
          {icon}
        </span>
        <h3 className="kpi__title">{title}</h3>
        <span className="kpi__badge">{badge}</span>
      </header>
      <div className={cn('kpi__value', isTextValue(value) && 'kpi__value--text')}>{value}</div>
      {caption && <div className="kpi__caption">{caption}</div>}
      {rows && <div className="kpi__rows">{rows}</div>}
      {actions && <footer className="kpi__actions">{actions}</footer>}
    </section>
  );
}

export function KpiSkeleton() {
  return (
    <section className="kpi">
      <div className="kpi__header">
        <Skeleton width={20} height={20} radius={6} />
        <Skeleton width={72} height={14} />
      </div>
      <Skeleton width={128} height={30} />
      <Skeleton width={200} height={12} />
      <div className="kpi__rows">
        <Kv
          items={[
            { label: ' ', value: <Skeleton width={120} height={12} /> },
            { label: ' ', value: <Skeleton width={160} height={12} /> },
          ]}
        />
      </div>
    </section>
  );
}

export function TableSkeleton({ rows = 4, cols = 4 }: { rows?: number; cols?: number }) {
  return (
    <div className="table-skeleton">
      {Array.from({ length: rows }, (_, r) => (
        <div className="table-skeleton__row" key={r}>
          {Array.from({ length: cols }, (_, c) => (
            <Skeleton key={c} width={`${30 + ((r * 17 + c * 29) % 50)}%`} height={14} />
          ))}
        </div>
      ))}
    </div>
  );
}
