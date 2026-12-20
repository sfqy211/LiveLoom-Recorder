import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';

import { Button } from '../components/Button';
import { PageHeader, UpdatedAt } from '../components/Layout';
import { IconAlert, IconArrowDown, IconClose, IconList, IconPause, IconSearch, IconTrash } from '../components/icons';
import { useLogStream } from '../hooks/useLogs';
import { useNow, useRefreshToken } from '../hooks/usePolling';
import { cn } from '../lib/cn';
import { formatClock, formatDateTime, formatNumber } from '../lib/format';
import type { PageProps } from '../lib/page';
import type { LogEntry } from '../lib/types';

const NOW_TICK_MS = 3000;
/** 距底部小于这个距离（px）就认为用户停在底部，可以继续自动滚动。 */
const BOTTOM_THRESHOLD_PX = 48;

type LevelFilter = 'all' | 'info' | 'warn' | 'error';

const LEVELS: ReadonlyArray<{ id: LevelFilter; label: string }> = [
  { id: 'all', label: '全部' },
  { id: 'info', label: '信息' },
  { id: 'warn', label: '警告' },
  { id: 'error', label: '错误' },
];

type LogRow = { kind: 'entry'; entry: LogEntry } | { kind: 'gap'; after: number; count: number };

/** 后端的 level 是大写（INFO / WARN / ERROR），这里统一成大写再比较。 */
function normalizeLevel(level: string): string {
  return (level ?? '').toUpperCase();
}

function levelTone(level: string): 'error' | 'warn' | 'info' | 'debug' {
  switch (normalizeLevel(level)) {
    case 'ERROR':
      return 'error';
    case 'WARN':
      return 'warn';
    case 'INFO':
      return 'info';
    default:
      return 'debug';
  }
}

export default function Logs({ refreshToken }: PageProps) {
  const stream = useLogStream();
  const now = useNow(NOW_TICK_MS);
  const [level, setLevel] = useState<LevelFilter>('all');
  const [query, setQuery] = useState('');
  const [autoScroll, setAutoScroll] = useState(true);
  const [atBottom, setAtBottom] = useState(true);
  const [cleared, setCleared] = useState(false);
  const scrollRef = useRef<HTMLDivElement>(null);
  const stick = useRef(true);

  useRefreshToken(refreshToken, stream.refresh);

  const counts = useMemo(() => {
    const result: Record<LevelFilter, number> = { all: stream.entries.length, info: 0, warn: 0, error: 0 };
    for (const entry of stream.entries) {
      const key = normalizeLevel(entry.level).toLowerCase();
      if (key === 'info' || key === 'warn' || key === 'error') result[key] += 1;
    }
    return result;
  }, [stream.entries]);

  const rows = useMemo(() => {
    const needle = query.trim().toLowerCase();
    const wanted = level.toUpperCase();
    // 只在不做任何筛选时才标「中间少了几条」：筛选本来就会藏起中间的条目，那不是丢日志。
    const markGaps = level === 'all' && needle === '';
    const result: LogRow[] = [];
    let previousSeq: number | null = null;
    for (const entry of stream.entries) {
      if (level !== 'all' && normalizeLevel(entry.level) !== wanted) continue;
      if (needle && !entry.message.toLowerCase().includes(needle) && !entry.target.toLowerCase().includes(needle)) continue;
      if (markGaps && previousSeq !== null && entry.seq - previousSeq > 1) {
        result.push({ kind: 'gap', after: previousSeq, count: entry.seq - previousSeq - 1 });
      }
      result.push({ kind: 'entry', entry });
      previousSeq = entry.seq;
    }
    return result;
  }, [stream.entries, level, query]);

  const hasEntries = stream.entries.length > 0;
  useEffect(() => {
    if (hasEntries && cleared) setCleared(false);
  }, [hasEntries, cleared]);

  const scrollToBottom = useCallback((smooth = false) => {
    const element = scrollRef.current;
    if (!element) return;
    stick.current = true;
    setAtBottom(true);
    element.scrollTo({ top: element.scrollHeight, behavior: smooth ? 'smooth' : 'auto' });
  }, []);

  const handleScroll = useCallback(() => {
    const element = scrollRef.current;
    if (!element) return;
    const near = element.scrollHeight - element.scrollTop - element.clientHeight < BOTTOM_THRESHOLD_PX;
    stick.current = near;
    setAtBottom(near);
  }, []);

  // 有新内容时贴底跟随；用户往上翻看旧日志时不打扰。
  useEffect(() => {
    if (autoScroll && stick.current) scrollToBottom();
  }, [rows, autoScroll, scrollToBottom]);

  const filtering = level !== 'all' || query.trim() !== '';
  const shown = rows.reduce((total, row) => total + (row.kind === 'entry' ? 1 : 0), 0);

  return (
    <>
      <PageHeader
        title="实时日志"
        description="节点最近的运行日志，每 3 秒增量拉取。这里只保留最新的一小段，长期留存请看终端输出或 docker logs。"
        actions={<UpdatedAt at={stream.updatedAt} now={now} loading={stream.updatedAt === null} />}
      />

      <div className="log-toolbar">
        <div className="chips" role="group" aria-label="日志级别">
          {LEVELS.map((item) => {
            const active = item.id === level;
            return (
              <button
                key={item.id}
                type="button"
                className={cn('chip', `chip--${item.id}`, active && 'chip--active')}
                aria-pressed={active}
                onClick={() => setLevel(item.id)}
              >
                {item.label}
                <span className="chip__count">{formatNumber(counts[item.id])}</span>
              </button>
            );
          })}
        </div>

        <label className="search">
          <IconSearch size={14} />
          <input
            className="search__input"
            type="search"
            placeholder="搜索日志内容或来源"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            aria-label="搜索日志"
            autoComplete="off"
            spellCheck={false}
          />
          {query && (
            <button type="button" className="search__clear" aria-label="清空搜索" onClick={() => setQuery('')}>
              <IconClose size={12} />
            </button>
          )}
        </label>

        <div className="log-toolbar__actions">
          <button
            type="button"
            className={cn('btn btn--secondary btn--sm', autoScroll && 'btn--on')}
            aria-pressed={autoScroll}
            title={autoScroll ? '新日志到达时自动滚到底部，点击暂停' : '已暂停自动滚动，点击恢复'}
            onClick={() => setAutoScroll((current) => !current)}
          >
            {autoScroll ? <IconArrowDown size={14} /> : <IconPause size={14} />}
            自动滚动
            <span className="btn__state">{autoScroll ? '开' : '暂停'}</span>
          </button>
          <Button size="sm" variant="secondary" icon={<IconTrash size={14} />} disabled={!hasEntries} onClick={() => {
            stream.clear();
            setCleared(true);
          }}>
            清空视图
          </Button>
        </div>
      </div>

      <div className="console">
        <div className="console__scroll" ref={scrollRef} onScroll={handleScroll} role="log" aria-live="off" aria-label="日志内容">
          {stream.resetAt !== null && (
            <div className="log-gap" role="status">
              节点已重启，日志序号已重置（{formatClock(stream.resetAt)}）
            </div>
          )}

          {rows.length > 0 ? (
            <ol className="log">
              {rows.map((row) =>
                row.kind === 'gap' ? (
                  <li key={`gap-${row.after}`} className="log-gap" role="separator">
                    中间 {formatNumber(row.count)} 条已被节点的日志缓冲区淘汰
                  </li>
                ) : (
                  <LogLine key={row.entry.seq} entry={row.entry} />
                ),
              )}
            </ol>
          ) : (
            <div className="console__empty">
              {stream.error && !hasEntries ? (
                <>
                  <IconAlert size={22} />
                  <p>暂时拿不到日志</p>
                  <p className="console__empty-detail">{stream.error}</p>
                </>
              ) : cleared ? (
                <>
                  <IconTrash size={22} />
                  <p>视图已清空，新日志会继续出现在这里</p>
                </>
              ) : filtering ? (
                <>
                  <IconSearch size={22} />
                  <p>没有匹配的日志</p>
                  <p className="console__empty-detail">换一个关键词，或切回「全部」级别</p>
                </>
              ) : (
                <>
                  <IconList size={22} />
                  <p>暂无日志</p>
                  <p className="console__empty-detail">节点产生日志后会自动出现在这里</p>
                </>
              )}
            </div>
          )}
        </div>

        <div className="console__footer">
          <span className={cn('console__count', shown !== stream.entries.length && 'console__count--filtered')}>
            显示 {formatNumber(shown)} / {formatNumber(stream.entries.length)} 条
          </span>
          {stream.error && (
            <span className="console__error" title={stream.error}>
              <IconAlert size={12} />
              拉取失败，正在自动重试
            </span>
          )}
        </div>

        {!atBottom && (
          <button type="button" className="jump-latest" onClick={() => scrollToBottom(true)}>
            <IconArrowDown size={14} />
            回到最新
          </button>
        )}
      </div>
    </>
  );
}

const LogLine = memo(function LogLine({ entry }: { entry: LogEntry }) {
  return (
    <li className={cn('log-line', `log-line--${levelTone(entry.level)}`)}>
      <span className="log-line__time mono" title={formatDateTime(entry.timestamp_ms)}>
        {formatClock(entry.timestamp_ms)}
      </span>
      <span className="log-line__level mono">{normalizeLevel(entry.level)}</span>
      <span className="log-line__target" title={entry.target}>
        {entry.target}
      </span>
      <span className="log-line__message">{entry.message}</span>
    </li>
  );
});
