import { useEffect, useRef, useState } from 'react';

import { Badge, type Tone } from '../../components/Badge';
import { Button } from '../../components/Button';
import { Modal } from '../../components/Modal';
import { IconAlert, IconCheck, IconCopy, IconExternal, IconRefresh } from '../../components/icons';
import { useNow } from '../../hooks/usePolling';
import { api, errorMessage } from '../../lib/api';
import { cn } from '../../lib/cn';
import { formatRemaining } from '../../lib/format';
import type { AccountItem, QrPollResponse, QrStartResponse } from '../../lib/types';

const POLL_INTERVAL_MS = 2000;
/** 登录成功后停留一会儿让用户看清结果，再自动关闭。 */
const SUCCESS_CLOSE_MS = 1800;
/** 轮询连续失败这么多次后停止并提示，避免后端异常时无限重试。 */
const MAX_POLL_FAILURES = 5;
/** 过期时间已过这么久仍未拿到 expired，客户端自行判定过期。 */
const EXPIRY_GRACE_MS = 5000;

interface Props {
  open: boolean;
  onClose: () => void;
  onSuccess: (account: AccountItem | null) => void;
}

const STATUS_META: Record<string, { label: string; tone: Tone }> = {
  pending: { label: '等待扫码', tone: 'muted' },
  scanned: { label: '已扫码，请在手机上确认', tone: 'info' },
  success: { label: '登录成功', tone: 'ok' },
  expired: { label: '二维码已过期', tone: 'warn' },
};

export default function QrModal({ open, onClose, onSuccess }: Props) {
  const [session, setSession] = useState<QrStartResponse | null>(null);
  const [pollResult, setPollResult] = useState<QrPollResponse | null>(null);
  const [startError, setStartError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const now = useNow(1000);

  // 回调走 ref：父组件每次渲染都会传新的内联函数，不能让它们触发轮询重启。
  const onCloseRef = useRef(onClose);
  const onSuccessRef = useRef(onSuccess);
  useEffect(() => {
    onCloseRef.current = onClose;
    onSuccessRef.current = onSuccess;
  }, [onClose, onSuccess]);

  // 打开或点「重新生成」时创建登录会话。关闭弹窗即作废这次请求的结果。
  useEffect(() => {
    if (!open) return;
    let cancelled = false;
    setSession(null);
    setPollResult(null);
    setStartError(null);
    setCopied(false);
    api.accounts
      .qrStart()
      .then((next) => {
        if (!cancelled) setSession(next);
      })
      .catch((error: unknown) => {
        if (!cancelled) setStartError(errorMessage(error));
      });
    return () => {
      cancelled = true;
    };
  }, [open, attempt]);

  // 每 2 秒轮询一次，直到成功 / 过期 / 关闭。用 setTimeout 串行，避免慢请求堆叠。
  useEffect(() => {
    if (!open || !session) return;
    let cancelled = false;
    let timer = 0;
    let failures = 0;

    const tick = async (): Promise<void> => {
      if (Date.now() > session.expires_at_ms + EXPIRY_GRACE_MS) {
        setPollResult({ status: 'expired', message: '二维码已过期', account: null });
        return;
      }
      let result: QrPollResponse;
      try {
        result = await api.accounts.qrPoll(session.session_id);
      } catch (error) {
        if (cancelled) return;
        failures += 1;
        if (failures >= MAX_POLL_FAILURES) {
          setStartError(`${errorMessage(error)}（已停止轮询）`);
          return;
        }
        timer = window.setTimeout(() => void tick(), POLL_INTERVAL_MS);
        return;
      }
      if (cancelled) return;
      failures = 0;
      setPollResult(result);
      if (result.status === 'success') {
        onSuccessRef.current(result.account);
        timer = window.setTimeout(() => onCloseRef.current(), SUCCESS_CLOSE_MS);
        return;
      }
      if (result.status === 'expired') return;
      timer = window.setTimeout(() => void tick(), POLL_INTERVAL_MS);
    };

    timer = window.setTimeout(() => void tick(), POLL_INTERVAL_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [open, session]);

  const status = pollResult?.status ?? 'pending';
  const meta = STATUS_META[status] ?? { label: status, tone: 'muted' as Tone };
  const succeeded = status === 'success';
  const expired = status === 'expired';
  const remaining = session ? formatRemaining(session.expires_at_ms, now) : '';

  async function copyLink(): Promise<void> {
    if (!session) return;
    try {
      await navigator.clipboard.writeText(session.url);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    } catch {
      setCopied(false);
    }
  }

  return (
    <Modal
      open={open}
      onClose={onClose}
      title="扫码添加 B 站账号"
      description="用哔哩哔哩 App 扫一扫，在手机上确认登录。登录态只保存在本节点的数据目录里。"
      width="sm"
    >
      <div className="qr">
        {startError ? (
          <div className="qr__error">
            <span className="qr__error-icon" aria-hidden="true">
              <IconAlert size={22} />
            </span>
            <p>{startError}</p>
            <Button variant="primary" onClick={() => setAttempt((value) => value + 1)} icon={<IconRefresh size={16} />}>
              重试
            </Button>
          </div>
        ) : (
          <>
            <div className={cn('qr__frame', (succeeded || expired) && 'qr__frame--dimmed')}>
              {session ? (
                <img className="qr__image" src={session.qr_data_url} alt="B 站登录二维码" width={220} height={220} />
              ) : (
                <span className="qr__placeholder" aria-label="正在获取二维码">
                  <span className="spinner" aria-hidden="true" />
                </span>
              )}
              {succeeded && (
                <span className="qr__overlay" role="status">
                  <span className="qr__overlay-icon qr__overlay-icon--ok" aria-hidden="true">
                    <IconCheck size={28} />
                  </span>
                  <strong>登录成功</strong>
                  <span>{pollResult?.account?.username ? `已添加：${pollResult.account.username}` : '账号已加入账号池'}</span>
                </span>
              )}
              {expired && (
                <span className="qr__overlay" role="status">
                  <span className="qr__overlay-icon qr__overlay-icon--warn" aria-hidden="true">
                    <IconAlert size={28} />
                  </span>
                  <strong>二维码已过期</strong>
                  <Button variant="primary" size="sm" onClick={() => setAttempt((value) => value + 1)} icon={<IconRefresh size={14} />}>
                    重新生成
                  </Button>
                </span>
              )}
            </div>

            <div className="qr__status">
              <Badge tone={meta.tone} dot pulse={status === 'pending' || status === 'scanned'}>
                {meta.label}
              </Badge>
              {session && !succeeded && !expired && remaining && <span className="qr__countdown">{remaining}后过期</span>}
            </div>

            {session && !succeeded && (
              <div className="qr__links">
                <a className="btn btn--ghost btn--sm" href={session.url} target="_blank" rel="noopener noreferrer">
                  <IconExternal size={14} />
                  在浏览器中打开
                </a>
                <Button variant="ghost" size="sm" onClick={() => void copyLink()} icon={<IconCopy size={14} />}>
                  {copied ? '已复制' : '复制链接'}
                </Button>
              </div>
            )}
            <p className="qr__hint">手机扫码不方便时，可以复制登录链接到已登录 B 站的手机浏览器中打开。</p>
          </>
        )}
      </div>
    </Modal>
  );
}
