import type { ReactNode } from 'react';

import { cn } from '../lib/cn';

export function EmptyState({
  icon,
  title,
  description,
  action,
  compact = false,
  className,
}: {
  icon?: ReactNode;
  title: string;
  description?: ReactNode;
  action?: ReactNode;
  compact?: boolean;
  className?: string;
}) {
  return (
    <div className={cn('empty', compact && 'empty--compact', className)}>
      {icon && (
        <span className="empty__icon" aria-hidden="true">
          {icon}
        </span>
      )}
      <p className="empty__title">{title}</p>
      {description && <p className="empty__description">{description}</p>}
      {action && <div className="empty__action">{action}</div>}
    </div>
  );
}

/** 与真实内容同尺寸的占位块，避免加载完成时布局跳动。 */
export function Skeleton({ width, height = 14, className, radius = 6 }: { width?: number | string; height?: number; className?: string; radius?: number }) {
  return <span className={cn('skeleton', className)} style={{ width, height, borderRadius: radius }} aria-hidden="true" />;
}

export function Spinner({ size = 16, className }: { size?: number; className?: string }) {
  return <span className={cn('spinner', className)} style={{ width: size, height: size }} aria-hidden="true" />;
}
