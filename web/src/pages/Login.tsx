import { useState, type FormEvent } from 'react';

import { api, errorMessage } from '../lib/api';
import { IconLock } from '../components/icons';

export default function Login({ version, onSuccess }: { version: string | null; onSuccess: () => void }) {
  const [password, setPassword] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  async function submit(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    if (busy) return;
    if (!password) {
      setError('请输入控制台密码');
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await api.authLogin(password);
      onSuccess();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="login">
      <form className="login__card" onSubmit={(event) => void submit(event)} aria-labelledby="login-title">
        <span className="brand__logo login__logo" aria-hidden="true">
          <svg width="26" height="26" viewBox="0 0 64 64" fill="none">
            <path d="M18 40V24M27 44V20M36 38V26M45 42V22" stroke="currentColor" strokeWidth="6" strokeLinecap="round" />
          </svg>
        </span>
        <h1 className="login__title" id="login-title">
          LiveLoom Recorder
        </h1>
        <p className="login__subtitle">节点控制台{version ? ` · v${version}` : ''}</p>

        <label className="field">
          <span className="field__label">
            <IconLock size={14} />
            控制台密码
          </span>
          <input
            className="input input--lg"
            type="password"
            name="password"
            autoComplete="current-password"
            placeholder="请输入 LIVELOOM_CONSOLE_PASSWORD"
            value={password}
            onChange={(event) => {
              setPassword(event.target.value);
              if (error) setError(null);
            }}
            autoFocus
            aria-invalid={error ? true : undefined}
            aria-describedby={error ? 'login-error' : undefined}
            disabled={busy}
          />
        </label>

        {error && (
          <p className="login__error" id="login-error" role="alert">
            {error}
          </p>
        )}

        <button type="submit" className="btn btn--primary btn--lg login__submit" disabled={busy || !password}>
          {busy ? <span className="spinner" aria-hidden="true" /> : null}
          {busy ? '正在登录…' : '登录'}
        </button>

        <p className="login__hint">密码由节点启动时的 LIVELOOM_CONSOLE_PASSWORD 环境变量或配置文件指定。</p>
      </form>
    </div>
  );
}
