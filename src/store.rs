use crate::capture::Room;
use crate::pipeline::{
    AiAnalysisReport, OutboxKind, PipelineConfig, RoomPipelineStatus, Secret, StoredPipeline,
    SubtitleBatch,
};
use crate::scheduler::DEFAULT_ACCOUNT_CAPACITY;
use anyhow::{bail, ensure, Context, Result};
use liveloom_contract::Batch;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use uuid::Uuid;

/// 单批上传的载荷上限。按字节而非条数，见 `next_batch` 的说明。
pub const MAX_BATCH_BYTES: usize = 512 * 1024;

/// 默认的中心站默认房间同步间隔（秒）。
pub const DEFAULT_SYNC_INTERVAL_SECS: u64 = 60;

/// 数据库文件名（位于状态目录下）。
const DATABASE_FILE: &str = "archive.sqlite3";

#[derive(Deserialize, Serialize)]
pub enum Item {
    /// 事件连同时间来源一起入队：上传时只发事件本体，来源用于本地排查。
    Event(danmaku_kit::time::TimedEvent),
}

pub struct Store(Connection);

impl Store {
    pub fn open(state: &Path) -> Result<Self> {
        fs::create_dir_all(state)?;
        // 状态目录里有 B 站 Cookie 与节点令牌：只允许本用户访问。
        restrict_permissions(state, 0o700);
        let database = state.join(DATABASE_FILE);
        let db = Connection::open(&database)?;
        restrict_permissions(&database, 0o600);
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
             );
             -- 运行时设置（中心站地址、节点令牌、容量、流水线配置），整份 JSON 存一行。
             CREATE TABLE IF NOT EXISTS settings (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                json TEXT NOT NULL, updated_at_ms INTEGER NOT NULL
             );
             -- 控制台里管理起来的 B 站账号。status 取 healthy / cooling / dead / unverified。
             CREATE TABLE IF NOT EXISTS managed_accounts (
                uid INTEGER PRIMARY KEY, username TEXT NOT NULL DEFAULT '',
                cookie_file TEXT NOT NULL, source TEXT NOT NULL DEFAULT 'manual',
                status TEXT NOT NULL DEFAULT 'healthy', status_reason TEXT,
                cooldown_until_ms INTEGER, updated_at_ms INTEGER NOT NULL
             );
             -- 控制台里管理起来的房间。source 为 local（手动添加）或 hub（中心站下发）。
             -- audio_subtitle_enabled / ai_analysis_enabled 为 NULL 表示跟随全局开关。
             CREATE TABLE IF NOT EXISTS managed_rooms (
                room_id INTEGER PRIMARY KEY, source TEXT NOT NULL DEFAULT 'local',
                enabled INTEGER NOT NULL DEFAULT 1, remark TEXT, streamer_uid TEXT,
                streamer_name TEXT, title TEXT, avatar_url TEXT, cover_url TEXT, guild TEXT,
                audio_subtitle_enabled INTEGER, ai_analysis_enabled INTEGER,
                created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
             );
             -- 用户在控制台里删掉的中心站默认房间。记下来，同步时才不会每隔
             -- sync_interval_secs 又把它加回来。
             CREATE TABLE IF NOT EXISTS hub_room_tombstones (
                room_id INTEGER PRIMARY KEY, deleted_at_ms INTEGER NOT NULL
             );
             -- 用户在控制台里删除的账号。启动导入（--config / 自动发现）时跳过，
             -- 否则删掉的账号一重启又回来了。
             CREATE TABLE IF NOT EXISTS account_tombstones (
                uid INTEGER PRIMARY KEY, removed_at_ms INTEGER NOT NULL
             );
             -- Stage 2 流水线在每个房间的状态快照（转写进度、token 用量、最近一次出错）。
             -- 控制台展示用；重启后读回来，不用从零开始猜。
             CREATE TABLE IF NOT EXISTS recognition_versions (
                room TEXT NOT NULL, anchor INTEGER NOT NULL, kind TEXT NOT NULL,
                fingerprint TEXT NOT NULL, run_id TEXT NOT NULL, revision INTEGER NOT NULL,
                PRIMARY KEY(room,anchor,kind)
             );
             CREATE TABLE IF NOT EXISTS pipeline_status (
                room TEXT PRIMARY KEY, status TEXT NOT NULL
             );",
        )?;
        // 老库的 outbox 没有 inflight / kind 列。SQLite 不支持 ADD COLUMN IF NOT EXISTS，
        // 只能先查 PRAGMA 再决定是否加。
        if !has_column(&db, "outbox", "inflight")? {
            db.execute(
                "ALTER TABLE outbox ADD COLUMN inflight INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // outbox.kind 标记这批数据是什么：弹幕批次、字幕批次还是 AI 报告。
        // 老库里的行全是弹幕批次，默认值正好是它。
        if !has_column(&db, "outbox", "kind")? {
            db.execute(
                "ALTER TABLE outbox ADD COLUMN kind TEXT NOT NULL DEFAULT 'batch'",
                [],
            )?;
        }
        // WAL / SHM 是 WAL 模式启用后才出现的，同样收紧。
        for suffix in ["-wal", "-shm"] {
            restrict_permissions(&state.join(format!("{DATABASE_FILE}{suffix}")), 0o600);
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
    /// 取下一批待发送的弹幕批次。
    ///
    /// 多房间并发录制时同一批可能被重复取走，用 `inflight` 标记避免：
    /// - 上一轮发送失败留下的批次（`inflight=0`）优先重发，保证顺序；
    /// - 同时允许为**其它房间**生成新批次，不能因为某个房间有在途批次就
    ///   把整条上传流水堵住。
    ///
    /// 只取 [`OutboxKind::Batch`]：字幕批次、AI 报告各有各的上传接口，
    /// 不能混进这里发到 `/api/v1/batches`。
    pub fn next_batch(&mut self) -> Result<Option<(String, String)>> {
        self.next_batch_of_kind(OutboxKind::Batch)
    }

    /// [`Self::next_batch_of_kind`] 最初的命名，保留给已有调用方。
    pub fn next_batch_of(&mut self, kind: OutboxKind) -> Result<Option<(String, String)>> {
        self.next_batch_of_kind(kind)
    }

    /// 取下一批指定类型的待发数据。
    ///
    /// 只有弹幕批次会从 observations 现场打包；其它类型（字幕、AI 报告）由
    /// 各自的流水线整件入队（见 [`Self::enqueue_subtitle_batch`] /
    /// [`Self::enqueue_ai_analysis`]），这里只负责按先来后到取走并标为在途。
    /// 各类型互不串台：取字幕不会碰 observations，取弹幕批次也取不到字幕。
    pub fn next_batch_of_kind(&mut self, kind: OutboxKind) -> Result<Option<(String, String)>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // 先看重发队列里有没有没人取的批次。
        let retry: Option<(String, String)> = tx
            .query_row(
                "SELECT id,body FROM outbox
                 WHERE sent=0 AND inflight=0 AND kind=?1 ORDER BY rowid LIMIT 1",
                [kind.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, body)) = retry.as_ref() {
            tx.execute("UPDATE outbox SET inflight=1 WHERE id=?1", [id])?;
            tx.commit()?;
            return Ok(Some((id.clone(), body.clone())));
        }
        if kind != OutboxKind::Batch {
            return Ok(None);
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
            let mut q = tx
                .prepare("SELECT id,item FROM observations WHERE held=0 AND room=?1 ORDER BY id")?;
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
            "INSERT INTO outbox(id,body,inflight,kind) VALUES(?1,?2,1,'batch')",
            params![id, body],
        )?;
        tx.commit()?;
        Ok(Some((id, body)))
    }

    /// 整件入队一条待发数据（字幕批次、AI 报告用）。
    ///
    /// 弹幕批次不走这里：它由 [`Self::next_batch`] 从 observations 现场打包。
    pub fn enqueue(&self, kind: OutboxKind, id: &str, body: &str) -> Result<()> {
        ensure!(
            kind != OutboxKind::Batch,
            "danmaku batches are built by next_batch, use record() instead"
        );
        self.insert_outbox(kind, id, body.to_string()).map(|_| ())
    }

    /// 把一批字幕整件入队，返回 outbox 行 id（就是 `batch_id`）。
    ///
    /// 先自检再入队：中心站会拒绝时间不合法或夹带凭据的载荷，在本地拦下来
    /// 才不会让 outbox 里堆满永远发不出去的行。
    pub fn enqueue_subtitle_batch(&self, batch: &SubtitleBatch) -> Result<String> {
        batch.validate().map_err(anyhow::Error::msg)?;
        let id = batch.batch_id.to_string();
        self.enqueue_versioned(OutboxKind::SubtitleBatch, id, serde_json::to_value(batch)?)
    }

    pub fn enqueue_ai_analysis(&self, report: &AiAnalysisReport) -> Result<String> {
        report.validate().map_err(anyhow::Error::msg)?;
        self.enqueue_versioned(
            OutboxKind::AiAnalysis,
            Uuid::new_v4().to_string(),
            serde_json::to_value(report)?,
        )
    }

    // 版本信息和载荷一起落盘。重试使用原文，配置切换后不回写旧队列。
    pub(crate) fn enqueue_versioned(
        &self,
        kind: OutboxKind,
        id: String,
        mut body: Value,
    ) -> Result<String> {
        let settings = self.settings()?.pipeline;
        let room = body["room_id"].as_str().context("missing room")?.to_owned();
        let anchor = body["live_start_ms"].as_i64().context("missing anchor")?;
        let tx = self.0.unchecked_transaction()?;
        let previous = |track: OutboxKind| -> Result<Option<(String, String, u32)>> {
            Ok(tx.query_row("SELECT fingerprint,run_id,revision FROM recognition_versions WHERE room=? AND anchor=? AND kind=?",
                params![room,anchor,track.as_str()],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?)
        };
        let mut input = None;
        let (model, version, config) = match kind {
            OutboxKind::SubtitleBatch => {
                let cfg = &settings.audio_subtitle;
                let bundled = crate::singing::bundled_models()
                    .is_some_and(|root| root.join("zh") == Path::new(&cfg.local_model_dir));
                let (model, version) = if cfg.provider == "local_sherpa" {
                    if bundled {
                        ("Zipformer Small CTC 中文", "2025-04-01 INT8")
                    } else {
                        ("本地 ASR", "自定义")
                    }
                } else {
                    (cfg.model.as_str(), "自定义")
                };
                (
                    model,
                    version,
                    json!([
                        cfg.provider,
                        cfg.model,
                        cfg.language,
                        cfg.local_model_dir,
                        cfg.x_asr_hotwords,
                        cfg.chunk_secs,
                        cfg.skip_silence
                    ]),
                )
            }
            OutboxKind::AiAnalysis => {
                input = previous(OutboxKind::SubtitleBatch)?.map(|r| r.1);
                let cfg = &settings.ai_analysis;
                (
                    body["model"].as_str().unwrap_or("AI"),
                    "1",
                    json!([
                        body["provider"],
                        body["model"],
                        cfg.include_danmaku_context,
                        input
                    ]),
                )
            }
            OutboxKind::Song => (
                "CED Tiny + Zipformer Small",
                "2024-04 INT8",
                json!([60, 36, 0.50]),
            ),
            OutboxKind::Batch => bail!("raw events have no model version"),
        };
        let model: String = model
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect::<String>()
            .replace(['/', '\\'], "·");
        let config_digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&config)?));
        let mut meta = json!({"model":model,"model_version":version,"pipeline_version":"2",
            "recorder_version":env!("CARGO_PKG_VERSION"),"config_digest":config_digest,"input_subtitle_run_id":input});
        let fingerprint = meta.to_string();
        let (run, revision) = match previous(kind)? {
            Some((old, key, n)) if old == fingerprint => (key, n),
            Some((_, _, n)) => (Uuid::new_v4().to_string(), n + 1),
            None => (Uuid::new_v4().to_string(), 1),
        };
        tx.execute(
            "INSERT OR REPLACE INTO recognition_versions VALUES(?,?,?,?,?,?)",
            params![room, anchor, kind.as_str(), fingerprint, run, revision],
        )?;
        meta["run_id"] = json!(run);
        meta["revision"] = json!(revision);
        body["recognition"] = meta;
        if kind == OutboxKind::SubtitleBatch {
            body["coverage"] =
                json!({"start_ms":body["window_start_ms"],"end_ms":body["window_end_ms"]});
        }
        tx.execute(
            "INSERT INTO outbox(id,body,inflight,kind) VALUES(?1,?2,0,?3)",
            params![id, body.to_string(), kind.as_str()],
        )?;
        tx.commit()?;
        Ok(id)
    }

    fn insert_outbox(&self, kind: OutboxKind, id: &str, body: String) -> Result<String> {
        self.0.execute(
            "INSERT INTO outbox(id,body,inflight,kind) VALUES(?1,?2,0,?3)",
            params![id, body, kind.as_str()],
        )?;
        Ok(id.to_string())
    }

    /// 某条 outbox 记录的类型；记录不存在或类型未知时为 `None`。
    pub fn outbox_kind(&self, id: &str) -> Result<Option<OutboxKind>> {
        let raw: Option<String> = self
            .0
            .query_row("SELECT kind FROM outbox WHERE id=?1", [id], |r| r.get(0))
            .optional()?;
        Ok(raw.as_deref().and_then(OutboxKind::parse))
    }

    /// 标记一条 outbox 数据已送达。
    ///
    /// 只有**弹幕批次**送达才意味着「场次汇总已经上报过」、需要清掉已发的汇总。
    /// 字幕批次和 AI 报告的载荷里同样有 `room_id`，要是照着它去清汇总，还没
    /// 随弹幕批次发出去的在线人数采样会被提前抹掉。所以类型一律取自 outbox
    /// 行本身，调用方说对说错都不要紧。
    pub fn acknowledged(&mut self, id: &str) -> Result<()> {
        let kind = self.outbox_kind(id)?.unwrap_or(OutboxKind::Batch);
        self.acknowledge(id, kind)
    }

    /// 标记指定类型的一条 outbox 数据已送达。
    ///
    /// 类型对不上说明调用方取错了行：报错，而不是将错就错地按另一种类型收尾。
    pub fn acknowledged_of_kind(&mut self, id: &str, kind: OutboxKind) -> Result<()> {
        match self.outbox_kind(id)? {
            Some(stored) if stored == kind => {}
            Some(stored) => bail!("outbox entry {id} is a {stored}, not a {kind}"),
            None => bail!("outbox entry {id} does not exist"),
        }
        self.acknowledge(id, kind)
    }

    fn acknowledge(&mut self, id: &str, kind: OutboxKind) -> Result<()> {
        let tx = self.0.transaction()?;
        if kind == OutboxKind::Batch {
            // 取出这一批属于哪个房间，用于清掉已上报的汇总。
            // summary 若每批都原样带上，服务端会把同一份在线采样重复插入
            // （ll_online_samples 用 seq 主键，所以不会撞主键，只会越堆越多）。
            let room: Option<String> = tx
                .query_row("SELECT body FROM outbox WHERE id=?1", [id], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
                .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
                .and_then(|body| {
                    body.get("room_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                });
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
        }
        tx.execute("UPDATE outbox SET sent=1, inflight=0 WHERE id=?1", [id])?;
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
    /// 不分类型：弹幕批次、字幕批次、AI 报告一起放开。
    pub fn release_inflight(&self) -> Result<()> {
        self.0
            .execute("UPDATE outbox SET inflight=0 WHERE sent=0", [])?;
        Ok(())
    }

    /// 只清掉某一种类型数据的在途标记。
    ///
    /// 某个上传接口中途失败时用：那一类数据留到下一轮重发，其它类型的在途
    /// 数据不受影响（它们可能正由另一个上传器发送）。
    pub fn release_inflight_of_kind(&self, kind: OutboxKind) -> Result<()> {
        self.0.execute(
            "UPDATE outbox SET inflight=0 WHERE sent=0 AND kind=?1",
            [kind.as_str()],
        )?;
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
        Ok(serde_json::json!({
            "queued_observations": count("SELECT COUNT(*) FROM observations WHERE held=0")?,
            "unresolved_observations": count("SELECT COUNT(*) FROM observations WHERE held=1")?,
            // 下面三个计数不分类型：弹幕批次、字幕批次、AI 报告都在 outbox 里排队。
            "pending_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=0")?,
            "rejected_batches": count("SELECT COUNT(*) FROM outbox WHERE sent<0")?,
            "sent_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=1")?,
            "dropped_events": count("SELECT COALESCE(SUM(count),0) FROM dropped_events")?,
            "rooms": self.capture_statuses()?,
            "last_upload_ms": last_upload_ms,
            "upload_error": upload_error,
            // Stage 2：按类型拆开的计数，字段名沿用「batches / reports」的习惯叫法。
            "pending_subtitle_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=0 AND kind='subtitle_batch'")?,
            "rejected_subtitle_batches": count("SELECT COUNT(*) FROM outbox WHERE sent<0 AND kind='subtitle_batch'")?,
            "sent_subtitle_batches": count("SELECT COUNT(*) FROM outbox WHERE sent=1 AND kind='subtitle_batch'")?,
            "pending_ai_reports": count("SELECT COUNT(*) FROM outbox WHERE sent=0 AND kind='ai_analysis'")?,
            "rejected_ai_reports": count("SELECT COUNT(*) FROM outbox WHERE sent<0 AND kind='ai_analysis'")?,
            "sent_ai_reports": count("SELECT COUNT(*) FROM outbox WHERE sent=1 AND kind='ai_analysis'")?,
            "pipeline_rooms": self.list_pipeline_statuses()?,
        }))
    }

    // -----------------------------------------------------------------
    // Stage 2 流水线状态
    // -----------------------------------------------------------------

    /// 写入某个房间的流水线状态，整份覆盖。
    pub fn save_pipeline_status(&self, room: &str, status: &RoomPipelineStatus) -> Result<()> {
        self.0.execute(
            "INSERT INTO pipeline_status(room,status) VALUES(?1,?2)
             ON CONFLICT(room) DO UPDATE SET status=excluded.status",
            params![room, serde_json::to_string(status)?],
        )?;
        Ok(())
    }

    /// 删除某个房间的流水线状态（删除房间时调用）。
    pub fn delete_pipeline_status(&self, room: &str) -> Result<()> {
        self.0
            .execute("DELETE FROM pipeline_status WHERE room=?1", [room])?;
        Ok(())
    }

    /// 某个房间的流水线状态；没记录过就是 `None`。
    pub fn load_pipeline_status(&self, room: &str) -> Result<Option<RoomPipelineStatus>> {
        let raw: Option<String> = self
            .0
            .query_row(
                "SELECT status FROM pipeline_status WHERE room=?1",
                [room],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        // 解析不了的行当作没有：状态只是快照，下一次写入就会覆盖它，
        // 不该让一行坏数据把整个状态接口拖垮。
        Ok(parse_pipeline_status(room, &raw))
    }

    /// 所有房间的流水线状态，按房间号排序。
    ///
    /// 解析不了的行（比如更新的节点版本写下、这一版读不懂的字段组合）直接跳过：
    /// 状态是随时会被重写的快照，为它让 `/status` 整个报错不值得。
    pub fn list_pipeline_statuses(&self) -> Result<Vec<RoomPipelineStatus>> {
        let mut statuses = Vec::new();
        {
            let mut query = self
                .0
                .prepare("SELECT room, status FROM pipeline_status ORDER BY room")?;
            let rows = query.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (room, raw) = row?;
                if let Some(status) = parse_pipeline_status(&room, &raw) {
                    statuses.push(status);
                }
            }
        }
        Ok(statuses)
    }

    /// 每个房间一份采集状态（带 `room_id`），按房间号排序。
    pub fn capture_statuses(&self) -> Result<Vec<serde_json::Value>> {
        let mut rooms = Vec::new();
        {
            let mut q = self
                .0
                .prepare("SELECT room, status FROM capture_status ORDER BY room")?;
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
        Ok(rooms)
    }

    /// 某个房间的采集状态；没录过就是 `None`。
    pub fn capture_status(&self, room: &str) -> Result<Option<serde_json::Value>> {
        let raw: Option<String> = self
            .0
            .query_row(
                "SELECT status FROM capture_status WHERE room=?1",
                [room],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut status: serde_json::Value = serde_json::from_str(&raw)?;
        if let Some(obj) = status.as_object_mut() {
            obj.insert(
                "room_id".into(),
                serde_json::Value::String(room.to_string()),
            );
        }
        Ok(Some(status))
    }

    // -----------------------------------------------------------------
    // 运行时设置
    // -----------------------------------------------------------------

    /// 读取运行时设置；从没保存过就是默认值。
    pub fn settings(&self) -> Result<RuntimeSettings> {
        let raw: Option<String> = self
            .0
            .query_row("SELECT json FROM settings WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(match raw {
            Some(json) => serde_json::from_str::<SettingsRow>(&json)?.into(),
            None => RuntimeSettings::default(),
        })
    }

    /// 是否已经保存过设置。用来区分「首次启动，可以写入种子值」和「用户改过了」。
    pub fn settings_saved(&self) -> Result<bool> {
        let saved: i64 =
            self.0
                .query_row("SELECT COUNT(*) FROM settings WHERE singleton=1", [], |r| {
                    r.get(0)
                })?;
        Ok(saved > 0)
    }

    /// 整份覆盖写入运行时设置。
    ///
    /// 节点令牌与流水线的 `api_key` 以明文落在这个文件里——所以数据库文件
    /// 与所在目录都收紧为仅本用户可读写，见 [`Store::open`]。
    pub fn save_settings(&self, settings: &RuntimeSettings) -> Result<()> {
        let json = serde_json::to_string(&SettingsRow::from(settings.clone()))?;
        self.0.execute(
            "INSERT INTO settings(singleton,json,updated_at_ms) VALUES(1,?1,?2)
             ON CONFLICT(singleton) DO UPDATE SET json=excluded.json, updated_at_ms=excluded.updated_at_ms",
            params![json, now_ms()],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------
    // 受管账号
    // -----------------------------------------------------------------

    pub fn managed_accounts(&self) -> Result<Vec<ManagedAccount>> {
        let mut query = self.0.prepare(
            "SELECT uid, username, cookie_file, source, status, status_reason, cooldown_until_ms, updated_at_ms
             FROM managed_accounts ORDER BY uid",
        )?;
        let rows = query.query_map([], account_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn managed_account(&self, uid: u64) -> Result<Option<ManagedAccount>> {
        Ok(self.0
            .query_row(
                "SELECT uid, username, cookie_file, source, status, status_reason, cooldown_until_ms, updated_at_ms
                 FROM managed_accounts WHERE uid=?1",
                [uid as i64],
                account_from_row,
            )
            .optional()?)
    }

    /// 插入或整体替换一个账号。
    pub fn upsert_managed_account(&self, account: &ManagedAccount) -> Result<()> {
        self.0.execute(
            "INSERT INTO managed_accounts
                 (uid, username, cookie_file, source, status, status_reason, cooldown_until_ms, updated_at_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(uid) DO UPDATE SET
                 username=excluded.username, cookie_file=excluded.cookie_file, source=excluded.source,
                 status=excluded.status, status_reason=excluded.status_reason,
                 cooldown_until_ms=excluded.cooldown_until_ms, updated_at_ms=excluded.updated_at_ms",
            params![
                account.uid as i64,
                account.username,
                path_text(&account.cookie_file),
                account.source,
                account.status.as_str(),
                account.status_reason,
                account.cooldown_until_ms,
                account.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    /// 只更新健康状态（与可选的昵称），不动 Cookie 路径与来源。
    ///
    /// 返回 `false` 表示这个账号已不存在。
    #[allow(clippy::too_many_arguments)]
    pub fn update_account_health(
        &self,
        uid: u64,
        status: AccountStatus,
        reason: Option<&str>,
        cooldown_until_ms: Option<i64>,
        username: Option<&str>,
    ) -> Result<bool> {
        let updated = self.0.execute(
            "UPDATE managed_accounts
             SET status=?2, status_reason=?3, cooldown_until_ms=?4, updated_at_ms=?5,
                 username=COALESCE(?6, username)
             WHERE uid=?1",
            params![
                uid as i64,
                status.as_str(),
                reason,
                cooldown_until_ms,
                now_ms(),
                username,
            ],
        )?;
        Ok(updated > 0)
    }

    /// 删除账号记录，返回是否真的删了。
    pub fn delete_managed_account(&self, uid: u64) -> Result<bool> {
        Ok(self
            .0
            .execute("DELETE FROM managed_accounts WHERE uid=?1", [uid as i64])?
            > 0)
    }

    pub fn tombstoned_accounts(&self) -> Result<Vec<u64>> {
        self.uids("SELECT uid FROM account_tombstones ORDER BY uid")
    }

    pub fn tombstone_account(&self, uid: u64) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO account_tombstones(uid, removed_at_ms) VALUES(?1, ?2)",
            params![uid as i64, now_ms()],
        )?;
        Ok(())
    }

    pub fn untombstone_account(&self, uid: u64) -> Result<()> {
        self.0
            .execute("DELETE FROM account_tombstones WHERE uid=?1", [uid as i64])?;
        Ok(())
    }

    fn uids(&self, sql: &str) -> Result<Vec<u64>> {
        let mut query = self.0.prepare(sql)?;
        let rows = query.query_map([], |row| row.get::<_, i64>(0))?;
        rows.map(|row| Ok(row? as u64)).collect()
    }

    // -----------------------------------------------------------------
    // 受管房间
    // -----------------------------------------------------------------

    pub fn managed_rooms(&self) -> Result<Vec<ManagedRoom>> {
        let mut query = self.0.prepare(
            "SELECT room_id, source, enabled, remark, streamer_uid, streamer_name, title,
                    avatar_url, cover_url, guild, audio_subtitle_enabled, ai_analysis_enabled,
                    created_at_ms, updated_at_ms
             FROM managed_rooms ORDER BY created_at_ms, room_id",
        )?;
        let rows = query.query_map([], room_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn managed_room(&self, room_id: u64) -> Result<Option<ManagedRoom>> {
        Ok(self
            .0
            .query_row(
                "SELECT room_id, source, enabled, remark, streamer_uid, streamer_name, title,
                        avatar_url, cover_url, guild, audio_subtitle_enabled, ai_analysis_enabled,
                        created_at_ms, updated_at_ms
                 FROM managed_rooms WHERE room_id=?1",
                [room_id as i64],
                room_from_row,
            )
            .optional()?)
    }

    /// 插入或整体替换一个房间。`created_at_ms` 以库里已有的为准（新建时用传入值）。
    pub fn upsert_managed_room(&self, room: &ManagedRoom) -> Result<()> {
        self.0.execute(
            "INSERT INTO managed_rooms
                 (room_id, source, enabled, remark, streamer_uid, streamer_name, title,
                  avatar_url, cover_url, guild, audio_subtitle_enabled, ai_analysis_enabled,
                  created_at_ms, updated_at_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
             ON CONFLICT(room_id) DO UPDATE SET
                 source=excluded.source, enabled=excluded.enabled, remark=excluded.remark,
                 streamer_uid=excluded.streamer_uid, streamer_name=excluded.streamer_name,
                 title=excluded.title, avatar_url=excluded.avatar_url, cover_url=excluded.cover_url,
                 guild=excluded.guild, audio_subtitle_enabled=excluded.audio_subtitle_enabled,
                 ai_analysis_enabled=excluded.ai_analysis_enabled,
                 updated_at_ms=excluded.updated_at_ms",
            params![
                room.room_id as i64,
                room.source,
                room.enabled,
                room.remark,
                room.streamer_uid,
                room.streamer_name,
                room.title,
                room.avatar_url,
                room.cover_url,
                // 公会三态：NULL = 不知道，空串 = 查过了、没有公会。
                room.guild.as_ref().map(|guild| match guild.as_deref() {
                    Some(name) => name.to_string(),
                    None => String::new(),
                }),
                room.audio_subtitle_enabled,
                room.ai_analysis_enabled,
                room.created_at_ms,
                room.updated_at_ms,
            ],
        )?;
        Ok(())
    }

    /// 删除房间记录，返回是否真的删了。
    pub fn delete_managed_room(&self, room_id: u64) -> Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM managed_rooms WHERE room_id=?1",
            [room_id as i64],
        )? > 0)
    }

    pub fn tombstoned_rooms(&self) -> Result<Vec<u64>> {
        self.uids("SELECT room_id FROM hub_room_tombstones ORDER BY room_id")
    }

    pub fn tombstone_room(&self, room_id: u64) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO hub_room_tombstones(room_id, deleted_at_ms) VALUES(?1, ?2)",
            params![room_id as i64, now_ms()],
        )?;
        Ok(())
    }

    pub fn untombstone_room(&self, room_id: u64) -> Result<()> {
        self.0.execute(
            "DELETE FROM hub_room_tombstones WHERE room_id=?1",
            [room_id as i64],
        )?;
        Ok(())
    }
}

fn account_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedAccount> {
    Ok(ManagedAccount {
        uid: row.get::<_, i64>(0)? as u64,
        username: row.get(1)?,
        cookie_file: PathBuf::from(row.get::<_, String>(2)?),
        source: row.get(3)?,
        status: AccountStatus::parse(&row.get::<_, String>(4)?),
        status_reason: row.get(5)?,
        cooldown_until_ms: row.get(6)?,
        updated_at_ms: row.get(7)?,
    })
}

fn room_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ManagedRoom> {
    let guild: Option<String> = row.get(9)?;
    Ok(ManagedRoom {
        room_id: row.get::<_, i64>(0)? as u64,
        source: row.get(1)?,
        enabled: row.get::<_, i64>(2)? != 0,
        remark: row.get(3)?,
        streamer_uid: row.get(4)?,
        streamer_name: row.get(5)?,
        title: row.get(6)?,
        avatar_url: row.get(7)?,
        cover_url: row.get(8)?,
        guild: guild.map(|value| (!value.is_empty()).then_some(value)),
        audio_subtitle_enabled: row.get::<_, Option<i64>>(10)?.map(|value| value != 0),
        ai_analysis_enabled: row.get::<_, Option<i64>>(11)?.map(|value| value != 0),
        created_at_ms: row.get(12)?,
        updated_at_ms: row.get(13)?,
    })
}

/// 账号健康状态（`managed_accounts.status` 列）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    /// 登录态校验通过，可以分配房间。
    Healthy,
    /// 被 B 站临时风控，冷却到期后自动恢复。
    Cooling,
    /// 登录态失效，需要重新登录。
    Dead,
    /// 还没校验过，或者校验时网络不通。
    Unverified,
}

impl AccountStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountStatus::Healthy => "healthy",
            AccountStatus::Cooling => "cooling",
            AccountStatus::Dead => "dead",
            AccountStatus::Unverified => "unverified",
        }
    }

    /// 库里出现不认识的状态值时按「未校验」处理：宁可多校验一次，
    /// 也不要把一个未知状态的账号当成健康的拿去分配房间。
    pub fn parse(value: &str) -> Self {
        match value {
            "healthy" => AccountStatus::Healthy,
            "cooling" => AccountStatus::Cooling,
            "dead" => AccountStatus::Dead,
            _ => AccountStatus::Unverified,
        }
    }
}

/// 账号来源（`managed_accounts.source` 列）。
pub mod account_source {
    /// 控制台里扫码或粘贴 Cookie 添加。
    pub const MANUAL: &str = "manual";
    /// 启动参数 `--bili-cookie-file` 指定。
    pub const FILE: &str = "file";
    /// `--config` 导入的配置文件。
    pub const CONFIG: &str = "config";
    /// 环境变量 `LIVELOOM_BILI_COOKIE`。
    pub const ENV: &str = "env";
    /// 启动时在状态目录里自动发现的旧 Cookie 文件。
    pub const DISCOVERED: &str = "discovered";
}

/// 房间来源（`managed_rooms.source` 列）。
pub mod room_source {
    /// 用户手动添加，或启动参数 `--room` / `--config` 导入。
    pub const LOCAL: &str = "local";
    /// 中心站下发的默认房间。
    pub const HUB: &str = "hub";
}

/// `managed_accounts` 的一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedAccount {
    pub uid: u64,
    pub username: String,
    /// Cookie 文件路径。文件内容不进数据库。
    pub cookie_file: PathBuf,
    pub source: String,
    pub status: AccountStatus,
    pub status_reason: Option<String>,
    /// 冷却到期时间（Unix 毫秒），仅 `cooling` 状态有值。
    pub cooldown_until_ms: Option<i64>,
    pub updated_at_ms: i64,
}

/// `managed_rooms` 的一行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedRoom {
    pub room_id: u64,
    pub source: String,
    pub enabled: bool,
    pub remark: Option<String>,
    pub streamer_uid: Option<String>,
    pub streamer_name: Option<String>,
    pub title: Option<String>,
    pub avatar_url: Option<String>,
    pub cover_url: Option<String>,
    /// 主播所属公会，三态（与上传契约一致）：`None` = 不知道；
    /// `Some(None)` = 查到了、没有公会；`Some(Some(name))` = 有公会。
    pub guild: Option<Option<String>>,
    /// `None` = 跟随全局流水线开关。
    pub audio_subtitle_enabled: Option<bool>,
    /// `None` = 跟随全局流水线开关。
    pub ai_analysis_enabled: Option<bool>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// 通过中心站账号登录绑定设备后保存的元信息（真实凭据在 `node_token`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundDevice {
    pub id: String,
    pub name: String,
    pub account_username: String,
    pub bound_at_ms: i64,
}

/// 运行时设置：控制台「设置」页看到的那一份。
///
/// 故意**不**实现 `Serialize`：里面有 [`Secret`]。对外一律用
/// [`crate::runtime::SettingsView`]（只含打码值），落盘用私有的 `SettingsRow`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeSettings {
    /// 中心站地址：HTTPS，或回环地址的 HTTP。
    pub server_url: Option<String>,
    /// 中心站暴露的 Unix socket。与 `server_url` 同时配置时以 `server_url` 为准。
    pub socket_path: Option<String>,
    /// 节点令牌（`LIVELOOM_NODE_TOKEN`）。
    pub node_token: Secret,
    pub account_capacity: usize,
    /// 是否从中心站拉取默认房间。
    pub hub_default_rooms_enabled: bool,
    pub sync_interval_secs: u64,
    /// 是否在后台自动检查、下载并安装新版本。
    pub auto_update_enabled: bool,
    pub pipeline: PipelineConfig,
    /// 用中心站账号登录绑定的设备信息；手动填写令牌或来源为环境变量时为 `None`。
    pub bound_device: Option<BoundDevice>,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            server_url: None,
            socket_path: None,
            node_token: Secret::default(),
            account_capacity: DEFAULT_ACCOUNT_CAPACITY,
            hub_default_rooms_enabled: true,
            sync_interval_secs: DEFAULT_SYNC_INTERVAL_SECS,
            auto_update_enabled: true,
            pipeline: PipelineConfig::default(),
            bound_device: None,
        }
    }
}

/// [`RuntimeSettings`] 的落盘形态。密钥只在这里以明文出现，且只进数据库文件。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SettingsRow {
    #[serde(default)]
    server_url: Option<String>,
    #[serde(default)]
    socket_path: Option<String>,
    #[serde(default)]
    node_token: Option<String>,
    #[serde(default = "default_account_capacity")]
    account_capacity: usize,
    #[serde(default = "default_true")]
    hub_default_rooms_enabled: bool,
    #[serde(default = "default_sync_interval")]
    sync_interval_secs: u64,
    #[serde(default = "default_true")]
    auto_update_enabled: bool,
    #[serde(default)]
    pipeline: StoredPipeline,
    #[serde(default)]
    bound_device: Option<BoundDevice>,
}

impl Default for SettingsRow {
    fn default() -> Self {
        RuntimeSettings::default().into()
    }
}

impl From<RuntimeSettings> for SettingsRow {
    fn from(settings: RuntimeSettings) -> Self {
        Self {
            server_url: settings.server_url,
            socket_path: settings.socket_path,
            node_token: settings.node_token.expose().map(str::to_string),
            account_capacity: settings.account_capacity,
            hub_default_rooms_enabled: settings.hub_default_rooms_enabled,
            sync_interval_secs: settings.sync_interval_secs,
            auto_update_enabled: settings.auto_update_enabled,
            pipeline: settings.pipeline.into(),
            bound_device: settings.bound_device,
        }
    }
}

impl From<SettingsRow> for RuntimeSettings {
    fn from(row: SettingsRow) -> Self {
        Self {
            server_url: row.server_url,
            socket_path: row.socket_path,
            node_token: Secret::new(row.node_token),
            account_capacity: row.account_capacity.max(1),
            hub_default_rooms_enabled: row.hub_default_rooms_enabled,
            sync_interval_secs: row.sync_interval_secs,
            auto_update_enabled: row.auto_update_enabled,
            pipeline: row.pipeline.into(),
            bound_device: row.bound_device,
        }
    }
}

fn default_account_capacity() -> usize {
    DEFAULT_ACCOUNT_CAPACITY
}

fn default_true() -> bool {
    true
}

fn default_sync_interval() -> u64 {
    DEFAULT_SYNC_INTERVAL_SECS
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 当前 Unix 毫秒。
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut query = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 把 `pipeline_status` 里的一行解析成状态；解析不了时记一条日志并返回 `None`。
///
/// 房间号以表的主键为准：状态里的 `room_id` 缺失或对不上时用主键补上。
fn parse_pipeline_status(room: &str, raw: &str) -> Option<RoomPipelineStatus> {
    match serde_json::from_str::<RoomPipelineStatus>(raw) {
        Ok(mut status) => {
            status.room_id = room.to_string();
            Some(status)
        }
        Err(error) => {
            tracing::warn!(room, %error, "流水线状态无法解析，已忽略");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 多任务共享的 Store
// ---------------------------------------------------------------------------

/// 可以在多个任务之间共享的 [`Store`]。
///
/// rusqlite 的 `Connection` 是 `Send` 但不是 `Sync`。录制任务、上传循环、
/// Web 请求都要读写同一个库，所以用一把互斥锁包起来。
///
/// **不要跨 `.await` 持锁**：上传时只在「取批次」「确认/拒绝」这两瞬间各拿一次，
/// 等 HTTP 响应期间锁是放开的，否则中心站一慢，所有房间的录制都会跟着卡住。
/// [`Self::with`] 强制每次只做一段同步操作，正是为此。
#[derive(Clone)]
pub struct SharedStore(Arc<Mutex<Store>>);

impl SharedStore {
    pub fn open(state: &Path) -> Result<Self> {
        Ok(Self(Arc::new(Mutex::new(Store::open(state)?))))
    }

    /// 在锁内执行一段同步的数据库操作。
    pub fn with<R>(&self, operation: impl FnOnce(&mut Store) -> Result<R>) -> Result<R> {
        operation(&mut self.lock())
    }

    /// 直接拿锁。只在需要多次调用 `Store` 方法、且中间不跨 `.await` 时使用。
    pub fn lock(&self) -> MutexGuard<'_, Store> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl std::fmt::Debug for SharedStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedStore")
    }
}

// ---------------------------------------------------------------------------
// 状态目录里的敏感文件
// ---------------------------------------------------------------------------

/// 写入只允许本用户读写的文本文件（Cookie、令牌之类）。
///
/// Unix 上以 `0600` 创建，文件从出现那一刻起就不对其他用户可读，
/// 而不是先写完再 chmod。
pub fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let result = write_file(path, contents);
    result.with_context(|| format!("写入文件失败：{}", path.display()))
}

#[cfg(unix)]
fn write_file(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())
}

#[cfg(not(unix))]
fn write_file(path: &Path, contents: &str) -> std::io::Result<()> {
    fs::write(path, contents)
}

/// 创建（或收紧）一个只允许本用户进入的目录，例如 `<state>/cookies`。
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    restrict_permissions(path, 0o700);
    Ok(())
}

/// Unix：把文件/目录权限收紧到 `mode`。其它平台是空操作。
///
/// 权限收不紧不应该让节点起不来（例如挂载卷不支持 chmod）：影响只是
/// 「别的用户能不能读到」，所以失败时只记一条调试日志。
#[cfg(unix)]
fn restrict_permissions(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
        tracing::debug!(path = %path.display(), %error, "无法收紧文件权限");
    }
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path, _mode: u32) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::OutboxKind;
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
            store.record(
                &room,
                false,
                Item::Event(event(7_300_000_000_000 + i, &big)),
            )?;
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

    // ------------------------------------------------------------------
    // 迁移与运行时设置
    // ------------------------------------------------------------------

    /// 最早期的库：outbox 没有 inflight 也没有 kind 列。升级后旧行要照常重发。
    #[test]
    fn old_database_without_inflight_or_kind_columns_is_migrated() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let legacy = Connection::open(dir.path().join("archive.sqlite3"))?;
        legacy.execute_batch(
            "CREATE TABLE outbox (id TEXT PRIMARY KEY, body TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0);
             INSERT INTO outbox(id, body, sent) VALUES('legacy-1', '{\"batch_id\":\"legacy-1\"}', 0);",
        )?;
        drop(legacy);

        let mut store = Store::open(dir.path())?;
        {
            let mut query = store.0.prepare("PRAGMA table_info(outbox)")?;
            let columns: Vec<String> = query
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<_>>()?;
            assert!(columns.iter().any(|name| name == "inflight"));
            assert!(columns.iter().any(|name| name == "kind"));
        }
        // 旧行默认是弹幕批次，且没有被标成在途。
        let (kind, inflight): (String, i64) = store.0.query_row(
            "SELECT kind, inflight FROM outbox WHERE id='legacy-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(kind, "batch");
        assert_eq!(inflight, 0);
        assert_eq!(store.outbox_kind("legacy-1")?, Some(OutboxKind::Batch));
        let (id, _) = store
            .next_batch()?
            .context("legacy batch must still be sent")?;
        assert_eq!(id, "legacy-1");
        // 重复打开是幂等的：迁移不会加第二遍。
        let again = Store::open(dir.path())?;
        let count: i64 = again.0.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('outbox') WHERE name='kind'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
        // 新建的控制台表也都在。
        for table in [
            "settings",
            "managed_accounts",
            "managed_rooms",
            "hub_room_tombstones",
            "account_tombstones",
        ] {
            let exists: i64 = again.0.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )?;
            assert_eq!(exists, 1, "缺少表 {table}");
        }
        Ok(())
    }

    fn sample_settings() -> RuntimeSettings {
        RuntimeSettings {
            server_url: Some("http://127.0.0.1:8080".into()),
            socket_path: Some("/run/liveloom/ingest.sock".into()),
            node_token: Secret::from_raw("lln_node_token_0001"),
            account_capacity: 5,
            hub_default_rooms_enabled: false,
            sync_interval_secs: 120,
            auto_update_enabled: false,
            pipeline: crate::pipeline::PipelineConfig {
                audio_subtitle: crate::pipeline::AudioSubtitleConfig {
                    enabled: true,
                    base_url: "http://127.0.0.1:9000/v1".into(),
                    api_key: Secret::from_raw("asr-secret"),
                    ..Default::default()
                },
                ai_analysis: crate::pipeline::AiAnalysisConfig {
                    api_key: Secret::from_raw("ai-secret"),
                    ..Default::default()
                },
            },
            bound_device: Some(BoundDevice {
                id: "0b3a1d5e-0000-4000-8000-000000000001".into(),
                name: "家里的主机".into(),
                account_username: "helper".into(),
                bound_at_ms: 1_800_000_000_000,
            }),
        }
    }

    #[test]
    fn settings_round_trip_through_the_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        // 从没保存过：默认值。
        assert!(!store.settings_saved()?);
        let defaults = store.settings()?;
        assert_eq!(defaults, RuntimeSettings::default());
        assert_eq!(defaults.account_capacity, DEFAULT_ACCOUNT_CAPACITY);
        assert_eq!(defaults.sync_interval_secs, 60);
        assert!(!defaults.node_token.is_set());

        let settings = sample_settings();
        store.save_settings(&settings)?;
        assert!(store.settings_saved()?);
        assert_eq!(store.settings()?, settings);
        // 重启后读回一致，密钥原样保留。
        let reopened = Store::open(dir.path())?.settings()?;
        assert_eq!(reopened, settings);
        assert_eq!(reopened.node_token.expose(), Some("lln_node_token_0001"));
        assert_eq!(
            reopened.pipeline.audio_subtitle.api_key.expose(),
            Some("asr-secret")
        );

        // 整份覆盖：清掉令牌后读回也是空。
        let mut cleared = settings.clone();
        cleared.node_token = Secret::default();
        store.save_settings(&cleared)?;
        assert!(!store.settings()?.node_token.is_set());
        Ok(())
    }

    /// 老库的 settings.json 没有后加的字段：缺的回到默认值。
    #[test]
    fn settings_json_missing_fields_reads_back_as_defaults() -> Result<()> {
        let row: SettingsRow = serde_json::from_str(
            r#"{"server_url": "https://liveloom.example.com", "node_token": "lln_old"}"#,
        )?;
        let settings = RuntimeSettings::from(row);
        assert_eq!(
            settings.server_url.as_deref(),
            Some("https://liveloom.example.com")
        );
        assert_eq!(settings.account_capacity, DEFAULT_ACCOUNT_CAPACITY);
        assert!(settings.hub_default_rooms_enabled);
        assert!(settings.auto_update_enabled);
        assert_eq!(settings.sync_interval_secs, 60);
        assert_eq!(
            settings.pipeline,
            crate::pipeline::PipelineConfig::default()
        );
        // 容量为 0 会让所有房间都分不到账号：读回时抬到 1。
        let zero: SettingsRow = serde_json::from_str(r#"{"account_capacity": 0}"#)?;
        assert_eq!(RuntimeSettings::from(zero).account_capacity, 1);
        Ok(())
    }

    #[test]
    fn managed_accounts_crud() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        assert!(store.managed_accounts()?.is_empty());

        let account = ManagedAccount {
            uid: 42,
            username: "观众甲".into(),
            cookie_file: PathBuf::from("/data/cookies/uid-42.txt"),
            source: account_source::MANUAL.to_string(),
            status: AccountStatus::Healthy,
            status_reason: None,
            cooldown_until_ms: None,
            updated_at_ms: 1_000,
        };
        store.upsert_managed_account(&account)?;
        assert_eq!(store.managed_accounts()?, vec![account.clone()]);
        assert_eq!(store.managed_account(42)?, Some(account.clone()));
        assert_eq!(store.managed_account(43)?, None);

        // 只改健康状态：Cookie 路径与来源保持不变。
        assert!(store.update_account_health(
            42,
            AccountStatus::Cooling,
            Some("风控"),
            Some(1_700_000),
            Some("新昵称")
        )?);
        let updated = store.managed_account(42)?.unwrap();
        assert_eq!(updated.status, AccountStatus::Cooling);
        assert_eq!(updated.status_reason.as_deref(), Some("风控"));
        assert_eq!(updated.cooldown_until_ms, Some(1_700_000));
        assert_eq!(updated.username, "新昵称");
        assert_eq!(updated.cookie_file, account.cookie_file);
        assert_eq!(updated.source, account_source::MANUAL);
        // 不存在的账号：更新不生效、不报错。
        assert!(!store.update_account_health(43, AccountStatus::Healthy, None, None, None)?);

        // 同 uid 再写一次是替换，不是第二行。
        store.upsert_managed_account(&ManagedAccount {
            source: account_source::CONFIG.to_string(),
            ..account.clone()
        })?;
        let accounts = store.managed_accounts()?;
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].source, account_source::CONFIG);

        assert!(store.delete_managed_account(42)?);
        assert!(!store.delete_managed_account(42)?);
        assert!(store.managed_accounts()?.is_empty());

        // 删除标记：阻止启动导入把账号再加回来。
        store.tombstone_account(42)?;
        store.tombstone_account(42)?;
        assert_eq!(store.tombstoned_accounts()?, vec![42]);
        store.untombstone_account(42)?;
        assert!(store.tombstoned_accounts()?.is_empty());
        Ok(())
    }

    #[test]
    fn managed_rooms_crud_keeps_three_state_fields() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        assert!(store.managed_rooms()?.is_empty());

        let room = ManagedRoom {
            room_id: 527206,
            source: room_source::LOCAL.to_string(),
            enabled: true,
            remark: Some("测试房间".into()),
            streamer_uid: Some("42".into()),
            streamer_name: Some("主播".into()),
            title: Some("标题".into()),
            avatar_url: Some("https://i0.hdslb.com/face.jpg".into()),
            cover_url: Some("https://i0.hdslb.com/cover.jpg".into()),
            // 查到了、没有公会：Some(None)。
            guild: Some(None),
            audio_subtitle_enabled: None,
            ai_analysis_enabled: Some(false),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        store.upsert_managed_room(&room)?;
        assert_eq!(store.managed_rooms()?, vec![room.clone()]);
        assert_eq!(store.managed_room(527206)?, Some(room.clone()));

        // 整体替换：created_at_ms 以库里已有的为准。
        let mut changed = room.clone();
        changed.enabled = false;
        changed.guild = Some(Some("八木百货".into()));
        changed.audio_subtitle_enabled = Some(true);
        changed.ai_analysis_enabled = None;
        changed.remark = None;
        changed.created_at_ms = 9_999;
        changed.updated_at_ms = 2_000;
        store.upsert_managed_room(&changed)?;
        let stored = store.managed_room(527206)?.unwrap();
        assert_eq!(stored.created_at_ms, 1_000);
        assert!(!stored.enabled);
        assert_eq!(stored.guild, Some(Some("八木百货".into())));
        assert_eq!(stored.audio_subtitle_enabled, Some(true));
        assert_eq!(stored.ai_analysis_enabled, None);
        assert_eq!(stored.remark, None);

        // 公会「不知道」：NULL。
        let unknown_guild = ManagedRoom {
            room_id: 7,
            guild: None,
            created_at_ms: 2_000,
            streamer_name: None,
            remark: None,
            title: None,
            avatar_url: None,
            cover_url: None,
            streamer_uid: None,
            ..room.clone()
        };
        store.upsert_managed_room(&unknown_guild)?;
        assert_eq!(store.managed_room(7)?.unwrap().guild, None);
        // 按创建时间再按房间号排序。
        let ids: Vec<u64> = store.managed_rooms()?.iter().map(|r| r.room_id).collect();
        assert_eq!(ids, vec![527206, 7]);

        assert!(store.delete_managed_room(7)?);
        assert!(!store.delete_managed_room(7)?);
        store.tombstone_room(7)?;
        assert_eq!(store.tombstoned_rooms()?, vec![7]);
        store.untombstone_room(7)?;
        assert!(store.tombstoned_rooms()?.is_empty());
        Ok(())
    }

    /// outbox 里可以同时有待发的字幕批次与 AI 报告：弹幕上传器不能把它们取走。
    #[test]
    fn outbox_entries_are_routed_by_kind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        store.enqueue(OutboxKind::SubtitleBatch, "sub-1", r#"{"segments":[]}"#)?;
        store.enqueue(OutboxKind::AiAnalysis, "ai-1", r#"{"summary":"x"}"#)?;
        assert_eq!(store.outbox_kind("sub-1")?, Some(OutboxKind::SubtitleBatch));
        assert_eq!(store.outbox_kind("ai-1")?, Some(OutboxKind::AiAnalysis));
        assert_eq!(store.outbox_kind("missing")?, None);

        // 没有弹幕可打包，也没有待重发的弹幕批次：弹幕队列是空的。
        assert_eq!(store.next_batch()?, None);
        // 各自的类型各自取，且互不串台。
        let (id, _) = store
            .next_batch_of(OutboxKind::AiAnalysis)?
            .context("ai report")?;
        assert_eq!(id, "ai-1");
        assert_eq!(store.next_batch_of(OutboxKind::AiAnalysis)?, None);
        let (id, _) = store
            .next_batch_of(OutboxKind::SubtitleBatch)?
            .context("subtitle batch")?;
        assert_eq!(id, "sub-1");
        // 弹幕批次必须由 next_batch 现场打包，不能手工入队。
        assert!(store.enqueue(OutboxKind::Batch, "x", "{}").is_err());

        // status 里的批次计数不分类型：它们都在排队等上传。
        let status = store.status()?;
        assert_eq!(status["pending_batches"], 2);
        Ok(())
    }

    fn subtitle_batch() -> crate::pipeline::SubtitleBatch {
        crate::pipeline::SubtitleBatch {
            protocol_version: liveloom_contract::PROTOCOL_VERSION,
            batch_id: Uuid::parse_str("3f2a1c4e-8b7d-4e6f-9a0b-1c2d3e4f5a6b").unwrap(),
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "标题".into(),
            live_start_ms: 1_800_000_000_000,
            window_start_ms: 1_800_000_000_000,
            window_end_ms: 1_800_000_060_000,
            segments: vec![crate::pipeline::SubtitleSegment::new(
                1_800_000_000_500,
                1_800_000_003_000,
                "大家好",
            )],
        }
    }

    fn analysis_report() -> crate::pipeline::AiAnalysisReport {
        crate::pipeline::AiAnalysisReport {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            live_start_ms: 1_800_000_000_000,
            window_start_ms: 1_800_000_000_000,
            window_end_ms: 1_800_000_600_000,
            provider: "openai_compatible".into(),
            model: "gpt-4o-mini".into(),
            generated_at_ms: 1_800_000_601_000,
            summary: "聊了今天的排位赛".into(),
            highlights: vec![],
            topics: vec!["游戏".into()],
            keywords: vec!["排位".into()],
            danmaku_context_included: true,
            chat_tokens_used: 12_000,
        }
    }

    /// 字幕批次与 AI 报告整件入队：先自检，再按类型各自排队、各自取走。
    #[test]
    fn subtitle_batches_and_reports_are_validated_before_queuing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;

        // 自检不过的不入队：中心站反正会拒，留在 outbox 里只会越堆越多。
        let mut invalid = subtitle_batch();
        invalid.segments.clear();
        let id = invalid.batch_id.to_string();
        assert!(store.enqueue_subtitle_batch(&invalid).is_err());
        assert_eq!(store.outbox_kind(&id)?, None);
        let mut invalid = analysis_report();
        invalid.streamer_uid.clear();
        assert!(store.enqueue_ai_analysis(&invalid).is_err());

        // 合法的整件入队：字幕批次的行 id 就是 batch_id。
        let batch = subtitle_batch();
        let subtitle_id = store.enqueue_subtitle_batch(&batch)?;
        assert_eq!(subtitle_id, batch.batch_id.to_string());
        assert_eq!(
            store.outbox_kind(&subtitle_id)?,
            Some(OutboxKind::SubtitleBatch)
        );
        let report_id = store.enqueue_ai_analysis(&analysis_report())?;
        assert!(
            Uuid::parse_str(&report_id).is_ok(),
            "报告行 id 是新生成的 UUID"
        );
        assert_eq!(store.outbox_kind(&report_id)?, Some(OutboxKind::AiAnalysis));

        // 弹幕队列取不到它们：没有 observations 可打包，也没有待重发的弹幕批次。
        assert_eq!(store.next_batch()?, None);

        // 取走时原样取回：正文能解析回同一个载荷。
        let (id, subtitle_body) = store
            .next_batch_of_kind(OutboxKind::SubtitleBatch)?
            .context("subtitle batch")?;
        assert_eq!(id, subtitle_id);
        assert_eq!(
            serde_json::from_str::<crate::pipeline::SubtitleBatch>(&subtitle_body)?,
            batch
        );
        let (id, report_body) = store
            .next_batch_of_kind(OutboxKind::AiAnalysis)?
            .context("ai report")?;
        assert_eq!(id, report_id);
        assert_eq!(
            serde_json::from_str::<crate::pipeline::AiAnalysisReport>(&report_body)?,
            analysis_report()
        );
        // 两行都在途：不能重复取走。
        assert_eq!(store.next_batch_of_kind(OutboxKind::SubtitleBatch)?, None);
        assert_eq!(store.next_batch_of_kind(OutboxKind::AiAnalysis)?, None);

        // 只放开字幕的在途标记：字幕可以再取，AI 报告仍在途。
        store.release_inflight_of_kind(OutboxKind::SubtitleBatch)?;
        assert_eq!(
            store.next_batch_of_kind(OutboxKind::SubtitleBatch)?,
            Some((subtitle_id.clone(), subtitle_body))
        );
        assert_eq!(store.next_batch_of_kind(OutboxKind::AiAnalysis)?, None);
        // 全部放开（上传循环异常退出后的恢复路径）不分类型。
        store.release_inflight()?;
        assert_eq!(
            store.next_batch_of_kind(OutboxKind::AiAnalysis)?,
            Some((report_id, report_body))
        );
        Ok(())
    }

    /// 只有弹幕批次送达才清场次汇总：字幕批次、AI 报告里也有 room_id，
    /// 照着它清会把还没发出去的在线人数采样提前抹掉。
    #[test]
    fn acknowledging_stage2_kinds_leaves_the_session_summary_alone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let summary = liveloom_contract::SessionSummary {
            watched: Some(4_000),
            likes: Some(300),
            online: vec![liveloom_contract::OnlineSample {
                at_ms: 1_800_000_100_000,
                online: 5000,
                count: 1084,
            }],
            room_changes: vec![],
        };
        store.save_summary("1001", &summary)?;

        // 字幕批次入队、取走、按老接口（不带类型）确认送达。
        let subtitle_id = store.enqueue_subtitle_batch(&subtitle_batch())?;
        let (id, _) = store
            .next_batch_of_kind(OutboxKind::SubtitleBatch)?
            .context("subtitle batch")?;
        assert_eq!(id, subtitle_id);
        store.acknowledged(&id)?;
        let row: i64 = store
            .0
            .query_row("SELECT sent FROM outbox WHERE id=?1", [&id], |row| {
                row.get(0)
            })?;
        assert_eq!(row, 1);
        // 汇原样还在：它只随弹幕批次上报。
        assert_eq!(store.summary("1001")?, summary);

        // 确认送达可以重复（比如重发成功后又收到一次回执）。
        store.acknowledged_of_kind(&subtitle_id, OutboxKind::SubtitleBatch)?;
        // 类型对不上：报错，而不是把别的类型的数据顺手标成已送达。
        assert!(store
            .acknowledged_of_kind(&subtitle_id, OutboxKind::AiAnalysis)
            .is_err());
        assert!(store
            .acknowledged_of_kind("no-such-entry", OutboxKind::SubtitleBatch)
            .is_err());

        // 弹幕批次送达后才清「已经上报过」的部分。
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
        store.record(&room, false, Item::Event(event(7_300_000_000_001, "弹幕")))?;
        let (id, _) = store.next_batch()?.context("danmaku batch")?;
        store.acknowledged(&id)?;
        let cleared = store.summary("1001")?;
        assert_eq!(cleared.watched, None);
        assert_eq!(cleared.likes, None);
        assert!(cleared.online.is_empty());
        Ok(())
    }

    #[test]
    fn pipeline_status_is_persisted_per_room() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        // 没记录过：没有状态，状态接口里是空表。
        assert_eq!(store.load_pipeline_status("1001")?, None);
        assert!(store.list_pipeline_statuses()?.is_empty());
        assert_eq!(store.status()?["pipeline_rooms"], json!([]));

        let mut analyzing = RoomPipelineStatus::new("1002");
        analyzing.audio_subtitle_active = true;
        analyzing.stage = crate::pipeline::PipelineStageState::Analyzing;
        analyzing.chat_tokens_used = 12_345;
        analyzing.last_chunk_at_ms = Some(1_800_000_060_000);
        analyzing.last_error = Some("转写超时".into());
        let idle = RoomPipelineStatus::new("1001");
        store.save_pipeline_status("1002", &analyzing)?;
        store.save_pipeline_status("1001", &idle)?;

        assert_eq!(store.load_pipeline_status("1002")?, Some(analyzing.clone()));
        // 按房间号排序，不按写入顺序。
        assert_eq!(
            store.list_pipeline_statuses()?,
            vec![idle.clone(), analyzing.clone()]
        );
        let status = store.status()?;
        assert_eq!(status["pipeline_rooms"][0]["room_id"], "1001");
        assert_eq!(status["pipeline_rooms"][0]["stage"], "idle");
        assert_eq!(status["pipeline_rooms"][1]["stage"], "analyzing");
        assert_eq!(status["pipeline_rooms"][1]["chat_tokens_used"], 12_345);
        assert_eq!(status["pipeline_rooms"][1]["last_error"], "转写超时");

        // 整份覆盖：上一次的错误不会残留。
        let mut recovered = analyzing.clone();
        recovered.stage = crate::pipeline::PipelineStageState::CapturingAudio;
        recovered.last_error = None;
        store.save_pipeline_status("1002", &recovered)?;
        assert_eq!(store.load_pipeline_status("1002")?, Some(recovered.clone()));

        // 重启后还在。
        let reopened = Store::open(dir.path())?;
        assert_eq!(reopened.list_pipeline_statuses()?, vec![idle, recovered]);

        // 读不懂的行（更新的节点版本写下的）直接跳过，不让整个状态接口报错。
        reopened.0.execute(
            "INSERT INTO pipeline_status(room,status) VALUES('1003', '{\"stage\": \"??\"}')",
            [],
        )?;
        assert_eq!(reopened.load_pipeline_status("1003")?, None);
        let rooms = reopened.list_pipeline_statuses()?;
        assert_eq!(
            rooms
                .iter()
                .map(|room| room.room_id.as_str())
                .collect::<Vec<_>>(),
            ["1001", "1002"]
        );
        assert!(reopened.status()?["pipeline_rooms"].is_array());
        Ok(())
    }

    /// 状态接口里 Stage 2 的计数按类型分开；不分类型的老计数把它们都算在内。
    #[test]
    fn status_reports_stage2_counters_by_kind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        let subtitle_id = store.enqueue_subtitle_batch(&subtitle_batch())?;
        let first = store.enqueue_ai_analysis(&analysis_report())?;
        let _second = store.enqueue_ai_analysis(&analysis_report())?;

        let baseline = store.status()?;
        assert_eq!(baseline["pending_subtitle_batches"], 1);
        assert_eq!(baseline["pending_ai_reports"], 2);
        for key in [
            "rejected_subtitle_batches",
            "sent_subtitle_batches",
            "rejected_ai_reports",
            "sent_ai_reports",
        ] {
            assert_eq!(baseline[key], 0, "{key}");
        }
        // 老字段的行为不变：不分类型，三行都在排队。
        assert_eq!(baseline["pending_batches"], 3);

        // 一份报告送达、字幕批次被拒。
        let (id, _) = store
            .next_batch_of_kind(OutboxKind::AiAnalysis)?
            .context("ai report")?;
        assert_eq!(id, first);
        store.acknowledged_of_kind(&id, OutboxKind::AiAnalysis)?;
        let (id, _) = store
            .next_batch_of_kind(OutboxKind::SubtitleBatch)?
            .context("subtitle batch")?;
        assert_eq!(id, subtitle_id);
        store.rejected(&id, 422)?;

        let status = store.status()?;
        assert_eq!(status["sent_ai_reports"], 1);
        assert_eq!(status["pending_ai_reports"], 1);
        assert_eq!(status["rejected_subtitle_batches"], 1);
        assert_eq!(status["pending_subtitle_batches"], 0);
        assert_eq!(status["pending_batches"], 1);
        assert_eq!(status["rejected_batches"], 1);
        assert_eq!(status["sent_batches"], 1);
        Ok(())
    }

    /// 早于 Stage 2 的库里没有 pipeline_status 表：打开时补上。
    #[test]
    fn old_database_without_pipeline_status_table_is_migrated() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let legacy = Connection::open(dir.path().join("archive.sqlite3"))?;
        legacy.execute_batch(
            "CREATE TABLE outbox (id TEXT PRIMARY KEY, body TEXT NOT NULL, sent INTEGER NOT NULL DEFAULT 0);",
        )?;
        drop(legacy);

        let store = Store::open(dir.path())?;
        let exists: i64 = store.0.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='pipeline_status'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(exists, 1);
        let status = RoomPipelineStatus::new("1001");
        store.save_pipeline_status("1001", &status)?;
        assert_eq!(store.load_pipeline_status("1001")?, Some(status));
        // 幂等：重复打开不会再建一遍。
        assert!(Store::open(dir.path()).is_ok());
        Ok(())
    }

    #[test]
    fn capture_status_reads_a_single_room() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        assert_eq!(store.capture_status("1001")?, None);
        crate::capture::save_status(&store, 1001, crate::capture::Phase::WaitingForLive, None)?;
        crate::capture::save_status(
            &store,
            1002,
            crate::capture::Phase::Retrying,
            Some("连接断开".into()),
        )?;
        let status = store.capture_status("1001")?.context("status")?;
        assert_eq!(status["room_id"], "1001");
        assert_eq!(status["phase"], "waiting_for_live");
        let status = store.capture_status("1002")?.context("status")?;
        assert_eq!(status["phase"], "retrying");
        assert_eq!(status["last_error"], "连接断开");
        let all = store.capture_statuses()?;
        assert_eq!(all.len(), 2);
        Ok(())
    }

    #[test]
    fn shared_store_serializes_access() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = SharedStore::open(dir.path())?;
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        store.with(|s| s.count_dropped()).expect("count_dropped");
                        let _ = i;
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let dropped = store.with(|s| s.status())?["dropped_events"]
            .as_i64()
            .unwrap();
        assert_eq!(dropped, 8 * 50);
        // 中间一次失败不会毒化锁。
        assert!(store
            .with(|_: &mut Store| -> Result<()> { anyhow::bail!("boom") })
            .is_err());
        assert_eq!(store.with(|s| s.settings())?, RuntimeSettings::default());
        Ok(())
    }

    #[test]
    fn private_files_are_written_with_their_parent_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cookies").join("uid-42.txt");
        write_private_file(&path, "SESSDATA=abc; bili_jct=def")?;
        assert_eq!(fs::read_to_string(&path)?, "SESSDATA=abc; bili_jct=def");
        // 覆盖写不会留下旧内容。
        write_private_file(&path, "SESSDATA=new")?;
        assert_eq!(fs::read_to_string(&path)?, "SESSDATA=new");
        ensure_private_dir(&dir.path().join("cookies"))?;
        Ok(())
    }
}
