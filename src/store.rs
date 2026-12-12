use crate::capture::Room;
use anyhow::{Context, Result};
use liveloom_contract::Batch;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path, time::Duration};
use uuid::Uuid;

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
                id TEXT PRIMARY KEY, body TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS anchors (
                room TEXT PRIMARY KEY, anchor INTEGER, stopped INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS recorder_status (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                capture TEXT, last_upload_ms INTEGER, upload_error TEXT
             );
             INSERT OR IGNORE INTO recorder_status(singleton) VALUES (1);
             -- 场次汇总：状态类数据的最终值与房间变更记录。
             -- 与 observations 分开：这些是「整场一个值」，不随事件队列消费。
             CREATE TABLE IF NOT EXISTS session_summary (
                room TEXT PRIMARY KEY, summary TEXT NOT NULL
             );",
        )?;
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
    pub fn next_batch(&mut self) -> Result<Option<(String, String)>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT id,body FROM outbox WHERE sent=0 ORDER BY rowid LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if existing.is_some() {
            return Ok(existing);
        }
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
        let rows = {
            let mut q = tx.prepare(
                "SELECT id,item FROM observations WHERE held=0 AND room=?1 ORDER BY id LIMIT 64",
            )?;
            let mapped = q.query_map([&room_json], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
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
            "INSERT INTO outbox(id,body) VALUES(?1,?2)",
            params![id, body],
        )?;
        tx.commit()?;
        Ok(Some((id, body)))
    }

    pub fn acknowledged(&mut self, id: &str) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("UPDATE outbox SET sent=1 WHERE id=?1", [id])?;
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

    pub fn save_capture_status(&self, status: &impl Serialize) -> Result<()> {
        self.0.execute(
            "UPDATE recorder_status SET capture=?1 WHERE singleton=1",
            [serde_json::to_string(status)?],
        )?;
        Ok(())
    }

    pub fn rejected(&self, id: &str, status: u16) -> Result<()> {
        self.0.execute(
            "UPDATE outbox SET sent=?2 WHERE id=?1",
            params![id, -i64::from(status)],
        )?;
        Ok(())
    }

    pub fn status(&self) -> Result<serde_json::Value> {
        let count = |sql| self.0.query_row(sql, [], |r| r.get::<_, i64>(0));
        let (capture, last_upload_ms, upload_error): (Option<String>, Option<i64>, Option<String>) =
            self.0.query_row(
                "SELECT capture, last_upload_ms, upload_error FROM recorder_status WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
        let capture = capture
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()?;
        Ok(serde_json::json!({
            "queued_observations": count("SELECT COUNT(*) FROM observations WHERE held=0")?,
            "unresolved_observations": count("SELECT COUNT(*) FROM observations WHERE held=1")?,
            "pending_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=0")?,
            "rejected_batches": count("SELECT COUNT(*) FROM outbox WHERE sent<0")?,
            "sent_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=1")?,
            "capture": capture,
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
        let mut restarted = Store::open(dir.path())?;
        assert_eq!(restarted.next_batch()?, Some((id, body)));
        Ok(())
    }
}
