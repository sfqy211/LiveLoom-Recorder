import type { ReactNode } from 'react';

import { IconAlert } from './icons';
import { Modal } from './Modal';

export interface ConfirmDialogProps {
  open: boolean;
  title: string;
  message: ReactNode;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
  busy?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}

export function ConfirmDialog({
  open,
  title,
  message,
  confirmLabel = '确认',
  cancelLabel = '取消',
  danger = false,
  busy = false,
  onConfirm,
  onCancel,
}: ConfirmDialogProps) {
  return (
    <Modal
      open={open}
      onClose={onCancel}
      title={title}
      width="sm"
      closeOnBackdrop={false}
      footer={
        <>
          <button type="button" className="btn btn--secondary btn--md" onClick={onCancel} disabled={busy}>
            {cancelLabel}
          </button>
          <button type="button" className={`btn btn--${danger ? 'danger' : 'primary'} btn--md`} onClick={onConfirm} disabled={busy} aria-busy={busy || undefined}>
            {busy ? <span className="spinner" aria-hidden="true" /> : null}
            {confirmLabel}
          </button>
        </>
      }
    >
      <div className="confirm">
        <span className={`confirm__icon ${danger ? 'confirm__icon--danger' : ''}`} aria-hidden="true">
          <IconAlert size={20} />
        </span>
        <div className="confirm__text">{message}</div>
      </div>
    </Modal>
  );
}
