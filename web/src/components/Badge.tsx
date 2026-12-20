import type { ReactNode } from 'react';

import { cn, type ClassValue } from '../lib/cn';

export type Tone = 'ok' | 'warn' | 'danger' | 'info' | 'accent' | 'violet' | 'muted';

export interface BadgeProps {
  tone?: Tone;
  /** 在文字前加一个状态圆点。 */
  dot?: boolean;
  /** 状态点呼吸闪烁，用于「进行中」。 */
  pulse?: boolean;
  /** 等宽字体，用于版本号、UID 等技术值。 */
  mono?: boolean;
  /** 描边样式（更轻量）。 */
  outline?: boolean;
  className?: ClassValue;
  title?: string;
  children: ReactNode;
}

export function Badge({ tone = 'muted', dot, pulse, mono, outline, className, title, children }: BadgeProps) {
  return (
    <span
      className={cn('badge', `badge--${tone}`, dot && 'badge--dot', pulse && 'badge--pulse', mono && 'badge--mono', outline && 'badge--outline', className)}
      title={title}
    >
      {children}
    </span>
  );
}
