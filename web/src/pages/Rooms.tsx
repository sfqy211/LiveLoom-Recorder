import { useCallback, useEffect, useMemo, useRef, useState, type Dispatch, type FormEvent, type ReactNode, type SetStateAction } from 'react';

import { Badge } from '../components/Badge';
import { Button } from '../components/Button';
import { Avatar, Kv } from '../components/Data';
import { EmptyState } from '../components/Feedback';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { Card, PageHeader, StaleNotice, TableSkeleton, UpdatedAt } from '../components/Layout';
import { Switch } from '../components/Switch';
import { IconAlert, IconExternal, IconPlus, IconRadio, IconRefresh, IconSliders, IconSparkles, IconTrash } from '../components/icons';
import { useToast } from '../components/Toast';
import { useNow, usePolling, useRefreshToken } from '../hooks/usePolling';
import { api, errorMessage } from '../lib/api';
import { cn } from '../lib/cn';
import { formatCompact, formatMinutes, formatNumber, formatRelative } from '../lib/format';
import {
  isCapturing,
  OVERRIDE_OPTIONS,
  parseRoomInput,
  pipelineStageMeta,
  roomDisplayName,
  roomOverrideHint,
  roomOverrideLabel,
  roomPhaseMeta,
  roomSourceMeta,
  type RoomOverride,
} from '../lib/labels';
import type { PageProps } from '../lib/page';
import { navigate, useIntent } from '../lib/router';
import type { PipelineRoomStatus, RoomItem, RoomPatch } from '../lib/types';

const ROOM_POLL_MS = 5000;
/** 从别的页面跳过来时，目标行的高亮停留时间。 */
const HIGHLIGHT_MS = 3200;
/** Toast 里展示解析摘要的上限，免得一整篇报告糊满屏幕。 */
const SUMMARY_LIMIT = 120;

const EMPTY_ROOMS: readonly RoomItem[] = [];

type RoomFilter = 'all' | 'active' | 'paused' | 'hub' | 'local';

const FILTERS: ReadonlyArray<{ id: RoomFilter; label: string }> = [
  { id: 'all', label: '全部' },
  { id: 'active', label: '采集中' },
  { id: 'paused', label: '已暂停' },
  { id: 'hub', label: '中心站默认' },
  { id: 'local', label: '本地添加' },
];

/** 房间级管线开关落在 `RoomItem` 的哪两个字段上。 */
type OverrideKey = 'audio_subtitle_enabled' | 'ai_analysis_enabled';

const OVERRIDE_META: Readonly<Record<OverrideKey, { label: string; capability: string }>> = {
  audio_subtitle_enabled: { label: '字幕识别', capability: '运行字幕识别' },
  ai_analysis_enabled: { label: 'AI 解析', capability: '运行 AI 解析' },
};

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

/** 往「正在处理中的房间 id」集合里加一个 / 删一个。 */
function setMembership(setter: Dispatch<SetStateAction<ReadonlySet<number>>>, roomId: number, on: boolean): void {
  setter((prev) => {
    const next = new Set(prev);
    if (on) next.add(roomId);
    else next.delete(roomId);
    return next;
  });
}

function truncate(text: string, limit: number): string {
  const chars = [...text];
  return chars.length > limit ? `${chars.slice(0, limit).join('')}…` : text;
}

/**
 * 「立即解析」现在能不能用。能用返回 null，否则返回给用户看的原因。
 * 按钮始终可点，不能用时点一下把原因说清楚，并顺手展开管线设置。
 */
function analyzeBlockReason(room: RoomItem): string | null {
  if (!room.enabled) return '房间已暂停：重新启用后才能触发 AI 解析';
  if (room.pipeline?.ai_analysis_active || room.ai_analysis_enabled === true) return null;
  if (room.ai_analysis_enabled === false) return '这个房间已单独关闭 AI 解析：在管线设置里改回「跟随全局」或「强制开启」';
  return 'AI 解析尚未启用：在「节点与管线设置」里打开全局开关，或在这个房间的管线设置里选择「强制开启」';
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
  // 阶段二：展开着管线设置的行、正在「立即解析」的行。
  const [expanded, setExpanded] = useState<ReadonlySet<number>>(() => new Set());
  const [analyzing, setAnalyzing] = useState<ReadonlySet<number>>(() => new Set());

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
    setMembership(setPending, roomId, on);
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

  /** 展开 / 收起某一行的管线设置。 */
  const toggleExpanded = useCallback((roomId: number) => {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(roomId)) next.delete(roomId);
      else next.add(roomId);
      return next;
    });
  }, []);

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

  /** 房间级三态开关：null = 跟随全局，true / false = 这个房间单独指定。同样是乐观更新、失败回滚。 */
  async function setOverride(room: RoomItem, key: OverrideKey, value: RoomOverride): Promise<void> {
    const previous = room[key] ?? null;
    if (previous === value) return;
    const request: RoomPatch = key === 'audio_subtitle_enabled' ? { audio_subtitle_enabled: value } : { ai_analysis_enabled: value };
    const change = (override: RoomOverride): Partial<RoomItem> =>
      key === 'audio_subtitle_enabled' ? { audio_subtitle_enabled: override } : { ai_analysis_enabled: override };
    markPending(room.room_id, true);
    patchRoom(room.room_id, change(value));
    try {
      const result = await api.rooms.update(room.room_id, request);
      patchRoom(room.room_id, result.room);
      toast.success(`「${roomDisplayName(room)}」的${OVERRIDE_META[key].label}已设为${roomOverrideLabel(value)}`);
    } catch (error) {
      patchRoom(room.room_id, change(previous));
      toast.error(errorMessage(error));
    } finally {
      markPending(room.room_id, false);
    }
  }

  /** 立即对房间当前场次的字幕与弹幕做一次 AI 解析。 */
  async function analyzeNow(room: RoomItem): Promise<void> {
    const blocked = analyzeBlockReason(room);
    if (blocked) {
      toast.info(blocked);
      // 用不了多半是因为开关没开：把管线设置展开，用户当场就能改。
      if (room.enabled) setExpanded((prev) => new Set(prev).add(room.room_id));
      return;
    }
    const name = roomDisplayName(room);
    setMembership(setAnalyzing, room.room_id, true);
    try {
      const result = await api.rooms.analyzeNow(room.room_id);
      const summary = result.report_summary?.trim();
      if (result.ok) {
        toast.success(summary ? truncate(`解析完成：${summary}`, SUMMARY_LIMIT) : result.message || `已对「${name}」完成一次 AI 解析`);
      } else {
        toast.error(result.message || `「${name}」解析失败`);
      }
      // 解析会刷新报告数与 Token 用量，静默回读一次。
      void poll.refresh(true);
    } catch (error) {
      toast.error(errorMessage(error));
    } finally {
      setMembership(setAnalyzing, room.room_id, false);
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
      setMembership(setExpanded, roomId, false);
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
        description="要采集的直播间。可以手动添加，也可以在已连接中心站时同步默认房间；字幕识别与 AI 解析可以按房间单独设置。"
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
                expanded={expanded.has(room.room_id)}
                analyzing={analyzing.has(room.room_id)}
                onToggle={() => void toggle(room)}
                onAnalyze={() => void analyzeNow(room)}
                onToggleExpand={() => toggleExpanded(room.room_id)}
                onOverride={(key, value) => void setOverride(room, key, value)}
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
  expanded,
  analyzing,
  onToggle,
  onAnalyze,
  onToggleExpand,
  onOverride,
  onDelete,
}: {
  room: RoomItem;
  now: number;
  highlight: boolean;
  busy: boolean;
  /** 管线设置是否展开。 */
  expanded: boolean;
  /** 「立即解析」进行中。 */
  analyzing: boolean;
  onToggle: () => void;
  onAnalyze: () => void;
  onToggleExpand: () => void;
  onOverride: (key: OverrideKey, value: RoomOverride) => void;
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
  const panelId = `room-${room.room_id}-pipeline`;
  // 「立即解析」用不了时按钮不置灰，原因放在悬停提示里，点了再用 Toast 说明。
  const analyzeReason = analyzeBlockReason(room);

  return (
    <li ref={rowRef} id={`room-${room.room_id}`} className={cn('room-row', 'data-row', highlight && 'data-row--flash', expanded && 'room-row--expanded')}>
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
        <RoomPipelineBadges pipeline={room.pipeline ?? null} />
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
        <Button
          size="sm"
          variant="ghost"
          icon={<IconSparkles size={14} />}
          loading={analyzing}
          onClick={onAnalyze}
          title={analyzeReason ?? '立即用这个房间当前场次的字幕与弹幕做一次 AI 解析'}
        >
          立即解析
        </Button>
        <Button
          size="sm"
          variant="ghost"
          iconOnly
          icon={<IconSliders size={16} />}
          className={cn(expanded && 'btn--on')}
          aria-expanded={expanded}
          aria-controls={expanded ? panelId : undefined}
          aria-label={`房间 ${room.room_id} 的管线设置`}
          title="管线设置：这个房间的字幕识别 / AI 解析开关与运行统计"
          onClick={onToggleExpand}
        />
        <button type="button" className="icon-btn icon-btn--danger" title="删除房间" aria-label={`删除房间 ${room.room_id}`} disabled={busy} onClick={onDelete}>
          <IconTrash size={16} />
        </button>
      </div>

      {expanded && <RoomPipelinePanel id={panelId} room={room} now={now} busy={busy} onOverride={onOverride} />}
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

/**
 * 状态列里的阶段二管线徽标，只有这个房间真的开了字幕识别或 AI 解析（或者出过错）才出现：
 * [字幕 ASR] [转写中] 12 片 · 跳过静音 3   [AI 解析] [分析中] 2 份报告 · 12.3k Token
 */
function RoomPipelineBadges({ pipeline }: { pipeline: PipelineRoomStatus | null }): ReactNode {
  if (!pipeline) return null;
  const failed = pipeline.stage === 'error' || Boolean(pipeline.last_error);
  if (!pipeline.audio_subtitle_active && !pipeline.ai_analysis_active && !failed) return null;

  // `stage` 是整条管线所处的环节：抽音 / 转写归到字幕那一行，分析归到 AI 那一行。
  const stage = pipelineStageMeta(pipeline.stage);
  const asrStage = pipeline.stage !== 'analyzing' && pipeline.stage !== 'error' ? stage : null;
  const aiStage = pipeline.stage === 'analyzing' ? stage : null;

  return (
    <div className="pipe-row">
      {pipeline.audio_subtitle_active && (
        <span className="pipe-row__group">
          <Badge tone="violet" outline title="音频字幕识别已对这个房间生效">
            字幕 ASR
          </Badge>
          {asrStage && (
            <Badge tone={asrStage.tone} dot pulse={asrStage.active}>
              {asrStage.label}
            </Badge>
          )}
          <span className="pipe-row__stats" title={`已处理 ${formatNumber(pipeline.chunks_processed)} 个音频分片，其中 ${formatNumber(pipeline.chunks_skipped_silence)} 个因静音跳过`}>
            {formatNumber(pipeline.chunks_processed)} 片 · 跳过静音 {formatNumber(pipeline.chunks_skipped_silence)}
          </span>
        </span>
      )}
      {pipeline.ai_analysis_active && (
        <span className="pipe-row__group">
          <Badge tone="violet" outline title="AI 解析已对这个房间生效">
            AI 解析
          </Badge>
          {aiStage && (
            <Badge tone={aiStage.tone} dot pulse={aiStage.active}>
              {aiStage.label}
            </Badge>
          )}
          <span className="pipe-row__stats" title={`已生成 ${formatNumber(pipeline.reports_produced)} 份解析报告，累计 ${formatNumber(pipeline.chat_tokens_used)} Token`}>
            {formatNumber(pipeline.reports_produced)} 份报告 · {formatCompact(pipeline.chat_tokens_used)} Token
          </span>
        </span>
      )}
      {failed && (
        <Badge tone="danger" dot title={pipeline.last_error ?? '管线最近一次出错，详情见日志'}>
          管线出错
        </Badge>
      )}
      {pipeline.last_error && (
        <span className="row-detail row-detail--danger pipe-row__error" title={pipeline.last_error}>
          <IconAlert size={12} />
          {pipeline.last_error}
        </span>
      )}
    </div>
  );
}

/**
 * 展开后的管线设置行：两个三态开关 + 这个房间的实时运行统计。
 */
function RoomPipelinePanel({
  id,
  room,
  now,
  busy,
  onOverride,
}: {
  id: string;
  room: RoomItem;
  now: number;
  busy: boolean;
  onOverride: (key: OverrideKey, value: RoomOverride) => void;
}) {
  const pipeline = room.pipeline ?? null;
  const stage = pipeline ? pipelineStageMeta(pipeline.stage) : null;

  return (
    <div className="room-detail" id={id}>
      <div className="room-detail__overrides">
        <OverrideControl
          idPrefix={`room-${room.room_id}-asr`}
          label={OVERRIDE_META.audio_subtitle_enabled.label}
          capability={OVERRIDE_META.audio_subtitle_enabled.capability}
          value={room.audio_subtitle_enabled ?? null}
          busy={busy}
          onChange={(value) => onOverride('audio_subtitle_enabled', value)}
        />
        <OverrideControl
          idPrefix={`room-${room.room_id}-ai`}
          label={OVERRIDE_META.ai_analysis_enabled.label}
          capability={OVERRIDE_META.ai_analysis_enabled.capability}
          value={room.ai_analysis_enabled ?? null}
          busy={busy}
          onChange={(value) => onOverride('ai_analysis_enabled', value)}
        />
      </div>

      {pipeline && stage ? (
        <div className="room-detail__stats">
          <div className="room-detail__stats-head">
            <span className="room-detail__stats-title">运行统计</span>
            <Badge tone={stage.tone} dot pulse={stage.active}>
              {stage.label}
            </Badge>
          </div>
          <Kv
            className="pipe-kv"
            items={[
              { label: '已处理分片', value: formatNumber(pipeline.chunks_processed), mono: true },
              { label: '跳过静音', value: formatNumber(pipeline.chunks_skipped_silence), mono: true },
              { label: '转写用时', value: formatMinutes(pipeline.asr_minutes_used), mono: true },
              { label: '产出字幕', value: formatNumber(pipeline.subtitles_produced), mono: true },
              { label: '对话 Token', value: formatCompact(pipeline.chat_tokens_used), mono: true },
              { label: '产出报告', value: formatNumber(pipeline.reports_produced), mono: true },
              { label: '最近分片', value: formatRelative(pipeline.last_chunk_at_ms, now) },
              { label: '最近解析', value: formatRelative(pipeline.last_analysis_at_ms, now) },
              ...(pipeline.last_error ? [{ label: '最近错误', value: pipeline.last_error, danger: true, title: pipeline.last_error ?? undefined }] : []),
            ]}
          />
        </div>
      ) : (
        <p className="room-detail__empty">还没有运行数据：开启字幕识别或 AI 解析（全局或本房间）并开播后，这里会显示分片、字幕与报告的实时统计。</p>
      )}
    </div>
  );
}

/** 「跟随全局 / 强制开启 / 关闭」分段控件。 */
function OverrideControl({
  idPrefix,
  label,
  capability,
  value,
  busy,
  onChange,
}: {
  idPrefix: string;
  label: string;
  /** 用在说明句里，形如「运行字幕识别」。 */
  capability: string;
  value: RoomOverride;
  busy: boolean;
  onChange: (next: RoomOverride) => void;
}) {
  const labelId = `${idPrefix}-label`;
  return (
    <div className="override">
      <div className="override__head">
        <span className="override__label" id={labelId}>
          {label}
        </span>
        <Badge tone={value === null ? 'muted' : value ? 'ok' : 'warn'}>{roomOverrideLabel(value)}</Badge>
      </div>
      <div className="chips" role="radiogroup" aria-labelledby={labelId}>
        {OVERRIDE_OPTIONS.map((option) => {
          const active = option.value === value;
          return (
            <button
              key={option.label}
              type="button"
              role="radio"
              aria-checked={active}
              disabled={busy}
              className={cn('chip', 'override__option', active && 'chip--active', active && option.value === true && 'override__option--on')}
              onClick={() => onChange(option.value)}
            >
              {option.label}
            </button>
          );
        })}
      </div>
      <p className="override__hint">{roomOverrideHint(value, capability)}</p>
    </div>
  );
}
