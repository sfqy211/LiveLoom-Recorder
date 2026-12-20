import { useState } from 'react';

import { Badge } from '../components/Badge';
import { Button } from '../components/Button';
import { EmptyState } from '../components/Feedback';
import { CapacityBar, Kv } from '../components/Data';
import { KpiCard, KpiSkeleton, PageHeader, StaleNotice } from '../components/Layout';
import { IconActivity, IconCheck, IconChevronRight, IconLink, IconRadio, IconRefresh, IconServer, IconUpload, IconUsers, IconZap } from '../components/icons';
import { useToast } from '../components/Toast';
import { useNow, usePolling, useRefreshToken } from '../hooks/usePolling';
import { api, errorMessage } from '../lib/api';
import { cn } from '../lib/cn';
import { formatDateTime, formatNumber, formatRelative, formatUptime } from '../lib/format';
import type { PageProps } from '../lib/page';
import { navigate } from '../lib/router';
import type { HubStatus, StatusResponse } from '../lib/types';

const STATUS_POLL_MS = 3000;

type Busy = 'test' | 'sync' | 'flush' | null;

function hubModeLabel(hub: HubStatus): string {
  switch (hub.mode) {
    case 'server':
      return '中心站（HTTPS）';
    case 'socket':
      return '中心站（Unix Socket）';
    case 'none':
      return '未配置';
    default:
      return String(hub.mode);
  }
}

export default function Overview({ refreshToken }: PageProps) {
  const toast = useToast();
  const poll = usePolling(api.status, STATUS_POLL_MS);
  const now = useNow(STATUS_POLL_MS);
  const [busy, setBusy] = useState<Busy>(null);
  useRefreshToken(refreshToken, poll.refresh);

  const status = poll.data;

  async function run(kind: Exclude<Busy, null>, action: () => Promise<string>): Promise<void> {
    setBusy(kind);
    try {
      toast.success(await action());
      await poll.refresh(true);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setBusy(null);
    }
  }

  const testHub = (): Promise<void> =>
    run('test', async () => {
      const result = await api.hub.test();
      if (!result.ok) throw new Error(result.message || '连接测试失败');
      return `连接成功：${result.message}（${formatNumber(result.latency_ms)} ms）`;
    });

  const syncHub = (): Promise<void> =>
    run('sync', async () => {
      const result = await api.hub.sync();
      if (!result.ok) throw new Error(result.message || '同步失败');
      return `${result.message || '同步完成'}（${formatNumber(result.synced_count)} 个房间）`;
    });

  const flush = (): Promise<void> =>
    run('flush', async () => {
      const result = await api.uploadFlush();
      if (!result.ok) throw new Error(result.message || '上传失败');
      return `${result.message || '上传完成'}（已上传 ${formatNumber(result.uploaded_batches)} 个批次）`;
    });

  return (
    <>
      <PageHeader
        title="运行概览"
        actions={
          <span className="updated-at">
            <IconActivity size={14} />
            {poll.updatedAt ? `更新于 ${formatRelative(poll.updatedAt, now, '')}` : status ? '—' : '加载中'}
          </span>
        }
      />
      <StaleNotice error={poll.error} hasData={status !== null} onRetry={() => void poll.refresh(false)} />

      {status === null ? (
        poll.error ? (
          <EmptyState
            icon={<IconRefresh size={22} />}
            title="暂时拿不到节点状态"
            description={poll.error.message}
            action={
              <Button variant="primary" onClick={() => void poll.refresh(false)} icon={<IconRefresh size={16} />}>
                重试
              </Button>
            }
          />
        ) : (
          <section className="kpi-grid">
            {Array.from({ length: 5 }, (_, index) => (
              <KpiSkeleton key={index} />
            ))}
          </section>
        )
      ) : (
        <>
          {(!status.hub || status.hub.mode === 'none' || status.accounts_summary.total === 0) && <Onboarding status={status} />}
          <section className="kpi-grid">
            <NodeCard status={status} />
            <HubCard status={status} now={now} busy={busy} onTest={() => void testHub()} onSync={() => void syncHub()} />
            <AccountsCard status={status} />
            <RoomsCard status={status} />
            <QueueCard status={status} now={now} busy={busy} onFlush={() => void flush()} />
          </section>
        </>
      )}
    </>
  );
}

function Onboarding({ status }: { status: StatusResponse }) {
  const hubDone = status.hub.mode !== 'none';
  const accountDone = status.accounts_summary.total > 0;
  const roomDone = status.rooms_summary.total > 0;

  const missing = [!hubDone && '中心站连接', !accountDone && 'B 站账号'].filter(Boolean) as string[];

  const steps = [
    {
      title: '配置中心站连接',
      description: '填写 LiveLoom Web 的 HTTPS 地址或 Unix Socket 路径，并设置节点令牌。',
      done: hubDone,
      action: hubDone ? '查看' : '去配置',
      go: () => navigate('settings'),
    },
    {
      title: '扫码登录 B 站账号',
      description: '录制需要登录态：用哔哩哔哩 App 扫码，或直接导入已有 Cookie。',
      done: accountDone,
      action: accountDone ? '管理' : '去登录',
      go: () => navigate('accounts', { add: 'qr' }),
    },
    {
      title: '添加采集房间',
      description: '输入房间号或直播间链接；已连接中心站时也可以直接同步默认房间。',
      done: roomDone,
      action: roomDone ? '管理' : '去添加',
      go: () => navigate('rooms', { add: '1' }),
    },
  ];

  return (
    <section className="onboarding" aria-label="快速开始">
      <div className="onboarding__intro">
        <span className="onboarding__badge">
          <IconRadio size={14} />
          快速开始
        </span>
        <h3 className="onboarding__title">三步让节点跑起来</h3>
        <p className="onboarding__description">
          {missing.length > 0 ? `还缺少${missing.join('与')}，完成后即可开始采集弹幕与文本。` : '基本配置已就绪，可继续补充房间。'}
        </p>
      </div>
      <ol className="onboarding__steps">
        {steps.map((step, index) => (
          <li className={cn('step', step.done && 'step--done')} key={step.title}>
            <span className="step__index" aria-hidden="true">
              {step.done ? <IconCheck size={14} /> : index + 1}
            </span>
            <div className="step__body">
              <div className="step__head">
                <span className="step__title">{step.title}</span>
                <Badge tone={step.done ? 'ok' : 'warn'}>{step.done ? '已完成' : '待完成'}</Badge>
              </div>
              <p className="step__description">{step.description}</p>
            </div>
            <button type="button" className="btn btn--secondary btn--sm step__action" onClick={step.go}>
              {step.action}
              <IconChevronRight size={14} />
            </button>
          </li>
        ))}
      </ol>
    </section>
  );
}

function NodeCard({ status }: { status: StatusResponse }) {
  return (
    <KpiCard
      tone="accent"
      icon={<IconActivity size={18} />}
      title="节点状态"
      badge={
        <Badge tone={status.running ? 'ok' : 'muted'} dot pulse={status.running}>
          {status.running ? '运行中' : '未运行'}
        </Badge>
      }
      value={formatUptime(status.uptime_secs)}
      caption="运行时长"
      rows={
        <Kv
          items={[
            { label: 'PID', value: formatNumber(status.pid), mono: true },
            { label: '版本', value: status.version || '—', mono: true },
            { label: '数据目录', value: status.state_dir || '—', mono: true, title: status.state_dir ?? undefined },
          ]}
        />
      }
    />
  );
}

function HubCard({
  status,
  now,
  busy,
  onTest,
  onSync,
}: {
  status: StatusResponse;
  now: number;
  busy: Busy;
  onTest: () => void;
  onSync: () => void;
}) {
  const hub = status.hub;
  const configured = hub.mode !== 'none';

  const badge = !configured ? (
    <Badge tone="muted">未配置</Badge>
  ) : hub.connected ? (
    <Badge tone="ok" dot pulse>
      已连接
    </Badge>
  ) : (
    <Badge tone="warn" dot>
      未连接
    </Badge>
  );

  return (
    <KpiCard
      tone="info"
      icon={<IconServer size={18} />}
      title="中心站连接"
      badge={badge}
      value={hubModeLabel(hub)}
      caption={hub.mode === 'server' ? '通过 HTTPS 向中心站上传批次' : hub.mode === 'socket' ? '通过共享卷 Unix Socket 上传' : '尚未填写中心站地址'}
      rows={
        <Kv
          items={[
            ...(hub.server_url
              ? [{ label: '服务地址', value: hub.server_url, mono: true, title: hub.server_url ?? undefined }]
              : []),
            ...(hub.socket_path
              ? [{ label: 'Socket 路径', value: hub.socket_path, mono: true, title: hub.socket_path ?? undefined }]
              : []),
            {
              label: '节点令牌',
              value: hub.token_configured ? <code className="code">{hub.token_masked ?? '已配置'}</code> : '未配置',
            },
            { label: '最近检测', value: formatRelative(hub.last_check_ms, now) },
            {
              label: '默认房间',
              value: `${formatNumber(hub.default_rooms_count)} 个${hub.default_rooms_sync_ms ? ` · 同步于 ${formatRelative(hub.default_rooms_sync_ms, now)}` : ''}`,
            },
            ...(hub.last_error ? [{ label: '最近错误', value: hub.last_error, danger: true, title: hub.last_error ?? undefined }] : []),
          ]}
        />
      }
      actions={
        <>
          <Button size="sm" variant="secondary" onClick={onTest} loading={busy === 'test'} disabled={(busy !== null && busy !== 'test') || !configured} icon={<IconLink size={14} />}>
            测试连接
          </Button>
          <Button size="sm" variant="secondary" onClick={onSync} loading={busy === 'sync'} disabled={(busy !== null && busy !== 'sync') || !configured} icon={<IconRefresh size={14} />}>
            立即同步
          </Button>
          <button type="button" className="link-btn" onClick={() => navigate('settings')}>
            设置
          </button>
        </>
      }
    />
  );
}

function AccountsCard({ status }: { status: StatusResponse }) {
  const summary = status.accounts_summary;
  return (
    <KpiCard
      tone="ok"
      icon={<IconUsers size={18} />}
      title="B 站账号池"
      badge={<Badge tone={summary.healthy > 0 ? 'ok' : 'warn'}>{summary.healthy > 0 ? '可用' : '无可用账号'}</Badge>}
      value={
        <>
          {formatNumber(summary.healthy)}
          <span className="kpi__unit">/ {formatNumber(summary.total)} 健康</span>
        </>
      }
      caption="健康账号 / 账号总数"
      rows={
        <>
          <Kv
            items={[
              { label: '冷却中', value: formatNumber(summary.cooling) },
              { label: '已失效', value: formatNumber(summary.dead) },
              {
                label: '槽位',
                value: (
                  <>
                    <code className="code">
                      {formatNumber(summary.capacity_used)} / {formatNumber(summary.capacity_total)}
                    </code>
                    <CapacityBar used={summary.capacity_used} total={summary.capacity_total} />
                  </>
                ),
              },
            ]}
          />
        </>
      }
      actions={
        <button type="button" className="link-btn" onClick={() => navigate('accounts')}>
          管理账号
          <IconChevronRight size={14} />
        </button>
      }
    />
  );
}

function RoomsCard({ status }: { status: StatusResponse }) {
  const summary = status.rooms_summary;
  return (
    <KpiCard
      tone="violet"
      icon={<IconRadio size={18} />}
      title="采集房间"
      badge={<Badge tone={summary.connected > 0 ? 'ok' : 'muted'}>{summary.enabled > 0 ? `${formatNumber(summary.enabled)} 个启用` : '无启用房间'}</Badge>}
      value={
        <>
          {formatNumber(summary.connected)}
          <span className="kpi__unit">已连接</span>
        </>
      }
      caption="正在采集的直播间"
      rows={
        <Kv
          items={[
            { label: '等待开播', value: formatNumber(summary.waiting_for_live) },
            { label: '重试中', value: formatNumber(summary.retrying), danger: summary.retrying > 0 },
            { label: '等待槽位', value: formatNumber(summary.waiting_slot), danger: summary.waiting_slot > 0 },
            { label: '已暂停', value: formatNumber(summary.paused) },
            { label: '房间总数', value: formatNumber(summary.total) },
          ]}
        />
      }
      actions={
        <button type="button" className="link-btn" onClick={() => navigate('rooms')}>
          管理房间
          <IconChevronRight size={14} />
        </button>
      }
    />
  );
}

function QueueCard({ status, now, busy, onFlush }: { status: StatusResponse; now: number; busy: Busy; onFlush: () => void }) {
  const queue = status.queue;
  const hasIssue = queue.rejected_batches > 0 || queue.dropped_events > 0 || !!queue.upload_error;
  const buffered = queue.queued_observations + queue.unresolved_observations;

  return (
    <KpiCard
      tone="warn"
      icon={<IconUpload size={18} />}
      title="上传队列"
      badge={<Badge tone={hasIssue ? 'danger' : queue.pending_batches > 0 ? 'warn' : 'ok'} dot>
        {hasIssue ? '有异常' : queue.pending_batches > 0 ? '待上传' : '正常'}
      </Badge>}
      value={
        <>
          {formatNumber(queue.sent_batches)}
          <span className="kpi__unit">已发送批次</span>
        </>
      }
      caption="累计成功上传"
      rows={
        <Kv
          items={[
            { label: '待发批次', value: formatNumber(queue.pending_batches) },
            { label: '缓冲事件', value: formatNumber(buffered), title: `已入队 ${queue.queued_observations} · 待归集 ${queue.unresolved_observations}` },
            { label: '被拒批次', value: formatNumber(queue.rejected_batches), danger: queue.rejected_batches > 0 },
            { label: '丢弃事件', value: formatNumber(queue.dropped_events), danger: queue.dropped_events > 0 },
            { label: '上次上传', value: formatRelative(queue.last_upload_ms, now) },
            ...(queue.upload_error ? [{ label: '上传错误', value: queue.upload_error, danger: true, title: queue.upload_error ?? undefined }] : []),
          ]}
        />
      }
      actions={
        <>
          <Button size="sm" variant="secondary" onClick={onFlush} loading={busy === 'flush'} disabled={(busy !== null && busy !== 'flush') || status.hub.mode === 'none'} icon={<IconZap size={14} />}>
            立即 Flush
          </Button>
          <span className="kpi__hint" title={queue.last_upload_ms ? formatDateTime(queue.last_upload_ms) : undefined}>
            {queue.last_upload_ms ? `上次 ${formatDateTime(queue.last_upload_ms)}` : '尚未上传'}
          </span>
        </>
      }
    />
  );
}
