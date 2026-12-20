import { cn } from '../lib/cn';

export interface SwitchProps {
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  /** 提交中：禁用并降低透明度。 */
  busy?: boolean;
  /** 无可见标签时必须提供，供读屏使用。 */
  label: string;
  className?: string;
}

export function Switch({ checked, onChange, disabled, busy, label, className }: SwitchProps) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      title={label}
      className={cn('switch', checked && 'switch--on', busy && 'switch--busy', className)}
      disabled={disabled || busy}
      onClick={() => onChange(!checked)}
    >
      <span className="switch__thumb" />
    </button>
  );
}
