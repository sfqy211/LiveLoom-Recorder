use crate::capture::Room;
use anyhow::{Context, Result};
use liveloom_contract::Batch;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, time::Duration};
use uuid::Uuid;

/// 单批上传的载荷上限。按字节而非条数，见 `next_batch` 的说明。
pub const MAX_BATCH_BYTES: usize = 512 * 1024;

#[derive(Deserialize, Serialize)]
pub enum Item {
    /// 事件连同时间来源一起入队：上传时只发事件本体，来源用于本地排查。
    Event(danmaku_kit::time::TimedEvent),
}

pub struct Store(Connection);

impl Store {
    pub fn open(state: &Path) -> Result<Self> {
        fs::create_dir_all(state)?;
        let db = Connection::open(state.join("archive.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS observations (
                id INTEGER PRIMARY KEY, room TEXT NOT NULL, held INTEGER NOT NULL, item TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS observations_room ON observations(held,room,id);
             CREATE TABLE IF NOT EXISTS outbox (
                id TEXT PRIMARY KEY, body TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0,
                -- 1 表示正在发送中。多房间并发上传时同一批不能被重复取走，
                -- 但也不能因此阻塞其它房间的批次生成。
                inflight INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS anchors (
                room TEXT PRIMARY KEY, anchor INTEGER, stopped INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS recorder_status (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                last_upload_ms INTEGER, upload_error TEXT
             );
             INSERT OR IGNORE INTO recorder_status(singleton) VALUES (1);
             -- 按房间统计因缺锚点/早于锚点而丢弃的事件数，便于排查录到了却没上传。
             CREATE TABLE IF NOT EXISTS dropped_events (
                room TEXT PRIMARY KEY, count INTEGER NOT NULL DEFAULT 0
             );
             -- 每个房间独立的采集状态：多房间并发时不能共用一行。
             CREATE TABLE IF NOT EXISTS capture_status (
                room TEXT PRIMARY KEY, status TEXT NOT NULL
             );
             -- 场次汇总：状态类数据的最终值与房间变更记录。
             -- 与 observations 分开：这些是「整场一个值」，不随事件队列消费。
             CREATE TABLE IF NOT EXISTS session_summary (
                room TEXT PRIMARY KEY, summary TEXT NOT NULL
             );",
        )?;
        // 老库的 outbox 没有 inflight 列。SQLite 不支持 ADD COLUMN IF NOT EXISTS，
        // 只能先查 PRAGMA 再决定是否加。
        let has_inflight = db
            .prepare("PRAGMA table_info(outbox)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|name| name == "inflight");
        if !has_inflight {
            db.execute(
                "ALTER TABLE outbox ADD COLUMN inflight INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        Ok(Self(db))
    }

    // Once PREPARING was observed, the same start time can refer to two broadcasts.
    // Persist this fence across process restarts and metadata refreshes.
    pub fn set_anchor(&self, room: &str, anchor: Option<i64>, stopped: bool) -> Result<bool> {
        let previous: Option<(Option<i64>, bool)> = self
            .0
            .query_row(
                "SELECT anchor,stopped FROM anchors WHERE room=?1",
                [room],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (old_anchor, old_stop) = previous.unwrap_or((None, false));
        let fenced = stopped || (old_stop && (anchor.is_none() || anchor == old_anchor));
        self.0.execute(
            "INSERT INTO anchors(room,anchor,stopped) VALUES(?1,?2,?3)
             ON CONFLICT(room) DO UPDATE SET anchor=excluded.anchor,stopped=excluded.stopped",
            params![room, anchor.or(old_anchor), fenced],
        )?;
        Ok(fenced || anchor.is_none())
    }

    /// 记录一条因缺锚点而丢弃的事件。只计数不存内容：这些事件无法归属到
    /// 任何场次，存下来也传不上去。
    pub fn count_dropped(&self) -> Result<()> {
        self.0.execute(
            "INSERT INTO dropped_events(room,count) VALUES('', 1)
             ON CONFLICT(room) DO UPDATE SET count=count+1",
            [],
        )?;
        Ok(())
    }

    /// 读取场次汇总（缺省为空汇总）。
    pub fn summary(&self, room: &str) -> Result<liveloom_contract::SessionSummary> {
        let raw: Option<String> = self
            .0
            .query_row(
                "SELECT summary FROM session_summary WHERE room=?1",
                [room],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match raw {
            Some(json) => serde_json::from_str(&json)?,
            None => liveloom_contract::SessionSummary::default(),
        })
    }

    /// 覆盖写入场次汇总。
    pub fn save_summary(
        &self,
        room: &str,
        summary: &liveloom_contract::SessionSummary,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO session_summary(room,summary) VALUES(?1,?2)
             ON CONFLICT(room) DO UPDATE SET summary=excluded.summary",
            params![room, serde_json::to_string(summary)?],
        )?;
        Ok(())
    }

    /// 取走汇总并清空（上传成功后调用，避免下一场复用旧值）。
    pub fn take_summary(&self, room: &str) -> Result<liveloom_contract::SessionSummary> {
        let summary = self.summary(room)?;
        self.0
            .execute("DELETE FROM session_summary WHERE room=?1", [room])?;
        Ok(summary)
    }

    pub fn record(&self, room: &Room, held: bool, item: Item) -> Result<()> {
        self.0.execute(
            "INSERT INTO observations(room,held,item) VALUES(?1,?2,?3)",
            params![
                serde_json::to_string(room)?,
                held,
                serde_json::to_string(&item)?
            ],
        )?;
        Ok(())
    }

    // Allocate the UUID, freeze its body, and consume observations atomically, before HTTP.
    /// 取下一批待发送的数据。
    ///
    /// 多房间并发录制时同一批可能被重复取走，用 `inflight` 标记避免：
    /// - 上一轮发送失败留下的批次（`inflight=0`）优先重发，保证顺序；
    /// - 同时允许为**其它房间**生成新批次，不能因为某个房间有在途批次就
    ///   把整条上传流水堵住。
    pub fn next_batch(&mut self) -> Result<Option<(String, String)>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // 先看重发队列里有没有没人取的批次。
        let retry: Option<(String, String)> = tx
            .query_row(
                "SELECT id,body FROM outbox WHERE sent=0 AND inflight=0 ORDER BY rowid LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, body)) = retry.as_ref() {
            tx.execute("UPDATE outbox SET inflight=1 WHERE id=?1", [id])?;
            tx.commit()?;
            return Ok(Some((id.clone(), body.clone())));
        }
        // 所有待发批次都在途：可能还有别的房间的事件可以打包，继续往下面走。
        let room_json: Option<String> = tx
            .query_row(
                "SELECT room FROM observations WHERE held=0 ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(room_json) = room_json else {
            return Ok(None);
        };
        let room: Room = serde_json::from_str(&room_json)?;
        // 按字节打包，不按条数：弹幕正文长度差异很大（普通弹幕几十字节，
        // 醒目留言可能几百字节），按条数会打出体积极不稳定的批次。
        //
        // 上限 512KB 是经验值：一条 Batch 的 JSON 开销（字段名、id、时间戳）
        // 让单条事件约 300–600 字节，512KB 大约 1000–1700 条。
        let rows = {
            let mut q = tx.prepare(
                "SELECT id,item FROM observations WHERE held=0 AND room=?1 ORDER BY id",
            )?;
            let mut mapped = q.query_map([&room_json], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            let mut selected = Vec::new();
            let mut bytes = 0usize;
            for row in &mut mapped {
                let row = row?;
                let size = row.1.len();
                // 至少收一条：单条超过上限也要能发出去，否则会永久卡住队列。
                if !selected.is_empty() && bytes + size > MAX_BATCH_BYTES {
                    break;
                }
                bytes += size;
                selected.push(row);
            }
            selected
        };
        // 汇总直接走事务连接读取：summary() 会借用 &self，与已持有的事务冲突。
        let summary_raw: Option<String> = tx
            .query_row(
                "SELECT summary FROM session_summary WHERE room=?1",
                [&room.room_id],
                |r| r.get(0),
            )
            .optional()?;
        let summary: liveloom_contract::SessionSummary = match summary_raw {
            Some(json) => serde_json::from_str(&json)?,
            None => liveloom_contract::SessionSummary::default(),
        };
        let mut events: Vec<danmaku_kit::DanmakuEvent> = vec![];
        for (id, json) in rows {
            let Item::Event(timed) = serde_json::from_str(&json)?;
            events.push(timed.event);
            tx.execute("DELETE FROM observations WHERE id=?1", [id])?;
        }
        let batch = Batch {
            protocol_version: liveloom_contract::PROTOCOL_VERSION,
            batch_id: Uuid::new_v4(),
            room_id: room.room_id,
            streamer_uid: room.streamer_uid,
            title: room.title,
            streamer_name: room.streamer_name,
            cover_url: room.cover_url,
            avatar_url: room.avatar_url,
            guild: room.guild,
            live_start_ms: room
                .live_start_ms
                .context("unresolved item in upload queue")?,
            events,
            // 汇总随每批一起带上：状态类数据没有事件时间，只能走汇总通道。
            summary,
        };
        let id = batch.batch_id.to_string();
        let body = serde_json::to_string(&batch)?;
        tx.execute(
            "INSERT INTO outbox(id,body,inflight) VALUES(?1,?2,1)",
            params![id, body],
        )?;
        tx.commit()?;
        Ok(Some((id, body)))
    }

    pub fn acknowledged(&mut self, id: &str) -> Result<()> {
        let tx = self.0.transaction()?;
        // 取出这一批属于哪个房间，用于清掉已上报的汇总。
        // summary 若每批都原样带上，服务端会把同一份在线采样重复插入
        // （ll_online_samples 用 seq 主键，所以不会撞主键，只会越堆越多）。
        let room: Option<String> = tx
            .query_row("SELECT body FROM outbox WHERE id=?1", [id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
            .and_then(|body| body.get("room_id").and_then(|v| v.as_str()).map(str::to_string));
        tx.execute("UPDATE outbox SET sent=1, inflight=0 WHERE id=?1", [id])?;
        if let Some(room) = room {
            // 只清「已经上报过」的部分：watched/likes 是累计值，下一批带上更新的
            // 值即可；online 是时间序列，已发送的采样点不必再发一次。
            // SQLite 没有 jsonb_set，用 serde 改完再写回。
            let raw: Option<String> = tx
                .query_row(
                    "SELECT summary FROM session_summary WHERE room=?1",
                    [&room],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = raw {
                if let Ok(mut summary) =
                    serde_json::from_str::<liveloom_contract::SessionSummary>(&raw)
                {
                    summary.watched = None;
                    summary.likes = None;
                    summary.online.clear();
                    tx.execute(
                        "UPDATE session_summary SET summary=?2 WHERE room=?1",
                        params![room, serde_json::to_string(&summary)?],
                    )?;
                }
            }
        }
        tx.execute(
            "UPDATE recorder_status SET last_upload_ms=?1, upload_error=NULL WHERE singleton=1",
            [chrono::Utc::now().timestamp_millis()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn upload_failed(&self, error: &str) -> Result<()> {
        self.0.execute(
            "UPDATE recorder_status SET upload_error=?1 WHERE singleton=1",
            [error],
        )?;
        Ok(())
    }

    /// 写入某房间的采集状态。多房间各自一行，互不覆盖。
    pub fn save_capture_status(&self, room: &str, status: &impl Serialize) -> Result<()> {
        self.0.execute(
            "INSERT INTO capture_status(room,status) VALUES(?1,?2)
             ON CONFLICT(room) DO UPDATE SET status=excluded.status",
            params![room, serde_json::to_string(status)?],
        )?;
        Ok(())
    }

    /// 清除某房间的采集状态（收到下播时调用）。
    pub fn clear_capture_status(&self, room: &str) -> Result<()> {
        self.0
            .execute("DELETE FROM capture_status WHERE room=?1", [room])?;
        Ok(())
    }

    /// 清掉所有在途标记。上传循环异常退出时调用，让批次能重新取走。
    pub fn release_inflight(&self) -> Result<()> {
        self.0
            .execute("UPDATE outbox SET inflight=0 WHERE sent=0", [])?;
        Ok(())
    }

    pub fn rejected(&self, id: &str, status: u16) -> Result<()> {
        self.0.execute(
            "UPDATE outbox SET sent=?2, inflight=0 WHERE id=?1",
            params![id, -i64::from(status)],
        )?;
        Ok(())
    }

    pub fn status(&self) -> Result<serde_json::Value> {
        let count = |sql| self.0.query_row(sql, [], |r| r.get::<_, i64>(0));
        let (last_upload_ms, upload_error): (Option<i64>, Option<String>) = self.0.query_row(
            "SELECT last_upload_ms, upload_error FROM recorder_status WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        // 每个房间一份状态，前端按 room 展示。
        let mut rooms = Vec::new();
        {
            let mut q = self.0.prepare("SELECT room, status FROM capture_status ORDER BY room")?;
            let rows = q.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (room, raw) = row?;
                let mut status: serde_json::Value = serde_json::from_str(&raw)?;
                if let Some(obj) = status.as_object_mut() {
                    obj.insert("room_id".into(), serde_json::Value::String(room));
                }
                rooms.push(status);
            }
        }
        Ok(serde_json::json!({
            "queued_observations": count("SELECT COUNT(*) FROM observations WHERE held=0")?,
            "unresolved_observations": count("SELECT COUNT(*) FROM observations WHERE held=1")?,
            "pending_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=0")?,
            "rejected_batches": count("SELECT COUNT(*) FROM outbox WHERE sent<0")?,
            "sent_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=1")?,
            "dropped_events": count("SELECT COALESCE(SUM(count),0) FROM dropped_events")?,
            "rooms": rooms,
            "last_upload_ms": last_upload_ms,
            "upload_error": upload_error,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use danmaku_kit::protocol;
    use serde_json::json;

    /// 构造一条与真实解析结果同形的共享事件。`dmid` 落在 `info[0][5]`，
    /// 共享解析器直接拿它当事件 id。
    fn event(dmid: u64, text: &str) -> danmaku_kit::time::TimedEvent {
        let command = json!({
            "cmd": "DANMU_MSG",
            "info": [
                [0, 1, 25, 16777215, 1_800_000_000_123i64, dmid, 0, "", 0, 0, 0, "", 0, {}, {}],
                text,
                [42, "观众"]
            ]
        });
        let event = protocol::parse_danmaku_events(&command, 1001)
            .into_iter()
            .next()
            .expect("danmaku event");
        danmaku_kit::time::TimedEvent::server(event)
    }

    #[test]
    fn preserves_conflicting_events_in_one_batch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let room = Room {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "标题".into(),
            live_start_ms: Some(1_800_000_000_000),
            cover_url: None,
            avatar_url: None,
            guild: None,
        };
        // 同一个 message id、不同正文：两个节点给出的内容冲突，必须都保留到
        // 上传阶段，由云端拒绝整批。
        for text in ["第一条", "冲突文本"] {
            store.record(&room, false, Item::Event(event(7_300_000_000_001, text)))?;
        }
        let (id, body) = store.next_batch()?.context("expected pending batch")?;
        let batch: Batch = serde_json::from_str(&body)?;
        let texts: Vec<_> = batch
            .events
            .iter()
            .map(|event| event.content.as_str())
            .collect();
        assert_eq!(texts, ["第一条", "冲突文本"]);
        assert!(batch.events.iter().all(|event| event.id == "7300000000001"));
        // 重启后这一批仍是 pending，但已标记 inflight：不应被重复取走，
        // 否则上传会重复发送同一批。
        let mut restarted = Store::open(dir.path())?;
        assert_eq!(restarted.next_batch()?, None);
        // 释放在途标记后（上一个进程发送失败/崩溃的恢复路径）才能重发。
        restarted.release_inflight()?;
        assert_eq!(restarted.next_batch()?, Some((id, body)));
        Ok(())
    }

    /// 多房间并发录制时，批次必须按房间分组。
    ///
    /// 服务端用 (streamer_uid, live_start_ms) 算 session_id，把两个房间的事件
    /// 混进同一批会让其中一个房间的数据落到错误的场次上。
    #[test]
    fn batches_are_grouped_by_room() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let room_a = Room {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播A".into(),
            title: "A".into(),
            live_start_ms: Some(1_800_000_000_000),
            cover_url: None,
            avatar_url: None,
            guild: None,
        };
        let room_b = Room {
            room_id: "1002".into(),
            streamer_uid: "43".into(),
            streamer_name: "主播B".into(),
            title: "B".into(),
            live_start_ms: Some(1_800_000_100_000),
            cover_url: None,
            avatar_url: None,
            guild: None,
        };
        // 交替写入两个房间的事件
        store.record(&room_a, false, Item::Event(event(1, "A1")))?;
        store.record(&room_b, false, Item::Event(event(2, "B1")))?;
        store.record(&room_a, false, Item::Event(event(3, "A2")))?;

        // 第一批只应包含房间 A 的两条
        let (_, body) = store.next_batch()?.expect("first batch");
        let batch: Batch = serde_json::from_str(&body)?;
        assert_eq!(batch.room_id, "1001");
        assert_eq!(batch.events.len(), 2);
        assert!(batch.events.iter().all(|e| e.content.starts_with('A')));

        // 第二批是房间 B
        let (_, body) = store.next_batch()?.expect("second batch");
        let batch: Batch = serde_json::from_str(&body)?;
        assert_eq!(batch.room_id, "1002");
        assert_eq!(batch.events.len(), 1);
        Ok(())
    }

    /// 批次按字节而不是条数打包：序列化后的事件体积差异很大。
    #[test]
    fn batches_respect_byte_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let room = Room {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "标题".into(),
            live_start_ms: Some(1_800_000_000_000),
            cover_url: None,
            avatar_url: None,
            guild: None,
        };
        // 每条约 2KB 正文，512KB 上限下不该一次全塞进去。
        let big = "x".repeat(2_000);
        let total = 400;
        for i in 0..total {
            store.record(&room, false, Item::Event(event(7_300_000_000_000 + i, &big)))?;
        }
        let (_, body) = store.next_batch()?.expect("first batch");
        assert!(
            body.len() <= MAX_BATCH_BYTES + 4_000,
            "单批超过上限：{} 字节",
            body.len()
        );
        let batch: Batch = serde_json::from_str(&body)?;
        assert!(
            batch.events.len() < total as usize,
            "一批不该包含全部 {total} 条"
        );
        Ok(())
    }

    /// 录制时抓到的封面和头像必须随批次带到上传端；老回放数据没有这两个字段。
    #[test]
    fn batches_carry_room_cover_and_streamer_avatar() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let room = Room {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "标题".into(),
            live_start_ms: Some(1_800_000_000_000),
            cover_url: Some("https://i0.hdslb.com/bfs/live/cover.jpg".into()),
            avatar_url: Some("https://i1.hdslb.com/bfs/face/avatar.jpg".into()),
            guild: Some(Some("八木百货".into())),
        };
        store.record(&room, false, Item::Event(event(7_300_000_000_001, "x")))?;
        let (_, body) = store.next_batch()?.expect("batch");
        let batch: Batch = serde_json::from_str(&body)?;
        assert_eq!(
            batch.cover_url.as_deref(),
            Some("https://i0.hdslb.com/bfs/live/cover.jpg")
        );
        assert_eq!(
            batch.avatar_url.as_deref(),
            Some("https://i1.hdslb.com/bfs/face/avatar.jpg")
        );
        assert_eq!(batch.guild, Some(Some("八木百货".to_string())));

        // 回放/老库没有两个字段时，序列化结果里不出现它们，服务端按缺省保留原值。
        let legacy = Room {
            room_id: "1002".into(),
            streamer_uid: "43".into(),
            streamer_name: "旧主播".into(),
            title: "旧标题".into(),
            live_start_ms: Some(1_800_000_100_000),
            cover_url: None,
            avatar_url: None,
            guild: None,
        };
        store.record(&legacy, false, Item::Event(event(7_300_000_000_002, "y")))?;
        let (_, body) = store.next_batch()?.expect("legacy batch");
        let value: serde_json::Value = serde_json::from_str(&body)?;
        assert!(value.get("cover_url").is_none());
        assert!(value.get("avatar_url").is_none());
        assert!(value.get("guild").is_none());
        Ok(())
    }

    /// 三态公会字段：查无公会时序列化为显式 null，和「没查（字段缺省）」区分开。
    #[test]
    fn batches_carry_three_state_guild() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let mut room = Room {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "标题".into(),
            live_start_ms: Some(1_800_000_000_000),
            cover_url: None,
            avatar_url: None,
            guild: Some(None),
        };
        store.record(&room, false, Item::Event(event(7_300_000_000_010, "x")))?;
        let (_, body) = store.next_batch()?.expect("batch");
        let value: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(value.get("guild"), Some(&serde_json::Value::Null));

        room.guild = None;
        store.record(&room, false, Item::Event(event(7_300_000_000_011, "y")))?;
        let (_, body) = store.next_batch()?.expect("batch");
        let value: serde_json::Value = serde_json::from_str(&body)?;
        assert!(value.get("guild").is_none());
        Ok(())
    }
}
