import { useCallback, useEffect, useRef, useState } from 'react';

import { Badge } from '../components/Badge';
import { Button } from '../components/Button';
import { CapacityBar } from '../components/Data';
import { EmptyState } from '../components/Feedback';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { Card, PageHeader, StatStrip, StaleNotice, TableSkeleton, UpdatedAt } from '../components/Layout';
import { IconAlert, IconKey, IconQr, IconRefresh, IconTrash, IconUsers } from '../components/icons';
import { useToast } from '../components/Toast';
import { useNow, usePolling, useRefreshToken } from '../hooks/usePolling';
import { api, errorMessage } from '../lib/api';
import { cn } from '../lib/cn';
import { formatDateTime, formatNumber, formatRemaining, formatRelative } from '../lib/format';
import { accountDisplayName, accountSourceLabel, accountStatusMeta } from '../lib/labels';
import type { PageProps } from '../lib/page';
import { navigate, useIntent } from '../lib/router';
import type { AccountItem } from '../lib/types';
import CookieModal from './accounts/CookieModal';
import QrModal from './accounts/QrModal';

const ACCOUNT_POLL_MS = 5000;
/** 从别的页面跳过来时，目标行的高亮停留时间。 */
const HIGHLIGHT_MS = 3200;

const EMPTY_ACCOUNTS: readonly AccountItem[] = [];

export default function Accounts({ refreshToken }: PageProps) {
  const toast = useToast();
  const poll = usePolling(api.accounts.list, ACCOUNT_POLL_MS);
  const now = useNow(ACCOUNT_POLL_MS);
  useRefreshToken(refreshToken, poll.refresh);

  // 概览页「去登录」带来 add=qr，直接弹出扫码窗口；房间页的账号号带来 uid，高亮对应行。
  const addIntent = useIntent('add');
  const uidIntent = useIntent('uid');
  const [qrOpen, setQrOpen] = useState(addIntent === 'qr');
  const [cookieOpen, setCookieOpen] = useState(false);
  const [highlightUid, setHighlightUid] = useState<number | null>(() => (uidIntent && /^\d{1,20}$/.test(uidIntent) ? Number(uidIntent) : null));
  const [removeTarget, setRemoveTarget] = useState<AccountItem | null>(null);
  const [removing, setRemoving] = useState(false);
  const [rechecking, setRechecking] = useState<ReadonlySet<number>>(() => new Set());

  useEffect(() => {
    if (highlightUid === null) return;
    const timer = window.setTimeout(() => setHighlightUid(null), HIGHLIGHT_MS);
    return () => window.clearTimeout(timer);
  }, [highlightUid]);

  const data = poll.data;
  const accounts = data?.accounts ?? EMPTY_ACCOUNTS;
  const capacity = data?.capacity ?? 0;

  /** 写操作成功后把后端返回的那一行就地合并进列表，不必等下一轮轮询。 */
  const mergeAccount = useCallback(
    (account: AccountItem) => {
      poll.setData((prev) => {
        if (!prev) return prev;
        const exists = prev.accounts.some((item) => item.uid === account.uid);
        return {
          ...prev,
          accounts: exists ? prev.accounts.map((item) => (item.uid === account.uid ? account : item)) : [...prev.accounts, account],
        };
      });
    },
    [poll.setData],
  );

  /** 扫码 / 导入成功后的回填。扫码接口在个别情况下不带账号对象，那就只刷新列表。 */
  const handleAdded = useCallback(
    (account: AccountItem | null, via: 'qr' | 'cookie') => {
      if (account) mergeAccount(account);
      // 新账号的主播信息、槽位等由后端补全，静默回读一次拿全量。
      void poll.refresh(true);
      if (via === 'cookie') {
        setCookieOpen(false);
        toast.success(account ? `已导入账号「${accountDisplayName(account)}」` : 'Cookie 已导入');
      }
    },
    [mergeAccount, poll.refresh, toast],
  );

  async function recheck(account: AccountItem): Promise<void> {
    setRechecking((prev) => new Set(prev).add(account.uid));
    try {
      const result = await api.accounts.recheck(account.uid);
      mergeAccount(result.account);
      const name = accountDisplayName(result.account);
      const reason = result.account.status_reason ? `：${result.account.status_reason}` : '';
      if (result.account.status === 'healthy') toast.success(`「${name}」校验通过`);
      else if (result.account.status === 'dead') toast.error(`「${name}」已失效${reason}`);
      else toast.info(`「${name}」${accountStatusMeta(result.account.status).label}${reason}`);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setRechecking((prev) => {
        const next = new Set(prev);
        next.delete(account.uid);
        return next;
      });
    }
  }

  async function remove(): Promise<void> {
    const target = removeTarget;
    if (!target) return;
    const uid = target.uid;
    setRemoving(true);
    try {
      await api.accounts.remove(uid);
      poll.setData((prev) => (prev ? { ...prev, accounts: prev.accounts.filter((item) => item.uid !== uid) } : prev));
      toast.success(`已移除账号「${accountDisplayName(target)}」`);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setRemoving(false);
      setRemoveTarget(null);
    }
  }

  const healthy = accounts.filter((item) => item.status === 'healthy').length;
  const cooling = accounts.filter((item) => item.status === 'cooling').length;
  const dead = accounts.filter((item) => item.status === 'dead').length;
  const used = accounts.reduce((sum, item) => sum + item.assigned_rooms.length, 0);
  const totalSlots = capacity * accounts.length;

  // 先算成字符串再进 JSX：JSX 子节点里 TS 不做空值收窄。
  const removeTargetName = removeTarget ? accountDisplayName(removeTarget) : '';
  const removeTargetUid = removeTarget ? removeTarget.uid : 0;

  return (
    <>
      <PageHeader
        title="B 站账号池"
        description="连接直播间用的账号。每个账号按槽位分配房间；账号失效后，名下房间自动迁移到其它健康账号。"
        actions={
          <>
            <UpdatedAt at={poll.updatedAt} now={now} loading={poll.loading && data === null} />
            <Button icon={<IconKey size={16} />} onClick={() => setCookieOpen(true)}>
              手动导入 Cookie
            </Button>
            <Button variant="primary" icon={<IconQr size={16} />} onClick={() => setQrOpen(true)}>
              扫码添加 B 站账号
            </Button>
          </>
        }
      />
      <StaleNotice error={poll.error} hasData={data !== null} onRetry={() => void poll.refresh(false)} />

      {data === null ? (
        poll.error ? (
          <EmptyState
            icon={<IconAlert size={22} />}
            title="暂时拿不到账号列表"
            description={poll.error.message}
            action={
              <Button variant="primary" onClick={() => void poll.refresh(false)} icon={<IconRefresh size={16} />}>
                重试
              </Button>
            }
          />
        ) : (
          <Card>
            <TableSkeleton rows={4} cols={5} />
          </Card>
        )
      ) : accounts.length === 0 ? (
        <>
          <StatStrip
            items={[
              { label: '账号总数', value: '0' },
              { label: '健康', value: '0' },
              { label: '槽位占用', value: '0 / 0' },
            ]}
          />
          <Card>
            <EmptyState
              icon={<IconUsers size={24} />}
              title="还没有 B 站账号"
              description="录制需要登录态：用哔哩哔哩 App 扫码，或导入浏览器里已登录账号的 Cookie。登录信息只保存在本节点的数据目录。"
              action={
                <div className="empty__actions">
                  <Button variant="primary" icon={<IconQr size={16} />} onClick={() => setQrOpen(true)}>
                    扫码添加 B 站账号
                  </Button>
                  <Button icon={<IconKey size={16} />} onClick={() => setCookieOpen(true)}>
                    手动导入 Cookie
                  </Button>
                </div>
              }
            />
          </Card>
        </>
      ) : (
        <>
          <StatStrip
            items={[
              { label: '账号总数', value: formatNumber(accounts.length) },
              { label: '健康', value: formatNumber(healthy), tone: healthy > 0 ? 'ok' : 'warn' },
              { label: '冷却中', value: formatNumber(cooling), tone: cooling > 0 ? 'warn' : 'default' },
              { label: '已失效', value: formatNumber(dead), tone: dead > 0 ? 'danger' : 'default' },
              { label: '槽位占用', value: `${formatNumber(used)} / ${formatNumber(totalSlots)}` },
            ]}
          />

          <Card padded={false} className="data-card">
            {/* 表头与数据行共用同一套网格列宽，保证对齐。 */}
            <div className="account-row data-head" aria-hidden="true">
              <span>账号</span>
              <span>状态</span>
              <span>负载</span>
              <span>负责房间</span>
              <span className="data-head__actions">操作</span>
            </div>
            <ul className="data-list">
              {accounts.map((account) => (
                <AccountRow
                  key={account.uid}
                  account={account}
                  capacity={capacity}
                  now={now}
                  highlight={account.uid === highlightUid}
                  rechecking={rechecking.has(account.uid)}
                  onRecheck={() => void recheck(account)}
                  onRemove={() => setRemoveTarget(account)}
                />
              ))}
            </ul>
          </Card>
        </>
      )}

      <QrModal open={qrOpen} onClose={() => setQrOpen(false)} onSuccess={(account) => handleAdded(account, 'qr')} />
      <CookieModal open={cookieOpen} onClose={() => setCookieOpen(false)} onSuccess={(account) => handleAdded(account, 'cookie')} />
      <ConfirmDialog
        open={removeTarget !== null}
        title="移除 B 站账号"
        danger
        confirmLabel="移除"
        busy={removing}
        onConfirm={() => void remove()}
        onCancel={() => {
          if (!removing) setRemoveTarget(null);
        }}
        message={
          <>
            确定移除「{removeTargetName}」（UID {removeTargetUid}）？
            <span className="confirm__detail">它负责的房间会交回调度器重新分配；没有其它健康账号时，这些房间会停止采集。</span>
          </>
        }
      />
    </>
  );
}

function AccountRow({
  account,
  capacity,
  now,
  highlight,
  rechecking,
  onRecheck,
  onRemove,
}: {
  account: AccountItem;
  capacity: number;
  now: number;
  highlight: boolean;
  rechecking: boolean;
  onRecheck: () => void;
  onRemove: () => void;
}) {
  const rowRef = useRef<HTMLLIElement>(null);

  // 从房间页跳转过来时把这一行滚到视野中间。
  useEffect(() => {
    if (highlight) rowRef.current?.scrollIntoView({ block: 'center' });
  }, [highlight]);

  const meta = accountStatusMeta(account.status);
  const name = accountDisplayName(account);
  const used = account.assigned_rooms.length;
  const full = capacity > 0 && used >= capacity;
  const cooling = account.status === 'cooling';
  const remaining = cooling ? formatRemaining(account.cooldown_until_ms, now) : '';
  const initial = name.slice(0, 1).toUpperCase();

  return (
    <li
      ref={rowRef}
      id={`account-${account.uid}`}
      className={cn('account-row', 'data-row', highlight && 'data-row--flash', account.status === 'dead' && 'data-row--danger')}
    >
      <div className="cell-identity">
        <span className="initial-avatar" aria-hidden="true">
          {initial}
        </span>
        <div className="cell-identity__text">
          <span className="cell-identity__title">{name}</span>
          <span className="cell-identity__meta" title={`Cookie 文件：${account.cookie_file || '—'}`}>
            <span className="mono">UID {account.uid}</span>
            <span className="dot-sep" aria-hidden="true">
              ·
            </span>
            <span>{accountSourceLabel(account.source)}</span>
            <span className="dot-sep" aria-hidden="true">
              ·
            </span>
            <span title={formatDateTime(account.updated_at_ms)}>校验于 {formatRelative(account.updated_at_ms, now)}</span>
          </span>
          {account.status_reason && account.status !== 'dead' && (
            <span className="cell-identity__reason" title={account.status_reason}>
              {account.status_reason}
            </span>
          )}
        </div>
      </div>

      <div className="cell-status" data-label="状态">
        <Badge tone={meta.tone} dot pulse={account.status === 'healthy'} title={account.status_reason ?? undefined}>
          {cooling && remaining ? `${meta.label} · ${remaining}` : meta.label}
        </Badge>
        {account.status_reason && account.status === 'dead' && (
          <span className="row-detail row-detail--danger" title={account.status_reason}>
            {account.status_reason}
          </span>
        )}
      </div>

      <div className="cell-load" data-label="负载">
        <span className="load" title={`已占用 ${used} / ${capacity} 个房间槽位`}>
          <code className={cn('code', full && 'code--warn')}>
            {used} / {capacity}
          </code>
          <CapacityBar used={used} total={capacity} />
        </span>
      </div>

      <div className="cell-rooms" data-label="负责房间">
        {account.assigned_rooms.length === 0 ? (
          <span className="muted">未分配房间</span>
        ) : (
          <ul className="room-chips">
            {account.assigned_rooms.map((roomId) => (
              <li key={roomId}>
                <button type="button" className="room-chip mono" title="在「采集房间」中查看" onClick={() => navigate('rooms', { room: String(roomId) })}>
                  {roomId}
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>

      <div className="cell-actions" data-label="操作">
        <Button size="sm" variant="ghost" icon={<IconRefresh size={14} />} loading={rechecking} onClick={onRecheck}>
          重新校验
        </Button>
        <button type="button" className="icon-btn icon-btn--danger" title="移除账号" aria-label={`移除账号 ${name}`} disabled={rechecking} onClick={onRemove}>
          <IconTrash size={16} />
        </button>
      </div>
    </li>
  );
}
