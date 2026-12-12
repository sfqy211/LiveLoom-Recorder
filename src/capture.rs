use crate::store::{Item, Store};
use anyhow::{anyhow, ensure, Context, Result};
use danmaku_kit::protocol::{self, ParsedPacket};
use danmaku_kit::timeline as kit_timeline;
use danmaku_kit::DanmakuEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Room {
    pub streamer_uid: String,
    pub room_id: String,
    pub streamer_name: String,
    pub title: String,
    pub live_start_ms: Option<i64>,
}

pub fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

/// 归档只收 id 与时间都来自 B 站 payload 的事件。
///
/// 归档的唯一真相是「场次 ID + 官方时间」。多节点录制同一场时，`id` 是云端
/// 去重主键、`timestamp` 是共享时间轴，两者都必须由 B 站下发的字段决定，
/// 不能依赖「本机何时收到」。内核里目前有几类事件不满足：
///
/// - `live` / `preparing`：id 末尾带 `subsec_nanos`，每个节点都不同。
/// - `SEND_GIFT_V2` 解析出的 `gift`：id 是 `Uuid::new_v4()`。
/// - 房间统计类（`online` / `likes` / `watched` / `roomMeta` 等）：payload 里
///   没有时间字段，时间取 `system_unix_now()`。
///
/// 这些事件只在客户端本地解析展示，不进归档。
const ARCHIVE_EVENT_TYPES: [&str; 6] = ["danmaku", "gift", "entry", "superChat", "guard", "like"];

/// 解析一条原始命令。
///
/// 这里不自建解析器：归档事件就是客户端 `danmaku-received` 里那一个
/// [`DanmakuEvent`]，字段名、事件类型、时间单位全部来自共享内核，网页端拿到的
/// 就是客户端看到的消息。
fn events(room_id: &str, cmd: &Value) -> Vec<DanmakuEvent> {
    let Ok(room_id) = room_id.parse::<u64>() else {
        return Vec::new();
    };
    protocol::parse_danmaku_events(cmd, room_id)
        .into_iter()
        .filter(|event| ARCHIVE_EVENT_TYPES.contains(&event.event_type.as_str()))
        .collect()
}

pub struct Capture {
    pub store: Store,
    pub heartbeat_count: u64,
    pub refresh_metadata: bool,
    room: Option<Room>,
    held: bool,
    authenticated: bool,
    status: Option<CaptureStatus>,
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

#[derive(Serialize)]
struct CaptureStatus {
    room_id: String,
    phase: Phase,
    last_heartbeat_ms: Option<i64>,
    last_error: Option<String>,
    next_retry_at_ms: Option<i64>,
}

impl Capture {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            room: None,
            held: true,
            authenticated: false,
            heartbeat_count: 0,
            refresh_metadata: false,
            status: None,
        }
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
            self.store.save_capture_status(status)?;
        }
        Ok(())
    }

    pub fn retrying(&mut self, error: String, at_ms: i64) -> Result<()> {
        if let Some(status) = &mut self.status {
            status.phase = Phase::Retrying;
            status.last_error = Some(error);
            status.next_retry_at_ms = Some(at_ms);
            self.store.save_capture_status(status)?;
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
                    ensure!(
                        data.get("code").and_then(Value::as_i64) == Some(0),
                        "Bilibili WebSocket authentication rejected"
                    );
                    self.authenticated = true;
                    if let Some(status) = &mut self.status {
                        status.phase = Phase::Connected;
                        status.last_error = None;
                        self.store.save_capture_status(status)?;
                    }
                }
                ParsedPacket::HeartbeatReply(_) if self.authenticated => {
                    self.heartbeat_count += 1;
                    if let Some(status) = &mut self.status {
                        status.last_heartbeat_ms = Some(at_ms);
                        self.store.save_capture_status(status)?;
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
                    } else if typ == "LIVE" {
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
                    for event in events(&room.room_id, &cmd) {
                        let event_ts_ms = kit_timeline::secs_to_millis(event.timestamp as i64)
                            .unwrap_or(room.live_start_ms.unwrap_or_default());
                        let held = self.held
                            || room.live_start_ms.is_some_and(|start| event_ts_ms < start);
                        self.store.record(room, held, Item::Event(event))?;
                    }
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
        let event = &parsed[0];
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

    /// 只有 id 与时间都由 payload 决定的事件才进归档。
    ///
    /// `live` 的 id 带本机纳秒、房间统计类的 payload 没有时间字段，两者都会让
    /// 两个节点录同一场时产生不同 id 或不同时间。
    #[test]
    fn archive_skips_events_with_local_id_or_time() {
        let live = serde_json::json!({"cmd": "LIVE", "live_time": 1_800_000_000u64});
        assert!(events("1001", &live).is_empty(), "开播事件 id 带本机纳秒");

        let online = serde_json::json!({"cmd": "ONLINE_RANK_COUNT", "data": {"count": 5}});
        assert!(
            events("1001", &online).is_empty(),
            "房间统计事件没有 payload 时间"
        );

        // 进场事件的 id 完全由 room/uid/timestamp 组成，两个节点会得到同一个值。
        let entry = serde_json::json!({
            "cmd": "INTERACT_WORD",
            "data": {"uid": 42, "uname": "观众", "msg_type": 1, "timestamp": 1_800_000_002u64,
                     "uinfo": {"base": {"name": "观众"}}}
        });
        let parsed = events("1001", &entry);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "interact-1001-42-1800000002");
    }

    /// 归档不记录覆盖区间：心跳只更新状态，不产生任何归档条目。
    #[test]
    fn heartbeats_do_not_produce_archive_items() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut capture = Capture::new(Store::open(dir.path())?);
        replay(&mut capture, &Path::new("tests/fixtures/room.jsonl"))?;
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
}
