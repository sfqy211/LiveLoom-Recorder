import { useEffect, useState, type ReactNode } from 'react';

import { cn } from '../lib/cn';

/**
 * 头像 / 封面图。B 站 CDN 校验 Referer，命中 403 就不返回图片，
 * 所以一律 referrerPolicy="no-referrer"；加载失败退回首字母占位。
 */
export function Avatar({ src, name, size = 40, shape = 'circle' }: { src: string | null; name: string | null; size?: number; shape?: 'circle' | 'rounded' }) {
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    setFailed(false);
  }, [src]);

  const initial = (name ?? '').trim().slice(0, 1) || '?';

  if (!src || failed) {
    return (
      <span className={cn('avatar', 'avatar--fallback', shape === 'rounded' && 'avatar--rounded')} style={{ width: size, height: size, fontSize: Math.round(size * 0.42) }} aria-hidden="true">
        {initial}
      </span>
    );
  }

  return (
    <img
      className={cn('avatar', shape === 'rounded' && 'avatar--rounded')}
      src={src}
      alt=""
      width={size}
      height={size}
      referrerPolicy="no-referrer"
      loading="lazy"
      decoding="async"
      onError={() => setFailed(true)}
    />
  );
}

export function Kv({ items, className }: { items: Array<{ label: string; value: ReactNode; mono?: boolean; danger?: boolean; title?: string }>; className?: string }) {
  return (
    <dl className={cn('kv', className)}>
      {items.map((item) => (
        <div className={cn('kv__row', item.danger && 'kv__row--danger')} key={item.label}>
          <dt className="kv__label">{item.label}</dt>
          <dd className={cn('kv__value', item.mono && 'mono')} title={item.title}>
            {item.value}
          </dd>
        </div>
      ))}
    </dl>
  );
}

export function CapacityBar({ used, total }: { used: number; total: number }) {
  const safeTotal = Math.max(0, total);
  const ratio = safeTotal > 0 ? Math.min(1, Math.max(0, used / safeTotal)) : 0;
  return (
    <span className="meter" role="img" aria-label={`已用 ${used} / ${safeTotal}`}>
      <span className={cn('meter__fill', ratio >= 1 ? 'meter__fill--full' : ratio >= 0.75 ? 'meter__fill--high' : '')} style={{ width: `${ratio * 100}%` }} />
    </span>
  );
}
