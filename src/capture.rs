use crate::pipeline::DanmakuContextItem;
use crate::store::{Item, Store};
use anyhow::{anyhow, ensure, Context, Result};
use danmaku_kit::protocol::{self, ParsedPacket};
use danmaku_kit::timeline as kit_timeline;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Room {
    pub streamer_uid: String,
    pub room_id: String,
    pub streamer_name: String,
    pub title: String,
    pub live_start_ms: Option<i64>,
    /// 开播时抓到的直播间封面（B 站 `user_cover`）。老回放数据没有这个字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    /// 主播头像（B 站 `face`）。供归档写到主播档案上。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// 主播所属公会（LAPLACE `guildInfo` 最新一条），三态：缺省 = 没查到；
    /// `None` 包在 `Some` 里 = 查到了但该主播没有公会；`Some(Some(name))` = 有公会。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::capture::double_option"
    )]
    pub guild: Option<Option<String>>,
}

/// serde 默认会把 JSON `null` 解析成外层 `None`，三态字段的「缺省」和「显式 null」就分不开了。
pub fn double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

pub fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

/// 解析一条原始命令，返回可归档事件（带时间来源）。
///
/// 准入规则由共享内核的 `danmaku_kit::archive` 统一维护，Recorder 不再自带
/// 白名单：只有 payload 里真有 B 站服务端时间戳的事件才进归档。多节点录制
/// 同一场时，事件 id 与时间必须由 B 站下发字段决定，不能依赖「本机何时收到」。
///
/// 缺时间字段的事件（目前只有 `PREPARING` 可能）标为 `LocalFallback`，
/// 由调用方借用邻近的服务端事件时间，见 [`capture::borrow_pending_time`]。
fn events(room_id: &str, cmd: &Value) -> Vec<danmaku_kit::time::TimedEvent> {
    let Ok(room_id) = room_id.parse::<u64>() else {
        return Vec::new();
    };
    protocol::parse_timed_events(cmd, room_id)
}

/// 弹幕环形缓冲的默认容量。
pub const DEFAULT_RECENT_DANMAKU_CAPACITY: usize = 1000;

/// 不进 AI 分析上下文的事件类型。
///
/// 进场事件（`entry`）每条都是同一句「进入了直播间」，对理解直播内容没有帮助；
/// 热门房间里它一秒能来几十条，很快就把真正有内容的弹幕挤出缓冲。
const AI_CONTEXT_SKIP_KINDS: [&str; 1] = ["entry"];

/// 每个房间最近若干条弹幕的环形缓冲，供 Stage 2 的 AI 分析按时间窗口取上下文。
///
/// 只存轻量的 [`DanmakuContextItem`]（不是完整归档事件），所以一千条也占不了
/// 多少内存；满了就淘汰最旧的。事件按到达顺序入队，时间一律取 B 站服务端
/// 时间戳，和字幕、场次在同一条时间轴上。
///
/// 采集在同步代码里写、分析在异步任务里读，所以外面套的是 `std::sync::Mutex`：
/// 写入只占一瞬间，不需要也不能在写的时候 `.await`。
#[derive(Debug)]
pub struct RecentDanmaku {
    capacity: usize,
    items: VecDeque<DanmakuContextItem>,
}

impl RecentDanmaku {
    /// 容量至少为 1。
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            items: VecDeque::with_capacity(capacity.min(DEFAULT_RECENT_DANMAKU_CAPACITY)),
        }
    }

    /// 追加一条；满了就淘汰最旧的。
    pub fn push(&mut self, item: DanmakuContextItem) {
        while self.items.len() >= self.capacity {
            self.items.pop_front();
        }
        self.items.push_back(item);
    }

    /// 落在半开区间 `[start_ms, end_ms)` 里的事件，按时间先后排列。
    ///
    /// `limit` 是最多返回的条数：只保留**最近**的那么多条，`usize::MAX` 表示不限制。
    /// 事件偶尔会乱序到达，所以这里按时间戳稳定排序，而不是照搬到达顺序。
    pub fn window(&self, start_ms: i64, end_ms: i64, limit: usize) -> Vec<DanmakuContextItem> {
        if end_ms <= start_ms || limit == 0 {
            return Vec::new();
        }
        let mut items: Vec<DanmakuContextItem> = self
            .items
            .iter()
            .filter(|item| (start_ms..end_ms).contains(&item.timestamp_ms))
            .cloned()
            .collect();
        items.sort_by_key(|item| item.timestamp_ms);
        let keep = items.len().min(limit);
        items.split_off(items.len() - keep)
    }

    /// 半开区间 `[start_ms, end_ms)` 内的事件条数（不排序、不克隆，供按弹幕条数触发判断）。
    pub fn count_window(&self, start_ms: i64, end_ms: i64) -> usize {
        if end_ms <= start_ms {
            return 0;
        }
        self.items
            .iter()
            .filter(|item| (start_ms..end_ms).contains(&item.timestamp_ms))
            .count()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

impl Default for RecentDanmaku {
    fn default() -> Self {
        Self::new(DEFAULT_RECENT_DANMAKU_CAPACITY)
    }
}

/// 拿缓冲的锁。锁被毒化时照常取用里面的数据：弹幕上下文不涉及一致性，丢锁不如丢几条。
fn lock_recent_danmaku(buffer: &Arc<Mutex<RecentDanmaku>>) -> MutexGuard<'_, RecentDanmaku> {
    buffer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct Capture {
    pub store: Store,
    pub heartbeat_count: u64,
    pub refresh_metadata: bool,
    room: Option<Room>,
    held: bool,
    /// 最近一条带服务端时间的事件的 Unix 秒，用于给缺时间的事件借用。
    last_server_ts: Option<i64>,
    authenticated: bool,
    status: Option<CaptureStatus>,
    /// Stage 2：最近弹幕的环形缓冲。没挂（`None`）时采集完全照旧。
    recent_danmaku: Option<Arc<Mutex<RecentDanmaku>>>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Connecting,
    WaitingForLive,
    Connected,
    Retrying,
    Stopped,
}

/// 录制状态快照，供 `status` 命令与 Web 控制台展示。
#[derive(Serialize)]
pub struct CaptureStatus {
    pub room_id: String,
    pub phase: Phase,
    pub last_heartbeat_ms: Option<i64>,
    pub last_error: Option<String>,
    pub next_retry_at_ms: Option<i64>,
}

/// 不经过 [`Capture`] 实例，直接写入某个房间的采集状态。
///
/// 运行时启停房间时用：任务被停掉后不会有 `Capture` 替它收尾，
/// 这里把状态落成 `stopped`，控制台才不会一直显示「已连接」。
pub fn save_status(store: &Store, room_id: u64, phase: Phase, error: Option<String>) -> Result<()> {
    store.save_capture_status(
        &room_id.to_string(),
        &CaptureStatus {
            room_id: room_id.to_string(),
            phase,
            last_heartbeat_ms: None,
            last_error: error,
            next_retry_at_ms: None,
        },
    )
}

impl Capture {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            room: None,
            held: true,
            last_server_ts: None,
            authenticated: false,
            heartbeat_count: 0,
            refresh_metadata: false,
            status: None,
            recent_danmaku: None,
        }
    }

    /// 挂上弹幕环形缓冲（Stage 2 的 AI 分析用）。
    ///
    /// 挂上之后，每归档一条事件就顺手往缓冲里推一条轻量上下文。
    /// [`Capture::new`] 建出来的实例不挂缓冲，采集行为与之前完全一致。
    pub fn with_recent_danmaku(mut self, buffer: Arc<Mutex<RecentDanmaku>>) -> Self {
        self.recent_danmaku = Some(buffer);
        self
    }

    /// 挂上的弹幕缓冲（如果有）。
    pub fn recent_danmaku(&self) -> Option<&Arc<Mutex<RecentDanmaku>>> {
        self.recent_danmaku.as_ref()
    }

    pub fn monitor(&mut self, room_id: u64) -> Result<()> {
        self.status = Some(CaptureStatus {
            room_id: room_id.to_string(),
            phase: Phase::Connecting,
            last_heartbeat_ms: None,
            last_error: None,
            next_retry_at_ms: None,
        });
        self.phase(Phase::Connecting)
    }

    pub fn phase(&mut self, phase: Phase) -> Result<()> {
        if let Some(status) = &mut self.status {
            status.phase = phase;
            status.next_retry_at_ms = None;
            if matches!(phase, Phase::Connected | Phase::WaitingForLive) {
                status.last_error = None;
            }
            let room = status.room_id.clone();
            self.store.save_capture_status(&room, status)?;
        }
        Ok(())
    }

    pub fn retrying(&mut self, error: String, at_ms: i64) -> Result<()> {
        if let Some(status) = &mut self.status {
            status.phase = Phase::Retrying;
            status.last_error = Some(error);
            status.next_retry_at_ms = Some(at_ms);
            let room = status.room_id.clone();
            self.store.save_capture_status(&room, status)?;
        }
        Ok(())
    }

    pub fn room(&mut self, room: Room, offline: bool) -> Result<()> {
        self.disconnected();
        self.refresh_metadata = false;
        if let Some(t) = room.live_start_ms {
            ensure!(
                kit_timeline::is_valid_unix_millis(t),
                "room live_start_ms must use Unix milliseconds"
            );
        }
        self.held = self
            .store
            .set_anchor(&room.room_id, room.live_start_ms, offline)?;
        self.room = Some(room);
        Ok(())
    }

    pub fn disconnected(&mut self) {
        self.authenticated = false;
    }

    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    /// 从原始命令里提取场次汇总项并落库。
    ///
    /// 这些数据在 B 站 payload 里没有时间字段，不能进事件表；但它们是
    /// 「整场一个值」，每次覆盖即可。
    ///
    /// - `WATCHED_CHANGE` / `LIKE_INFO_V3_UPDATE`：累计值，保留最后一次
    /// - `ONLINE_RANK_COUNT`：时间序列，时间借用最近一条服务端事件
    /// - `ROOM_CHANGE`：标题/分区变更，按发生顺序追加
    fn capture_summary(&mut self, room_key: &str, cmd: &Value) -> Result<()> {
        use liveloom_contract::{OnlineSample, RoomChange};

        let typ = cmd
            .get("cmd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap();
        let mut summary = self.store.summary(room_key)?;
        let mut touched = false;

        match typ {
            "WATCHED_CHANGE" => {
                if let Some(num) = cmd
                    .get("data")
                    .and_then(|d| d.get("num"))
                    .and_then(|v| v.as_u64())
                {
                    summary.watched = Some(num);
                    touched = true;
                }
            }
            "LIKE_INFO_V3_UPDATE" => {
                if let Some(likes) = cmd
                    .get("data")
                    .and_then(|d| d.get("click_count"))
                    .and_then(|v| v.as_u64())
                {
                    summary.likes = Some(likes);
                    touched = true;
                }
            }
            "ONLINE_RANK_COUNT" => {
                let data = cmd.get("data");
                let online = data
                    .and_then(|d| d.get("online_count"))
                    .and_then(|v| v.as_u64());
                let count = data.and_then(|d| d.get("count")).and_then(|v| v.as_u64());
                // 时间借用最近一条服务端事件；还没有锚点时跳过，
                // 避免把本机时钟混进时间轴。
                if let (Some(online), Some(count), Some(anchor)) =
                    (online, count, self.last_server_ts)
                {
                    summary.online.push(OnlineSample {
                        at_ms: anchor.saturating_mul(1000),
                        online,
                        count,
                    });
                    touched = true;
                }
            }
            "ROOM_CHANGE" => {
                let Some(data) = cmd.get("data") else {
                    return Ok(());
                };
                let title = data.get("title").and_then(Value::as_str).unwrap_or("");
                let area_id = data.get("area_id").and_then(|v| v.as_u64());
                // 只在标题或分区真的变了时记一笔：B 站会重复下发相同内容。
                let last = summary.room_changes.last();
                let changed = match last {
                    None => true,
                    Some(prev) => prev.title != title || prev.area_id != area_id,
                };
                if changed && !title.is_empty() {
                    summary.room_changes.push(RoomChange {
                        title: title.to_string(),
                        area: data
                            .get("area_name")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        parent_area: data
                            .get("parent_area_name")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        area_id,
                        parent_area_id: data.get("parent_area_id").and_then(|v| v.as_u64()),
                    });
                    touched = true;
                }
            }
            _ => {}
        }

        if touched {
            self.store.save_summary(room_key, &summary)?;
        }
        Ok(())
    }

    pub fn frame(&mut self, bytes: &[u8], at_ms: i64) -> Result<()> {
        // `at_ms` 只用于状态展示与重试计时，不参与归档：归档时间一律取
        // B 站 payload 里的 `timestamp`，各节点才对得上同一条时间轴。
        ensure!(
            kit_timeline::is_valid_unix_millis(at_ms),
            "receive time must use Unix milliseconds"
        );
        for packet in protocol::decode_packets(bytes).map_err(|s| anyhow!(s))? {
            let room = self
                .room
                .as_mut()
                .context("room metadata required before frames")?;
            match packet {
                ParsedPacket::AuthReply(data) => {
                    // 必须把 B 站给的 code 拼进错误：上层靠 code 区分
                    // 「账号失效」与「网络抖动」，只给一句固定文案会让
                    // Cookie 过期时一直重试、永远不触发房间迁移。
                    let code = data.get("code").and_then(Value::as_i64).unwrap_or(-1);
                    ensure!(
                        code == 0,
                        "Bilibili WebSocket 鉴权被拒 code={code} msg={}",
                        data.get("message").and_then(Value::as_str).unwrap_or("")
                    );
                    self.authenticated = true;
                    if let Some(status) = &mut self.status {
                        status.phase = Phase::Connected;
                        status.last_error = None;
                        let room = status.room_id.clone();
                        self.store.save_capture_status(&room, status)?;
                    }
                }
                ParsedPacket::HeartbeatReply(_) if self.authenticated => {
                    self.heartbeat_count += 1;
                    if let Some(status) = &mut self.status {
                        status.last_heartbeat_ms = Some(at_ms);
                        let room = status.room_id.clone();
                        self.store.save_capture_status(&room, status)?;
                    }
                }
                ParsedPacket::Command(cmd) if self.authenticated => {
                    let typ = cmd
                        .get("cmd")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .split(':')
                        .next()
                        .unwrap();
                    if typ.starts_with("PREPARING") {
                        self.held =
                            self.store
                                .set_anchor(&room.room_id, room.live_start_ms, true)?;
                        // 下播是本场终点：汇总随最后一批发出（见 next_batch）。
                        // 清空放到下一场 LIVE，避免在途批次丢掉数据。
                        // 采集状态保留，前端能看到「已结束」。
                    } else if typ == "LIVE" {
                        // 新一场开始：清掉上一场残留的汇总与采集状态。
                        let key = room.room_id.clone();
                        self.store.take_summary(&key)?;
                        self.store.clear_capture_status(&key)?;
                        if let Some(status) = &mut self.status {
                            status.phase = Phase::Connected;
                            status.last_error = None;
                            let key = status.room_id.clone();
                            self.store.save_capture_status(&key, status)?;
                        }
                        let anchor = cmd
                            .get("live_time")
                            .and_then(number)
                            .and_then(kit_timeline::to_unix_millis);
                        self.refresh_metadata = anchor.is_none();
                        room.live_start_ms = anchor;
                        self.held = self.store.set_anchor(&room.room_id, anchor, false)?;
                    }
                    // 归档内容与客户端同源：共享解析器认得的事件原样收下，
                    // 网页端时间线里出现的就是客户端界面里出现的那些消息。
                    //
                    // 缺服务端时间的事件（目前只有下播可能）借用「最近一条服务端
                    // 事件的时间」，而不是本机时钟：各节点时区与时钟同步都不受控，
                    // 用本机会让同一场直播在不同节点上得到不同的下播时间。
                    let mut parsed = events(&room.room_id, &cmd);
                    danmaku_kit::time::borrow_time(&mut parsed, self.last_server_ts);
                    for timed in parsed {
                        let event_ts_ms =
                            kit_timeline::secs_to_millis(timed.event.timestamp as i64)
                                .unwrap_or(room.live_start_ms.unwrap_or_default());
                        if timed.source == danmaku_kit::time::TimeSource::Server {
                            self.last_server_ts = Some(timed.event.timestamp as i64);
                        }
                        // 锚点是场次身份的一部分：没有锚点就算不出 session_id，
                        // 事件无法归属到任何一场；早于锚点的事件属于上一场的残留。
                        // 两种都直接丢弃——留在本地队列永远传不上去，只会一直堆积。
                        let unresolved = self.held
                            || room.live_start_ms.is_none()
                            || room.live_start_ms.is_some_and(|start| event_ts_ms < start);
                        if unresolved {
                            self.store.count_dropped()?;
                            continue;
                        }
                        // Stage 2：归档一条，就顺手给 AI 分析留一条轻量上下文。
                        // 没挂缓冲、或是没有内容的事件类型（进场）就不留。
                        let context_item = self
                            .recent_danmaku
                            .is_some()
                            .then(|| DanmakuContextItem::from(&timed.event))
                            .filter(|_| {
                                !AI_CONTEXT_SKIP_KINDS.contains(&timed.event.event_type.as_str())
                            });
                        self.store.record(room, false, Item::Event(timed))?;
                        if let (Some(buffer), Some(item)) = (&self.recent_danmaku, context_item) {
                            lock_recent_danmaku(buffer).push(item);
                        }
                    }
                    // 状态类数据不进事件流：它们没有服务端时间，属于「整场一个值」。
                    let room_key = room.room_id.clone();
                    self.capture_summary(&room_key, &cmd)?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Observation {
    Room {
        #[serde(flatten)]
        room: Room,
        #[serde(default)]
        offline: bool,
    },
    Connected {
        at_ms: i64,
    },
    Command {
        at_ms: i64,
        command: Value,
    },
    Heartbeat {
        at_ms: i64,
    },
    Disconnected,
}

pub fn replay(capture: &mut Capture, path: &Path) -> Result<()> {
    for (i, line) in BufReader::new(File::open(path)?).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let observation = serde_json::from_str(&line)
            .with_context(|| format!("invalid fixture line {}", i + 1))?;
        let (at, op, body) = match observation {
            Observation::Room { room, offline } => {
                capture.room(room, offline)?;
                continue;
            }
            Observation::Disconnected => {
                capture.disconnected();
                continue;
            }
            Observation::Connected { at_ms } => {
                (at_ms, protocol::OP_AUTH_REPLY, br#"{"code":0}"#.to_vec())
            }
            Observation::Heartbeat { at_ms } => (
                at_ms,
                protocol::OP_HEARTBEAT_REPLY,
                0u32.to_be_bytes().to_vec(),
            ),
            Observation::Command { at_ms, command } => {
                (at_ms, protocol::OP_SEND_MSG, serde_json::to_vec(&command)?)
            }
        };
        let bytes = protocol::make_packet(&body, op).map_err(|s| anyhow!(s))?;
        capture
            .frame(&bytes, at)
            .with_context(|| format!("fixture line {}", i + 1))?;
    }
    capture.disconnected();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 归档事件与客户端事件同源：解析、时间单位与消息 id 都由共享内核给出。
    #[test]
    fn events_match_shared_parser_output() {
        let command = serde_json::json!({
            "cmd": "DANMU_MSG",
            "info": [
                // info[0][5] 是 B 站 dmid，共享解析器直接用它作为事件 id
                [0, 1, 25, 16777215, 1_800_000_061_234i64, 7_300_000_000_001i64, 0, "",
                 0, 0, 0, "", 0, {}, {}],
                "第一条弹幕",
                [9001, "测试观众"]
            ]
        });
        let parsed = events("1001", &command);
        assert_eq!(parsed.len(), 1);
        let timed = &parsed[0];
        assert_eq!(timed.source, danmaku_kit::time::TimeSource::Server);
        let event = &timed.event;
        // 共享契约的时间单位是秒；毫秒由 secs_to_millis 派生，供排序使用。
        assert_eq!(event.timestamp, 1_800_000_061);
        assert_eq!(
            kit_timeline::secs_to_millis(event.timestamp as i64),
            Some(1_800_000_061_000)
        );
        assert_eq!(event.id, "7300000000001");
        assert_eq!(event.event_type, "danmaku");
        assert_eq!(event.content, "第一条弹幕");
        assert_eq!(event.username, "测试观众");
        assert_eq!(event.uid, 9001);
    }

    /// 归档只收服务端时间；房间状态快照类事件不进事件流。
    ///
    /// 在线人数、点赞数、看过人数的 payload 里没有任何时间字段，本机收到的时刻
    /// 在各节点上都不同，因此不进事件表，改由场次汇总取最终值。
    #[test]
    fn archive_skips_events_without_server_time() {
        let online = serde_json::json!({"cmd": "ONLINE_RANK_COUNT", "data": {"count": 5}});
        assert!(
            events("1001", &online).is_empty(),
            "房间统计事件没有 payload 时间"
        );

        for command in [
            serde_json::json!({"cmd": "LIKE_INFO_V3_UPDATE", "data": {"click_count": 300}}),
            serde_json::json!({"cmd": "WATCHED_CHANGE", "data": {"num": 4000}}),
            serde_json::json!({"cmd": "WARNING", "msg": "警告", "roomid": 1001}),
            serde_json::json!({"cmd": "ROOM_CHANGE", "data": {"title": "新标题"}}),
        ] {
            assert!(events("1001", &command).is_empty());
        }

        // 进场事件的 id 完全由 room/uid/timestamp 组成，两个节点会得到同一个值。
        let entry = serde_json::json!({
            "cmd": "INTERACT_WORD",
            "data": {"uid": 42, "uname": "观众", "msg_type": 1, "timestamp": 1_800_000_002u64,
                     "uinfo": {"base": {"name": "观众"}}}
        });
        let parsed = events("1001", &entry);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].source, danmaku_kit::time::TimeSource::Server);
        assert_eq!(parsed[0].event.id, "interact-1001-42-1800000002");
    }

    /// 开播/下播是场次边界，必须进归档：开播带 `live_time`，下播带 `send_time`。
    #[test]
    fn archive_keeps_session_boundaries() {
        let live = serde_json::json!({"cmd": "LIVE", "live_time": 1_800_000_000u64});
        let parsed = events("1001", &live);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].source, danmaku_kit::time::TimeSource::Server);
        assert_eq!(parsed[0].event.id, "live-1001-1800000000");

        let preparing = serde_json::json!({
            "cmd": "PREPARING",
            "roomid": "1001",
            "send_time": 1_800_003_600_000i64
        });
        let parsed = events("1001", &preparing);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].source, danmaku_kit::time::TimeSource::Server);
        assert_eq!(parsed[0].event.timestamp, 1_800_003_600);
    }

    /// 状态类数据走汇总通道：不占事件时间轴，整场只保留最终值与变更序列。
    #[test]
    fn summary_collects_state_without_event_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut capture = Capture::new(super::super::store::Store::open(dir.path()).unwrap());
        let room = Room {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "原标题".into(),
            live_start_ms: Some(1_800_000_000_000),
            cover_url: None,
            avatar_url: None,
            guild: None,
        };
        capture.room = Some(room.clone());

        // 先来一条服务端事件，给在线人数提供时间锚点。
        capture.last_server_ts = Some(1_800_000_100);

        for cmd in [
            serde_json::json!({"cmd": "WATCHED_CHANGE", "data": {"num": 17903}}),
            serde_json::json!({"cmd": "LIKE_INFO_V3_UPDATE", "data": {"click_count": 3227}}),
            serde_json::json!({"cmd": "ONLINE_RANK_COUNT", "data": {"count": 1084, "online_count": 5000}}),
            serde_json::json!({"cmd": "ROOM_CHANGE", "data": {
                "title": "新标题", "area_id": 371, "area_name": "虚拟主播",
                "parent_area_id": 9, "parent_area_name": "虚拟主播"
            }}),
            // 重复下发同一标题不应重复记录
            serde_json::json!({"cmd": "ROOM_CHANGE", "data": {
                "title": "新标题", "area_id": 371, "area_name": "虚拟主播",
                "parent_area_id": 9, "parent_area_name": "虚拟主播"
            }}),
        ] {
            capture.capture_summary("1001", &cmd).unwrap();
        }

        let summary = capture.store.summary("1001").unwrap();
        assert_eq!(summary.watched, Some(17903));
        assert_eq!(summary.likes, Some(3227));
        assert_eq!(summary.online.len(), 1);
        // 时间借用服务端事件，不是本机时钟
        assert_eq!(summary.online[0].at_ms, 1_800_000_100_000);
        assert_eq!(summary.online[0].online, 5000);
        assert_eq!(summary.online[0].count, 1084);
        // 重复的标题变更只记一次
        assert_eq!(summary.room_changes.len(), 1);
        assert_eq!(summary.room_changes[0].title, "新标题");
        assert_eq!(summary.room_changes[0].area_id, Some(371));
    }

    /// 没有服务端时间锚点时跳过在线人数，不把本机时钟混进时间轴。
    #[test]
    fn summary_skips_online_without_server_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let mut capture = Capture::new(super::super::store::Store::open(dir.path()).unwrap());
        capture.capture_summary(
            "1001",
            &serde_json::json!({"cmd": "ONLINE_RANK_COUNT", "data": {"count": 1, "online_count": 2}}),
        )
        .unwrap();
        let summary = capture.store.summary("1001").unwrap();
        assert!(summary.online.is_empty());
    }

    /// 下播缺 `send_time` 时标为本机兜底，交给 frame() 借用邻近服务端时间。
    #[test]
    fn preparing_without_send_time_is_flagged_for_borrowing() {
        let preparing = serde_json::json!({"cmd": "PREPARING", "roomid": "1001"});
        let parsed = events("1001", &preparing);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].source,
            danmaku_kit::time::TimeSource::LocalFallback
        );
    }

    /// 归档不记录覆盖区间：心跳只更新状态，不产生任何归档条目。
    #[test]
    fn heartbeats_do_not_produce_archive_items() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut capture = Capture::new(Store::open(dir.path())?);
        replay(&mut capture, Path::new("tests/fixtures/room.jsonl"))?;
        let db = rusqlite::Connection::open(dir.path().join("archive.sqlite3"))?;
        let items: Vec<String> = db
            .prepare("SELECT item FROM observations ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert!(!items.is_empty());
        assert!(
            items.iter().all(|item| !item.contains("Coverage")),
            "心跳不应写入覆盖区间"
        );
        Ok(())
    }

    // ------------------------------------------------------------------
    // Stage 2：弹幕环形缓冲
    // ------------------------------------------------------------------

    fn context_item(timestamp_ms: i64, content: &str) -> DanmakuContextItem {
        DanmakuContextItem {
            timestamp_ms,
            kind: "danmaku".into(),
            username: "观众".into(),
            content: content.into(),
        }
    }

    fn contents(items: &[DanmakuContextItem]) -> Vec<&str> {
        items.iter().map(|item| item.content.as_str()).collect()
    }

    #[test]
    fn recent_danmaku_keeps_the_newest_items_within_capacity() {
        let mut recent = RecentDanmaku::new(3);
        assert_eq!(recent.capacity(), 3);
        assert!(recent.is_empty());
        for content in ["一", "二", "三", "四"] {
            recent.push(context_item(1_000, content));
        }
        assert_eq!(recent.len(), 3);
        // 最旧的被淘汰，留下最近的。
        assert_eq!(
            contents(&recent.window(i64::MIN, i64::MAX, usize::MAX)),
            ["二", "三", "四"]
        );
        // 容量至少为 1；默认 1000。
        assert_eq!(RecentDanmaku::new(0).capacity(), 1);
        assert_eq!(
            RecentDanmaku::default().capacity(),
            DEFAULT_RECENT_DANMAKU_CAPACITY
        );
    }

    /// 窗口是半开区间，按时间排序（不是到达顺序），上限只保留最近的。
    #[test]
    fn recent_danmaku_window_is_half_open_sorted_and_limited() {
        let mut recent = RecentDanmaku::default();
        // 服务端时间戳偶尔会乱序到达。
        for (timestamp_ms, content) in [
            (5_000, "e"),
            (1_000, "a"),
            (3_000, "c"),
            (2_000, "b"),
            (4_000, "d"),
        ] {
            recent.push(context_item(timestamp_ms, content));
        }
        let all = recent.window(i64::MIN, i64::MAX, usize::MAX);
        assert_eq!(contents(&all), ["a", "b", "c", "d", "e"]);
        // 半开区间 [1000, 4000)：不含 4000。
        assert_eq!(
            contents(&recent.window(1_000, 4_000, usize::MAX)),
            ["a", "b", "c"]
        );
        // 上限取最近的几条。
        assert_eq!(contents(&recent.window(1_000, 4_000, 2)), ["b", "c"]);
        assert_eq!(contents(&recent.window(1_000, 4_000, 100)), ["a", "b", "c"]);
        // 空区间、空上限、窗口外：都是空。
        assert!(recent.window(2_000, 2_000, 10).is_empty());
        assert!(recent.window(4_000, 1_000, 10).is_empty());
        assert!(recent.window(1_000, 4_000, 0).is_empty());
        assert!(recent.window(10_000, 20_000, 10).is_empty());
        // 触发阈值用的计数：与 window 同样的半开区间，且不受 limit 影响。
        assert_eq!(recent.count_window(1_000, 4_000), 3);
        assert_eq!(recent.count_window(1_000, 5_000), 4);
        assert_eq!(recent.count_window(1_000, 5_001), 5);
        assert_eq!(recent.count_window(4_000, 1_000), 0);
        assert_eq!(recent.count_window(2_000, 2_000), 0);
        recent.clear();
        assert!(recent.is_empty());
        assert_eq!(recent.len(), 0);
    }

    /// 挂了缓冲的采集：归档一条事件，缓冲里就多一条同时间的轻量上下文；
    /// 进场事件不入缓冲；没挂缓冲的采集一切照旧。
    #[test]
    fn capture_feeds_archived_events_into_the_danmaku_ring() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let recent = Arc::new(Mutex::new(RecentDanmaku::default()));
        let mut capture =
            Capture::new(Store::open(dir.path())?).with_recent_danmaku(Arc::clone(&recent));
        assert!(capture.recent_danmaku().is_some());
        replay(&mut capture, Path::new("tests/fixtures/room.jsonl"))?;

        // 回放文件里是「房间 → 已连接 → 弹幕 → 心跳 → 断开 → 重连 → 弹幕」：
        // 两条弹幕都进了缓冲，时间取服务端时间戳（共享事件是秒，转成毫秒）。
        let items = recent.lock().unwrap().window(0, i64::MAX, usize::MAX);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].content, "第一条弹幕");
        assert_eq!(items[0].timestamp_ms, 1_800_000_001_000);
        assert_eq!(items[0].kind, "danmaku");
        assert_eq!(items[0].username, "测试观众");
        assert_eq!(items[1].content, "第二条弹幕");
        assert_eq!(items[1].timestamp_ms, 1_800_000_061_000);
        // 窗口只取后半段：只剩第二条。
        let later = recent
            .lock()
            .unwrap()
            .window(1_800_000_003_000, i64::MAX, 100);
        assert_eq!(contents(&later), ["第二条弹幕"]);

        // 进场事件有服务端时间、会归档，但内容对分析没有价值：不入缓冲。
        capture.authenticated = true;
        let entry = serde_json::json!({
            "cmd": "INTERACT_WORD",
            "data": {"uid": 42, "uname": "观众", "msg_type": 1, "timestamp": 1_800_000_007u64,
                     "uinfo": {"base": {"name": "观众"}}}
        });
        let bytes = protocol::make_packet(&serde_json::to_vec(&entry)?, protocol::OP_SEND_MSG)
            .map_err(|s| anyhow!(s))?;
        capture.frame(&bytes, 1_800_000_007_000)?;
        assert_eq!(recent.lock().unwrap().len(), 2);

        // 没挂缓冲的采集：同样的回放照常跑完，不会因为没有缓冲而出错。
        let mut plain = Capture::new(Store::open(dir.path())?);
        assert!(plain.recent_danmaku().is_none());
        replay(&mut plain, Path::new("tests/fixtures/room.jsonl"))?;
        Ok(())
    }
}
