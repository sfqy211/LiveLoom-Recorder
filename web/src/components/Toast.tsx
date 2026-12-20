import { createContext, useCallback, useContext, useMemo, useState, type ReactNode } from 'react';

import { cn } from '../lib/cn';
import { IconAlert, IconCheck, IconClose, IconInfo } from './icons';

type ToastTone = 'success' | 'error' | 'info';

interface ToastItem {
  id: number;
  tone: ToastTone;
  message: string;
}

export interface ToastApi {
  success: (message: string) => void;
  error: (message: string) => void;
  info: (message: string) => void;
}

const ToastContext = createContext<ToastApi | null>(null);
let counter = 0;

const TONE_META: Record<ToastTone, { icon: ReactNode; ttl: number; label: string }> = {
  success: { icon: <IconCheck size={18} />, ttl: 4000, label: '成功' },
  error: { icon: <IconAlert size={18} />, ttl: 7000, label: '错误' },
  info: { icon: <IconInfo size={18} />, ttl: 4000, label: '提示' },
};

export function ToastProvider({ children }: { children: ReactNode }) {
  const [items, setItems] = useState<ToastItem[]>([]);

  const dismiss = useCallback((id: number) => {
    setItems((prev) => prev.filter((item) => item.id !== id));
  }, []);

  const push = useCallback(
    (tone: ToastTone, message: string) => {
      const id = ++counter;
      // 最多同时显示 4 条，新消息挤掉最旧的。
      setItems((prev) => [...prev.slice(-3), { id, tone, message }]);
      window.setTimeout(() => dismiss(id), TONE_META[tone].ttl);
    },
    [dismiss],
  );

  const api = useMemo<ToastApi>(
    () => ({
      success: (message) => push('success', message),
      error: (message) => push('error', message),
      info: (message) => push('info', message),
    }),
    [push],
  );

  return (
    <ToastContext.Provider value={api}>
      {children}
      <div className="toast-stack" role="region" aria-label="通知">
        {items.map((item) => {
          const meta = TONE_META[item.tone];
          return (
            <div key={item.id} className={cn('toast', `toast--${item.tone}`)} role="status">
              <span className="toast__icon" aria-hidden="true">
                {meta.icon}
              </span>
              <span className="toast__message">{item.message}</span>
              <button type="button" className="toast__close" onClick={() => dismiss(item.id)} aria-label={`关闭${meta.label}提示`}>
                <IconClose size={14} />
              </button>
            </div>
          );
        })}
      </div>
    </ToastContext.Provider>
  );
}

export function useToast(): ToastApi {
  const context = useContext(ToastContext);
  if (!context) throw new Error('useToast 必须在 <ToastProvider> 内使用');
  return context;
}
