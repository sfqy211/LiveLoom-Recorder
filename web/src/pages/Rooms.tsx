import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent, type ReactNode } from 'react';

import { Badge } from '../components/Badge';
import { Button } from '../components/Button';
import { Avatar } from '../components/Data';
import { EmptyState } from '../components/Feedback';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { Card, PageHeader, StaleNotice, TableSkeleton, UpdatedAt } from '../components/Layout';
import { Switch } from '../components/Switch';
import { IconAlert, IconExternal, IconPlus, IconRadio, IconRefresh, IconTrash } from '../components/icons';
import { useToast } from '../components/Toast';
import { useNow, usePolling, useRefreshToken } from '../hooks/usePolling';
import { api, errorMessage } from '../lib/api';
import { cn } from '../lib/cn';
import { formatRelative } from '../lib/format';
import { isCapturing, parseRoomInput, roomDisplayName, roomPhaseMeta, roomSourceMeta } from '../lib/labels';
import type { PageProps } from '../lib/page';
import { navigate, useIntent } from '../lib/router';
import type { RoomItem } from '../lib/types';

const ROOM_POLL_MS = 5000;
/** 从别的页面跳过来时，目标行的高亮停留时间。 */
const HIGHLIGHT_MS = 3200;

const EMPTY_ROOMS: readonly RoomItem[] = [];

type RoomFilter = 'all' | 'active' | 'paused' | 'hub' | 'local';

const FILTERS: ReadonlyArray<{ id: RoomFilter; label: string }> = [
  { id: 'all', label: '全部' },
  { id: 'active', label: '采集中' },
  { id: 'paused', label: '已暂停' },
  { id: 'hub', label: '中心站默认' },
  { id: 'local', label: '本地添加' },
];

function matchesFilter(room: RoomItem, filter: RoomFilter): boolean {
  switch (filter) {
    case 'active':
      return isCapturing(room);
    case 'paused':
      return !isCapturing(room);
    case 'hub':
      return room.source === 'hub';
    case 'local':
      // 凡不是中心站下发的都算本地添加（含 --room / --config 导入的房间）。
      return room.source !== 'hub';
    default:
      return true;
  }
}

export default function Rooms({ refreshToken }: PageProps) {
  const toast = useToast();
  const poll = usePolling(api.rooms.list, ROOM_POLL_MS);
  const now = useNow(ROOM_POLL_MS);
  useRefreshToken(refreshToken, poll.refresh);

  // 概览页「去添加」带来 add=1：把焦点放进输入框；账号页的房间号带来 room=…：高亮对应行。
  const addIntent = useIntent('add');
  const roomIntent = useIntent('room');
  const inputRef = useRef<HTMLInputElement>(null);
  const [filter, setFilter] = useState<RoomFilter>('all');
  const [highlight, setHighlight] = useState<number | null>(() => (roomIntent && /^\d{1,20}$/.test(roomIntent) ? Number(roomIntent) : null));
  const [roomInput, setRoomInput] = useState('');
  const [remarkInput, setRemarkInput] = useState('');
  const [addError, setAddError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [pending, setPending] = useState<ReadonlySet<number>>(() => new Set());
  const [deleteTarget, setDeleteTarget] = useState<RoomItem | null>(null);
  const [deleting, setDeleting] = useState(false);

  useEffect(() => {
    if (highlight === null) return;
    const timer = window.setTimeout(() => setHighlight(null), HIGHLIGHT_MS);
    return () => window.clearTimeout(timer);
  }, [highlight]);

  useEffect(() => {
    if (addIntent !== null) inputRef.current?.focus();
  }, [addIntent]);

  const rooms = poll.data?.rooms ?? EMPTY_ROOMS;

  const counts = useMemo(() => {
    const result: Record<RoomFilter, number> = { all: rooms.length, active: 0, paused: 0, hub: 0, local: 0 };
    for (const room of rooms) {
      for (const item of FILTERS) {
        if (item.id !== 'all' && matchesFilter(room, item.id)) result[item.id] += 1;
      }
    }
    return result;
  }, [rooms]);

  const visible = useMemo(() => rooms.filter((room) => matchesFilter(room, filter)), [rooms, filter]);

  const markPending = useCallback((roomId: number, on: boolean) => {
    setPending((prev) => {
      const next = new Set(prev);
      if (on) next.add(roomId);
      else next.delete(roomId);
      return next;
    });
  }, []);

  /** 就地改写列表里的一行：乐观更新时只改个别字段，成功后用后端返回的整行覆盖。 */
  const patchRoom = useCallback(
    (roomId: number, patch: Partial<RoomItem>) => {
      poll.setData((prev) =>
        prev ? { rooms: prev.rooms.map((room) => (room.room_id === roomId ? { ...room, ...patch } : room)) } : prev,
      );
    },
    [poll.setData],
  );

  async function submitAdd(event: FormEvent<HTMLFormElement>): Promise<void> {
    event.preventDefault();
    if (adding) return;
    const room = parseRoomInput(roomInput);
    if (!room) {
      setAddError('请输入房间号或哔哩哔哩直播间链接，例如 21452505 或 https://live.bilibili.com/21452505');
      inputRef.current?.focus();
      return;
    }
    setAdding(true);
    setAddError(null);
    try {
      const result = await api.rooms.add(room, remarkInput.trim() || null);
      const created = result.room;
      poll.setData((prev) => (prev && !prev.rooms.some((item) => item.room_id === created.room_id) ? { rooms: [...prev.rooms, created] } : prev));
      setRoomInput('');
      setRemarkInput('');
      setFilter('all');
      setHighlight(created.room_id);
      toast.success(`已添加房间 ${created.room_id}`);
      // 主播昵称、标题、头像由后端异步补全，静默回读一次。
      void poll.refresh(true);
    } catch (error) {
      // 后端的错误信息已经是中文（重复添加、房间不存在等），直接显示在输入框下方。
      setAddError(errorMessage(error));
    } finally {
      setAdding(false);
    }
  }

  async function toggle(room: RoomItem): Promise<void> {
    const next = !room.enabled;
    markPending(room.room_id, true);
    // 乐观更新：开关立刻翻转，失败时回滚，避免等 PATCH 回来前开关「卡住」。
    patchRoom(room.room_id, { enabled: next });
    try {
      const result = await api.rooms.update(room.room_id, { enabled: next });
      patchRoom(room.room_id, result.room);
    } catch (error) {
      patchRoom(room.room_id, { enabled: room.enabled });
      toast.error(errorMessage(error));
    } finally {
      markPending(room.room_id, false);
    }
  }

  async function remove(): Promise<void> {
    const target = deleteTarget;
    if (!target) return;
    const roomId = target.room_id;
    setDeleting(true);
    try {
      await api.rooms.remove(roomId);
      poll.setData((prev) => (prev ? { rooms: prev.rooms.filter((room) => room.room_id !== roomId) } : prev));
      toast.success(`已删除房间 ${roomDisplayName(target)}`);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setDeleting(false);
      setDeleteTarget(null);
    }
  }

  // 先算成字符串再进 JSX：JSX 子节点里 TS 不做空值收窄。
  const deleteTargetName = deleteTarget ? roomDisplayName(deleteTarget) : '';
  const deleteTargetId = deleteTarget ? deleteTarget.room_id : 0;

  return (
    <>
      <PageHeader
        title="采集房间"
        description="要采集的直播间。可以手动添加，也可以在已连接中心站时同步默认房间。"
        actions={<UpdatedAt at={poll.updatedAt} now={now} loading={poll.loading && poll.data === null} />}
      />
      <StaleNotice error={poll.error} hasData={poll.data !== null} onRetry={() => void poll.refresh(false)} />

      <form className="quick-add" onSubmit={(event) => void submitAdd(event)} noValidate aria-label="添加采集房间">
        <label className="quick-add__main">
          <span className="quick-add__icon" aria-hidden="true">
            <IconPlus size={16} />
          </span>
          <input
            ref={inputRef}
            className="input"
            name="room"
            inputMode="url"
            autoComplete="off"
            spellCheck={false}
            placeholder="房间号或直播间链接，例如 21452505、https://live.bilibili.com/21452505"
            value={roomInput}
            onChange={(event) => {
              setRoomInput(event.target.value);
              if (addError) setAddError(null);
            }}
            aria-invalid={addError ? true : undefined}
            aria-describedby={addError ? 'quick-add-error' : undefined}
            disabled={adding}
          />
        </label>
        <input
          className="input quick-add__remark"
          name="remark"
          maxLength={64}
          autoComplete="off"
          placeholder="备注（可选）"
          value={remarkInput}
          onChange={(event) => setRemarkInput(event.target.value)}
          aria-label="备注（可选）"
          disabled={adding}
        />
        <Button type="submit" variant="primary" loading={adding} icon={<IconPlus size={16} />}>
          添加房间
        </Button>
        {addError && (
          <p className="quick-add__error" id="quick-add-error" role="alert">
            {addError}
          </p>
        )}
      </form>

      <div className="pills" role="tablist" aria-label="房间筛选">
        {FILTERS.map((item) => {
          const active = item.id === filter;
          return (
            <button
              key={item.id}
              type="button"
              role="tab"
              aria-selected={active}
              className={cn('pill', active && 'pill--active')}
              onClick={() => setFilter(item.id)}
            >
              {item.label}
              <span className={cn('pill__count', active && 'pill__count--active')}>{counts[item.id]}</span>
            </button>
          );
        })}
      </div>

      {poll.data === null ? (
        poll.error ? (
          <Card>
            <EmptyState
              icon={<IconAlert size={22} />}
              title="暂时拿不到房间列表"
              description={poll.error.message}
              action={
                <Button variant="primary" onClick={() => void poll.refresh(false)} icon={<IconRefresh size={16} />}>
                  重试
                </Button>
              }
            />
          </Card>
        ) : (
          <Card>
            <TableSkeleton rows={4} cols={5} />
          </Card>
        )
      ) : visible.length === 0 ? (
        <Card>
          {rooms.length === 0 ? (
            <EmptyState
              icon={<IconRadio size={24} />}
              title="还没有采集房间"
              description="在上方输入房间号或直播间链接添加第一个房间；已连接中心站时，也可以在「运行概览」里点击「立即同步」拉取默认房间。"
              action={
                <Button variant="primary" icon={<IconPlus size={16} />} onClick={() => inputRef.current?.focus()}>
                  添加房间
                </Button>
              }
            />
          ) : (
            <EmptyState
              compact
              title="没有符合条件的房间"
              action={
                <Button size="sm" variant="ghost" onClick={() => setFilter('all')}>
                  查看全部
                </Button>
              }
            />
          )}
        </Card>
      ) : (
        <Card padded={false} className="data-card">
          {/* 表头与数据行共用同一套网格列宽，保证对齐。 */}
          <div className="room-row data-head" aria-hidden="true">
            <span>房间</span>
            <span>状态</span>
            <span>负责账号</span>
            <span className="data-head__center">启用</span>
            <span className="data-head__actions">操作</span>
          </div>
          <ul className="data-list">
            {visible.map((room) => (
              <RoomRow
                key={room.room_id}
                room={room}
                now={now}
                highlight={room.room_id === highlight}
                busy={pending.has(room.room_id)}
                onToggle={() => void toggle(room)}
                onDelete={() => setDeleteTarget(room)}
              />
            ))}
          </ul>
        </Card>
      )}

      <ConfirmDialog
        open={deleteTarget !== null}
        title="删除采集房间"
        danger
        confirmLabel="删除"
        busy={deleting}
        onConfirm={() => void remove()}
        onCancel={() => {
          if (!deleting) setDeleteTarget(null);
        }}
        message={
          <>
            确定删除「{deleteTargetName}」（房间 {deleteTargetId}）？
            <span className="confirm__detail">删除后停止采集该房间；如果是中心站默认房间，之后也不会再被同步回来。</span>
          </>
        }
      />
    </>
  );
}

function RoomRow({
  room,
  now,
  highlight,
  busy,
  onToggle,
  onDelete,
}: {
  room: RoomItem;
  now: number;
  highlight: boolean;
  busy: boolean;
  onToggle: () => void;
  onDelete: () => void;
}) {
  const rowRef = useRef<HTMLLIElement>(null);

  // 从账号页跳转过来、或刚添加成功时，把这一行滚到视野中间。
  useEffect(() => {
    if (highlight) rowRef.current?.scrollIntoView({ block: 'center' });
  }, [highlight]);

  const phase = roomPhaseMeta(room);
  const source = roomSourceMeta(room.source);
  const name = roomDisplayName(room);
  // 设了备注时把主播名放在旁边，备注再怎么写都知道实际录的是谁。
  const streamer = room.remark?.trim() && room.streamer_name?.trim() && room.streamer_name.trim() !== name ? room.streamer_name.trim() : null;

  return (
    <li ref={rowRef} id={`room-${room.room_id}`} className={cn('room-row', 'data-row', highlight && 'data-row--flash')}>
      <div className="cell-identity">
        <Avatar src={room.avatar_url} name={room.streamer_name ?? room.remark} size={44} />
        <div className="cell-identity__text">
          <span className="cell-identity__title">
            {name}
            {streamer && <span className="cell-identity__alias">{streamer}</span>}
          </span>
          <span className="cell-identity__meta">
            <a className="room-link mono" href={`https://live.bilibili.com/${room.room_id}`} target="_blank" rel="noopener noreferrer" title="在哔哩哔哩打开直播间">
              {room.room_id}
              <IconExternal size={12} />
            </a>
            {room.title && (
              <>
                <span className="dot-sep" aria-hidden="true">
                  ·
                </span>
                <span className="truncate" title={room.title}>
                  {room.title}
                </span>
              </>
            )}
          </span>
        </div>
      </div>

      <div className="cell-status" data-label="状态">
        <div className="badge-row">
          <Badge tone={phase.tone} dot pulse={phase.active}>
            {phase.label}
          </Badge>
          <Badge tone={source.tone} outline>
            {source.label}
          </Badge>
          {room.guild && (
            <Badge tone="accent" outline className="badge--guild" title={`所属公会：${room.guild}`}>
              {room.guild}
            </Badge>
          )}
        </div>
        <RoomStatusDetail room={room} now={now} />
      </div>

      <div className="cell-account" data-label="负责账号">
        {room.assigned_uid !== null ? (
          <button type="button" className="uid-link mono" title="在「B 站账号池」中查看" onClick={() => navigate('accounts', { uid: String(room.assigned_uid) })}>
            {room.assigned_uid}
          </button>
        ) : (
          <span className="muted">{room.phase === 'waiting_slot' ? '等待分配' : '未分配'}</span>
        )}
      </div>

      <div className="cell-toggle" data-label="启用">
        <Switch checked={room.enabled} onChange={onToggle} busy={busy} label={`${room.enabled ? '暂停' : '启用'}房间 ${room.room_id}`} />
      </div>

      <div className="cell-actions cell-actions--end" data-label="操作">
        <button type="button" className="icon-btn icon-btn--danger" title="删除房间" aria-label={`删除房间 ${room.room_id}`} disabled={busy} onClick={onDelete}>
          <IconTrash size={16} />
        </button>
      </div>
    </li>
  );
}

/** 徽标下面的一行补充说明：出了什么错、什么时候重试、最后一次心跳。 */
function RoomStatusDetail({ room, now }: { room: RoomItem; now: number }): ReactNode {
  if (!room.enabled) return null;
  if (room.last_error) {
    return (
      <span className="row-detail row-detail--danger" title={room.last_error}>
        <IconAlert size={12} />
        {room.last_error}
      </span>
    );
  }
  if (room.phase === 'retrying' && room.next_retry_at_ms) return <span className="row-detail">{formatRelative(room.next_retry_at_ms, now, '')}重试</span>;
  if (room.phase === 'connected' && room.last_heartbeat_ms) return <span className="row-detail">心跳 {formatRelative(room.last_heartbeat_ms, now)}</span>;
  if (room.phase === 'waiting_for_live') return <span className="row-detail">主播未开播，自动等待</span>;
  if (room.phase === 'waiting_slot') return <span className="row-detail">没有空闲的账号槽位</span>;
  if (room.phase === 'stopped') return <span className="row-detail row-detail--danger">没有可用的健康账号</span>;
  return null;
}
