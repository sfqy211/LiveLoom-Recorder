import { useEffect, useState } from 'react';

import { Button } from '../../components/Button';
import { Modal } from '../../components/Modal';
import { api, errorMessage } from '../../lib/api';
import type { AccountItem } from '../../lib/types';

interface Props {
  open: boolean;
  onClose: () => void;
  onSuccess: (account: AccountItem) => void;
}

export default function CookieModal({ open, onClose, onSuccess }: Props) {
  const [cookie, setCookie] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  // 每次打开都从空白开始：Cookie 是敏感信息，不在界面里残留。
  useEffect(() => {
    if (open) {
      setCookie('');
      setError(null);
      setBusy(false);
    }
  }, [open]);

  async function submit(): Promise<void> {
    if (busy) return;
    const trimmed = cookie.trim();
    if (!trimmed) {
      setError('请先粘贴 Cookie 内容');
      return;
    }
    if (!/sessdata=/i.test(trimmed)) {
      setError('Cookie 中缺少 SESSDATA：请从浏览器复制完整的 Cookie 字符串');
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const result = await api.accounts.importCookie(trimmed);
      onSuccess(result.account);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal
      open={open}
      onClose={onClose}
      title="手动导入 Cookie"
      description="从已登录 B 站的浏览器里复制 Cookie，粘贴到下面。导入时会立即校验登录态。"
      width="md"
      closeOnBackdrop={false}
      footer={
        <>
          <Button variant="secondary" onClick={onClose} disabled={busy}>
            取消
          </Button>
          <Button variant="primary" onClick={() => void submit()} loading={busy} disabled={!cookie.trim()}>
            校验并导入
          </Button>
        </>
      }
    >
      <div className="form">
        <label className="field">
          <span className="field__label">Cookie 字符串</span>
          <textarea
            className="textarea textarea--mono"
            rows={5}
            spellCheck={false}
            autoComplete="off"
            placeholder={'SESSDATA=...; bili_jct=...; DedeUserID=...'}
            value={cookie}
            onChange={(event) => {
              setCookie(event.target.value);
              if (error) setError(null);
            }}
            aria-invalid={error ? true : undefined}
            aria-describedby="cookie-hint"
            disabled={busy}
          />
        </label>
        <p className="field__hint" id="cookie-hint">
          至少包含 <code className="code">SESSDATA</code> 与 <code className="code">bili_jct</code>；缺少 buvid3 时节点会自动补齐。
        </p>
        {error && (
          <p className="form__error" role="alert">
            {error}
          </p>
        )}
      </div>
    </Modal>
  );
}
