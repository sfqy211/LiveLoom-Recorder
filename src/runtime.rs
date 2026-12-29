//! 常驻录制运行时：Web 控制台背后那个「不重启就能改」的录制器。
//!
//! 与 `capture` 命令的区别在于一切都是动态的：
//!
//! - 账号可以随时扫码 / 粘贴 Cookie 加入、复检、删除；
//! - 房间可以随时添加、启停、删除。没有可用账号时房间先进等待队列，
//!   账号一上线就自动开录——所以先加房间、后登录账号也完全可以；
//! - 中心站地址、节点令牌、容量、流水线配置改了立即生效：上传器与同步循环
//!   通过 `watch` 通道重载配置，不需要重启。
//!
//! # 并发模型
//!
//! 调度状态（会话、任务、调度器）放在一把同步互斥锁里。所有修改都是短小的
//! 同步操作，**从不跨 `.await` 持锁**；需要联网的步骤（校验 Cookie、探测房间）
//! 一律在锁外完成，再回锁提交结果。这样任何一个慢请求都不会挡住别的房间。
//!
//! # 不变量
//!
//! - `tasks` 里有条目 ⇔ 这个房间有一个在跑（或刚起）的任务；
//! - `plan` 里的每个账号都对应 `sessions` 里的一个已校验会话；
//! - 「等待槽位」= 数据库里启用、但 `tasks` 里没有的房间。它不是一张单独的表，
//!   每次对账时从这两处推出来，所以永远不会和真实状态对不上。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use danmaku_kit::bili::credential::BiliCredential;
use danmaku_kit::bili::login::QrPollResult;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, watch, Notify},
    task::JoinHandle,
    time::MissedTickBehavior,
};
use tracing::{info, warn};

use crate::{
    analyzer::{self, AnalysisInput},
    asr::{self, AudioCaptureRequest, ClientOptions, Endpoint, OpenAiModelClient, TempAudioFile},
    bilibili::{self, AccountFailure, Session},
    capture::{self, Capture, Phase, RecentDanmaku},
    hub::{
        device_login, DeviceLoginCredentials, HubClient, HubDefaultRoom, HubDevice, HubEndpoint,
        HubTestResult, RoomsResponse,
    },
    local_asr,
    pipeline::{
        detect_ffmpeg, AudioSubtitleConfig, DanmakuContextItem, PipelineStageState,
        RoomPipelineStatus, Secret, SubtitleBatch, SubtitleSegment, PROVIDER_LOCAL_SHERPA,
    },
    scheduler::{self, Health, Scheduler},
    store::{
        account_source, ensure_private_dir, now_ms, room_source, write_private_file, AccountStatus,
        BoundDevice, ManagedAccount, ManagedRoom, RuntimeSettings, SharedStore, Store,
    },
    update::{
        UpdateManager, UpdatePhase, UpdateStatus, UPDATE_CHECK_INTERVAL, UPDATE_STARTUP_DELAY,
    },
    uploader::Uploader,
};

/// 上传循环的间隔。与 `capture` 命令一致。
const UPLOAD_INTERVAL: Duration = Duration::from_secs(15);
/// 对账间隔：恢复冷却到期的账号、重排等待中的房间、重试没校验通过的账号。
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
/// 登录二维码的有效期。B 站的二维码一般 180 秒过期。
const QR_TTL: Duration = Duration::from_secs(180);
/// 二维码轮询间隔。B 站建议 2 秒一次。
const QR_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// 扫码会话结束后还保留多久，让前端来得及读到最终状态。
const QR_RETENTION: Duration = Duration::from_secs(600);
/// 控制台里登录二维码每个模块的边长（像素）。
const QR_MODULE_PX: u32 = 6;
/// 默认房间同步间隔的合法区间（秒）。下限防止把中心站打爆。
const SYNC_INTERVAL_RANGE: (u64, u64) = (5, 86_400);
/// 因网络原因没校验通过的账号，隔多久自动重试。
const UNVERIFIED_RETRY: Duration = Duration::from_secs(60);
/// 房间元信息补全失败后，隔多久再试。
const ENRICH_RETRY: Duration = Duration::from_secs(600);
/// 探测房间信息最多等多久：这是用户在页面上点「添加」时同步等待的。
const ROOM_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// 任务跑够了这么久再异常退出，不算「一启动就失败」，退避计数归零。
const STABLE_RUN: Duration = Duration::from_secs(60);
/// 上传连续失败时，除了第一次和原因变化，每隔这么多次再记一条日志。
///
/// 不然中心站一断就是每 15 秒一条，两分钟就把控制台的 500 条日志刷满了。
const UPLOAD_LOG_EVERY: u32 = 20;

/// 运行时补充的房间阶段（采集任务自己写入的阶段之外）。
pub mod phase {
    /// 启用了，但没有可用账号或槽位。
    pub const WAITING_SLOT: &str = "waiting_slot";
    /// 任务刚起，还没上报任何状态。
    pub const PENDING: &str = "pending";
    /// 被用户停用。
    pub const PAUSED: &str = "paused";
}

/// 运行时操作的失败原因。
///
/// `Invalid` / `NotFound` / `Conflict` 是用户看得懂、能修正的，Web 层分别映射成
/// 400 / 404 / 409；`Internal` 是内部错误，只记日志，不把细节暴露给浏览器。
#[derive(Debug)]
pub enum RuntimeError {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for RuntimeError {
    fn from(error: anyhow::Error) -> Self {
        RuntimeError::Internal(error)
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuntimeError::Invalid(message)
            | RuntimeError::NotFound(message)
            | RuntimeError::Conflict(message) => f.write_str(message),
            RuntimeError::Internal(error) => write!(f, "{error:#}"),
        }
    }
}

/// 重连退避：指数增长，上限 60 秒，带 ±20% 抖动。
///
/// 抖动是必需的：多房间录同一台机器、走同一个出口 IP，断网恢复时如果所有
/// 房间都在第 5 秒同时重连，会瞬间打出一批并发请求，容易触发 IP 级风控。
/// 抖动让重连时间自然错开。
pub fn reconnect_delay(consecutive_failures: u32) -> Duration {
    let base = 5u64 * 2_u64.pow(consecutive_failures.min(4));
    let base_ms = (base.min(60) * 1000) as f64;
    // 用房间号与失败次数做确定性抖动，避免引入 rand 依赖，同时保证可测。
    let jitter = 0.8 + 0.4 * ((consecutive_failures as f64 * 0.618_033_988_75).fract());
    Duration::from_millis((base_ms * jitter) as u64)
}

/// 一个房间的录制任务退出时带回的结果。
#[derive(Debug)]
pub enum RoomExit {
    /// 账号出问题，需要把这个房间迁给别的账号。
    AccountFailure(AccountFailure),
}

/// 一个房间的录制任务：连上、录、断了重连，直到任务被取消。
///
/// 每个房间独立 task、独立 SQLite 连接。这样某个房间的 B 站连接出问题
/// （断流、被风控、房间不存在）只影响它自己，其它房间照常录。
pub async fn room_loop(state: PathBuf, login: Session, room: u64) -> Result<RoomExit> {
    let recent = Arc::new(Mutex::new(RecentDanmaku::default()));
    room_loop_with_recent(state, login, room, recent).await
}

/// 带共享弹幕环形缓冲的录制任务（常驻运行时用它给 Stage 2 AI 分析留上下文）。
pub async fn room_loop_with_recent(
    state: PathBuf,
    login: Session,
    room: u64,
    recent: Arc<Mutex<RecentDanmaku>>,
) -> Result<RoomExit> {
    // 每个 task 用自己的连接：rusqlite 的 Connection 不是 Sync，
    // 共享一个会给所有房间加锁，多房间就退化成串行了。
    let mut store = Store::open(&state)?;
    let mut capture = Capture::new(store).with_recent_danmaku(Arc::clone(&recent));
    capture.monitor(room)?;
    let mut consecutive_failures = 0_u32;
    loop {
        capture.phase(Phase::Connecting)?;
        let heartbeats = capture.heartbeat_count;
        let result = bilibili::session(&login, &mut capture, room).await;
        if result.is_ok() || capture.heartbeat_count != heartbeats {
            consecutive_failures = 0;
        }
        capture.disconnected();
        let delay = reconnect_delay(consecutive_failures);
        if let Err(error) = result {
            // 账号问题不能靠退避重试解决：必须交给调度器迁走。
            if let Some(failure) = bilibili::account_failure(&error) {
                let next_retry_at_ms = now_ms() + delay.as_millis() as i64;
                capture.retrying(
                    format!("账号问题（{failure:?}）：{error:#}"),
                    next_retry_at_ms,
                )?;
                warn!("Room {room}: 账号问题 {failure:?}，交由调度器迁移");
                return Ok(RoomExit::AccountFailure(failure));
            }
            let next_retry_at_ms = now_ms() + delay.as_millis() as i64;
            capture.retrying(format!("{error:#}"), next_retry_at_ms)?;
            warn!(
                "Room {room}: {error:#}. Next retry in {}s.",
                delay.as_secs()
            );
            consecutive_failures = consecutive_failures.saturating_add(1);
        }
        tokio::time::sleep(delay).await;
        // 释放连接，下一轮重新打开
        store = Store::open(&state)?;
        capture = Capture::new(store).with_recent_danmaku(Arc::clone(&recent));
        capture.monitor(room)?;
    }
}

/// 全局开关与房间三态覆盖合成出的实际启用状态：(音频转字幕, AI 分析)。
fn effective_pipeline(settings: &RuntimeSettings, room: &ManagedRoom) -> (bool, bool) {
    let audio = room
        .audio_subtitle_enabled
        .unwrap_or(settings.pipeline.audio_subtitle.enabled);
    let analysis = room
        .ai_analysis_enabled
        .unwrap_or(settings.pipeline.ai_analysis.enabled);
    (audio, analysis)
}

/// 设置页「测试连接」用的短超时参数（不让用户等太久）。
fn probe_client_options() -> ClientOptions {
    ClientOptions {
        connect_timeout: Duration::from_secs(5),
        asr_timeout: Duration::from_secs(30),
        chat_timeout: Duration::from_secs(30),
        ..ClientOptions::default()
    }
}

/// 直播间正在直播时探测到的场次信息。
#[derive(Clone)]
struct LiveRoomInfo {
    room_id: u64,
    streamer_uid: String,
    streamer_name: String,
    title: String,
    live_start_ms: i64,
}

/// 查询直播间是否在播；正在直播则连同真实开播锚点一起返回。
async fn fetch_live_room(session: &Session, room_id: u64) -> anyhow::Result<Option<LiveRoomInfo>> {
    let info = session
        .api
        .get_room_info(room_id)
        .await
        .map_err(|error| anyhow!("获取房间信息失败：{error}"))?;
    if !info.is_live {
        return Ok(None);
    }
    let live_secs = session
        .api
        .get_live_time(room_id)
        .await
        .map_err(|error| anyhow!("获取开播时间失败：{error}"))?
        .ok_or_else(|| anyhow!("房间在直播中，但接口没有返回开播时间"))?;
    let live_start_ms = danmaku_kit::timeline::to_unix_millis(live_secs as i64)
        .ok_or_else(|| anyhow!("开播时间不是合法的 Unix 时间戳：{live_secs}"))?;
    let streamer_uid = info
        .room
        .uid
        .filter(|uid| *uid > 0)
        .map(|uid| uid.to_string())
        .unwrap_or_default();
    let streamer_name = if info.room.uname.is_empty() {
        format!("UID {streamer_uid}")
    } else {
        info.room.uname.clone()
    };
    let title = if info.room.title.is_empty() {
        "直播间".to_string()
    } else {
        info.room.title.clone()
    };
    Ok(Some(LiveRoomInfo {
        room_id,
        streamer_uid,
        streamer_name,
        title,
        live_start_ms,
    }))
}

/// 给手动「立即解析」划定时间窗口：取最近字幕起点（没有字幕取最近 5 分钟）
/// 一直到现在，覆盖最近产生的尾部弹幕。
fn analysis_window(subtitles: &[SubtitleSegment], now_ms: i64, live_start_ms: i64) -> (i64, i64) {
    let now_ms = now_ms.max(live_start_ms);
    let start = subtitles
        .iter()
        .map(|segment| segment.start_ms)
        .min()
        .unwrap_or_else(|| now_ms.saturating_sub(5 * 60_000))
        .max(live_start_ms)
        .min(now_ms);
    let end = now_ms.max(start.saturating_add(1));
    (start, end)
}

/// AI 自动分析是否到点：距上次分析（或开播）满 `interval_ms` 才进入下一轮。
///
/// 字幕仍然按每个音频分片（默认 60 秒）实时转写并上传；AI 解析按这个间隔把
/// 窗口内的字幕与弹幕聚在一起只调用一次模型。
fn ai_analysis_due(
    status: &RoomPipelineStatus,
    live_start_ms: i64,
    now_ms: i64,
    interval_ms: i64,
) -> bool {
    let since = status.last_analysis_at_ms.unwrap_or(live_start_ms);
    now_ms >= since.saturating_add(interval_ms.max(1_000))
}

/// 按新增弹幕条数触发 AI 分析：自上次分析后累计达到 `min_danmaku` 条即触发；
/// `min_danmaku == 0` 表示关闭条数触发，只按时间间隔。
fn ai_analysis_by_count(new_danmaku: usize, min_danmaku: u64) -> bool {
    min_danmaku > 0 && new_danmaku as u64 >= min_danmaku
}

/// 某个房间的 Stage 2 后台循环：开播时抓音频 → 转写 → 入队 → 联合弹幕做 AI 分析。
///
/// 每轮重新读取全局设置与房间覆盖，所以页面上的开关与参数改了下一轮就生效；
/// 被 `sync_pipeline_tasks` abort 时，正在跑的 ffmpeg 子进程与临时音频文件都会
/// 在析构函数里清理掉。
async fn pipeline_room_loop(
    weak: Weak<RecorderRuntime>,
    state_dir: PathBuf,
    session: Session,
    room_id: u64,
) {
    let room_key = room_id.to_string();
    let mut status = {
        let Some(rt) = weak.upgrade() else {
            return;
        };
        rt.store
            .with(|store| store.load_pipeline_status(&room_key))
            .ok()
            .flatten()
            .unwrap_or_else(|| RoomPipelineStatus::new(&room_key))
    };
    // 上一轮确认在播的场次信息：下播跳变时用它给尾段内容做一次收尾分析。
    let mut last_live: Option<LiveRoomInfo> = None;
    loop {
        let Some(rt) = weak.upgrade() else {
            return;
        };
        if rt.is_shutting_down() {
            break;
        }
        let settings = rt.settings();
        let Ok(Some(room)) = rt.store.with(|store| store.managed_room(room_id)) else {
            break;
        };
        if !room.enabled {
            break;
        }
        let (asr_on, ai_on) = effective_pipeline(&settings, &room);
        status.audio_subtitle_active = asr_on;
        status.ai_analysis_active = ai_on;
        if !asr_on && !ai_on {
            status.stage = PipelineStageState::Idle;
            let _ = rt
                .store
                .with(|store| store.save_pipeline_status(&room_key, &status));
            break;
        }

        // 探测是否在播：未开播就等下一轮。
        let mut live =
            match tokio::time::timeout(Duration::from_secs(10), fetch_live_room(&session, room_id))
                .await
            {
                Ok(Ok(Some(live))) => live,
                Ok(Ok(None)) => {
                    // 下播：把上一段还没分析的字幕与弹幕做一次收尾分析，避免尾段被丢掉。
                    let pending_live = if ai_on { last_live.take() } else { None };
                    if let Some(last) = pending_live {
                        match run_ai_analysis(&rt, &last, &mut status).await {
                            Ok(()) | Err(AiRunError::NoContent) => {
                                status.stage = PipelineStageState::Idle;
                                status.last_error = None;
                            }
                            Err(AiRunError::Skip(message)) => {
                                status.stage = PipelineStageState::Error;
                                status.last_error = Some(message);
                            }
                        }
                    } else {
                        status.stage = PipelineStageState::Idle;
                        status.last_error = None;
                    }
                    let _ = rt
                        .store
                        .with(|store| store.save_pipeline_status(&room_key, &status));
                    drop(rt);
                    tokio::time::sleep(PIPELINE_IDLE_POLL).await;
                    continue;
                }
                Ok(Err(error)) => {
                    status.stage = PipelineStageState::Error;
                    status.last_error = Some(error.to_string());
                    let _ = rt
                        .store
                        .with(|store| store.save_pipeline_status(&room_key, &status));
                    drop(rt);
                    tokio::time::sleep(PIPELINE_IDLE_POLL).await;
                    continue;
                }
                Err(_) => {
                    status.stage = PipelineStageState::Error;
                    status.last_error = Some("查询直播间状态超时".to_string());
                    let _ = rt
                        .store
                        .with(|store| store.save_pipeline_status(&room_key, &status));
                    drop(rt);
                    tokio::time::sleep(PIPELINE_IDLE_POLL).await;
                    continue;
                }
            };
        if status.session_anchor_ms != Some(live.live_start_ms) {
            // 换场了：计数清零，并丢掉上一场的字幕缓存。
            status.reset_for_session_if_needed(live.live_start_ms);
            locked(&rt.room_subtitles).remove(&room_id);
        }
        locked(&rt.room_anchor).insert(room_id, live.live_start_ms);
        last_live = Some(live.clone());

        if asr_on {
            let session_end =
                run_asr_session(&rt, &session, &mut live, &mut status, &state_dir).await;
            last_live = Some(live.clone());
            match session_end {
                AsrSessionEnd::Stopped => {}
                AsrSessionEnd::Offline | AsrSessionEnd::NewSession => {
                    save_pipeline_status(&rt, &status);
                    drop(rt);
                    continue;
                }
                AsrSessionEnd::Failed(AsrRunError::Skip(message)) => {
                    status.stage = PipelineStageState::Error;
                    status.last_error = Some(message);
                    save_pipeline_status(&rt, &status);
                    drop(rt);
                    tokio::time::sleep(PIPELINE_SKIP_DELAY).await;
                    continue;
                }
                AsrSessionEnd::Failed(AsrRunError::Retry(message)) => {
                    status.stage = PipelineStageState::Error;
                    status.last_error = Some(message);
                    save_pipeline_status(&rt, &status);
                    drop(rt);
                    tokio::time::sleep(PIPELINE_IDLE_POLL).await;
                    continue;
                }
            }
        }

        // AI 解析聚合触发：满足任一条件就分析一次——
        // 1) 距上次分析已满 `analysis_interval_secs` 秒；
        // 2) 自上次分析后累计的新弹幕达到 `analysis_min_danmaku` 条（0 表示关闭）。
        // 字幕仍按音频分片实时转写入队，不逐片调用对话模型。
        auto_analyze_if_due(&rt, &live, &mut status).await;
        let _ = rt
            .store
            .with(|store| store.save_pipeline_status(&room_key, &status));
        drop(rt);
        if asr_on {
            tokio::time::sleep(Duration::from_secs(1)).await;
        } else {
            tokio::time::sleep(PIPELINE_DANMAKU_ONLY_INTERVAL).await;
        }
    }
}

/// 抓音频并转写一轮时的失败分类。
#[derive(Debug)]
enum AsrRunError {
    /// 配置不齐、额度耗尽、找不到 ffmpeg 等：不必马上重试。
    Skip(String),
    /// 网络、抓流、转写接口失败：下一轮重试。
    Retry(String),
}

/// 已经抓好的音频分片，连同采集时刻一起交给分析侧。
///
/// `start_ms` / `end_ms` 在采集侧、ffmpeg 启动前就定好，排队和转写耗时都不会
/// 改变它们，所以字幕时间轴与采集时的真实时间对齐。
struct CapturedChunk {
    /// 临时文件所有权：分片被转写或被丢弃时析构删除文件。
    temp: TempAudioFile,
    audio: asr::CapturedAudioChunk,
    start_ms: i64,
    end_ms: i64,
}

impl CapturedChunk {
    fn new(temp: TempAudioFile, audio: asr::CapturedAudioChunk, start_ms: i64) -> Self {
        let end_ms = start_ms.saturating_add(audio.duration_ms);
        Self {
            temp,
            audio,
            start_ms,
            end_ms,
        }
    }
}

/// 采集侧交给分析侧的消息。
enum CaptureEvent {
    Chunk(CapturedChunk),
    Failed(AsrRunError),
}

struct CaptureQueueState {
    events: VecDeque<CaptureEvent>,
    closed: bool,
    dropped_chunks: u64,
}

/// 采集与分析之间的有界分片队列。
///
/// 采集侧 `push_chunk` 是同步且非阻塞的；分析侧（ASR/AI）再慢也不会让采集
/// 停下来。队列里分片数达到容量时丢掉最旧的一个，保留最新音频。
struct CaptureQueue {
    capacity: usize,
    state: Mutex<CaptureQueueState>,
    notify: Notify,
}

impl CaptureQueue {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity: capacity.max(1),
            state: Mutex::new(CaptureQueueState {
                events: VecDeque::new(),
                closed: false,
                dropped_chunks: 0,
            }),
            notify: Notify::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, CaptureQueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 非阻塞入队。队列满时丢弃最旧分片并腾位置给新分片。
    ///
    /// 返回是否丢弃了一个旧分片（临时文件在锁外析构删除）。
    fn push_chunk(&self, chunk: CapturedChunk) -> bool {
        let dropped_event = {
            let mut state = self.lock();
            if state.closed {
                return false;
            }
            let chunk_count = state
                .events
                .iter()
                .filter(|event| matches!(event, CaptureEvent::Chunk(_)))
                .count();
            let dropped_event = if chunk_count >= self.capacity {
                state
                    .events
                    .iter()
                    .position(|event| matches!(event, CaptureEvent::Chunk(_)))
                    .map(|index| state.events.remove(index))
            } else {
                None
            };
            if dropped_event.is_some() {
                state.dropped_chunks = state.dropped_chunks.saturating_add(1);
            }
            state.events.push_back(CaptureEvent::Chunk(chunk));
            dropped_event
        };
        let dropped = dropped_event.is_some();
        // 锁外析构被丢弃的分片，让它的临时文件被删掉。
        drop(dropped_event);
        self.notify.notify_one();
        dropped
    }

    /// 记录采集侧的终止错误，并关闭队列（已入队的分片仍会先被消费）。
    fn push_failed(&self, error: AsrRunError) {
        {
            let mut state = self.lock();
            if !state.closed {
                state.events.push_back(CaptureEvent::Failed(error));
                state.closed = true;
            }
        }
        self.notify.notify_one();
    }

    fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_one();
    }

    #[cfg(test)]
    fn dropped_chunks(&self) -> u64 {
        self.lock().dropped_chunks
    }

    /// 取下一个事件；队列关闭且消费完后返回 `None`。
    async fn recv(&self) -> Option<CaptureEvent> {
        loop {
            let notified = self.notify.notified();
            {
                let mut state = self.lock();
                if let Some(event) = state.events.pop_front() {
                    return Some(event);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

/// 采集任务结束（正常、出错或被 abort）时关闭队列，唤醒可能还在等待的分析侧。
struct CaptureQueueCloser(Arc<CaptureQueue>);

impl Drop for CaptureQueueCloser {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// 独立的音频采集源：生产实现是 B 站直播流 + ffmpeg，测试里可替换成假实现。
trait CaptureSource: Send {
    fn next_chunk(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CapturedChunk>, AsrRunError>> + Send + '_>>;
}

/// 持续采集循环：把分片推入队列，不等待分析侧消费。
///
/// 采集与分析耗时完全解耦：分析侧在等 ASR 返回或跑 AI 分析时，这里仍会按
/// `chunk_secs` 接着抓下一段音频。
async fn capture_worker_loop<S: CaptureSource>(mut source: S, queue: Arc<CaptureQueue>) {
    let _closer = CaptureQueueCloser(Arc::clone(&queue));
    loop {
        match source.next_chunk().await {
            Ok(Some(chunk)) => {
                let dropped = queue.push_chunk(chunk);
                if dropped {
                    warn!(
                        "音频分析积压超过 {} 个分片，已丢弃最旧分片并继续采集",
                        queue.capacity
                    );
                }
            }
            Ok(None) => return,
            Err(error) => {
                queue.push_failed(error);
                return;
            }
        }
    }
}

/// 从直播流里抓一段音频的生产实现。
struct LiveCapture {
    rt: Weak<RecorderRuntime>,
    session: Session,
    live: LiveRoomInfo,
    state_dir: PathBuf,
}

impl CaptureSource for LiveCapture {
    fn next_chunk(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<CapturedChunk>, AsrRunError>> + Send + '_>> {
        Box::pin(self.capture_next_chunk())
    }
}

impl LiveCapture {
    async fn capture_next_chunk(&mut self) -> Result<Option<CapturedChunk>, AsrRunError> {
        let Some(rt) = self.rt.upgrade() else {
            return Ok(None);
        };
        if rt.is_shutting_down() {
            return Ok(None);
        }
        let settings = rt.settings();
        let Ok(Some(room)) = rt.store.with(|store| store.managed_room(self.live.room_id)) else {
            return Ok(None);
        };
        let (asr_on, _) = effective_pipeline(&settings, &room);
        if !asr_on {
            return Ok(None);
        }
        let cfg = settings.pipeline.audio_subtitle.clone();
        validate_asr_config(&cfg)?;

        let stream_url = fetch_audio_stream_url(&self.session, self.live.room_id).await?;

        let temp = TempAudioFile::new(self.state_dir.join("audio-tmp"), "mp3");
        let chunk_start_ms = now_ms();
        let request = AudioCaptureRequest {
            stream_url,
            headers: capture_headers(&self.session, self.live.room_id),
            ffmpeg_path: cfg.ffmpeg_path.clone(),
            chunk_secs: cfg.chunk_secs,
            skip_silence: cfg.skip_silence,
            output_path: temp.path().to_path_buf(),
        };
        let captured = asr::capture_audio_chunk(&request)
            .await
            .map_err(|error| AsrRunError::Retry(format!("抓取直播音频失败：{error}")))?;
        Ok(Some(CapturedChunk::new(temp, captured, chunk_start_ms)))
    }
}

fn capture_headers(session: &Session, room_id: u64) -> std::collections::BTreeMap<String, String> {
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("User-Agent".to_string(), bilibili::USER_AGENT.to_string());
    headers.insert(
        "Referer".to_string(),
        format!("https://live.bilibili.com/{room_id}"),
    );
    let cookie = session.credential.cookie_header();
    if !cookie.trim().is_empty() {
        headers.insert("Cookie".to_string(), cookie);
    }
    headers
}

/// 取当前直播音频流地址：优先要纯音频流（FLV 内只有 AAC），拿不到再退回完整流。
async fn fetch_audio_stream_url(session: &Session, room_id: u64) -> Result<String, AsrRunError> {
    let stream_info = match session.api.get_room_play_info(room_id, true).await {
        Ok(info) => info,
        Err(first) => match session.api.get_room_play_info(room_id, false).await {
            Ok(info) => info,
            Err(second) => {
                return Err(AsrRunError::Retry(format!(
                    "获取直播流地址失败：{first}；重试：{second}"
                )));
            }
        },
    };
    if stream_info.stream_url.trim().is_empty() {
        return Err(AsrRunError::Retry(
            "B 站返回的直播流地址为空（可能已下播）".to_string(),
        ));
    }
    Ok(stream_info.stream_url)
}

/// 采集前置校验：配置缺失和找不到 ffmpeg 属于「不必马上重试」。
fn validate_asr_config(cfg: &AudioSubtitleConfig) -> Result<(), AsrRunError> {
    if cfg.provider == PROVIDER_LOCAL_SHERPA {
        if cfg.local_model_dir.trim().is_empty() {
            return Err(AsrRunError::Skip(
                "使用本地识别需要填写本地模型目录（local_model_dir）".to_string(),
            ));
        }
    } else if cfg.base_url.trim().is_empty() || cfg.model.trim().is_empty() {
        return Err(AsrRunError::Skip(
            "音频转字幕已启用但尚未配置 ASR 接口地址（Base URL）或模型".to_string(),
        ));
    }
    if !detect_ffmpeg(&cfg.ffmpeg_path) {
        return Err(AsrRunError::Skip(format!(
            "找不到可用的 ffmpeg（{}）：安装 ffmpeg 或在设置中填写 ffmpeg_path",
            cfg.ffmpeg_path
        )));
    }
    Ok(())
}

/// 本地模型缓存键：`(模型目录, 主播昵称热词, 自定义热词)`。
/// 仅 X-ASR 模型按主播昵称和自定义热词区分，其余模型在多房间间共用同一实例。
type LocalModelCacheKey = (PathBuf, String, Vec<String>);

/// 加载（或复用缓存中的）本地 sherpa-onnx 模型。
async fn load_local_model(
    rt: &RecorderRuntime,
    cfg: &AudioSubtitleConfig,
    anchor: Option<&str>,
) -> Result<Arc<local_asr::LocalAsrModel>, AsrRunError> {
    let configured = cfg.local_model_dir.trim().to_string();
    if configured.is_empty() {
        return Err(AsrRunError::Skip(
            "使用本地识别需要填写本地模型目录（local_model_dir）".to_string(),
        ));
    }
    let path = PathBuf::from(&configured);
    if !path.is_dir() {
        return Err(AsrRunError::Skip(format!(
            "本地识别模型目录不存在：{}",
            path.display()
        )));
    }
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let is_x_asr = local_asr::x_asr::is_model_dir(&canonical);
    let hotwords = if is_x_asr {
        local_asr::x_asr::LiveHotwords {
            anchor: anchor.unwrap_or_default().trim().to_string(),
            custom: cfg.x_asr_hotwords.clone(),
        }
    } else {
        local_asr::x_asr::LiveHotwords::default()
    };
    let key: LocalModelCacheKey = (
        canonical.clone(),
        hotwords.anchor.clone(),
        hotwords.custom.clone(),
    );
    if let Some(model) = locked(&rt.local_models).get(&key).cloned() {
        return Ok(model);
    }
    let load_path = canonical;
    let load_configured = configured.clone();
    let load_hotwords = hotwords;
    let loaded = tokio::task::spawn_blocking(move || {
        local_asr::LocalAsrModel::load(&load_path, &load_configured, &load_hotwords)
    })
    .await
    .map_err(|error| AsrRunError::Skip(format!("加载本地 ASR 模型失败：{error}")))?;
    let model = Arc::new(
        loaded.map_err(|error| AsrRunError::Skip(format!("加载本地 ASR 模型失败：{error}")))?,
    );
    locked(&rt.local_models).insert(key, Arc::clone(&model));
    Ok(model)
}

fn save_pipeline_status(rt: &RecorderRuntime, status: &RoomPipelineStatus) {
    let _ = rt
        .store
        .with(|store| store.save_pipeline_status(&status.room_id, status));
}

/// 一轮直播会话里音频采集任务的退出原因。
enum AsrSessionEnd {
    /// 采集侧正常停止（例如设置里关了音频转字幕，或运行时正在退出）。
    Stopped,
    /// 直播间已下播。
    Offline,
    /// 开播时间变了：换场了，交给外层按新场次重置状态。
    NewSession,
    /// 采集或转写出错。
    Failed(AsrRunError),
}

/// 分析侧刷新直播间元信息的结果。
enum LiveRefresh {
    Updated(LiveRoomInfo),
    Offline,
    NewSession,
    Transient,
}

async fn refresh_session_live(session: &Session, live: &LiveRoomInfo) -> LiveRefresh {
    match tokio::time::timeout(
        Duration::from_secs(10),
        fetch_live_room(session, live.room_id),
    )
    .await
    {
        Ok(Ok(Some(updated))) if updated.live_start_ms == live.live_start_ms => {
            LiveRefresh::Updated(updated)
        }
        Ok(Ok(Some(_))) => LiveRefresh::NewSession,
        Ok(Ok(None)) => LiveRefresh::Offline,
        Ok(Err(_)) | Err(_) => LiveRefresh::Transient,
    }
}

/// 本地流式识别任务交给分析侧的事件。
enum LocalStreamEvent {
    Segment {
        start_ms: i64,
        end_ms: i64,
        text: String,
        language: Option<String>,
    },
    /// 已喂给识别器的音频时长，用于分钟额度计费与护栏。
    Progress {
        fed_ms: i64,
    },
    Failed(AsrRunError),
}

fn segment_event(segment: local_asr::LocalRecognizedSegment) -> LocalStreamEvent {
    LocalStreamEvent::Segment {
        start_ms: segment.start_ms,
        end_ms: segment.end_ms,
        text: segment.text,
        language: segment.language,
    }
}

fn local_stream_config_changed(
    rt: &RecorderRuntime,
    room_id: u64,
    configured_dir: &str,
    detect_songs: bool,
    x_asr_hotwords: &[String],
) -> bool {
    let settings = rt.settings();
    let Ok(Some(room)) = rt.store.with(|store| store.managed_room(room_id)) else {
        return true;
    };
    let (asr_on, _) = effective_pipeline(&settings, &room);
    if !asr_on {
        return true;
    }
    let cfg = &settings.pipeline.audio_subtitle;
    cfg.detect_songs != detect_songs
        || cfg.provider != PROVIDER_LOCAL_SHERPA
        || cfg.local_model_dir.trim() != configured_dir.trim()
        || cfg.x_asr_hotwords.as_slice() != x_asr_hotwords
}

fn start_song_feed(
    store: SharedStore,
    live: LiveRoomInfo,
    root: PathBuf,
    start_ms: i64,
) -> crate::singing::live::Feed {
    crate::singing::live::Feed::start(
        root,
        start_ms,
        move |start_ms, end_ms, singing_ms, needs_review, title_guess| {
            let song_id = uuid::Uuid::new_v4().to_string();
            let body = serde_json::json!({
                "protocol_version":liveloom_contract::PROTOCOL_VERSION,
                "song_id":song_id,
                "streamer_uid":live.streamer_uid,
                "room_id":live.room_id.to_string(),
                "streamer_name":live.streamer_name,
                "title":live.title,
                "live_start_ms":live.live_start_ms,
                "start_ms":start_ms,
                "end_ms":end_ms,
                "singing_ms":singing_ms,
                "needs_review":needs_review,
                "performance_type":"unknown",
                "title_guess":title_guess,
                "evidence":{"audio":true,"announced":title_guess.is_some()},
            });
            store.with(|db| {
                db.enqueue_versioned(crate::pipeline::OutboxKind::Song, song_id, body)
            })?;
            info!(
                room = live.room_id,
                start_ms, end_ms, "演唱片段已加入上传队列"
            );
            Ok(())
        },
    )
}

/// 本地流式识别 worker：连续拉取 PCM → OnlineRecognizer → 把定稿片段/进度发给分析侧。
async fn local_streaming_worker(
    rt: Weak<RecorderRuntime>,
    session: Session,
    live: LiveRoomInfo,
    model: Arc<local_asr::LocalAsrModel>,
    configured_dir: String,
    tx: mpsc::Sender<LocalStreamEvent>,
    stop: Arc<AtomicBool>,
) {
    if let Err(error) =
        local_streaming_worker_run(&rt, &session, &live, model, &configured_dir, &tx, &stop).await
    {
        let _ = tx.send(LocalStreamEvent::Failed(error)).await;
    }
}

async fn local_streaming_worker_run(
    rt: &Weak<RecorderRuntime>,
    session: &Session,
    live: &LiveRoomInfo,
    model: Arc<local_asr::LocalAsrModel>,
    configured_dir: &str,
    tx: &mpsc::Sender<LocalStreamEvent>,
    stop: &AtomicBool,
) -> Result<(), AsrRunError> {
    let Some(rt_arc) = rt.upgrade() else {
        return Ok(());
    };
    if rt_arc.is_shutting_down() {
        return Ok(());
    }
    let settings = rt_arc.settings();
    let cfg = settings.pipeline.audio_subtitle.clone();
    let store = rt_arc.store.clone();
    drop(rt_arc);
    if cfg.provider != PROVIDER_LOCAL_SHERPA || cfg.local_model_dir.trim() != configured_dir.trim()
    {
        return Ok(());
    }
    validate_asr_config(&cfg)?;

    let stream_url = fetch_audio_stream_url(session, live.room_id).await?;
    let request = asr::PcmStreamRequest {
        stream_url,
        headers: capture_headers(session, live.room_id),
        ffmpeg_path: cfg.ffmpeg_path.clone(),
    };
    let song_models = if cfg.detect_songs {
        crate::singing::bundled_models()
    } else {
        None
    };
    if cfg.detect_songs && song_models.is_none() {
        warn!("找不到内置歌曲模型，继续识别字幕");
    }
    let mut stream = asr::start_pcm_channels(&request, song_models.is_some())
        .await
        .map_err(|error| AsrRunError::Retry(format!("抓取直播音频流失败：{error}")))?;
    let stream_start_ms = now_ms().max(live.live_start_ms);
    let mut songs =
        song_models.map(|root| start_song_feed(store, live.clone(), root, stream_start_ms));
    let ced_dir = crate::singing::bundled_ced_dir(Some(&model.model_dir));
    let mut recognizer = model
        .start_stream(
            stream_start_ms,
            Some(live.room_id),
            &cfg.language,
            ced_dir.as_deref(),
        )
        .map_err(|error| AsrRunError::Skip(format!("启动本地流式识别失败：{error}")))?;
    let mut last_config_check = Instant::now();
    let mut last_progress_ms = 0_i64;

    loop {
        if stop.load(Ordering::Relaxed) {
            for segment in recognizer.finish() {
                if let Some(feed) = songs.as_mut() {
                    feed.subtitle(&segment);
                }
                let _ = tx.try_send(segment_event(segment));
            }
            return Ok(());
        }
        if last_config_check.elapsed() >= Duration::from_secs(1) {
            let Some(rt_arc) = rt.upgrade() else {
                return Ok(());
            };
            let changed = rt_arc.is_shutting_down()
                || local_stream_config_changed(
                    &rt_arc,
                    live.room_id,
                    configured_dir,
                    cfg.detect_songs,
                    &cfg.x_asr_hotwords,
                );
            drop(rt_arc);
            if changed {
                for segment in recognizer.finish() {
                    if let Some(feed) = songs.as_mut() {
                        feed.subtitle(&segment);
                    }
                    let _ = tx.try_send(segment_event(segment));
                }
                return Ok(());
            }
            last_config_check = Instant::now();
        }

        let samples = match stream
            .read_samples(LOCAL_STREAM_READ_BYTES, LOCAL_STREAM_IDLE_TIMEOUT)
            .await
        {
            Ok(Some(samples)) => samples,
            Ok(None) => {
                for segment in recognizer.finish() {
                    if let Some(feed) = songs.as_mut() {
                        feed.subtitle(&segment);
                    }
                    let _ = tx.try_send(segment_event(segment));
                }
                return Err(AsrRunError::Retry("直播音频流已结束".to_string()));
            }
            Err(error) => {
                return Err(AsrRunError::Retry(format!("抓取直播音频流失败：{error}")));
            }
        };
        if samples.is_empty() {
            continue;
        }
        let samples = if let Some(feed) = songs.as_mut() {
            feed.accept(&samples)
        } else {
            samples
        };
        for segment in recognizer.accept(&samples) {
            if let Some(feed) = songs.as_mut() {
                feed.subtitle(&segment);
            }
            let _ = tx.try_send(segment_event(segment));
        }
        let fed_ms = recognizer.audio_ms();
        if fed_ms >= last_progress_ms.saturating_add(LOCAL_STREAM_PROGRESS_INTERVAL_MS) {
            last_progress_ms = fed_ms;
            let _ = tx.try_send(LocalStreamEvent::Progress { fed_ms });
        }
    }
}

/// 本地流式模型的一轮直播会话：真实音频由 worker 连续识别，这里落库、触发 AI 分析。
async fn run_local_streaming_session(
    rt: &Arc<RecorderRuntime>,
    session: &Session,
    live: &mut LiveRoomInfo,
    status: &mut RoomPipelineStatus,
    model: Arc<local_asr::LocalAsrModel>,
    cfg: &AudioSubtitleConfig,
) -> AsrSessionEnd {
    let max_minutes = cfg.max_asr_minutes_per_session;
    if status.asr_minutes_used >= max_minutes {
        return AsrSessionEnd::Failed(AsrRunError::Skip(format!(
            "本场音频转写已达到上限 {max_minutes} 分钟，本场不再继续转写"
        )));
    }
    let configured_dir = cfg.local_model_dir.trim().to_string();
    let (tx, mut rx) = mpsc::channel::<LocalStreamEvent>(LOCAL_STREAM_CHANNEL_CAPACITY);
    let stop = Arc::new(AtomicBool::new(false));
    let _worker = CaptureWorkerGuard::spawn(local_streaming_worker(
        Arc::downgrade(rt),
        session.clone(),
        live.clone(),
        model,
        configured_dir,
        tx,
        Arc::clone(&stop),
    ));
    status.stage = PipelineStageState::Transcribing;
    save_pipeline_status(rt, status);
    let base_minutes = status.asr_minutes_used;
    let mut live_tick = tokio::time::interval(LOCAL_STREAM_LIVE_REFRESH);
    live_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    live_tick.tick().await;

    loop {
        tokio::select! {
            event = rx.recv() => match event {
                Some(LocalStreamEvent::Segment { start_ms, end_ms, text, language }) => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let seg_end = end_ms.max(start_ms.saturating_add(1));
                    status.chunks_processed = status.chunks_processed.saturating_add(1);
                    status.last_chunk_at_ms = Some(seg_end);
                    let mut segment = SubtitleSegment::new(start_ms, seg_end, text);
                    segment.language = language;
                    if let Err(error) = enqueue_subtitle_segments(
                        rt,
                        live,
                        status,
                        start_ms,
                        seg_end,
                        &[segment],
                    ) {
                        stop.store(true, Ordering::Relaxed);
                        return AsrSessionEnd::Failed(error);
                    }
                    save_pipeline_status(rt, status);
                    auto_analyze_if_due(rt, live, status).await;
                    if status.stage == PipelineStageState::Idle {
                        status.stage = PipelineStageState::Transcribing;
                    }
                    save_pipeline_status(rt, status);
                }
                Some(LocalStreamEvent::Progress { fed_ms }) => {
                    let charged = if fed_ms > 0 {
                        fed_ms as u64 / 60_000
                    } else {
                        0
                    };
                    let used = base_minutes.saturating_add(charged);
                    if used > status.asr_minutes_used {
                        status.asr_minutes_used = used;
                        save_pipeline_status(rt, status);
                    }
                    let max = rt
                        .settings()
                        .pipeline
                        .audio_subtitle
                        .max_asr_minutes_per_session;
                    if status.asr_minutes_used >= max {
                        stop.store(true, Ordering::Relaxed);
                        return AsrSessionEnd::Failed(AsrRunError::Skip(format!(
                            "本场音频转写已达到上限 {max} 分钟，本场不再继续转写"
                        )));
                    }
                }
                Some(LocalStreamEvent::Failed(error)) => {
                    return AsrSessionEnd::Failed(error);
                }
                None => return AsrSessionEnd::Stopped,
            },
            _ = live_tick.tick() => {
                match refresh_session_live(session, live).await {
                    LiveRefresh::Updated(updated) => *live = updated,
                    LiveRefresh::Offline => {
                        stop.store(true, Ordering::Relaxed);
                        return AsrSessionEnd::Offline;
                    }
                    LiveRefresh::NewSession => {
                        stop.store(true, Ordering::Relaxed);
                        return AsrSessionEnd::NewSession;
                    }
                    LiveRefresh::Transient => {}
                }
            }
        }
    }
}

/// 一个直播会话的采集/转写任务：采集在独立任务里持续运行，这里串行消费队列。
///
/// 队列让「ASR 转写/等待返回」和「AI 分析」不再阻塞采集：采集任务照常按分片
/// 时长接着录，分片稍后在分析侧按采集时的时间轴转写并上传。
async fn run_asr_session(
    rt: &Arc<RecorderRuntime>,
    session: &Session,
    live: &mut LiveRoomInfo,
    status: &mut RoomPipelineStatus,
    state_dir: &Path,
) -> AsrSessionEnd {
    let settings = rt.settings();
    let cfg = settings.pipeline.audio_subtitle.clone();
    if let Err(error) = validate_asr_config(&cfg) {
        return AsrSessionEnd::Failed(error);
    }
    // 本地流式模型与具备 VAD 的 FunASR-Nano 走连续 PCM 路径；其余本地离线模型按分片识别。
    let local_model = if cfg.provider == PROVIDER_LOCAL_SHERPA {
        match load_local_model(rt, &cfg, Some(&live.streamer_name)).await {
            Ok(model) if model.is_continuous() => {
                return run_local_streaming_session(rt, session, live, status, model, &cfg).await;
            }
            Ok(model) => Some(model),
            Err(error) => return AsrSessionEnd::Failed(error),
        }
    } else {
        None
    };

    let queue = CaptureQueue::new(AUDIO_CHUNK_QUEUE_CAPACITY);
    let source = LiveCapture {
        rt: Arc::downgrade(rt),
        session: session.clone(),
        live: live.clone(),
        state_dir: state_dir.to_path_buf(),
    };
    let mut worker = CaptureWorkerGuard::spawn(capture_worker_loop(source, Arc::clone(&queue)));
    status.stage = PipelineStageState::CapturingAudio;
    save_pipeline_status(rt, status);

    loop {
        match queue.recv().await {
            Some(CaptureEvent::Chunk(job)) => {
                if let Err(error) =
                    transcribe_chunk(rt, live, status, job, local_model.as_ref()).await
                {
                    worker.abort();
                    queue.close();
                    return AsrSessionEnd::Failed(error);
                }
                match refresh_session_live(session, live).await {
                    LiveRefresh::Updated(updated) => *live = updated,
                    LiveRefresh::Offline => {
                        worker.abort();
                        queue.close();
                        drain_queued_chunks(rt, live, status, &queue, local_model.as_ref()).await;
                        return AsrSessionEnd::Offline;
                    }
                    LiveRefresh::NewSession => {
                        worker.abort();
                        queue.close();
                        return AsrSessionEnd::NewSession;
                    }
                    LiveRefresh::Transient => {}
                }
                auto_analyze_if_due(rt, live, status).await;
                // AI 分析出错时保留错误状态给控制台看；成功/未到点时继续采集。
                if status.stage == PipelineStageState::Idle {
                    status.stage = PipelineStageState::CapturingAudio;
                }
                save_pipeline_status(rt, status);
            }
            Some(CaptureEvent::Failed(error)) => {
                worker.abort();
                queue.close();
                return AsrSessionEnd::Failed(error);
            }
            None => {
                worker.abort();
                return AsrSessionEnd::Stopped;
            }
        }
    }
}

/// 下播时把已经抓好的队列分片补转写掉，避免丢掉尾段音频。
async fn drain_queued_chunks(
    rt: &RecorderRuntime,
    live: &LiveRoomInfo,
    status: &mut RoomPipelineStatus,
    queue: &CaptureQueue,
    local_model: Option<&Arc<local_asr::LocalAsrModel>>,
) {
    while let Some(event) = queue.recv().await {
        if let CaptureEvent::Chunk(job) = event {
            if transcribe_chunk(rt, live, status, job, local_model)
                .await
                .is_err()
            {
                break;
            }
        }
    }
    save_pipeline_status(rt, status);
}

/// 采集 worker 句柄：无论正常退出、显式停止还是任务被 abort，都会终止子任务。
struct CaptureWorkerGuard {
    handle: Option<JoinHandle<()>>,
}

impl CaptureWorkerGuard {
    fn spawn(future: impl Future<Output = ()> + Send + 'static) -> Self {
        Self {
            handle: Some(tokio::spawn(future)),
        }
    }

    fn abort(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl Drop for CaptureWorkerGuard {
    fn drop(&mut self) {
        self.abort();
    }
}

/// 把一段字幕写进 outbox 并维护缓存/计数（分片识别和流式识别共用）。
fn enqueue_subtitle_segments(
    rt: &RecorderRuntime,
    live: &LiveRoomInfo,
    status: &mut RoomPipelineStatus,
    window_start_ms: i64,
    window_end_ms: i64,
    segments: &[SubtitleSegment],
) -> Result<(), AsrRunError> {
    if segments.is_empty() {
        status.stage = PipelineStageState::Idle;
        status.last_error = None;
        return Ok(());
    }
    let batch = SubtitleBatch {
        protocol_version: liveloom_contract::PROTOCOL_VERSION,
        batch_id: uuid::Uuid::new_v4(),
        room_id: live.room_id.to_string(),
        streamer_uid: live.streamer_uid.clone(),
        streamer_name: live.streamer_name.clone(),
        title: live.title.clone(),
        live_start_ms: live.live_start_ms,
        window_start_ms,
        window_end_ms,
        segments: segments.to_vec(),
    };
    if let Err(error) = rt.store.with(|store| store.enqueue_subtitle_batch(&batch)) {
        warn!(room = live.room_id, "字幕批次入队失败：{error:#}");
        return Err(AsrRunError::Retry(format!("字幕批次入队失败：{error:#}")));
    }
    status.subtitles_produced = status
        .subtitles_produced
        .saturating_add(segments.len() as u64);
    status.last_error = None;
    status.stage = PipelineStageState::Idle;
    {
        let mut cache = locked(&rt.room_subtitles);
        let list = cache.entry(live.room_id).or_default();
        list.extend(segments.iter().cloned());
        // 字幕缓存至少要覆盖一个 AI 分析间隔，否则间隔调大后窗口开头的字幕会被提前清掉。
        let interval_ms = (rt.settings().pipeline.ai_analysis.analysis_interval_secs as i64)
            .saturating_mul(1_000);
        let keep_ms = PIPELINE_SUBTITLE_WINDOW_MS.max(interval_ms.saturating_add(5 * 60_000));
        let cutoff = window_end_ms.saturating_sub(keep_ms);
        list.retain(|segment| segment.end_ms >= cutoff);
    }
    Ok(())
}

/// 静音判断 → ASR 转写 → 字幕批次入队。
///
/// 使用分片在采集侧定好的 `start_ms` / `end_ms`，分析侧排队再久也不会把字幕
/// 时间轴挪到转写时刻。
async fn transcribe_chunk(
    rt: &RecorderRuntime,
    live: &LiveRoomInfo,
    status: &mut RoomPipelineStatus,
    job: CapturedChunk,
    local_model: Option<&Arc<local_asr::LocalAsrModel>>,
) -> Result<(), AsrRunError> {
    let settings = rt.settings();
    let cfg = settings.pipeline.audio_subtitle.clone();
    validate_asr_config(&cfg)?;
    if status.asr_minutes_used >= cfg.max_asr_minutes_per_session {
        return Err(AsrRunError::Skip(format!(
            "本场音频转写已达到上限 {} 分钟，本场不再继续转写",
            cfg.max_asr_minutes_per_session
        )));
    }

    let CapturedChunk {
        temp,
        audio,
        start_ms: chunk_start_ms,
        end_ms: chunk_end_ms,
    } = job;
    status.chunks_processed = status.chunks_processed.saturating_add(1);
    // 用分片在采集侧的实际结束时间，排队等待不会让「最近分片」看起来更新。
    status.last_chunk_at_ms = Some(chunk_end_ms);
    if audio.silent {
        status.chunks_skipped_silence = status.chunks_skipped_silence.saturating_add(1);
        status.stage = PipelineStageState::Idle;
        return Ok(());
    }

    status.stage = PipelineStageState::Transcribing;
    save_pipeline_status(rt, status);

    let transcription = if cfg.provider == PROVIDER_LOCAL_SHERPA {
        let Some(model) = local_model else {
            return Err(AsrRunError::Retry(
                "本地识别模型尚未加载，重新开始音频会话".to_string(),
            ));
        };
        if cfg.local_model_dir.trim() != model.configured_dir.trim() {
            return Err(AsrRunError::Retry(
                "本地识别模型配置已变更，重新开始音频会话".to_string(),
            ));
        }
        let ffmpeg_path = cfg.ffmpeg_path.clone();
        let path = temp.path().to_path_buf();
        let samples = tokio::task::spawn_blocking(move || {
            asr::decode_audio_file_to_mono16k(&ffmpeg_path, &path)
        })
        .await
        .map_err(|error| AsrRunError::Retry(format!("解码音频分片失败：{error}")))?
        .map_err(|error| AsrRunError::Retry(format!("解码音频分片失败：{error}")))?;
        let model = Arc::clone(model);
        let language = cfg.language.clone();
        tokio::task::spawn_blocking(move || {
            model.transcribe_chunk(&samples, chunk_start_ms, chunk_end_ms, &language)
        })
        .await
        .map_err(|error| AsrRunError::Retry(format!("本地音频转写失败：{error}")))?
        .map_err(|error| AsrRunError::Retry(format!("本地音频转写失败：{error}")))?
    } else {
        let audio_bytes = match temp.read() {
            Ok(bytes) => bytes,
            Err(error) => {
                return Err(AsrRunError::Retry(format!("读取音频分片失败：{error}")));
            }
        };
        let endpoint = Endpoint::new(&cfg.base_url, &cfg.model).with_key(cfg.api_key.clone());
        let client = OpenAiModelClient::new(endpoint, ClientOptions::default())
            .map_err(|error| AsrRunError::Skip(format!("ASR 接口配置无效：{error}")))?;
        client
            .transcribe(
                audio_bytes,
                asr::AUDIO_FILENAME,
                &cfg.language,
                chunk_start_ms,
                chunk_end_ms,
            )
            .await
            .map_err(|error| AsrRunError::Retry(format!("音频转写失败：{error}")))?
    };

    // 记录本场转写时长（分钟向上取整）。
    let minutes = (audio.duration_ms.max(1) as u64).div_ceil(60_000);
    status.asr_minutes_used = status.asr_minutes_used.saturating_add(minutes);

    enqueue_subtitle_segments(
        rt,
        live,
        status,
        chunk_start_ms,
        chunk_end_ms,
        &transcription.segments,
    )
}

/// AI 解析聚合触发：满足任一条件就分析一次——
/// 1) 距上次分析已满 `analysis_interval_secs` 秒；
/// 2) 自上次分析后累计的新弹幕达到 `analysis_min_danmaku` 条（0 表示关闭）。
///
/// 字幕仍按音频分片实时转写入队，不逐片调用对话模型。
async fn auto_analyze_if_due(
    rt: &RecorderRuntime,
    live: &LiveRoomInfo,
    status: &mut RoomPipelineStatus,
) {
    let settings = rt.settings();
    let Ok(Some(room)) = rt.store.with(|store| store.managed_room(live.room_id)) else {
        return;
    };
    let (_, ai_on) = effective_pipeline(&settings, &room);
    if !ai_on {
        return;
    }
    let cfg = &settings.pipeline.ai_analysis;
    let interval_ms = (cfg.analysis_interval_secs as i64).saturating_mul(1_000);
    let min_danmaku = cfg.analysis_min_danmaku;
    let now = now_ms();
    let since_ms = status
        .last_analysis_at_ms
        .unwrap_or(live.live_start_ms)
        .max(live.live_start_ms);
    let due_by_time = ai_analysis_due(status, live.live_start_ms, now, interval_ms);
    let new_danmaku = if min_danmaku > 0 {
        let buffer = rt.danmaku_buffer(live.room_id);
        let guard = buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.count_window(since_ms.saturating_add(1), now.saturating_add(1))
    } else {
        0
    };
    let due_by_count = ai_analysis_by_count(new_danmaku, min_danmaku);
    if !due_by_time && !due_by_count {
        return;
    }
    match run_ai_analysis(rt, live, status).await {
        Ok(()) | Err(AiRunError::NoContent) => {
            status.stage = PipelineStageState::Idle;
            status.last_error = None;
        }
        Err(AiRunError::Skip(message)) => {
            status.stage = PipelineStageState::Error;
            status.last_error = Some(message);
        }
    }
}

/// 自动 AI 分析失败的原因。
enum AiRunError {
    /// 自上次分析以来没有新的字幕或弹幕可分析（不算错误）。
    NoContent,
    /// 配置/接口/预算失败。
    Skip(String),
}

/// 用「上次分析之后新产出的字幕 + 同窗口弹幕」做一次 AI 解析并入队报告。
async fn summarize(
    input: &AnalysisInput,
    config: &crate::pipeline::AiAnalysisConfig,
    used: u64,
) -> Result<analyzer::AnalysisOutcome> {
    let endpoint = Endpoint::new(&config.base_url, &config.model).with_key(config.api_key.clone());
    let client = OpenAiModelClient::new(endpoint, ClientOptions::default())?;
    Ok(analyzer::analyze(input, &client, config, used).await?)
}

async fn run_ai_analysis(
    rt: &RecorderRuntime,
    live: &LiveRoomInfo,
    status: &mut RoomPipelineStatus,
) -> Result<(), AiRunError> {
    let settings = rt.settings();
    let cfg = settings.pipeline.ai_analysis.clone();
    if cfg.base_url.trim().is_empty() || cfg.model.trim().is_empty() {
        return Err(AiRunError::Skip(
            "AI 解析已启用但尚未配置对话接口地址或模型".to_string(),
        ));
    }
    let now = now_ms();
    let since_ms = status
        .last_analysis_at_ms
        .unwrap_or(live.live_start_ms)
        .max(live.live_start_ms);
    let window_start_ms = since_ms;
    let window_end_ms = now.max(window_start_ms.saturating_add(1));
    let subtitles: Vec<SubtitleSegment> = {
        let cache = locked(&rt.room_subtitles);
        cache
            .get(&live.room_id)
            .map(|list| {
                list.iter()
                    .filter(|segment| segment.end_ms > since_ms)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    let danmaku: Vec<DanmakuContextItem> = {
        let buffer = rt.danmaku_buffer(live.room_id);
        let guard = buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 右端开区间：多取 1ms 把恰好落在 now 的弹幕也覆盖进来。
        guard
            .window(window_start_ms, window_end_ms.saturating_add(1), usize::MAX)
            .into_iter()
            .filter(|item| item.timestamp_ms > since_ms)
            .collect()
    };
    if subtitles.is_empty() && danmaku.is_empty() {
        // 空窗也把水位推进到本轮截止，避免每个循环都重复扫描同一段静默期。
        status.last_analysis_at_ms = Some(now);
        return Err(AiRunError::NoContent);
    }
    let input = AnalysisInput {
        room_id: live.room_id.to_string(),
        streamer_uid: live.streamer_uid.clone(),
        streamer_name: live.streamer_name.clone(),
        title: live.title.clone(),
        live_start_ms: live.live_start_ms,
        window_start_ms,
        window_end_ms,
        subtitles,
        danmaku,
    };
    status.stage = PipelineStageState::Analyzing;
    let _ = rt
        .store
        .with(|store| store.save_pipeline_status(&status.room_id, status));
    match summarize(&input, &cfg, status.chat_tokens_used).await {
        Ok(outcome) => {
            if let Err(error) = rt
                .store
                .with(|store| store.enqueue_ai_analysis(&outcome.report))
            {
                return Err(AiRunError::Skip(format!("分析报告入队失败：{error:#}")));
            }
            status.reports_produced = status.reports_produced.saturating_add(1);
            status.chat_tokens_used = status.chat_tokens_used.saturating_add(outcome.tokens_used);
            // 水位记本轮窗口截止（分析开始时刻），而不是模型返回时刻：分析期间
            // 新到的字幕与弹幕属于下一窗，不能漏掉。
            status.last_analysis_at_ms = Some(now);
            status.stage = PipelineStageState::Idle;
            status.last_error = None;
            Ok(())
        }
        Err(error) => Err(AiRunError::Skip(error.to_string())),
    }
}

/// 启动种子：来自命令行与环境变量，只填充「还没保存过」的那一部分。
///
/// 一旦控制台里保存过设置，这里的值就不再覆盖它——否则用户在页面上改的
/// 配置会被启动参数悄悄冲掉。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeOptions {
    /// `--server` / `LIVELOOM_SERVER_URL`
    pub server_url: Option<String>,
    /// `--socket` / `LIVELOOM_INGEST_SOCKET`
    pub socket_path: Option<PathBuf>,
    /// `LIVELOOM_NODE_TOKEN`
    pub node_token: Option<String>,
    /// `LIVELOOM_BILI_COOKIE`
    pub bili_cookie: Option<String>,
    /// `--bili-cookie-file`
    pub bili_cookie_file: Option<PathBuf>,
    /// `--config`
    pub config: Option<PathBuf>,
    /// `--room`，可重复。
    pub rooms: Vec<u64>,
    /// `--account-capacity`：这是显式覆盖，总是生效。
    pub account_capacity: Option<usize>,
    /// 是否启动后台自动更新循环。`serve` 命令会开启，测试与无头运行默认关闭。
    pub auto_update_checker: bool,
    /// 覆盖 GitHub API 基址（测试 / 镜像）；留空用官方地址或 `LIVELOOM_UPDATE_API_BASE`。
    pub update_api_base: Option<String>,
}

// ---------------------------------------------------------------------------
// 对外视图：浏览器能看到的全部数据。密钥一律不出现。
// ---------------------------------------------------------------------------

/// 控制台「设置」页看到的那一份。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SettingsView {
    pub server_url: Option<String>,
    pub socket_path: Option<String>,
    pub token_configured: bool,
    pub token_masked: Option<String>,
    pub account_capacity: usize,
    pub hub_default_rooms_enabled: bool,
    pub sync_interval_secs: u64,
    /// 是否自动检查、下载并安装新版本。
    pub auto_update_enabled: bool,
    pub pipeline: PipelineView,
    /// 用中心站账号登录绑定设备后保存的信息；手工令牌或未绑定时为 `None`。
    pub device: Option<BoundDevice>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PipelineView {
    pub audio_subtitle: AudioSubtitleView,
    pub ai_analysis: AiAnalysisView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AudioSubtitleView {
    pub enabled: bool,
    pub provider: String,
    pub base_url: String,
    pub api_key_configured: bool,
    pub model: String,
    pub local_model_dir: String,
    pub x_asr_hotwords: Vec<String>,
    pub language: String,
    pub chunk_secs: u64,
    pub skip_silence: bool,
    pub detect_songs: bool,
    pub bundled_model_dir: Option<String>,
    pub max_asr_minutes_per_session: u64,
    pub ffmpeg_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AiAnalysisView {
    pub enabled: bool,
    pub base_url: String,
    pub api_key_configured: bool,
    pub model: String,
    pub include_danmaku_context: bool,
    pub max_chat_tokens_per_session: u64,
    pub analysis_interval_secs: u64,
    pub analysis_min_danmaku: u64,
}

impl From<&RuntimeSettings> for SettingsView {
    fn from(settings: &RuntimeSettings) -> Self {
        let audio = &settings.pipeline.audio_subtitle;
        let analysis = &settings.pipeline.ai_analysis;
        Self {
            server_url: settings.server_url.clone(),
            socket_path: settings.socket_path.clone(),
            token_configured: settings.node_token.is_set(),
            token_masked: settings.node_token.masked(),
            account_capacity: settings.account_capacity,
            hub_default_rooms_enabled: settings.hub_default_rooms_enabled,
            sync_interval_secs: settings.sync_interval_secs,
            auto_update_enabled: settings.auto_update_enabled,
            pipeline: PipelineView {
                audio_subtitle: AudioSubtitleView {
                    enabled: audio.enabled,
                    provider: audio.provider.clone(),
                    base_url: audio.base_url.clone(),
                    api_key_configured: audio.api_key.is_set(),
                    model: audio.model.clone(),
                    local_model_dir: audio.local_model_dir.clone(),
                    x_asr_hotwords: audio.x_asr_hotwords.clone(),
                    language: audio.language.clone(),
                    chunk_secs: audio.chunk_secs,
                    skip_silence: audio.skip_silence,
                    detect_songs: audio.detect_songs,
                    bundled_model_dir: crate::singing::bundled_models()
                        .map(|dir| local_asr::clean_path(&dir.join("zh"))),
                    max_asr_minutes_per_session: audio.max_asr_minutes_per_session,
                    ffmpeg_path: audio.ffmpeg_path.clone(),
                },
                ai_analysis: AiAnalysisView {
                    enabled: analysis.enabled,
                    base_url: analysis.base_url.clone(),
                    api_key_configured: analysis.api_key.is_set(),
                    model: analysis.model.clone(),
                    include_danmaku_context: analysis.include_danmaku_context,
                    max_chat_tokens_per_session: analysis.max_chat_tokens_per_session,
                    analysis_interval_secs: analysis.analysis_interval_secs,
                    analysis_min_danmaku: analysis.analysis_min_danmaku,
                },
            },
            device: settings.bound_device.clone(),
        }
    }
}

/// `PUT /api/v1/settings` 的请求体：每个字段都可省略，省略的不动。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct SettingsPatch {
    #[serde(default)]
    pub server_url: Option<String>,
    #[serde(default)]
    pub socket_path: Option<String>,
    /// 空串或省略表示保留现有令牌。
    #[serde(default)]
    pub node_token: Option<String>,
    #[serde(default)]
    pub clear_node_token: bool,
    #[serde(default)]
    pub account_capacity: Option<usize>,
    #[serde(default)]
    pub hub_default_rooms_enabled: Option<bool>,
    #[serde(default)]
    pub sync_interval_secs: Option<u64>,
    #[serde(default)]
    pub auto_update_enabled: Option<bool>,
    #[serde(default)]
    pub pipeline: Option<PipelinePatch>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PipelinePatch {
    #[serde(default)]
    pub audio_subtitle: Option<AudioSubtitlePatch>,
    #[serde(default)]
    pub ai_analysis: Option<AiAnalysisPatch>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AudioSubtitlePatch {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    /// 空串或省略表示保留现有密钥。
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub local_model_dir: Option<String>,
    #[serde(default)]
    pub x_asr_hotwords: Option<Vec<String>>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub chunk_secs: Option<u64>,
    #[serde(default)]
    pub skip_silence: Option<bool>,
    #[serde(default)]
    pub detect_songs: Option<bool>,
    #[serde(default)]
    pub max_asr_minutes_per_session: Option<u64>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AiAnalysisPatch {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub base_url: Option<String>,
    /// 空串或省略表示保留现有密钥。
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub include_danmaku_context: Option<bool>,
    #[serde(default)]
    pub max_chat_tokens_per_session: Option<u64>,
    #[serde(default)]
    pub analysis_interval_secs: Option<u64>,
    #[serde(default)]
    pub analysis_min_danmaku: Option<u64>,
}

/// 一个账号在控制台里的样子。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AccountView {
    pub uid: u64,
    pub username: String,
    pub status: AccountStatus,
    pub status_reason: Option<String>,
    pub cooldown_until_ms: Option<i64>,
    pub assigned_rooms: Vec<u64>,
    pub cookie_file: String,
    pub source: String,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AccountsView {
    pub capacity: usize,
    pub accounts: Vec<AccountView>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AccountsSummary {
    pub total: usize,
    pub healthy: usize,
    pub cooling: usize,
    pub dead: usize,
    pub capacity_total: usize,
    pub capacity_used: usize,
}

/// 一个房间在控制台里的样子。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RoomView {
    pub room_id: u64,
    pub source: String,
    pub enabled: bool,
    pub remark: Option<String>,
    pub streamer_uid: Option<String>,
    pub streamer_name: Option<String>,
    pub title: Option<String>,
    pub avatar_url: Option<String>,
    pub cover_url: Option<String>,
    pub guild: Option<String>,
    pub assigned_uid: Option<u64>,
    pub phase: String,
    pub last_heartbeat_ms: Option<i64>,
    pub last_error: Option<String>,
    pub next_retry_at_ms: Option<i64>,
    pub audio_subtitle_enabled: Option<bool>,
    pub ai_analysis_enabled: Option<bool>,
    /// Stage 2 流水线的实时状态快照（没有运行过则是 `None`）。
    pub pipeline: Option<RoomPipelineStatus>,
    pub created_at_ms: i64,
}

/// `PATCH /api/v1/rooms/{id}` 的请求体：每个字段都可省略，省略的不动。
///
/// `audio_subtitle_enabled` / `ai_analysis_enabled` 是三态：省略 = 不动，
/// `null` = 恢复为「跟随全局开关」，`true`/`false` = 房间单独指定。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RoomPatch {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub audio_subtitle_enabled: Option<Option<bool>>,
    #[serde(default, deserialize_with = "double_option")]
    pub ai_analysis_enabled: Option<Option<bool>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RoomsSummary {
    pub total: usize,
    pub enabled: usize,
    pub connected: usize,
    pub waiting_for_live: usize,
    pub retrying: usize,
    pub waiting_slot: usize,
    pub paused: usize,
}

/// `/api/v1/status` 里的中心站部分。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HubStatusView {
    /// `server` / `socket` / `none`。
    pub mode: &'static str,
    pub server_url: Option<String>,
    pub socket_path: Option<String>,
    pub token_configured: bool,
    pub token_masked: Option<String>,
    /// `None` 表示还没探测过。
    pub connected: Option<bool>,
    pub last_check_ms: Option<i64>,
    pub last_error: Option<String>,
    pub default_rooms_sync_ms: Option<i64>,
    pub default_rooms_count: usize,
    pub device: Option<HubDevice>,
}

/// 控制台首页的状态总览。
#[derive(Clone, Debug, Serialize)]
pub struct StatusView {
    pub running: bool,
    pub pid: u32,
    pub version: &'static str,
    pub uptime_secs: u64,
    pub state_dir: String,
    pub ffmpeg_available: bool,
    pub hub: HubStatusView,
    /// 本地队列与上传统计，与 `status` 命令输出同形。
    pub queue: serde_json::Value,
    pub accounts_summary: AccountsSummary,
    pub rooms_summary: RoomsSummary,
    /// Stage 2 各房间流水线状态快照。
    pub pipeline_rooms: Vec<RoomPipelineStatus>,
}

/// `POST /api/v1/hub/device-login` 的请求体：用中心站账号登录并绑定一台设备。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct HubDeviceLoginRequest {
    #[serde(default)]
    pub server_url: Option<String>,
    pub username: String,
    pub password: String,
    pub device_name: String,
    /// 首次注册新账号时由超级管理员生成的邀请码；已有账号留空。
    #[serde(default)]
    pub invitation: Option<String>,
}

/// `POST /api/v1/pipeline/test-asr` 的请求体：全部可省略，省略的沿用已保存配置。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PipelineAsrTestRequest {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub local_model_dir: Option<String>,
    #[serde(default)]
    pub ffmpeg_path: Option<String>,
}

/// `POST /api/v1/pipeline/test-ai` 的请求体。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PipelineAiTestRequest {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// `POST /api/v1/pipeline/ai-models` 的请求体。
#[derive(Clone, Debug, Default, Deserialize)]
pub struct PipelineAiModelsRequest {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// 拉取 AI 模型列表的结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PipelineModelsOutcome {
    pub ok: bool,
    pub models: Vec<String>,
    pub message: String,
    pub latency_ms: u64,
}

/// 模型接口连通性测试的结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PipelineTestOutcome {
    pub ok: bool,
    pub message: String,
    pub latency_ms: u64,
}

/// `POST /api/v1/rooms/{room_id}/analyze-now` 的结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AnalyzeNowOutcome {
    pub ok: bool,
    pub message: String,
    pub report_summary: Option<String>,
}

/// `POST /api/v1/accounts/qr/start` 的响应。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QrStartView {
    pub session_id: String,
    /// 二维码内容（B 站登录链接）。
    pub url: String,
    /// `data:image/png;base64,…`，前端直接放进 `<img src>`。
    pub qr_data_url: String,
    pub expires_at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QrStatus {
    Pending,
    Scanned,
    Success,
    Expired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QrStatusView {
    pub status: QrStatus,
    pub message: String,
    /// 登录成功后带上的账号。
    pub account: Option<AccountView>,
}

/// 连通性测试结果，对应 `POST /api/v1/hub/test`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubTestOutcome {
    pub device: Option<HubDevice>,
    pub ok: bool,
    pub message: String,
    pub latency_ms: u64,
}

/// 默认房间同步的三项结果，对应 `POST /api/v1/hub/sync`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubSyncOutcome {
    pub ok: bool,
    pub message: String,
    pub synced_count: usize,
}

// ---------------------------------------------------------------------------
// 内部状态
// ---------------------------------------------------------------------------

/// 一个已校验通过的登录会话。
struct SessionSlot {
    session: Session,
    /// 每次重新登录加一。任务带着启动时的 epoch，旧会话的失败事件据此被忽略。
    epoch: u64,
}

/// 一个房间任务。
struct TaskSlot {
    uid: u64,
    epoch: u64,
    spawned_at: Instant,
    /// 任务刚起的一瞬间可能还没来得及记下句柄。
    handle: Option<JoinHandle<()>>,
}

struct Inner {
    settings: RuntimeSettings,
    plan: Scheduler,
    sessions: HashMap<u64, SessionSlot>,
    tasks: HashMap<u64, TaskSlot>,
    /// 启动即失败的房间：退避截止时间。
    retry_at: HashMap<u64, Instant>,
    failures: HashMap<u64, u32>,
    /// 已经记过「等待可用账号」日志的房间，避免每次对账都重复记。
    waiting: HashSet<u64>,
    next_epoch: u64,
}

struct RoomExitEvent {
    uid: u64,
    epoch: u64,
    exit: RoomExit,
}

#[derive(Clone, Debug, Default)]
struct HubHealth {
    device: Option<HubDevice>,
    connected: Option<bool>,
    last_check_ms: Option<i64>,
    last_error: Option<String>,
    default_rooms_sync_ms: Option<i64>,
}

#[derive(Default)]
struct UploadLog {
    streak: u32,
    last_error: Option<String>,
}

struct QrSession {
    #[allow(dead_code)]
    auth_code: String,
    status: QrStatus,
    message: String,
    expires_at_ms: i64,
    account: Option<AccountView>,
    /// 成功或失效的时刻，用来决定何时清理。
    finished_at: Option<Instant>,
}

/// 还不知道 uid、要联网校验后才能入库的 Cookie。
struct PendingImport {
    raw: String,
    cookie_file: PathBuf,
    source: String,
}

/// 常驻录制运行时。
pub struct RecorderRuntime {
    state_dir: PathBuf,
    store: SharedStore,
    /// 任务用来找回运行时的弱引用；在 [`Self::start`] 里设好。
    me: OnceLock<Weak<RecorderRuntime>>,
    inner: Mutex<Inner>,
    exit_tx: mpsc::UnboundedSender<RoomExitEvent>,
    settings_tx: watch::Sender<RuntimeSettings>,
    shutdown_tx: watch::Sender<bool>,
    shutting_down: Arc<AtomicBool>,
    hub: Mutex<HubHealth>,
    upload_log: Mutex<UploadLog>,
    uploader: Mutex<Option<Uploader>>,
    /// 保证同一时刻只有一个上传在跑：后台循环与手动 flush 互斥。
    upload_gate: tokio::sync::Mutex<()>,
    /// 每个账号最近一次校验到期可以重试的时间。
    retry_verify: Mutex<HashMap<u64, Instant>>,
    /// 每个房间最近一次尝试补全信息的时间。
    enriched_at: Mutex<HashMap<u64, Instant>>,
    qr: Mutex<HashMap<String, QrSession>>,
    background: Mutex<Vec<JoinHandle<()>>>,
    /// 上次探测 ffmpeg 用的路径，变了才重新探测。
    ffmpeg_checked: Mutex<String>,
    ffmpeg_available: AtomicBool,
    /// 每个房间最近弹幕的环形缓冲，AI 分析按时间窗口取上下文。
    room_danmaku: Mutex<HashMap<u64, Arc<Mutex<RecentDanmaku>>>>,
    /// 每个房间最近的字幕分段（Stage 2 AI 分析用）。
    room_subtitles: Mutex<HashMap<u64, Vec<SubtitleSegment>>>,
    /// 每个房间最近一次确认的开播锚点（Unix 毫秒），供「立即解析」使用。
    room_anchor: Mutex<HashMap<u64, i64>>,
    /// 每个房间的 Stage 2 流水线后台任务。
    pipeline_tasks: Mutex<HashMap<u64, JoinHandle<()>>>,
    /// 本地 sherpa-onnx 模型缓存：同一模型目录（X-ASR 含热词）加载一次，供多个房间共享。
    local_models: Mutex<HashMap<LocalModelCacheKey, Arc<local_asr::LocalAsrModel>>>,
    /// 串行化手动「立即解析」，避免连点重复计费。
    analyze_gate: tokio::sync::Mutex<()>,
    /// 自动更新管理器：检查、下载、校验与安装更新。
    updates: Arc<UpdateManager>,
    /// 是否允许后台自动检查更新（测试与无头模式关闭）。
    update_checker_enabled: bool,
    started_at: Instant,
}

/// Stage 2 流水线：未开播时的轮询间隔。
const PIPELINE_IDLE_POLL: Duration = Duration::from_secs(15);
/// 达到预算/配置缺失等「不必立刻重试」的情况时，隔多久再看一眼。
const PIPELINE_SKIP_DELAY: Duration = Duration::from_secs(60);
/// 仅开启 AI 分析（没有音频转字幕）时，纯弹幕分析的间隔。
const PIPELINE_DANMAKU_ONLY_INTERVAL: Duration = Duration::from_secs(60);
/// 字幕缓存与 AI 分析窗口的最大回溯时长。
const PIPELINE_SUBTITLE_WINDOW_MS: i64 = 15 * 60_000;
/// 采集任务与分析任务之间最多缓存的音频分片数。
///
/// 分析（ASR/AI）偶尔变慢时分片先在这里排队，采集照常进行；队列满时丢弃
/// 最旧的分片而不是阻塞采集——直播音频是实时的，卡住采集会把后续所有音频
/// 都漏掉。
const AUDIO_CHUNK_QUEUE_CAPACITY: usize = 4;
/// 本地流式识别：采集/识别任务到字幕落库任务之间最多缓存的事件数。
const LOCAL_STREAM_CHANNEL_CAPACITY: usize = 128;
/// 本地流式识别每次从 ffmpeg 管道读取的字节数（f32le，约 64ms 音频）。
const LOCAL_STREAM_READ_BYTES: usize = 4096;
/// 连续 PCM 流超过这么久没有任何数据，判定为流卡住。
const LOCAL_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// 流式识别期间刷新直播间元信息/检测下播的间隔。
const LOCAL_STREAM_LIVE_REFRESH: Duration = Duration::from_secs(30);
/// 流式识别向分析侧上报已处理音频时长的间隔（毫秒）。
const LOCAL_STREAM_PROGRESS_INTERVAL_MS: i64 = 5_000;

/// 拿锁。临界区里的数据结构在任何退出路径上都保持完整，所以中毒后直接继续用：
/// 一次 panic 不应该让整个控制台从此打不开。
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl RecorderRuntime {
    /// 启动运行时：导入启动种子、校验账号、起后台循环，然后把所有权交给调用方。
    ///
    /// 这个函数本身不联网：账号校验在后台任务里做，控制台可以立刻打开。
    pub async fn start(state: &Path, options: RuntimeOptions) -> Result<Arc<Self>> {
        let state_dir = std::path::absolute(state)?;
        ensure_private_dir(&state_dir.join("cookies"))?;
        let store = SharedStore::open(&state_dir)?;
        let (settings, pending) = Self::seed(&store, &state_dir, &options)?;

        let capacity = settings.account_capacity;
        let (settings_tx, _) = watch::channel(settings.clone());
        let (shutdown_tx, _) = watch::channel(false);
        let (exit_tx, exit_rx) = mpsc::unbounded_channel();
        let updates = Arc::new(UpdateManager::new(
            &state_dir,
            options.update_api_base.as_deref(),
        ));
        let update_checker_enabled = options.auto_update_checker;
        let runtime = Arc::new(Self {
            state_dir: state_dir.clone(),
            store,
            me: OnceLock::new(),
            inner: Mutex::new(Inner {
                settings,
                plan: Scheduler::new(&[], capacity),
                sessions: HashMap::new(),
                tasks: HashMap::new(),
                retry_at: HashMap::new(),
                failures: HashMap::new(),
                waiting: HashSet::new(),
                next_epoch: 1,
            }),
            exit_tx,
            settings_tx,
            shutdown_tx,
            shutting_down: Arc::new(AtomicBool::new(false)),
            hub: Mutex::new(HubHealth::default()),
            upload_log: Mutex::new(UploadLog::default()),
            uploader: Mutex::new(None),
            upload_gate: tokio::sync::Mutex::new(()),
            retry_verify: Mutex::new(HashMap::new()),
            enriched_at: Mutex::new(HashMap::new()),
            qr: Mutex::new(HashMap::new()),
            background: Mutex::new(Vec::new()),
            ffmpeg_checked: Mutex::new(String::new()),
            ffmpeg_available: AtomicBool::new(false),
            room_danmaku: Mutex::new(HashMap::new()),
            room_subtitles: Mutex::new(HashMap::new()),
            room_anchor: Mutex::new(HashMap::new()),
            pipeline_tasks: Mutex::new(HashMap::new()),
            local_models: Mutex::new(HashMap::new()),
            analyze_gate: tokio::sync::Mutex::new(()),
            updates,
            update_checker_enabled,
            started_at: Instant::now(),
        });
        let _ = runtime.me.set(Arc::downgrade(&runtime));

        runtime.spawn_background(RecorderRuntime::upload_loop);
        runtime.spawn_background(RecorderRuntime::hub_loop);
        runtime.spawn_background(RecorderRuntime::reconcile_loop);
        runtime.spawn_background(move |weak| RecorderRuntime::exit_loop(weak, exit_rx));
        if options.auto_update_checker {
            runtime.spawn_background(RecorderRuntime::update_loop);
        }
        runtime.spawn_background(move |weak| async move {
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.verify_startup_accounts(pending).await;
        });
        runtime.refresh_ffmpeg(true).await;
        runtime.rebalance();
        info!(
            target: "liveloom_recorder::runtime",
            "录制运行时已启动：{}",
            runtime.summary()
        );
        Ok(runtime)
    }

    /// 后台任务找回运行时用的句柄。
    fn handle(&self) -> Option<Arc<Self>> {
        self.me.get().and_then(Weak::upgrade)
    }

    /// 起一个后台任务。
    ///
    /// 任务只拿到弱引用：空闲等待期间不阻止运行时被释放，要干活时再升级成
    /// 强引用。这样调用方丢掉 `Arc` 就能停掉一切，不依赖显式关闭。
    fn spawn_background<F, Fut>(&self, task: F)
    where
        F: FnOnce(Weak<Self>) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let Some(weak) = self.me.get().cloned() else {
            return;
        };
        let mut background = locked(&self.background);
        // 顺手清掉已经跑完的一次性任务（比如启动时的账号校验）。
        background.retain(|handle| !handle.is_finished());
        background.push(tokio::spawn(task(weak)));
    }

    /// 一句话摘要，写进启动日志。
    fn summary(&self) -> String {
        let settings = self.settings();
        let count = |read: Result<Vec<u64>>| read.map(|items| items.len()).unwrap_or(0);
        let accounts = count(self.store.with(|store| {
            Ok(store
                .managed_accounts()?
                .into_iter()
                .map(|a| a.uid)
                .collect())
        }));
        let rooms = count(self.store.with(|store| {
            Ok(store
                .managed_rooms()?
                .into_iter()
                .map(|r| r.room_id)
                .collect())
        }));
        let hub = HubEndpoint::from_settings(&settings)
            .ok()
            .flatten()
            .map(|endpoint| endpoint.describe())
            .unwrap_or_else(|| "未配置".to_string());
        format!(
            "{} 个账号，{} 个房间，中心站 {hub}，单账号容量 {}",
            accounts, rooms, settings.account_capacity
        )
    }

    /// 当前设置（副本）。
    pub fn settings(&self) -> RuntimeSettings {
        locked(&self.inner).settings.clone()
    }

    pub fn settings_view(&self) -> SettingsView {
        SettingsView::from(&self.settings())
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    /// 自动更新管理器（Web 控制台的更新接口与优雅退出信号使用）。
    pub fn updates(&self) -> &Arc<UpdateManager> {
        &self.updates
    }

    pub fn update_status(&self) -> UpdateStatus {
        self.updates.status()
    }

    /// 手动检查更新；开启自动更新时发现新版本会继续下载并应用。
    pub async fn check_update(&self) -> UpdateStatus {
        let auto_apply = self.settings().auto_update_enabled;
        self.updates.check(auto_apply).await
    }

    /// 手动立即下载并安装更新（会先检查一次）。
    pub async fn apply_update(&self) -> UpdateStatus {
        self.updates.apply().await
    }

    /// 后台自动更新循环：开启自动更新时定期检查，发现新版本自动下载并重启应用。
    async fn update_loop(weak: Weak<Self>) {
        let Some(this) = weak.upgrade() else {
            return;
        };
        let manager = this.updates.clone();
        drop(this);
        if !manager.self_update_supported() {
            info!(
                target: "liveloom_recorder::update",
                "当前运行环境不支持进程内自动更新（Docker 容器或平台不受支持），跳过后台更新检查"
            );
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(UPDATE_STARTUP_DELAY) => {}
            _ = manager.wait_kick() => {}
        }
        loop {
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.is_shutting_down() {
                return;
            }
            let enabled = this.settings().auto_update_enabled;
            drop(this);
            if enabled {
                let status = manager.check(true).await;
                match status.phase {
                    UpdatePhase::Installing => return,
                    UpdatePhase::Error => warn!(
                        target: "liveloom_recorder::update",
                        "自动检查更新失败：{}",
                        status.message.as_deref().unwrap_or("未知错误")
                    ),
                    UpdatePhase::Available => info!(
                        target: "liveloom_recorder::update",
                        "{}",
                        status.message.as_deref().unwrap_or("发现新版本")
                    ),
                    UpdatePhase::UpToDate => info!(
                        target: "liveloom_recorder::update",
                        "自动检查更新：当前已是最新版本"
                    ),
                    _ => {}
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(UPDATE_CHECK_INTERVAL) => {}
                _ = manager.wait_kick() => {}
            }
        }
    }

    /// 最近一次探测的结果：ffmpeg 是否可用。
    pub fn ffmpeg_available(&self) -> bool {
        self.ffmpeg_available.load(Ordering::Relaxed)
    }

    /// 某个账号的 Cookie 文件路径：<state>/cookies/uid-<uid>.txt。
    fn cookie_path(&self, uid: u64) -> PathBuf {
        self.state_dir
            .join("cookies")
            .join(format!("uid-{uid}.txt"))
    }

    // -----------------------------------------------------------------
    // 启动：导入种子
    // -----------------------------------------------------------------

    /// 把启动种子并进运行时设置，返回 `(设置, 需要联网校验后才能入库的 Cookie)`。
    ///
    /// 原则是「只填空位」：设置里已有的值一律保留，启动参数只负责第一次启动
    /// 或补上缺失的字段。唯一例外是 `--account-capacity`，它是显式覆盖。
    fn seed(
        store: &SharedStore,
        state_dir: &Path,
        options: &RuntimeOptions,
    ) -> Result<(RuntimeSettings, Vec<PendingImport>)> {
        let mut settings = store.with(|store| store.settings())?;
        let previous = settings.clone();
        // 旧预览版首次启动时自动写入了本地总结配置。升级时关闭，等待用户指定 API。
        let analysis = &mut settings.pipeline.ai_analysis;
        if analysis.base_url.trim() == "local://summary" {
            analysis.enabled = false;
            analysis.base_url.clear();
            analysis.model.clear();
        }
        let first_run = !store.with(|store| store.settings_saved())?;
        if first_run {
            if let Some(dir) = crate::singing::bundled_models() {
                let audio = &mut settings.pipeline.audio_subtitle;
                audio.provider = PROVIDER_LOCAL_SHERPA.into();
                audio.local_model_dir = local_asr::clean_path(&dir.join("zh"));
                audio.enabled = true;
                audio.detect_songs = true;
            }
        }
        let mut pending = Vec::new();

        // 中心站地址与 socket：只填空着的那个。
        if non_empty(&settings.server_url).is_none() {
            if let Some(server) = non_empty(&options.server_url) {
                settings.server_url = Some(HubEndpoint::server(server)?.describe());
            }
        }
        if non_empty(&settings.socket_path).is_none() {
            if let Some(socket) = &options.socket_path {
                let candidate = RuntimeSettings {
                    socket_path: Some(socket.to_string_lossy().into_owned()),
                    ..RuntimeSettings::default()
                };
                match HubEndpoint::from_settings(&candidate) {
                    Ok(Some(endpoint)) => {
                        settings.socket_path = Some(socket_path_text(&endpoint));
                    }
                    Ok(None) => {}
                    Err(error) => warn!("忽略 --socket：{error:#}"),
                }
            }
        }

        // 节点令牌：已保存的优先。环境变量不一样时提醒一声，免得用户以为改了没生效。
        match (non_empty(&options.node_token), settings.node_token.is_set()) {
            (Some(token), false) => settings.node_token = Secret::from_raw(token),
            (Some(token), true) if Secret::from_raw(token) != settings.node_token => {
                warn!(
                    "环境变量 LIVELOOM_NODE_TOKEN 与已保存的节点令牌不同；以已保存的为准，需要更换请在控制台里修改"
                );
            }
            _ => {}
        }

        if let Some(capacity) = options.account_capacity {
            settings.account_capacity = capacity.max(1);
        }

        if let Some(path) = &options.config {
            match scheduler::read_config(path) {
                Ok(file) => {
                    if first_run && options.account_capacity.is_none() {
                        if let Some(capacity) = file.capacity {
                            settings.account_capacity = capacity;
                        }
                    }
                    for account in &file.accounts {
                        if let Err(error) = import_cookie_file(
                            store,
                            &account.cookie_file,
                            account_source::CONFIG,
                            &mut pending,
                        ) {
                            warn!("导入配置里的账号失败：{error:#}");
                        }
                    }
                    for room in &file.rooms {
                        upsert_local_room(store, *room)?;
                    }
                }
                Err(error) => warn!("导入配置失败 {}：{error:#}", path.display()),
            }
        }

        for room in &options.rooms {
            upsert_local_room(store, *room)?;
        }

        if let Some(path) = &options.bili_cookie_file {
            if let Err(error) = import_cookie_file(store, path, account_source::FILE, &mut pending)
            {
                warn!("导入 Cookie 文件失败 {}：{error:#}", path.display());
            }
        }
        if let Some(raw) = non_empty(&options.bili_cookie) {
            if let Err(error) = import_env_cookie(store, state_dir, raw, &mut pending) {
                warn!("导入 LIVELOOM_BILI_COOKIE 失败：{error:#}");
            }
        }
        if let Err(error) = discover_cookie_files(store, state_dir, &mut pending) {
            warn!("查找已有 Cookie 文件失败：{error:#}");
        }

        if settings != previous {
            store.with(|store| store.save_settings(&settings))?;
        }
        Ok((settings, pending))
    }

    // -----------------------------------------------------------------
    // 后台循环
    // -----------------------------------------------------------------

    async fn upload_loop(weak: Weak<Self>) {
        let mut ticker = tokio::time::interval(UPLOAD_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // 订阅要趁运行时还在：Sender 就在运行时里。
        let Some(this) = weak.upgrade() else {
            return;
        };
        let mut settings_rx = this.settings_tx.subscribe();
        let mut shutdown = this.shutdown_tx.subscribe();
        this.reload_uploader();
        drop(this);

        let mut reload = false;
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                // 设置变了：重载上传器，并立刻补传一次。
                changed = settings_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    reload = true;
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                    continue;
                }
            }
            let Some(this) = weak.upgrade() else {
                return;
            };
            if reload {
                this.reload_uploader();
                reload = false;
            }
            this.upload_once(false).await;
        }
    }

    /// 按当前设置重建上传器。上传目标没变时什么都不做，也就不会重复打日志。
    fn reload_uploader(&self) {
        let settings = self.settings();
        let next = match HubEndpoint::from_settings(&settings) {
            Err(error) => Err(format!("{error:#}")),
            Ok(None) => Ok(None),
            Ok(Some(_)) if !settings.node_token.is_set() => {
                Err("已配置中心站地址，但尚未配置节点令牌（node_token），无法上传".to_string())
            }
            Ok(Some(endpoint)) => Uploader::for_endpoint(endpoint, settings.node_token.clone())
                .map(Some)
                .map_err(|error| format!("{error:#}")),
        };
        match next {
            Ok(uploader) => {
                if self.replace_uploader(uploader) {
                    let current = locked(&self.uploader);
                    match current.as_ref() {
                        Some(uploader) => info!("上传目标已就绪：{}", uploader.batches_url()),
                        None => info!("未配置上传目标，数据暂存在本地队列"),
                    }
                }
            }
            Err(message) => {
                if self.replace_uploader(None) {
                    warn!("上传不可用：{message}");
                }
                locked(&self.hub).last_error = Some(message);
            }
        }
    }

    /// 换掉当前上传器，返回上传目标是否真的变了。
    fn replace_uploader(&self, next: Option<Uploader>) -> bool {
        let mut current = locked(&self.uploader);
        let changed = match (current.as_ref(), next.as_ref()) {
            (Some(before), Some(after)) => before.batches_url() != after.batches_url(),
            (None, None) => false,
            _ => true,
        };
        *current = next;
        changed
    }

    /// 发一轮。返回 `None` 表示没有可用的上传目标。
    async fn upload_once(&self, manual: bool) -> Option<Result<usize>> {
        let uploader = locked(&self.uploader).clone();
        let uploader = uploader?;
        // 同一时刻只跑一个上传：后台循环与手动补传互斥，避免重复取批次。
        let _serial = self.upload_gate.lock().await;
        let result = uploader.flush(&self.store).await;
        self.record_upload_result(&result, manual);
        Some(result)
    }

    fn record_upload_result(&self, result: &Result<usize>, manual: bool) {
        match result {
            Ok(sent) => {
                let recovered = {
                    let mut log = locked(&self.upload_log);
                    let recovered = log.streak > 0;
                    log.streak = 0;
                    log.last_error = None;
                    recovered
                };
                // 没东西可发时不打日志：每 15 秒一条「已上传 0 批」只是噪音。
                if *sent > 0 {
                    info!("已上传 {sent} 批");
                } else if recovered {
                    info!("上传已恢复");
                }
                if *sent > 0 {
                    self.note_hub_contact(true, None);
                }
            }
            Err(error) => {
                // 传输层错误（连不上、超时）说明中心站不可达；被拒绝、载荷
                // 有问题时中心站明明是通的，不该把连接状态标成断开。
                let transport = error.downcast_ref::<reqwest::Error>().is_some();
                let message = format!("{error:#}");
                {
                    let mut log = locked(&self.upload_log);
                    log.streak = log.streak.saturating_add(1);
                    let first_or_changed = log.last_error.as_deref() != Some(message.as_str());
                    log.last_error = Some(message.clone());
                    // 中心站断了会每 15 秒失败一次：只在第一次、原因变化时，
                    // 以及之后每隔一阵记一条，不把控制台的日志刷满。
                    if manual || first_or_changed || log.streak.is_multiple_of(UPLOAD_LOG_EVERY) {
                        warn!("上传失败（已连续失败 {} 次）：{message}", log.streak);
                    }
                }
                self.note_hub_contact(!transport, Some(message));
            }
        }
    }

    /// 记一次与中心站的接触，更新连接状态；状态翻转时记一条日志。
    fn note_hub_contact(&self, connected: bool, error: Option<String>) {
        let changed = {
            let mut hub = locked(&self.hub);
            let changed = hub.connected != Some(connected);
            hub.connected = Some(connected);
            hub.last_check_ms = Some(now_ms());
            hub.last_error = error;
            changed
        };
        if changed {
            if connected {
                info!("中心站连接正常");
            } else {
                warn!("中心站连接中断");
            }
        }
    }

    async fn hub_loop(weak: Weak<Self>) {
        let Some(this) = weak.upgrade() else {
            return;
        };
        let mut settings_rx = this.settings_tx.subscribe();
        let mut shutdown = this.shutdown_tx.subscribe();
        drop(this);
        let mut first = true;
        loop {
            if !first {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let interval = Duration::from_secs(this.settings().sync_interval_secs);
                drop(this);
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    // 设置变了立刻同步一次：用户改完地址不用等下一个周期。
                    changed = settings_rx.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            return;
                        }
                        continue;
                    }
                }
            }
            first = false;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.hub_tick().await;
        }
    }

    /// 一个同步周期：探活 + （可选）拉取默认房间。
    async fn hub_tick(&self) {
        let settings = self.settings();
        let Ok(Some(client)) = HubClient::from_settings(&settings) else {
            return;
        };
        let result = client.probe(settings.hub_default_rooms_enabled).await;
        if !self.record_probe(&settings, &result) || !settings.hub_default_rooms_enabled {
            return;
        }
        if let Some(rooms) = result.rooms {
            match self.apply_default_rooms(&rooms) {
                Ok(_) => locked(&self.hub).default_rooms_sync_ms = Some(now_ms()),
                Err(error) => warn!("同步默认房间失败：{error}"),
            }
        }
    }

    /// 请求期间可能已切换中心站或重新绑定，丢弃旧配置的响应。
    fn record_probe(&self, settings: &RuntimeSettings, result: &HubTestResult) -> bool {
        let inner = locked(&self.inner);
        if &inner.settings != settings {
            return false;
        }
        locked(&self.hub).device = result.device.clone();
        self.note_hub_contact(
            result.reachable,
            (!result.ok).then(|| result.message.clone()),
        );
        true
    }

    async fn reconcile_loop(weak: Weak<Self>) {
        let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.is_shutting_down() {
                return;
            }
            this.reconcile().await;
        }
    }

    /// 一次对账：把内存里的调度状态和数据库里的房间、账号对齐。
    async fn reconcile(&self) {
        self.recover_cooled_accounts();
        self.rebalance();
        self.prune_qr_sessions();
        self.refresh_ffmpeg(false).await;
        self.enrich_room_metadata().await;
        self.retry_unverified_accounts().await;
    }

    async fn exit_loop(weak: Weak<Self>, mut exits: mpsc::UnboundedReceiver<RoomExitEvent>) {
        while let Some(event) = exits.recv().await {
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.handle_room_exit(event);
        }
    }

    // -----------------------------------------------------------------
    // 账号
    // -----------------------------------------------------------------

    /// 启动时逐个校验已登记的账号，再把没有 uid 的 Cookie 联网核实后入库。
    ///
    /// 串行进行：一次只打一个 nav 请求，对 B 站温和一点。账号多、网络差时
    /// 这会持续一会儿，但控制台不受影响——每个账号校验完就立刻可以开始录。
    async fn verify_startup_accounts(self: Arc<Self>, pending: Vec<PendingImport>) {
        let Ok(accounts) = self.store.with(|store| store.managed_accounts()) else {
            return;
        };
        if accounts.is_empty() && pending.is_empty() {
            return;
        }
        for account in &accounts {
            if self.is_shutting_down() {
                return;
            }
            let _ = self.verify(account).await;
        }
        for import in pending {
            if self.is_shutting_down() {
                return;
            }
            if let Err(error) = self.import_verified(import).await {
                warn!("校验 Cookie 失败：{error:#}");
            }
        }
        let available = locked(&self.inner).sessions.len();
        info!("账号校验完成：{available} 个可用");
        self.rebalance();
    }

    /// 用 Cookie 文件重新校验一个账号，并同步内存与数据库里的状态。
    async fn verify(&self, account: &ManagedAccount) -> Result<AccountStatus> {
        let uid = account.uid;
        // 先占住「最近校验过」的位置，对账循环才不会在同一个账号上重复校验。
        locked(&self.retry_verify).insert(uid, Instant::now() + UNVERIFIED_RETRY);
        let connected = match bilibili::credential_from_file(&account.cookie_file) {
            Ok(credential) => match Session::connect(credential).await {
                Ok(session) => {
                    if session.uid != uid {
                        // 文件里的 Cookie 其实是另一个账号：以校验结果为准。
                        info!(
                            "登记为 uid={uid} 的 Cookie 实际属于 uid={}，按实际账号登记",
                            session.uid
                        );
                        self.store.with(|store| {
                            let source = account.source.clone();
                            let username = session.username.clone();
                            store.delete_managed_account(uid)?;
                            store.upsert_managed_account(&ManagedAccount {
                                uid: session.uid,
                                username,
                                cookie_file: account.cookie_file.clone(),
                                source,
                                status: AccountStatus::Healthy,
                                status_reason: None,
                                cooldown_until_ms: None,
                                updated_at_ms: now_ms(),
                            })
                        })?;
                    }
                    self.activate(session)?;
                    return Ok(AccountStatus::Healthy);
                }
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        let error = match connected {
            Ok(()) => return Ok(AccountStatus::Healthy),
            Err(error) => error,
        };

        let status = classify_verify_error(&format!("{error:#}"));
        let cooldown_until_ms = if status == AccountStatus::Cooling {
            AccountFailure::Throttled
                .cooldown()
                .map(|after| now_ms() + after.as_millis() as i64)
        } else {
            None
        };
        let reason = format!("{error:#}");
        match status {
            AccountStatus::Dead => warn!("账号 {uid} 登录态失效，需要重新登录：{reason}"),
            AccountStatus::Cooling => warn!("账号 {uid} 被 B 站临时风控，稍后自动重试：{reason}"),
            _ => warn!("账号 {uid} 暂时无法校验（网络问题？），稍后自动重试：{reason}"),
        }
        self.store.with(|store| {
            store.update_account_health(uid, status, Some(&reason), cooldown_until_ms, None)
        })?;
        self.detach(uid);
        Ok(status)
    }

    /// Cookie 文件里没写 uid：联网校验，通过后才知道该登记成哪个账号。
    async fn import_verified(&self, import: PendingImport) -> Result<()> {
        let mut credential = BiliCredential::from_cookie_str(import.raw.trim());
        credential
            .validate_for_send()
            .map_err(|reason| anyhow!("Cookie 不完整：{reason}"))?;
        danmaku_kit::bili::buvid::ensure_buvid(&mut credential);
        let session = Session::connect(credential).await?;
        let uid = session.uid;
        register_pending_account(
            &self.store,
            uid,
            &import.cookie_file,
            &import.source,
            session.username.clone(),
        )?;
        if self
            .store
            .with(|store| store.tombstoned_accounts())?
            .contains(&uid)
        {
            return Ok(());
        }
        self.activate(session)?;
        Ok(())
    }

    /// 让一个校验通过的会话参与调度：登记为健康账号，并把等待中的房间分给它。
    fn activate(&self, session: Session) -> Result<()> {
        let uid = session.uid;
        let username = session.username.clone();
        self.store.with(|store| {
            store.update_account_health(uid, AccountStatus::Healthy, None, None, Some(&username))
        })?;
        {
            let mut inner = locked(&self.inner);
            let epoch = inner.next_epoch;
            inner.next_epoch += 1;
            inner.plan.add_account(uid);
            inner.plan.mark_healthy(uid);
            inner.sessions.insert(uid, SessionSlot { session, epoch });
        }
        locked(&self.retry_verify).remove(&uid);
        info!("B 站账号 uid={uid}（{username}）已就绪，可以分配房间");
        self.rebalance();
        Ok(())
    }

    /// 让一个账号退出调度，停掉它名下的所有任务。返回需要迁走的房间。
    fn detach(&self, uid: u64) -> Vec<u64> {
        let mut inner = locked(&self.inner);
        let orphans = inner.plan.remove_account(uid);
        inner.sessions.remove(&uid);
        let stale: Vec<u64> = inner
            .tasks
            .iter()
            .filter(|(_, slot)| slot.uid == uid)
            .map(|(room, _)| *room)
            .collect();
        for room in &stale {
            if let Some(handle) = take_task(&mut inner, *room) {
                handle.abort();
            }
        }
        orphans
    }

    /// 添加一个账号：校验 Cookie、落盘、登记、参与调度。
    pub async fn add_cookie_account(&self, raw_cookie: &str) -> Result<AccountView, RuntimeError> {
        let raw = raw_cookie.trim();
        if raw.is_empty() {
            return Err(RuntimeError::Invalid("Cookie 不能为空".to_string()));
        }
        let mut credential = BiliCredential::from_cookie_str(raw);
        credential
            .validate_for_send()
            .map_err(|reason| RuntimeError::Invalid(format!("Cookie 不完整：{reason}")))?;
        danmaku_kit::bili::buvid::ensure_buvid(&mut credential);
        let session = Session::connect(credential)
            .await
            .map_err(|error| RuntimeError::Invalid(format!("B 站登录校验失败：{error:#}")))?;
        let cookie_file = self.cookie_path(session.uid);
        write_private_file(&cookie_file, raw).map_err(RuntimeError::from)?;
        self.register_account(session)
    }

    /// 重新校验一个已登记的账号。
    pub async fn recheck_account(&self, uid: u64) -> Result<AccountView, RuntimeError> {
        let account = self
            .store
            .with(|store| store.managed_account(uid))?
            .ok_or_else(|| RuntimeError::NotFound(format!("账号 {uid} 不存在")))?;
        self.verify(&account).await.map_err(RuntimeError::from)?;
        self.account_view(uid)
    }

    /// 删除账号：停任务、删记录、删状态目录里的 Cookie 文件，房间迁给其它账号。
    pub fn remove_account(&self, uid: u64) -> Result<(), RuntimeError> {
        let account = self
            .store
            .with(|store| store.managed_account(uid))?
            .ok_or_else(|| RuntimeError::NotFound(format!("账号 {uid} 不存在")))?;
        let orphans = self.detach(uid);
        self.store.with(|store| {
            store.delete_managed_account(uid)?;
            // 记下「用户删过这个账号」：启动导入才不会把它再加回来。
            store.tombstone_account(uid)
        })?;
        // 只删状态目录里的 Cookie 文件；--config 指向的外部文件是用户的，不动。
        if account.cookie_file.starts_with(&self.state_dir) {
            if let Err(error) = fs::remove_file(&account.cookie_file) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    warn!(
                        "删除 Cookie 文件失败 {}：{error}",
                        account.cookie_file.display()
                    );
                }
            }
        }
        if !orphans.is_empty() {
            info!("账号 {uid} 名下的房间 {orphans:?} 将迁给其它账号");
        }
        info!("已移除账号 uid={uid}");
        self.rebalance();
        Ok(())
    }

    /// 把一个校验通过的会话登记为受管账号（用户明确添加的，来源记为手动）。
    /// 已有同 uid 的账号会被更新。
    fn register_account(&self, session: Session) -> Result<AccountView, RuntimeError> {
        let uid = session.uid;
        let username = session.username.clone();
        let source = self
            .store
            .with(|store| store.managed_account(uid))?
            .map(|account| account.source)
            .unwrap_or_else(|| account_source::MANUAL.to_string());
        let cookie_file = self.cookie_path(uid);
        self.store.with(|store| {
            store.upsert_managed_account(&ManagedAccount {
                uid,
                username,
                cookie_file,
                source,
                status: AccountStatus::Healthy,
                status_reason: None,
                cooldown_until_ms: None,
                updated_at_ms: now_ms(),
            })
        })?;
        // 用户明确添加了这个账号：撤掉之前可能留下的删除标记。
        self.store.with(|store| store.untombstone_account(uid))?;
        self.activate(session).map_err(RuntimeError::from)?;
        self.account_view(uid)
    }

    pub fn accounts_view(&self) -> Result<AccountsView> {
        let capacity = self.settings().account_capacity;
        let rows = self.store.with(|store| store.managed_accounts())?;
        let assignments = locked(&self.inner).plan.assignments_snapshot();
        let mut accounts: Vec<AccountView> = rows
            .into_iter()
            .map(|row| {
                let mut assigned_rooms: Vec<u64> = assignments
                    .iter()
                    .filter(|(_, uid)| **uid == row.uid)
                    .map(|(room, _)| *room)
                    .collect();
                assigned_rooms.sort_unstable();
                AccountView::from_row(row, assigned_rooms)
            })
            .collect();
        accounts.sort_by_key(|account| account.uid);
        Ok(AccountsView { capacity, accounts })
    }

    pub fn account_view(&self, uid: u64) -> Result<AccountView, RuntimeError> {
        let row = self
            .store
            .with(|store| store.managed_account(uid))?
            .ok_or_else(|| RuntimeError::NotFound(format!("账号 {uid} 不存在")))?;
        Ok(AccountView::from_row(
            row,
            assigned_rooms_of(&self.inner, uid),
        ))
    }

    // -----------------------------------------------------------------
    // 扫码登录
    // -----------------------------------------------------------------

    /// 向 B 站申请登录二维码，并开始后台轮询扫码状态。
    pub async fn start_qr_login(&self) -> Result<QrStartView, RuntimeError> {
        self.prune_qr_sessions();
        let qr = danmaku_kit::bili::login::request_tv_qr(bilibili::USER_AGENT)
            .await
            .map_err(|error| RuntimeError::Invalid(format!("获取登录二维码失败：{error}")))?;
        let png = bilibili::qr_png(&qr.url, QR_MODULE_PX).map_err(RuntimeError::from)?;
        let session_id = uuid::Uuid::new_v4().simple().to_string();
        let expires_at_ms = now_ms() + QR_TTL.as_millis() as i64;
        locked(&self.qr).insert(
            session_id.clone(),
            QrSession {
                auth_code: qr.auth_code.clone(),
                status: QrStatus::Pending,
                message: "等待扫码".to_string(),
                expires_at_ms,
                account: None,
                finished_at: None,
            },
        );
        // 二维码内容与 auth_code 都不进日志。
        info!("已发起扫码登录（二维码 {} 秒内有效）", QR_TTL.as_secs());
        let poll_session = session_id.clone();
        self.spawn_background(move |weak| Self::poll_qr_session(weak, poll_session, qr.auth_code));
        Ok(QrStartView {
            session_id,
            url: qr.url,
            qr_data_url: format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(png)
            ),
            expires_at_ms,
        })
    }

    /// 查询扫码状态。
    pub fn poll_qr_login(&self, session_id: &str) -> Option<QrStatusView> {
        self.prune_qr_sessions();
        let sessions = locked(&self.qr);
        let session = sessions.get(session_id)?;
        Some(QrStatusView {
            status: session.status,
            message: session.message.clone(),
            account: session.account.clone(),
        })
    }

    fn set_qr_status(&self, session_id: &str, status: QrStatus, message: impl Into<String>) {
        let mut sessions = locked(&self.qr);
        if let Some(session) = sessions.get_mut(session_id) {
            session.status = status;
            session.message = message.into();
            if matches!(status, QrStatus::Success | QrStatus::Expired) {
                session.finished_at = Some(Instant::now());
            }
        }
    }

    /// 轮询到成功、过期或超时为止。
    async fn poll_qr_session(weak: Weak<Self>, session_id: String, auth_code: String) {
        let deadline = Instant::now() + QR_TTL;
        loop {
            tokio::time::sleep(QR_POLL_INTERVAL).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.is_shutting_down() {
                return;
            }
            if Instant::now() >= deadline {
                this.set_qr_status(&session_id, QrStatus::Expired, "二维码已过期，请重新获取");
                return;
            }
            let polled =
                danmaku_kit::bili::login::poll_tv_qr(bilibili::USER_AGENT, &auth_code).await;
            match polled {
                Ok(QrPollResult::Success(success)) => {
                    this.finish_qr_login(&session_id, *success).await;
                    return;
                }
                Ok(QrPollResult::Scanned { message }) => {
                    this.set_qr_status(&session_id, QrStatus::Scanned, message);
                }
                Ok(QrPollResult::Pending { message }) => {
                    this.set_qr_status(&session_id, QrStatus::Pending, message);
                }
                Ok(QrPollResult::Expired { message }) => {
                    this.set_qr_status(&session_id, QrStatus::Expired, message);
                    return;
                }
                // 网络抖动：不算失败，下一轮接着问。
                Err(error) => this.set_qr_status(
                    &session_id,
                    QrStatus::Pending,
                    format!("轮询扫码状态失败，稍后重试：{error}"),
                ),
            }
        }
    }

    async fn finish_qr_login(
        &self,
        session_id: &str,
        success: danmaku_kit::bili::login::LoginSuccess,
    ) {
        let session = match Session::connect(success.credential).await {
            Ok(session) => session,
            Err(error) => {
                self.set_qr_status(
                    session_id,
                    QrStatus::Expired,
                    format!("扫码成功但登录态校验失败，请重新扫码：{error:#}"),
                );
                return;
            }
        };
        let cookie_file = self.cookie_path(session.uid);
        // 只写 cookie 本体：文件里不放 access_token，避免凭据扩散。
        let registered = write_private_file(&cookie_file, &success.cookie).and_then(|()| {
            self.register_account(session)
                .map_err(|error| anyhow::anyhow!("{error:#}"))
        });
        match registered {
            Ok(account) => {
                info!(
                    "扫码登录成功：uid={} 昵称={}",
                    account.uid, account.username
                );
                let mut sessions = locked(&self.qr);
                if let Some(entry) = sessions.get_mut(session_id) {
                    entry.status = QrStatus::Success;
                    entry.message = format!("登录成功：{}", account.username);
                    entry.account = Some(account);
                    entry.finished_at = Some(Instant::now());
                }
            }
            Err(error) => {
                warn!("保存扫码登录结果失败：{error:#}");
                self.set_qr_status(
                    session_id,
                    QrStatus::Expired,
                    format!("登录成功但保存失败：{error:#}"),
                );
            }
        }
    }

    /// 清掉早就结束的扫码会话。
    fn prune_qr_sessions(&self) {
        locked(&self.qr).retain(|_, session| match session.finished_at {
            // 结束的会话再留一会儿，让前端来得及读到最终状态。
            Some(finished) => finished.elapsed() < QR_RETENTION,
            None => now_ms() < session.expires_at_ms + QR_RETENTION.as_millis() as i64,
        });
    }

    // -----------------------------------------------------------------
    // 房间
    // -----------------------------------------------------------------

    /// 添加房间，返回它在控制台里的样子。
    ///
    /// `input` 可以是房间号，也可以是 B 站直播间链接或 `b23.tv` 短链接。
    /// 有已登录账号时顺带把主播、标题、封面补全；探测失败不影响添加。
    pub async fn add_room(
        &self,
        input: &str,
        remark: Option<String>,
    ) -> Result<RoomView, RuntimeError> {
        let room_id = bilibili::resolve_room_input(input)
            .await
            .map_err(|error| RuntimeError::Invalid(format!("{error:#}")))?;
        if self
            .store
            .with(|store| store.managed_room(room_id))?
            .is_some()
        {
            return Err(RuntimeError::Conflict(format!("房间 {room_id} 已在列表中")));
        }
        let session = any_session(&self.inner);
        let metadata = match session {
            Some(session) => Self::probe_room(&session, room_id).await,
            None => None,
        };
        let now = now_ms();
        let metadata = metadata.as_ref();
        let room = ManagedRoom {
            room_id,
            source: room_source::LOCAL.to_string(),
            enabled: true,
            remark: normalize_optional(remark.as_deref()),
            streamer_uid: metadata.and_then(|meta| meta.streamer_uid.clone()),
            streamer_name: metadata.and_then(|meta| meta.streamer_name.clone()),
            title: metadata.and_then(|meta| meta.title.clone()),
            avatar_url: metadata.and_then(|meta| meta.avatar_url.clone()),
            cover_url: metadata.and_then(|meta| meta.cover_url.clone()),
            guild: metadata.and_then(|meta| meta.guild.clone()),
            audio_subtitle_enabled: None,
            ai_analysis_enabled: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        self.store.with(|store| store.upsert_managed_room(&room))?;
        // 用户手动添加（包括把删掉的中心站默认房间加回来）：撤掉删除标记。
        self.store.with(|store| store.untombstone_room(room_id))?;
        match (&room.streamer_name, &room.title) {
            (Some(name), Some(title)) => info!("已添加房间 {room_id}（{name}：{title}）"),
            _ => info!("已添加房间 {room_id}"),
        }
        self.rebalance();
        self.room_view(room_id)
    }

    /// 修改房间设置：启停、备注、是否单独开关转写 / 分析。
    pub fn update_room(&self, room_id: u64, patch: RoomPatch) -> Result<RoomView, RuntimeError> {
        let mut room = self
            .store
            .with(|store| store.managed_room(room_id))?
            .ok_or_else(|| RuntimeError::NotFound(format!("房间 {room_id} 不存在")))?;
        let mut resumed = false;
        if let Some(enabled) = patch.enabled {
            if enabled != room.enabled {
                room.enabled = enabled;
                if enabled {
                    resumed = true;
                } else {
                    self.stop_room_task(room_id);
                }
            }
        }
        if let Some(remark) = patch.remark {
            room.remark = normalize_optional(Some(&remark));
        }
        if let Some(enabled) = patch.audio_subtitle_enabled {
            room.audio_subtitle_enabled = enabled;
        }
        if let Some(enabled) = patch.ai_analysis_enabled {
            room.ai_analysis_enabled = enabled;
        }
        room.updated_at_ms = now_ms();
        self.store.with(|store| store.upsert_managed_room(&room))?;
        if !room.enabled {
            // 任务被停掉后没有 Capture 替它收尾，这里把状态落成 stopped。
            let _ = self
                .store
                .with(|store| capture::save_status(store, room_id, Phase::Stopped, None));
            info!("已暂停房间 {room_id}");
        } else if resumed {
            info!("已启用房间 {room_id}");
        }
        self.rebalance();
        self.room_view(room_id)
    }

    /// 删除房间。中心站下发的房间删掉后记一个标记，同步时不再加回来。
    pub fn remove_room(&self, room_id: u64) -> Result<(), RuntimeError> {
        let room = self
            .store
            .with(|store| store.managed_room(room_id))?
            .ok_or_else(|| RuntimeError::NotFound(format!("房间 {room_id} 不存在")))?;
        self.stop_room_task(room_id);
        if let Some(handle) = locked(&self.pipeline_tasks).remove(&room_id) {
            handle.abort();
        }
        let from_hub = room.source == room_source::HUB;
        self.store.with(|store| {
            store.delete_managed_room(room_id)?;
            if from_hub {
                store.tombstone_room(room_id)?;
            }
            store.clear_capture_status(&room_id.to_string())?;
            store.delete_pipeline_status(&room_id.to_string())
        })?;
        locked(&self.room_subtitles).remove(&room_id);
        locked(&self.room_anchor).remove(&room_id);
        locked(&self.room_danmaku).remove(&room_id);
        if from_hub {
            info!(
                "已删除中心站下发的房间 {room_id}；之后的默认房间同步不会再加回来，需要恢复请手动添加"
            );
        } else {
            info!("已删除房间 {room_id}");
        }
        Ok(())
    }

    /// 房间元信息（主播、标题、封面、公会）。探测不到就返回 `None`。
    async fn probe_room(session: &Session, room_id: u64) -> Option<RoomMetadata> {
        let full = tokio::time::timeout(
            ROOM_PROBE_TIMEOUT,
            bilibili::probe_room(&session.api, room_id),
        )
        .await;
        if let Ok(Ok((room, _))) = full {
            return Some(RoomMetadata::from(room));
        }
        // 完整探测失败（未开播、缺开播时间……）时退一步只取基础信息。
        let basic =
            tokio::time::timeout(ROOM_PROBE_TIMEOUT, session.api.get_room_info(room_id)).await;
        match basic {
            Ok(Ok(info)) => Some(RoomMetadata {
                streamer_uid: info
                    .room
                    .uid
                    .filter(|uid| *uid > 0)
                    .map(|uid| uid.to_string()),
                streamer_name: non_empty(&Some(info.room.uname)).map(str::to_string),
                title: non_empty(&Some(info.room.title)).map(str::to_string),
                avatar_url: info.room.avatar,
                cover_url: info.room.cover,
                guild: None,
            }),
            _ => None,
        }
    }

    /// 给还没补全过信息的房间补主播、标题、封面。每个周期最多探一个房间。
    async fn enrich_room_metadata(&self) {
        let now = Instant::now();
        let Some(session) = any_session(&self.inner) else {
            return;
        };
        let Ok(rooms) = self.store.with(|store| store.managed_rooms()) else {
            return;
        };
        let target = rooms.into_iter().find(|room| {
            room.enabled
                && room.streamer_name.is_none()
                && locked(&self.enriched_at)
                    .get(&room.room_id)
                    .is_none_or(|at| *at <= now)
        });
        let Some(room) = target else {
            return;
        };
        // 先记下尝试时间：探测失败也要隔一阵再试，不能每个周期都去打 B 站。
        locked(&self.enriched_at).insert(room.room_id, now + ENRICH_RETRY);
        let Some(metadata) = Self::probe_room(&session, room.room_id).await else {
            return;
        };
        let mut updated = room;
        merge_room_metadata(&mut updated, metadata);
        updated.updated_at_ms = now_ms();
        if let Err(error) = self.store.with(|store| store.upsert_managed_room(&updated)) {
            warn!("保存房间 {} 的信息失败：{error:#}", updated.room_id);
        }
    }

    pub fn rooms_view(&self) -> Result<Vec<RoomView>> {
        let rows = self.store.with(|store| store.managed_rooms())?;
        let statuses = self.store.with(|store| store.capture_statuses())?;
        let pipelines: HashMap<String, RoomPipelineStatus> = self
            .store
            .with(|store| store.list_pipeline_statuses())?
            .into_iter()
            .map(|status| (status.room_id.clone(), status))
            .collect();
        let assigned = assigned_uids(&self.inner);
        rows.into_iter()
            .map(|row| {
                let uid = assigned.get(&row.room_id).copied();
                let pipeline = pipelines.get(&row.room_id.to_string()).cloned();
                room_view(row, uid, &statuses, pipeline)
            })
            .collect()
    }

    pub fn room_view(&self, room_id: u64) -> Result<RoomView, RuntimeError> {
        let row = self
            .store
            .with(|store| store.managed_room(room_id))?
            .ok_or_else(|| RuntimeError::NotFound(format!("房间 {room_id} 不存在")))?;
        let statuses = self.store.with(|store| store.capture_statuses())?;
        let pipeline = self
            .store
            .with(|store| store.load_pipeline_status(&room_id.to_string()))?;
        let assigned = assigned_uids(&self.inner).get(&room_id).copied();
        room_view(row, assigned, &statuses, pipeline).map_err(RuntimeError::from)
    }

    // -----------------------------------------------------------------
    // 中心站
    // -----------------------------------------------------------------

    /// 用中心站账号登录并绑定一台设备：自动保存规范化后的中心站地址与签发的设备凭据。
    ///
    /// 首次注册贡献者账号需要 `invitation`；已有账号留空。每次成功登录都会在中心站
    /// 新增一台设备，旧设备可在中心站「我的设备」里单独撤销。
    pub async fn bind_hub_device(
        &self,
        request: HubDeviceLoginRequest,
    ) -> Result<SettingsView, RuntimeError> {
        let invalid = |message: String| RuntimeError::Invalid(message);
        let server_url = request
            .server_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                invalid("请先填写中心站地址（HTTPS 地址，或本机回环 HTTP 地址）".to_string())
            })?
            .to_string();
        let username = request.username.trim().to_string();
        if username.is_empty() {
            return Err(invalid("请填写中心站账号".to_string()));
        }
        if request.password.is_empty() {
            return Err(invalid("请填写中心站账号密码".to_string()));
        }
        let device_name = request.device_name.trim().to_string();
        if device_name.is_empty() {
            return Err(invalid(
                "请填写设备名称（用于在中心站「我的设备」里辨认这台机器）".to_string(),
            ));
        }
        if device_name.chars().count() > 80 || device_name.chars().any(char::is_control) {
            return Err(invalid(
                "设备名称需为 1–80 个字符，且不能包含控制字符".to_string(),
            ));
        }
        let invitation = request
            .invitation
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let outcome = device_login(
            &server_url,
            &DeviceLoginCredentials {
                username: username.clone(),
                password: request.password,
                device_name: device_name.clone(),
                invitation,
            },
        )
        .await
        .map_err(invalid)?;

        let mut settings = self.settings();
        settings.server_url = Some(outcome.server_url);
        settings.node_token = outcome.node_token;
        settings.bound_device = Some(BoundDevice {
            id: outcome.device_id.clone(),
            name: outcome.device_name.clone(),
            account_username: username.clone(),
            bound_at_ms: now_ms(),
        });
        self.store
            .with(|store| store.save_settings(&settings))
            .map_err(RuntimeError::from)?;
        {
            let mut inner = locked(&self.inner);
            inner.settings = settings.clone();
            *locked(&self.hub) = HubHealth::default();
        }
        // 通知上传循环与同步循环重载配置：立刻换用新的中心站地址与设备凭据。
        let _ = self.settings_tx.send(settings.clone());
        self.reload_uploader();
        self.note_hub_contact(true, None);
        info!(
            account = %username,
            device = %outcome.device_name,
            device_id = %outcome.device_id,
            "已绑定中心站账号与设备，设备凭据已自动保存"
        );
        Ok(SettingsView::from(&settings))
    }

    /// 测试与中心站的连接。
    pub async fn test_hub(&self) -> Result<HubTestOutcome, RuntimeError> {
        let settings = self.settings();
        let Some(client) = HubClient::from_settings(&settings)? else {
            return Ok(HubTestOutcome {
                device: None,
                ok: false,
                message: "尚未配置中心站地址（server_url 或 socket_path）".to_string(),
                latency_ms: 0,
            });
        };
        let result = client.test_connection().await;
        if !self.record_probe(&settings, &result) {
            return Err(RuntimeError::Invalid(
                "设置已变更，请重新测试连接".to_string(),
            ));
        }
        Ok(HubTestOutcome {
            device: result.device,
            ok: result.ok,
            message: result.message,
            latency_ms: result.latency_ms,
        })
    }

    /// 立即从中心站拉一次默认房间。
    pub async fn sync_default_rooms(&self) -> Result<HubSyncOutcome, RuntimeError> {
        let not_configured = |message: &str| HubSyncOutcome {
            ok: false,
            message: message.to_string(),
            synced_count: 0,
        };
        let settings = self.settings();
        let Some(client) = HubClient::from_settings(&settings)? else {
            return Ok(not_configured(
                "尚未配置中心站地址（server_url 或 socket_path）",
            ));
        };
        if !client.token_configured() {
            return Ok(not_configured(
                "尚未配置节点令牌（node_token），无法拉取默认房间",
            ));
        }
        let fetched = match client.fetch_default_rooms_response().await {
            Ok(fetched) => fetched,
            Err(error) => {
                let message = format!("拉取默认房间失败：{error}");
                if error.rejected && self.settings() == settings {
                    locked(&self.hub).device = None;
                    self.note_hub_contact(true, Some(message.clone()));
                }
                warn!("{message}");
                return Ok(not_configured(&message));
            }
        };
        if self.settings() != settings {
            return Ok(not_configured("设置已变更，请重新同步"));
        }
        let (synced_count, message) = match fetched {
            // 老版本中心站没有这个接口：不是错误，节点照常工作。
            RoomsResponse::NotFound => (
                0,
                "已连接中心站（服务端暂未提供默认房间下发接口）".to_string(),
            ),
            RoomsResponse::Rooms(rooms) => {
                let count = self.apply_default_rooms(&rooms)?;
                (count, format!("已同步中心站下发的 {count} 个默认房间"))
            }
        };
        locked(&self.hub).default_rooms_sync_ms = Some(now_ms());
        Ok(HubSyncOutcome {
            ok: true,
            message,
            synced_count,
        })
    }

    /// 把中心站下发的默认房间并进房间表，返回现在有多少个中心站房间。
    fn apply_default_rooms(&self, rooms: &[HubDefaultRoom]) -> Result<usize> {
        let tombstoned = self.store.with(|store| store.tombstoned_rooms())?;
        let mut stopped = Vec::new();
        for default in rooms {
            // 用户在控制台里删掉的默认房间不再加回来。
            if tombstoned.contains(&default.room_id) {
                continue;
            }
            let existing = self
                .store
                .with(|store| store.managed_room(default.room_id))?;
            match existing {
                None => {
                    let now = now_ms();
                    self.store.with(|store| {
                        store.upsert_managed_room(&ManagedRoom {
                            room_id: default.room_id,
                            source: room_source::HUB.to_string(),
                            enabled: default.enabled,
                            remark: default.remark.clone(),
                            streamer_uid: None,
                            streamer_name: None,
                            title: None,
                            avatar_url: None,
                            cover_url: None,
                            guild: None,
                            audio_subtitle_enabled: None,
                            ai_analysis_enabled: None,
                            created_at_ms: now,
                            updated_at_ms: now,
                        })
                    })?;
                    info!("中心站下发了默认房间 {}，已加入列表", default.room_id);
                }
                Some(mut existing) if existing.source == room_source::HUB => {
                    // 中心站是这些房间的来源：它说停用就停用，备注变了就跟着变。
                    let mut changed = false;
                    if existing.enabled != default.enabled {
                        existing.enabled = default.enabled;
                        changed = true;
                        if !default.enabled {
                            stopped.push(existing.room_id);
                        }
                    }
                    if existing.remark != default.remark {
                        existing.remark = default.remark.clone();
                        changed = true;
                    }
                    if changed {
                        existing.updated_at_ms = now_ms();
                        self.store
                            .with(|store| store.upsert_managed_room(&existing))?;
                    }
                }
                // 用户自己添加过的房间：不动他的设置。
                Some(_) => {}
            }
        }
        for room in stopped {
            self.stop_room_task(room);
        }
        self.rebalance();
        Ok(self
            .store
            .with(|store| store.managed_rooms())?
            .iter()
            .filter(|room| room.source == room_source::HUB)
            .count())
    }

    pub fn hub_status_view(&self) -> Result<HubStatusView> {
        let settings = self.settings();
        let endpoint = HubEndpoint::from_settings(&settings).ok().flatten();
        let default_rooms_count = self
            .store
            .with(|store| store.managed_rooms())?
            .iter()
            .filter(|room| room.source == room_source::HUB)
            .count();
        let health = locked(&self.hub).clone();
        Ok(HubStatusView {
            mode: endpoint.as_ref().map_or("none", HubEndpoint::mode),
            server_url: settings.server_url.clone(),
            socket_path: settings.socket_path.clone(),
            token_configured: settings.node_token.is_set(),
            token_masked: settings.node_token.masked(),
            connected: health.connected,
            last_check_ms: health.last_check_ms,
            last_error: health.last_error,
            default_rooms_sync_ms: health.default_rooms_sync_ms,
            default_rooms_count,
            device: health.device,
        })
    }

    // -----------------------------------------------------------------
    // 设置
    // -----------------------------------------------------------------

    /// 更新设置：只改请求里出现的字段，校验后立即生效。
    pub async fn update_settings(
        &self,
        patch: SettingsPatch,
    ) -> Result<SettingsView, RuntimeError> {
        let invalid = |message: String| RuntimeError::Invalid(message);
        let mut settings = self.settings();
        let before = settings.clone();

        if let Some(server) = &patch.server_url {
            // 空串表示清掉。
            settings.server_url = match non_empty(&Some(server.clone())) {
                Some(server) => Some(
                    HubEndpoint::server(server)
                        .map_err(|error| invalid(format!("{error:#}")))?
                        .describe(),
                ),
                None => None,
            };
        }
        if let Some(socket) = &patch.socket_path {
            let candidate = RuntimeSettings {
                socket_path: Some(socket.trim().to_string()),
                ..RuntimeSettings::default()
            };
            // 这里必须报错而不是忽略：用户是在页面上明确保存这个值的。
            settings.socket_path = HubEndpoint::from_settings(&candidate)
                .map_err(|error| invalid(format!("{error:#}")))?
                .map(|endpoint| socket_path_text(&endpoint));
        }
        if patch.clear_node_token {
            settings.node_token = Secret::default();
        } else if let Some(token) = non_empty(&patch.node_token) {
            if token.chars().any(char::is_control) {
                return Err(invalid(
                    "节点令牌不能包含换行、制表符等控制字符".to_string(),
                ));
            }
            settings.node_token = Secret::from_raw(token);
        }
        if let Some(capacity) = patch.account_capacity {
            if capacity == 0 {
                return Err(invalid("单账号容量至少为 1".to_string()));
            }
            settings.account_capacity = capacity;
        }
        if let Some(enabled) = patch.hub_default_rooms_enabled {
            settings.hub_default_rooms_enabled = enabled;
        }
        if let Some(secs) = patch.sync_interval_secs {
            if !(SYNC_INTERVAL_RANGE.0..=SYNC_INTERVAL_RANGE.1).contains(&secs) {
                return Err(invalid(format!(
                    "同步间隔必须在 {}–{} 秒之间",
                    SYNC_INTERVAL_RANGE.0, SYNC_INTERVAL_RANGE.1
                )));
            }
            settings.sync_interval_secs = secs;
        }
        if let Some(enabled) = patch.auto_update_enabled {
            settings.auto_update_enabled = enabled;
        }
        if let Some(pipeline) = &patch.pipeline {
            if let Some(audio) = &pipeline.audio_subtitle {
                let config = &mut settings.pipeline.audio_subtitle;
                if let Some(value) = audio.enabled {
                    config.enabled = value;
                }
                if let Some(value) = &audio.provider {
                    config.provider = value.trim().to_string();
                }
                if let Some(value) = &audio.base_url {
                    config.base_url = value.trim().to_string();
                }
                if audio.clear_api_key {
                    config.api_key = Secret::default();
                } else if let Some(value) = non_empty(&audio.api_key) {
                    config.api_key = Secret::from_raw(value);
                }
                if let Some(value) = &audio.model {
                    config.model = value.trim().to_string();
                }
                if let Some(value) = &audio.local_model_dir {
                    config.local_model_dir = value.trim().to_string();
                }
                if let Some(words) = &audio.x_asr_hotwords {
                    let mut normalized = Vec::new();
                    for raw in words {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() && !normalized.iter().any(|w| w == trimmed) {
                            normalized.push(trimmed.to_string());
                        }
                    }
                    config.x_asr_hotwords = normalized;
                }
                if let Some(value) = &audio.language {
                    config.language = value.trim().to_string();
                }
                if let Some(value) = audio.chunk_secs {
                    config.chunk_secs = value;
                }
                if let Some(value) = audio.detect_songs {
                    config.detect_songs = value;
                }
                if let Some(value) = audio.skip_silence {
                    config.skip_silence = value;
                }
                if let Some(value) = audio.max_asr_minutes_per_session {
                    config.max_asr_minutes_per_session = value;
                }
                if let Some(value) = &audio.ffmpeg_path {
                    config.ffmpeg_path = value.trim().to_string();
                }
            }
            if let Some(analysis) = &pipeline.ai_analysis {
                let config = &mut settings.pipeline.ai_analysis;
                if let Some(value) = analysis.enabled {
                    config.enabled = value;
                }
                if let Some(value) = &analysis.base_url {
                    config.base_url = value.trim().to_string();
                }
                if analysis.clear_api_key {
                    config.api_key = Secret::default();
                } else if let Some(value) = non_empty(&analysis.api_key) {
                    config.api_key = Secret::from_raw(value);
                }
                if let Some(value) = &analysis.model {
                    config.model = value.trim().to_string();
                }
                if let Some(value) = analysis.include_danmaku_context {
                    config.include_danmaku_context = value;
                }
                if let Some(value) = analysis.max_chat_tokens_per_session {
                    config.max_chat_tokens_per_session = value;
                }
                if let Some(value) = analysis.analysis_interval_secs {
                    config.analysis_interval_secs = value;
                }
                if let Some(value) = analysis.analysis_min_danmaku {
                    config.analysis_min_danmaku = value;
                }
            }
        }
        // 手动改了地址或凭据：之前账号绑定设备的信息不再对应，清掉避免展示过期归属。
        let hub_changed = settings.server_url != before.server_url
            || settings.socket_path != before.socket_path
            || settings.node_token != before.node_token;
        if hub_changed {
            settings.bound_device = None;
        }
        settings.pipeline.validate().map_err(invalid)?;
        // 有效端点必须合法：宁可当场拒绝，也不要让上传器在后台悄悄罢工。
        HubEndpoint::from_settings(&settings).map_err(|error| invalid(format!("{error:#}")))?;

        self.store
            .with(|store| store.save_settings(&settings))
            .map_err(RuntimeError::from)?;
        {
            let mut inner = locked(&self.inner);
            inner.settings = settings.clone();
            if hub_changed {
                *locked(&self.hub) = HubHealth::default();
            }
            inner.plan.set_capacity(settings.account_capacity);
        }
        // 本地模型目录、识别提供方或热词变了：丢弃已加载的模型缓存，后续会话按新配置重载。
        if before.pipeline.audio_subtitle.provider != settings.pipeline.audio_subtitle.provider
            || before.pipeline.audio_subtitle.local_model_dir
                != settings.pipeline.audio_subtitle.local_model_dir
            || before.pipeline.audio_subtitle.x_asr_hotwords
                != settings.pipeline.audio_subtitle.x_asr_hotwords
        {
            locked(&self.local_models).clear();
            locked(&self.room_subtitles).clear();
        }
        // 上传循环与同步循环 watch 着这个通道，收到就重载配置。
        let _ = self.settings_tx.send(settings.clone());
        self.refresh_ffmpeg(false).await;
        self.rebalance();
        // 刚打开自动更新时立刻唤醒后台循环检查一次，不用等下一个 6 小时周期。
        if self.update_checker_enabled
            && !before.auto_update_enabled
            && settings.auto_update_enabled
        {
            self.updates.kick();
        }
        info!("设置已更新");
        Ok(SettingsView::from(&settings))
    }

    /// 探测 ffmpeg 是否可用。路径没变就不重复探测。
    async fn refresh_ffmpeg(&self, force: bool) {
        let path = self.settings().pipeline.audio_subtitle.ffmpeg_path.clone();
        if !force && *locked(&self.ffmpeg_checked) == path {
            return;
        }
        // 要起一个子进程，放到阻塞线程池里做，不占异步工作线程。
        let probe = path.clone();
        let available = tokio::task::spawn_blocking(move || detect_ffmpeg(&probe))
            .await
            .unwrap_or(false);
        *locked(&self.ffmpeg_checked) = path;
        let previous = self.ffmpeg_available.swap(available, Ordering::Relaxed);
        if previous != available {
            if available {
                info!("ffmpeg 可用");
            } else {
                info!("未找到可用的 ffmpeg；启用音频转字幕前需要先安装");
            }
        }
    }

    // -----------------------------------------------------------------
    // Stage 2：音频转字幕 + 字幕/弹幕 AI 分析
    // -----------------------------------------------------------------

    /// 取（或建）某个房间的弹幕环形缓冲。
    fn danmaku_buffer(&self, room_id: u64) -> Arc<Mutex<RecentDanmaku>> {
        let mut map = locked(&self.room_danmaku);
        map.entry(room_id)
            .or_insert_with(|| Arc::new(Mutex::new(RecentDanmaku::default())))
            .clone()
    }

    /// 按当前设置与房间覆盖，拉起 / 停掉各房间的 Stage 2 流水线任务。
    fn sync_pipeline_tasks(&self) {
        if self.is_shutting_down() {
            return;
        }
        let Some(this) = self.handle() else {
            return;
        };
        let settings = self.settings();
        let rooms = match self.store.with(|store| store.managed_rooms()) {
            Ok(rooms) => rooms,
            Err(error) => {
                warn!("读取房间列表失败，无法同步流水线任务：{error:#}");
                return;
            }
        };
        let (assignments, sessions): (HashMap<u64, u64>, HashMap<u64, Session>) = {
            let inner = locked(&self.inner);
            (
                inner
                    .tasks
                    .iter()
                    .map(|(room, slot)| (*room, slot.uid))
                    .collect(),
                inner
                    .sessions
                    .iter()
                    .map(|(uid, slot)| (*uid, slot.session.clone()))
                    .collect(),
            )
        };
        let mut pipeline_tasks = locked(&self.pipeline_tasks);
        pipeline_tasks.retain(|_, handle| !handle.is_finished());

        let room_ids: HashSet<u64> = rooms.iter().map(|room| room.room_id).collect();
        let stale: Vec<u64> = pipeline_tasks
            .keys()
            .copied()
            .filter(|room_id| !room_ids.contains(room_id))
            .collect();
        for room_id in stale {
            if let Some(handle) = pipeline_tasks.remove(&room_id) {
                handle.abort();
            }
        }

        for room in &rooms {
            let (asr_on, ai_on) = effective_pipeline(&settings, room);
            let wants_task = room.enabled && (asr_on || ai_on);
            let room_key = room.room_id.to_string();
            let mut status = self
                .store
                .with(|store| store.load_pipeline_status(&room_key))
                .ok()
                .flatten()
                .unwrap_or_else(|| RoomPipelineStatus::new(&room_key));
            let mut changed = false;
            if status.audio_subtitle_active != asr_on {
                status.audio_subtitle_active = asr_on;
                changed = true;
            }
            if status.ai_analysis_active != ai_on {
                status.ai_analysis_active = ai_on;
                changed = true;
            }
            if !wants_task
                && (status.stage != PipelineStageState::Idle || status.last_error.is_some())
            {
                status.stage = PipelineStageState::Idle;
                status.last_error = None;
                changed = true;
            }
            if changed {
                let _ = self
                    .store
                    .with(|store| store.save_pipeline_status(&room_key, &status));
            }
            if !wants_task {
                if let Some(handle) = pipeline_tasks.remove(&room.room_id) {
                    handle.abort();
                }
                continue;
            }
            if sessions.is_empty() || pipeline_tasks.contains_key(&room.room_id) {
                continue;
            }
            let session = assignments
                .get(&room.room_id)
                .and_then(|uid| sessions.get(uid))
                .cloned()
                .or_else(|| sessions.values().next().cloned());
            let Some(session) = session else {
                continue;
            };
            let weak = Arc::downgrade(&this);
            let state_dir = self.state_dir.clone();
            let room_id = room.room_id;
            let handle = tokio::spawn(pipeline_room_loop(weak, state_dir, session, room_id));
            pipeline_tasks.insert(room_id, handle);
        }
    }

    /// 测试 ASR 接口/本地模型是否可用。请求里的非空字段覆盖已保存配置，方便先测再存。
    pub async fn test_asr_endpoint(&self, request: PipelineAsrTestRequest) -> PipelineTestOutcome {
        let saved = self.settings().pipeline.audio_subtitle;
        let provider = non_empty(&request.provider)
            .map(str::to_string)
            .unwrap_or_else(|| saved.provider.clone());
        let base_url = non_empty(&request.base_url)
            .map(str::to_string)
            .unwrap_or_else(|| saved.base_url.trim().to_string());
        let model = non_empty(&request.model)
            .map(str::to_string)
            .unwrap_or_else(|| saved.model.trim().to_string());
        let local_model_dir = non_empty(&request.local_model_dir)
            .map(str::to_string)
            .unwrap_or_else(|| saved.local_model_dir.trim().to_string());
        let api_key = match non_empty(&request.api_key) {
            Some(key) => Secret::from_raw(key),
            None => saved.api_key.clone(),
        };
        let ffmpeg_path = non_empty(&request.ffmpeg_path)
            .map(str::to_string)
            .unwrap_or_else(|| saved.ffmpeg_path.trim().to_string());
        let ffmpeg_probe = ffmpeg_path.clone();
        let ffmpeg_check = tokio::task::spawn_blocking(move || detect_ffmpeg(&ffmpeg_probe)).await;
        let ffmpeg_ok = ffmpeg_check.unwrap_or(false);

        if provider == PROVIDER_LOCAL_SHERPA {
            if local_model_dir.is_empty() {
                return PipelineTestOutcome {
                    ok: false,
                    message: "尚未填写本地模型目录（local_model_dir）".to_string(),
                    latency_ms: 0,
                };
            }
            let mut cfg = saved.clone();
            cfg.provider = PROVIDER_LOCAL_SHERPA.to_string();
            cfg.local_model_dir = local_model_dir.clone();
            cfg.ffmpeg_path = ffmpeg_path.clone();
            let started = Instant::now();
            let result = load_local_model(self, &cfg, None).await;
            let latency_ms = started.elapsed().as_millis() as u64;
            return match result {
                Ok(local) => {
                    if !ffmpeg_ok {
                        PipelineTestOutcome {
                            ok: false,
                            message: format!(
                                "本地 ASR 模型可用（{}），但未找到可用的 ffmpeg（{ffmpeg_path}）：安装 ffmpeg 或在设置中填写 ffmpeg_path 后才能抓音频转写",
                                local.kind.as_str()
                            ),
                            latency_ms,
                        }
                    } else {
                        let mode = if local.is_nano {
                            "连续(Nano)"
                        } else if local.is_streaming() {
                            "流式"
                        } else {
                            "离线"
                        };
                        let hotword_note = if local_asr::x_asr::is_model_dir(&local.model_dir) {
                            format!("，自定义热词 {} 个", cfg.x_asr_hotwords.len())
                        } else {
                            String::new()
                        };
                        PipelineTestOutcome {
                            ok: true,
                            message: format!(
                                "本地 ASR 模型加载成功（{} · {mode}{hotword_note}，目录 {local_model_dir}）",
                                local.kind.as_str()
                            ),
                            latency_ms,
                        }
                    }
                }
                Err(AsrRunError::Skip(message)) | Err(AsrRunError::Retry(message)) => {
                    PipelineTestOutcome {
                        ok: false,
                        message,
                        latency_ms,
                    }
                }
            };
        }

        if base_url.is_empty() {
            return PipelineTestOutcome {
                ok: false,
                message: "尚未填写 ASR 接口地址（Base URL），例如 https://api.openai.com/v1"
                    .to_string(),
                latency_ms: 0,
            };
        }
        if model.is_empty() {
            return PipelineTestOutcome {
                ok: false,
                message: "尚未填写转写模型名称（model）".to_string(),
                latency_ms: 0,
            };
        }
        let endpoint = Endpoint::new(&base_url, &model).with_key(api_key);
        let client = match OpenAiModelClient::new(endpoint, probe_client_options()) {
            Ok(client) => client,
            Err(error) => {
                return PipelineTestOutcome {
                    ok: false,
                    message: format!("ASR 接口配置无效：{error}"),
                    latency_ms: 0,
                };
            }
        };
        let started = Instant::now();
        let probe = client.probe_asr_endpoint().await;
        let latency_ms = started.elapsed().as_millis() as u64;
        match probe {
            Ok(status) => {
                if !ffmpeg_ok {
                    return PipelineTestOutcome {
                        ok: false,
                        message: format!(
                            "ASR 接口可达（HTTP {status}），但未找到可用的 ffmpeg（{ffmpeg_path}）：安装 ffmpeg 或在设置中填写 ffmpeg_path 后才能抓音频转写"
                        ),
                        latency_ms,
                    };
                }
                let note = if status == 404 {
                    "服务未提供 /models 接口（属正常情况）"
                } else {
                    "鉴权通过"
                };
                PipelineTestOutcome {
                    ok: true,
                    message: format!("ASR 接口连接成功（{note}，模型 {model}）"),
                    latency_ms,
                }
            }
            Err(error) => PipelineTestOutcome {
                ok: false,
                message: format!("ASR 接口连接失败：{error}"),
                latency_ms,
            },
        }
    }

    /// 测试 AI 对话接口连通性。请求里的非空字段覆盖已保存配置。
    pub async fn test_ai_endpoint(&self, request: PipelineAiTestRequest) -> PipelineTestOutcome {
        let saved = self.settings().pipeline.ai_analysis;
        let base_url = non_empty(&request.base_url)
            .map(str::to_string)
            .unwrap_or_else(|| saved.base_url.trim().to_string());
        let model = non_empty(&request.model)
            .map(str::to_string)
            .unwrap_or_else(|| saved.model.trim().to_string());
        let api_key = match non_empty(&request.api_key) {
            Some(key) => Secret::from_raw(key),
            None => saved.api_key.clone(),
        };
        if base_url.is_empty() {
            return PipelineTestOutcome {
                ok: false,
                message: "尚未填写 AI 接口地址（Base URL），例如 https://api.openai.com/v1"
                    .to_string(),
                latency_ms: 0,
            };
        }
        if model.is_empty() {
            return PipelineTestOutcome {
                ok: false,
                message: "尚未填写对话模型名称（model）".to_string(),
                latency_ms: 0,
            };
        }
        let endpoint = Endpoint::new(&base_url, &model).with_key(api_key);
        let client = match OpenAiModelClient::new(endpoint, probe_client_options()) {
            Ok(client) => client,
            Err(error) => {
                return PipelineTestOutcome {
                    ok: false,
                    message: format!("AI 接口配置无效：{error}"),
                    latency_ms: 0,
                };
            }
        };
        let probe = client.probe_chat_report().await;
        PipelineTestOutcome {
            ok: probe.ok,
            message: if probe.ok {
                format!("AI 对话接口连接成功：{}", probe.message)
            } else {
                format!("AI 对话接口连接失败：{}", probe.message)
            },
            latency_ms: probe.latency_ms,
        }
    }

    /// 用当前表单配置（未填字段沿用已保存值）拉取 AI 服务提供的对话模型列表。
    pub async fn fetch_ai_models(&self, request: PipelineAiModelsRequest) -> PipelineModelsOutcome {
        let saved = self.settings().pipeline.ai_analysis;
        let base_url = non_empty(&request.base_url)
            .map(str::to_string)
            .unwrap_or_else(|| saved.base_url.trim().to_string());
        let model = non_empty(&request.model)
            .map(str::to_string)
            .unwrap_or_else(|| saved.model.trim().to_string());
        let api_key = match non_empty(&request.api_key) {
            Some(key) => Secret::from_raw(key),
            None => saved.api_key.clone(),
        };
        if base_url.is_empty() {
            return PipelineModelsOutcome {
                ok: false,
                models: Vec::new(),
                message: "尚未填写 AI 接口地址（Base URL），例如 https://api.openai.com/v1"
                    .to_string(),
                latency_ms: 0,
            };
        }
        let endpoint = Endpoint::new(&base_url, &model).with_key(api_key);
        let client = match OpenAiModelClient::new(endpoint, probe_client_options()) {
            Ok(client) => client,
            Err(error) => {
                return PipelineModelsOutcome {
                    ok: false,
                    models: Vec::new(),
                    message: format!("AI 接口配置无效：{error}"),
                    latency_ms: 0,
                };
            }
        };
        let started = Instant::now();
        match client.fetch_models().await {
            Ok(models) => {
                let latency_ms = started.elapsed().as_millis() as u64;
                let message = if models.is_empty() {
                    "接口可达，但未返回可用的对话模型".to_string()
                } else {
                    format!("已拉取 {} 个可用模型", models.len())
                };
                PipelineModelsOutcome {
                    ok: true,
                    models,
                    message,
                    latency_ms,
                }
            }
            Err(error) => PipelineModelsOutcome {
                ok: false,
                models: Vec::new(),
                message: format!("拉取模型列表失败：{error}"),
                latency_ms: started.elapsed().as_millis() as u64,
            },
        }
    }

    /// 立即对某个房间当前已有的字幕与弹幕做一次 AI 解析。
    pub async fn analyze_room_now(&self, room_id: u64) -> Result<AnalyzeNowOutcome, RuntimeError> {
        let room = self
            .store
            .with(|store| store.managed_room(room_id))?
            .ok_or_else(|| RuntimeError::NotFound(format!("房间 {room_id} 不存在")))?;
        let settings = self.settings();
        let ai_on = room
            .ai_analysis_enabled
            .unwrap_or(settings.pipeline.ai_analysis.enabled);
        if !ai_on {
            return Ok(AnalyzeNowOutcome {
                ok: false,
                message: "这个房间未启用 AI 解析：请先在「节点与管线设置」打开全局开关，或在房间管线设置里单独开启"
                    .to_string(),
                report_summary: None,
            });
        }
        let config = settings.pipeline.ai_analysis.clone();
        if config.base_url.trim().is_empty() || config.model.trim().is_empty() {
            return Ok(AnalyzeNowOutcome {
                ok: false,
                message: "AI 解析已启用但尚未配置对话接口地址或模型，请先到「节点与管线设置」填写"
                    .to_string(),
                report_summary: None,
            });
        }

        let session = self.session_for_room_or_any(room_id);
        let mut live_start_ms = locked(&self.room_anchor).get(&room_id).copied();
        let mut streamer_uid = non_empty(&room.streamer_uid).map(str::to_string);
        let mut streamer_name = room.streamer_name.clone().unwrap_or_default();
        let mut title = room.title.clone().unwrap_or_default();
        if let Some(session) = session {
            if let Ok(Ok(Some(live))) =
                tokio::time::timeout(Duration::from_secs(8), fetch_live_room(&session, room_id))
                    .await
            {
                live_start_ms = Some(live.live_start_ms);
                if !live.streamer_uid.trim().is_empty() {
                    streamer_uid = Some(live.streamer_uid);
                }
                if !live.streamer_name.trim().is_empty() {
                    streamer_name = live.streamer_name;
                }
                if !live.title.trim().is_empty() {
                    title = live.title;
                }
            }
        }
        let (Some(live_start_ms), Some(streamer_uid)) = (live_start_ms, streamer_uid) else {
            return Ok(AnalyzeNowOutcome {
                ok: false,
                message: "暂时拿不到这场直播的开播时间与主播信息（房间可能未开播且没有登录账号），请等开播后再试"
                    .to_string(),
                report_summary: None,
            });
        };

        let now = now_ms();
        let subtitles: Vec<SubtitleSegment> = {
            let cache = locked(&self.room_subtitles);
            let cutoff = now - PIPELINE_SUBTITLE_WINDOW_MS;
            cache
                .get(&room_id)
                .map(|list| {
                    list.iter()
                        .filter(|segment| segment.end_ms >= cutoff)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };
        let (window_start_ms, window_end_ms) = analysis_window(&subtitles, now, live_start_ms);
        let danmaku: Vec<DanmakuContextItem> = {
            let buffer = self.danmaku_buffer(room_id);
            let guard = buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.window(window_start_ms, window_end_ms, usize::MAX)
        };
        if subtitles.is_empty() && danmaku.is_empty() {
            return Ok(AnalyzeNowOutcome {
                ok: false,
                message: "这个房间还没有可分析的字幕或弹幕，请等开播并录制一会儿后再试".to_string(),
                report_summary: None,
            });
        }

        let input = AnalysisInput {
            room_id: room_id.to_string(),
            streamer_uid,
            streamer_name,
            title,
            live_start_ms,
            window_start_ms,
            window_end_ms,
            subtitles,
            danmaku,
        };
        let _gate = self.analyze_gate.lock().await;
        let room_key = room_id.to_string();
        let mut status = self
            .store
            .with(|store| store.load_pipeline_status(&room_key))
            .ok()
            .flatten()
            .unwrap_or_else(|| RoomPipelineStatus::new(&room_key));
        status.reset_for_session_if_needed(live_start_ms);
        status.ai_analysis_active = true;
        status.stage = PipelineStageState::Analyzing;
        let _ = self
            .store
            .with(|store| store.save_pipeline_status(&room_key, &status));

        match summarize(&input, &config, status.chat_tokens_used).await {
            Ok(outcome) => {
                if let Err(error) = self
                    .store
                    .with(|store| store.enqueue_ai_analysis(&outcome.report))
                {
                    status.stage = PipelineStageState::Error;
                    status.last_error = Some(format!("分析报告入队失败：{error:#}"));
                    let _ = self
                        .store
                        .with(|store| store.save_pipeline_status(&room_key, &status));
                    return Ok(AnalyzeNowOutcome {
                        ok: false,
                        message: status.last_error.clone().unwrap_or_default(),
                        report_summary: None,
                    });
                }
                status.reports_produced = status.reports_produced.saturating_add(1);
                status.chat_tokens_used =
                    status.chat_tokens_used.saturating_add(outcome.tokens_used);
                // 水位记本次分析开始时刻：分析期间新到的内容留给下一轮。
                status.last_analysis_at_ms = Some(now);
                status.stage = PipelineStageState::Idle;
                status.last_error = None;
                let _ = self
                    .store
                    .with(|store| store.save_pipeline_status(&room_key, &status));
                info!(room = room_id, "已完成一次手动 AI 解析");
                Ok(AnalyzeNowOutcome {
                    ok: true,
                    message: "解析完成".to_string(),
                    report_summary: Some(outcome.report.summary),
                })
            }
            Err(error) => {
                status.stage = PipelineStageState::Error;
                status.last_error = Some(error.to_string());
                let _ = self
                    .store
                    .with(|store| store.save_pipeline_status(&room_key, &status));
                Ok(AnalyzeNowOutcome {
                    ok: false,
                    message: error.to_string(),
                    report_summary: None,
                })
            }
        }
    }

    /// 取某房间当前分配的账号会话；没有就用任意一个可用会话。
    fn session_for_room_or_any(&self, room_id: u64) -> Option<Session> {
        let inner = locked(&self.inner);
        inner
            .tasks
            .get(&room_id)
            .and_then(|slot| inner.sessions.get(&slot.uid))
            .map(|slot| slot.session.clone())
            .or_else(|| {
                inner
                    .sessions
                    .values()
                    .next()
                    .map(|slot| slot.session.clone())
            })
    }

    // -----------------------------------------------------------------
    // 状态与补传
    // -----------------------------------------------------------------

    pub fn status_view(&self) -> Result<StatusView> {
        let queue = self.store.with(|store| store.status())?;
        let rooms = self.rooms_view()?;
        let pipeline_rooms = self.store.with(|store| store.list_pipeline_statuses())?;
        Ok(StatusView {
            running: !self.is_shutting_down(),
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION"),
            uptime_secs: self.started_at.elapsed().as_secs(),
            state_dir: self.state_dir.display().to_string(),
            ffmpeg_available: self.ffmpeg_available.load(Ordering::Relaxed),
            hub: self.hub_status_view()?,
            queue,
            accounts_summary: self.accounts_view()?.summary(),
            rooms_summary: RoomsSummary::from_rooms(&rooms),
            pipeline_rooms,
        })
    }

    /// 立即补传一次，返回送达的批数。
    pub async fn flush_now(&self) -> Result<usize, RuntimeError> {
        match self.upload_once(true).await {
            Some(result) => result.map_err(RuntimeError::from),
            None => Err(RuntimeError::Invalid(
                "尚未配置可用的上传目标：请在设置里填写中心站地址与节点令牌".to_string(),
            )),
        }
    }

    /// 停掉所有房间任务与后台循环。
    pub fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::Relaxed) {
            return;
        }
        let _ = self.shutdown_tx.send(true);
        let rooms: Vec<u64> = {
            let mut inner = locked(&self.inner);
            let rooms = inner.tasks.keys().copied().collect::<Vec<_>>();
            for room in &rooms {
                if let Some(handle) = take_task(&mut inner, *room) {
                    handle.abort();
                }
            }
            rooms
        };
        for room in rooms {
            let _ = self
                .store
                .with(|store| capture::save_status(store, room, Phase::Stopped, None));
        }
        for (_, handle) in locked(&self.pipeline_tasks).drain() {
            handle.abort();
        }
        for handle in locked(&self.background).drain(..) {
            handle.abort();
        }
        info!("已停止全部录制任务与后台循环");
    }

    // -----------------------------------------------------------------
    // 调度
    // -----------------------------------------------------------------

    /// 把启用的房间分给可用账号：能分的立刻起任务，分不到的留在等待队列。
    ///
    /// 可以随时调用，重复调用没有副作用：已经有任务的房间不会被再分一次。
    fn rebalance(&self) {
        let Some(this) = self.handle() else {
            return;
        };
        let enabled: Vec<u64> = match self.store.with(|store| store.managed_rooms()) {
            Ok(rooms) => rooms
                .into_iter()
                .filter(|room| room.enabled)
                .map(|room| room.room_id)
                .collect(),
            Err(error) => {
                warn!("读取房间列表失败，无法调度：{error:#}");
                return;
            }
        };
        let enabled_set: HashSet<u64> = enabled.iter().copied().collect();
        let now = Instant::now();
        let mut launches = Vec::new();
        let mut newly_waiting = Vec::new();
        {
            let mut inner = locked(&self.inner);
            for room_id in enabled {
                if inner.tasks.contains_key(&room_id) {
                    inner.waiting.remove(&room_id);
                    continue;
                }
                // 启动即失败、还在退避期里的房间先不动。
                if inner.retry_at.get(&room_id).is_some_and(|at| *at > now) {
                    continue;
                }
                match inner.plan.assign(room_id) {
                    Some(uid) => {
                        let Some(slot) = inner.sessions.get(&uid) else {
                            inner.plan.unassign(room_id);
                            continue;
                        };
                        let (epoch, session) = (slot.epoch, slot.session.clone());
                        inner.tasks.insert(
                            room_id,
                            TaskSlot {
                                uid,
                                epoch,
                                spawned_at: now,
                                handle: None,
                            },
                        );
                        inner.waiting.remove(&room_id);
                        launches.push((room_id, uid, epoch, session));
                    }
                    None => {
                        if inner.waiting.insert(room_id) {
                            newly_waiting.push(room_id);
                        }
                    }
                }
            }
            // 被删掉、停用的房间不再占着「等待中」的名额。
            inner.waiting.retain(|room| enabled_set.contains(room));
        }
        for (room_id, uid, epoch, session) in launches {
            self.launch_room(&this, room_id, uid, epoch, session);
        }
        if !newly_waiting.is_empty() {
            newly_waiting.sort_unstable();
            info!("房间 {newly_waiting:?} 暂无可用账号，已进入等待队列；登录账号后会自动开录");
        }
        self.sync_pipeline_tasks();
    }

    /// 起一个房间的录制任务。
    fn launch_room(&self, this: &Arc<Self>, room_id: u64, uid: u64, epoch: u64, session: Session) {
        let weak = Arc::downgrade(this);
        let state = self.state_dir.clone();
        let recent = self.danmaku_buffer(room_id);
        let handle = tokio::spawn(async move {
            let result = room_loop_with_recent(state, session, room_id, recent).await;
            // 运行时已经没了就没什么可上报的。
            let Some(runtime) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(exit) => {
                    let _ = runtime.exit_tx.send(RoomExitEvent { uid, epoch, exit });
                }
                Err(error) => runtime.room_task_failed(room_id, uid, epoch, &error),
            }
        });
        let mut inner = locked(&self.inner);
        // 任务可能已经结束并被清理；只有仍是这一代时才记下句柄。
        if let Some(slot) = inner.tasks.get_mut(&room_id) {
            if slot.uid == uid && slot.epoch == epoch {
                slot.handle = Some(handle);
            }
        }
    }

    /// 房间任务以错误退出：解绑，按指数退避延迟重排。
    fn room_task_failed(&self, room_id: u64, uid: u64, epoch: u64, error: &anyhow::Error) {
        let delay = {
            let mut inner = locked(&self.inner);
            let Some(slot) = inner.tasks.get(&room_id) else {
                return;
            };
            if slot.uid != uid || slot.epoch != epoch {
                return;
            }
            // 跑了一阵才挂的不算「一启动就失败」，计数从头来。
            let stable = slot.spawned_at.elapsed() >= STABLE_RUN;
            if let Some(handle) = take_task(&mut inner, room_id) {
                handle.abort();
            }
            let failures = if stable {
                1
            } else {
                inner
                    .failures
                    .get(&room_id)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1)
            };
            inner.failures.insert(room_id, failures);
            let delay = reconnect_delay(failures.saturating_sub(1));
            inner.retry_at.insert(room_id, Instant::now() + delay);
            delay
        };
        let _ = self.store.with(|store| {
            capture::save_status(
                store,
                room_id,
                Phase::Retrying,
                Some(format!(
                    "任务异常退出：{}；{} 秒后重试",
                    format_args!("{error:#}"),
                    delay.as_secs()
                )),
            )
        });
        warn!(
            "Room {room_id}: 任务异常退出：{error:#}；{} 秒后重新调度",
            delay.as_secs()
        );
        self.rebalance();
    }

    /// 房间任务的退出事件：账号出问题时把该账号名下的房间迁给别的账号。
    fn handle_room_exit(&self, event: RoomExitEvent) {
        let RoomExitEvent { uid, epoch, exit } = event;
        match exit {
            RoomExit::AccountFailure(failure) => {
                let retry = failure.cooldown();
                let orphans = {
                    let mut inner = locked(&self.inner);
                    // 这个账号已经重新登录过：旧会话的失败不代表新会话。
                    if inner.sessions.get(&uid).map(|slot| slot.epoch) != Some(epoch) {
                        return;
                    }
                    let orphans = inner
                        .plan
                        .mark_unhealthy(uid, format!("{failure:?}"), retry);
                    // 登录态真失效了：这个会话不能再用了。风控则留着，冷却后还能用。
                    if retry.is_none() {
                        inner.sessions.remove(&uid);
                        inner.plan.remove_account(uid);
                    }
                    let stale: Vec<u64> = inner
                        .tasks
                        .iter()
                        .filter(|(_, slot)| slot.uid == uid && slot.epoch == epoch)
                        .map(|(room, _)| *room)
                        .collect();
                    for room in stale {
                        if let Some(handle) = take_task(&mut inner, room) {
                            handle.abort();
                        }
                        inner.failures.remove(&room);
                        inner.retry_at.remove(&room);
                    }
                    orphans
                };
                let cooldown_until_ms = retry.map(|after| now_ms() + after.as_millis() as i64);
                let status = if retry.is_some() {
                    warn!(
                        "账号 {uid} 被 B 站临时风控，冷却 {} 秒后恢复；房间 {orphans:?} 迁给其它账号",
                        retry.map_or(0, |after| after.as_secs())
                    );
                    AccountStatus::Cooling
                } else {
                    warn!("账号 {uid} 登录态失效，需要重新登录；房间 {orphans:?} 迁给其它账号");
                    AccountStatus::Dead
                };
                let _ = self.store.with(|store| {
                    store.update_account_health(
                        uid,
                        status,
                        Some(&format!("{failure:?}")),
                        cooldown_until_ms,
                        None,
                    )
                });
            }
        }
        self.rebalance();
    }

    /// 停掉一个房间的任务并清掉它的退避状态。任务不在的话什么都不做。
    fn stop_room_task(&self, room_id: u64) {
        let handle = {
            let mut inner = locked(&self.inner);
            inner.failures.remove(&room_id);
            inner.retry_at.remove(&room_id);
            inner.waiting.remove(&room_id);
            take_task(&mut inner, room_id)
        };
        if let Some(handle) = handle {
            handle.abort();
        }
    }

    /// 冷却到期的账号恢复为健康，等待中的房间随即可以分过去。
    fn recover_cooled_accounts(&self) {
        let recovered: Vec<u64> = {
            let mut inner = locked(&self.inner);
            let mut recovered = Vec::new();
            for (uid, health) in inner.plan.health_snapshot() {
                if let Health::Cooling { until, .. } = health {
                    if until <= Instant::now() {
                        inner.plan.mark_healthy(uid);
                        recovered.push(uid);
                    }
                }
            }
            recovered
        };
        for uid in recovered {
            info!("账号 {uid} 冷却结束，恢复可用");
            let _ = self.store.with(|store| {
                store.update_account_health(uid, AccountStatus::Healthy, None, None, None)
            });
        }
    }

    /// 没校验通过的账号（多半是网络原因）隔一阵重试一次。
    async fn retry_unverified_accounts(&self) {
        let now = Instant::now();
        let Ok(accounts) = self.store.with(|store| store.managed_accounts()) else {
            return;
        };
        for account in accounts {
            if account.status != AccountStatus::Unverified {
                continue;
            }
            if locked(&self.retry_verify)
                .get(&account.uid)
                .is_some_and(|at| *at > now)
            {
                continue;
            }
            if self.is_shutting_down() {
                return;
            }
            let _ = self.verify(&account).await;
        }
    }
}

/// 从调度状态里摘掉一个房间的任务，返回它的句柄（刚起的一瞬间可能还没记下来）。
fn take_task(inner: &mut Inner, room_id: u64) -> Option<JoinHandle<()>> {
    inner.plan.unassign(room_id);
    inner.tasks.remove(&room_id).and_then(|slot| slot.handle)
}

/// 任意一个已校验的会话（用来探测房间信息）。
fn any_session(inner: &Mutex<Inner>) -> Option<Session> {
    locked(inner)
        .sessions
        .values()
        .next()
        .map(|slot| slot.session.clone())
}

/// 房间 → 负责它的账号。
fn assigned_uids(inner: &Mutex<Inner>) -> HashMap<u64, u64> {
    locked(inner)
        .tasks
        .iter()
        .map(|(room, slot)| (*room, slot.uid))
        .collect()
}

/// 某个账号当前负责的房间（升序）。
fn assigned_rooms_of(inner: &Mutex<Inner>, uid: u64) -> Vec<u64> {
    let mut rooms = locked(inner).plan.rooms_of(uid).to_vec();
    rooms.sort_unstable();
    rooms
}

/// socket 端点在设置里存的样子：纯路径，不带 `unix:` 前缀。
fn socket_path_text(endpoint: &HubEndpoint) -> String {
    endpoint.describe().trim_start_matches("unix:").to_string()
}

impl Drop for RecorderRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// 视图之间的换算
// ---------------------------------------------------------------------------

impl AccountView {
    fn from_row(row: ManagedAccount, assigned_rooms: Vec<u64>) -> Self {
        Self {
            uid: row.uid,
            username: row.username,
            status: row.status,
            status_reason: row.status_reason,
            cooldown_until_ms: row.cooldown_until_ms,
            assigned_rooms,
            cookie_file: row.cookie_file.display().to_string(),
            source: row.source,
            updated_at_ms: row.updated_at_ms,
        }
    }
}

impl AccountsView {
    fn summary(&self) -> AccountsSummary {
        let count = |status: AccountStatus| {
            self.accounts
                .iter()
                .filter(|account| account.status == status)
                .count()
        };
        let healthy = count(AccountStatus::Healthy);
        AccountsSummary {
            total: self.accounts.len(),
            healthy,
            cooling: count(AccountStatus::Cooling),
            dead: count(AccountStatus::Dead),
            capacity_total: healthy * self.capacity,
            capacity_used: self
                .accounts
                .iter()
                .map(|account| account.assigned_rooms.len())
                .sum(),
        }
    }
}

/// 把一行房间记录变成控制台里的样子。
///
/// 阶段这样判定：停用的显示 `paused`；有任务的显示采集任务上报的阶段
/// （还没上报时是 `pending`）；启用了但没任务的显示 `waiting_slot`。
fn room_view(
    row: ManagedRoom,
    assigned_uid: Option<u64>,
    statuses: &[serde_json::Value],
    pipeline: Option<RoomPipelineStatus>,
) -> Result<RoomView> {
    let room_key = serde_json::Value::String(row.room_id.to_string());
    let live = statuses.iter().find(|status| status["room_id"] == room_key);
    let (phase, assigned_uid, last_heartbeat_ms, last_error, next_retry_at_ms) = if !row.enabled {
        (phase::PAUSED, None, None, None, None)
    } else if let Some(uid) = assigned_uid {
        match live {
            Some(status) => (
                status["phase"].as_str().unwrap_or(phase::PENDING),
                Some(uid),
                status["last_heartbeat_ms"].as_i64(),
                status["last_error"].as_str(),
                status["next_retry_at_ms"].as_i64(),
            ),
            None => (phase::PENDING, Some(uid), None, None, None),
        }
    } else {
        (phase::WAITING_SLOT, None, None, None, None)
    };
    Ok(RoomView {
        room_id: row.room_id,
        source: row.source,
        enabled: row.enabled,
        remark: row.remark,
        streamer_uid: row.streamer_uid,
        streamer_name: row.streamer_name,
        title: row.title,
        avatar_url: row.avatar_url,
        cover_url: row.cover_url,
        // 控制台只展示「有没有公会」，不区分「不知道」和「没有」。
        guild: row.guild.flatten(),
        assigned_uid,
        phase: phase.to_string(),
        last_heartbeat_ms,
        last_error: last_error.map(str::to_string),
        next_retry_at_ms,
        audio_subtitle_enabled: row.audio_subtitle_enabled,
        ai_analysis_enabled: row.ai_analysis_enabled,
        pipeline,
        created_at_ms: row.created_at_ms,
    })
}

impl RoomsSummary {
    fn from_rooms(rooms: &[RoomView]) -> Self {
        let count = |name: &str| rooms.iter().filter(|room| room.phase == name).count();
        Self {
            total: rooms.len(),
            enabled: rooms.iter().filter(|room| room.enabled).count(),
            connected: count("connected"),
            waiting_for_live: count("waiting_for_live"),
            retrying: count("retrying"),
            waiting_slot: count(phase::WAITING_SLOT),
            paused: count(phase::PAUSED),
        }
    }
}

/// 房间元信息：添加房间时从 B 站取回的展示信息。
struct RoomMetadata {
    streamer_uid: Option<String>,
    streamer_name: Option<String>,
    title: Option<String>,
    avatar_url: Option<String>,
    cover_url: Option<String>,
    guild: Option<Option<String>>,
}

impl From<capture::Room> for RoomMetadata {
    fn from(room: capture::Room) -> Self {
        Self {
            streamer_uid: Some(room.streamer_uid),
            streamer_name: Some(room.streamer_name),
            title: Some(room.title),
            avatar_url: room.avatar_url,
            cover_url: room.cover_url,
            guild: room.guild,
        }
    }
}

/// 合并探测到的房间元信息：仅在探测返回非空值时更新对应字段，
/// 避免 B 站限频降级或部分字段缺失时覆盖库里已有的头像、昵称、封面或公会。
fn merge_room_metadata(room: &mut ManagedRoom, metadata: RoomMetadata) {
    let keep = |slot: &mut Option<String>, incoming: Option<String>| {
        if let Some(value) = incoming.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            *slot = Some(value);
        }
    };
    keep(&mut room.streamer_uid, metadata.streamer_uid);
    keep(&mut room.streamer_name, metadata.streamer_name);
    keep(&mut room.title, metadata.title);
    keep(&mut room.avatar_url, metadata.avatar_url);
    keep(&mut room.cover_url, metadata.cover_url);
    if let Some(guild) = metadata.guild {
        match guild
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(value) => room.guild = Some(Some(value)),
            None if room.guild.is_none() => room.guild = Some(None),
            None => {}
        }
    }
}

/// 三态可选字段：字段缺省 = 不动，`null` = 恢复默认，`true`/`false` = 单独指定。
///
/// serde 默认把 `null` 读成外层 `None`，和「字段没出现」分不开，所以要用这个。
fn double_option<'de, T, D>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// 备注之类的可选文本：空白串按「没填」处理。
fn normalize_optional(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 把一次「校验登录态」的失败归类成账号状态。
///
/// `Session::connect` 的错误是格式化后的文本，只能按内容判断：
///
/// - `-352`：临时风控，冷却后多半能恢复；
/// - nav 接口说没登录（`登录态无效`）或 `-101`：Cookie 真的失效了；
/// - 其它（超时、连不上、DNS 失败）：不知道，过一会儿再试。
pub fn classify_verify_error(message: &str) -> AccountStatus {
    if message.contains("-352") {
        AccountStatus::Cooling
    } else if message.contains("登录态无效") || message.contains("-101") {
        AccountStatus::Dead
    } else {
        AccountStatus::Unverified
    }
}

/// 把一个 Cookie 登记为待校验账号（uid 已知时用）。
///
/// 已有同 uid 的账号、或用户删过这个账号时不覆盖。
fn register_pending_account(
    store: &SharedStore,
    uid: u64,
    cookie_file: &Path,
    source: &str,
    username: String,
) -> Result<()> {
    if store
        .with(|store| store.tombstoned_accounts())?
        .contains(&uid)
    {
        return Ok(());
    }
    if store.with(|store| store.managed_account(uid))?.is_some() {
        return Ok(());
    }
    store.with(|store| {
        store.upsert_managed_account(&ManagedAccount {
            uid,
            username,
            cookie_file: cookie_file.to_path_buf(),
            source: source.to_string(),
            status: AccountStatus::Unverified,
            status_reason: None,
            cooldown_until_ms: None,
            updated_at_ms: now_ms(),
        })
    })
}

/// 把一段 Cookie 原文登记为受管账号。文件里没写 uid 的留给联网校验。
fn import_cookie_text(
    store: &SharedStore,
    raw: &str,
    cookie_file: &Path,
    source: &str,
    pending: &mut Vec<PendingImport>,
) -> Result<()> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("Cookie 文件为空：{}", cookie_file.display());
    }
    match bilibili::claimed_uid(raw) {
        Some(uid) => register_pending_account(store, uid, cookie_file, source, String::new()),
        None => {
            pending.push(PendingImport {
                raw: raw.to_string(),
                cookie_file: cookie_file.to_path_buf(),
                source: source.to_string(),
            });
            Ok(())
        }
    }
}

/// 读取一个 Cookie 文件并登记。路径按绝对路径保存，换工作目录也找得到。
fn import_cookie_file(
    store: &SharedStore,
    path: &Path,
    source: &str,
    pending: &mut Vec<PendingImport>,
) -> Result<()> {
    let path = std::path::absolute(path)?;
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("读取 Cookie 文件失败：{}", path.display()))?;
    import_cookie_text(store, &raw, &path, source, pending)
}

/// 环境变量 `LIVELOOM_BILI_COOKIE`：落成文件后登记，文件已存在时以文件为准。
fn import_env_cookie(
    store: &SharedStore,
    state_dir: &Path,
    raw: &str,
    pending: &mut Vec<PendingImport>,
) -> Result<()> {
    let raw = raw.trim();
    let path = match bilibili::claimed_uid(raw) {
        Some(uid) => state_dir.join("cookies").join(format!("uid-{uid}.txt")),
        None => state_dir.join("bili-cookie.txt"),
    };
    if path.exists() {
        // 已经落过盘了：以文件为准（可能是控制台里更新过的）。
        return import_cookie_file(store, &path, account_source::ENV, pending);
    }
    write_private_file(&path, raw)?;
    import_cookie_text(store, raw, &path, account_source::ENV, pending)
}

/// 状态目录里已有的 Cookie 文件：<state>/cookies/*.txt 与旧的 <state>/bili-cookie.txt。
fn discover_cookie_files(
    store: &SharedStore,
    state_dir: &Path,
    pending: &mut Vec<PendingImport>,
) -> Result<()> {
    let mut files = Vec::new();
    match fs::read_dir(state_dir.join("cookies")) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_cookie =
                    path.is_file() && path.extension().is_some_and(|extension| extension == "txt");
                if is_cookie {
                    files.push(path);
                }
            }
        }
        // 这个目录还没建出来不是错误。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let legacy = state_dir.join("bili-cookie.txt");
    if legacy.is_file() {
        files.push(legacy);
    }
    for path in files {
        match fs::read_to_string(&path) {
            Ok(raw) => {
                if let Err(error) =
                    import_cookie_text(store, &raw, &path, account_source::DISCOVERED, pending)
                {
                    warn!("忽略 Cookie 文件 {}：{error:#}", path.display());
                }
            }
            Err(error) => {
                warn!("读取 Cookie 文件失败 {}：{error}", path.display());
            }
        }
    }
    Ok(())
}

/// `--room` / `--config` 里的房间：已有的不动，没有的按本地房间添加。
fn upsert_local_room(store: &SharedStore, room_id: u64) -> Result<()> {
    if store.with(|store| store.managed_room(room_id))?.is_some() {
        return Ok(());
    }
    let now = now_ms();
    store.with(|store| {
        store.upsert_managed_room(&ManagedRoom {
            room_id,
            source: room_source::LOCAL.to_string(),
            enabled: true,
            remark: None,
            streamer_uid: None,
            streamer_name: None,
            title: None,
            avatar_url: None,
            cover_url: None,
            guild: None,
            audio_subtitle_enabled: None,
            ai_analysis_enabled: None,
            created_at_ms: now,
            updated_at_ms: now,
        })
    })
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    /// 在一个干净的状态目录里起运行时。`TempDir` 由调用方拿住，别提前删了。
    async fn start(dir: &Path, options: RuntimeOptions) -> Arc<RecorderRuntime> {
        RecorderRuntime::start(dir, options)
            .await
            .expect("runtime should start")
    }

    /// 在隔离的测试中心站运行。样本应包含至少 60 秒连续歌声，并含可转写的中文。
    #[tokio::test]
    #[ignore = "requires bundled audio assets, a local recording and an isolated Web node"]
    async fn live_song_and_subtitles_round_trip() -> Result<()> {
        use crate::pipeline::OutboxKind;
        let dir = tempfile::tempdir()?;
        let rt = start(dir.path(), RuntimeOptions::default()).await;
        let live = LiveRoomInfo {
            room_id: "224466".parse()?,
            streamer_uid: "224467".into(),
            streamer_name: "本地联调".into(),
            title: "歌曲时间轴".into(),
            live_start_ms: now_ms() - 600_000,
        };
        let root = crate::singing::bundled_models().context("missing model package")?;
        let config = rt.settings().pipeline.audio_subtitle;
        assert!(config.enabled && config.detect_songs);
        let model = load_local_model(&rt, &config, Some(&live.streamer_name))
            .await
            .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        let request = asr::PcmStreamRequest::new(
            std::env::var("LIVELOOM_TEST_SONG_AUDIO")?,
            root.parent()
                .unwrap()
                .join("ffmpeg/bin/ffmpeg.exe")
                .to_string_lossy(),
        );
        let mut stream = asr::start_pcm_channels(&request, true).await?;
        let start_ms = live.live_start_ms + 15000;
        let ced_dir = crate::singing::bundled_ced_dir(Some(&model.model_dir));
        let mut recognizer = model
            .start_stream(start_ms, Some(live.room_id), "zh", ced_dir.as_deref())
            .map_err(anyhow::Error::msg)?;
        let mut feed = start_song_feed(rt.store.clone(), live.clone(), root, start_ms);
        let mut segments = Vec::new();
        while let Some(samples) = stream.read_samples(4092, Duration::from_secs(15)).await? {
            for seg in recognizer.accept(&feed.accept(&samples)) {
                feed.subtitle(&seg);
                segments.push(SubtitleSegment::new(seg.start_ms, seg.end_ms, seg.text));
            }
        }
        for seg in recognizer.finish() {
            feed.subtitle(&seg);
            segments.push(SubtitleSegment::new(seg.start_ms, seg.end_ms, seg.text));
        }
        drop(feed);
        assert!(!segments.is_empty());
        let mut status = RoomPipelineStatus::new(live.room_id.to_string());
        enqueue_subtitle_segments(
            &rt,
            &live,
            &mut status,
            start_ms,
            start_ms + recognizer.audio_ms(),
            &segments,
        )
        .map_err(|err| anyhow::anyhow!("{err:?}"))?;
        let ai = rt.settings().pipeline.ai_analysis;
        assert!(!ai.enabled && ai.base_url.is_empty() && ai.model.is_empty());
        let body = tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                if let Some((_, json)) = rt
                    .store
                    .with(|s| s.next_batch_of_kind(OutboxKind::Song))
                    .unwrap()
                {
                    break json;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        rt.store.with(|s| s.release_inflight())?;
        let url = std::env::var("LIVELOOM_TEST_SONG_WEB")?;
        assert!(url.starts_with("http://127.0.0.1:"));
        let token = std::env::var("LIVELOOM_TEST_SONG_TOKEN")?;
        let uploader =
            Uploader::for_endpoint(HubEndpoint::server(&url)?, Secret::from_raw(&token))?;
        assert!(uploader.flush(&rt.store).await? >= 2);
        let client = reqwest::Client::new();
        let song: serde_json::Value = serde_json::from_str(&body)?;
        let replay = client
            .post(format!("{url}/api/v1/songs"))
            .bearer_auth(&token)
            .json(&song)
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        assert_eq!(replay["duplicate"], true);
        let id = replay["session_id"].as_str().unwrap();
        let detail = client
            .get(format!("{url}/api/v1/sessions/{id}"))
            .send()
            .await?
            .error_for_status()?
            .json::<serde_json::Value>()
            .await?;
        assert_eq!(detail["subtitle_batches"], 1);
        assert_eq!(detail["analysis_reports"], 0);
        assert_eq!(detail["songs"].as_array().unwrap().len(), 1);
        assert_eq!(detail["songs"][0]["start_ms"], song["start_ms"]);
        let first = song["start_ms"].as_i64().unwrap();
        let last = song["end_ms"].as_i64().unwrap();
        assert!(
            first >= start_ms && last <= start_ms + recognizer.audio_ms() && last - first >= 60_000
        );
        println!(
            "session={id} subtitles={} song={}..{} ms",
            segments.len(),
            first - start_ms,
            last - start_ms
        );
        Ok(())
    }

    /// 按浏览器发来的 JSON 构造房间补丁。
    fn patch(body: serde_json::Value) -> RoomPatch {
        serde_json::from_value(body).expect("room patch should deserialize")
    }

    /// 按浏览器发来的 JSON 构造设置补丁。
    fn settings_patch(body: serde_json::Value) -> SettingsPatch {
        serde_json::from_value(body).expect("settings patch should deserialize")
    }

    fn is_invalid<T>(result: Result<T, RuntimeError>) -> bool {
        matches!(result, Err(RuntimeError::Invalid(_)))
    }

    fn is_not_found<T>(result: Result<T, RuntimeError>) -> bool {
        matches!(result, Err(RuntimeError::NotFound(_)))
    }

    fn default_room(room_id: u64, enabled: bool, remark: Option<&str>) -> HubDefaultRoom {
        HubDefaultRoom {
            room_id,
            enabled,
            remark: remark.map(str::to_string),
        }
    }

    /// 房间号 → 视图。顺序与数据库无关，断言起来稳定。
    fn rooms_by_id(runtime: &RecorderRuntime) -> BTreeMap<u64, RoomView> {
        runtime
            .rooms_view()
            .expect("rooms view")
            .into_iter()
            .map(|room| (room.room_id, room))
            .collect()
    }

    #[test]
    fn verify_failures_are_classified_for_the_user() {
        // 风控：冷却后多半能恢复。
        assert_eq!(
            classify_verify_error("接口返回 -352：访问被风控"),
            AccountStatus::Cooling
        );
        // 登录态真失效了：要重新登录。
        assert_eq!(classify_verify_error("登录态无效"), AccountStatus::Dead);
        assert_eq!(
            classify_verify_error("code: -101, message: 账号未登录"),
            AccountStatus::Dead
        );
        // 网络问题：不知道，过一会儿再试。
        assert_eq!(classify_verify_error("请求超时"), AccountStatus::Unverified);
        assert_eq!(
            classify_verify_error("dns error"),
            AccountStatus::Unverified
        );
    }

    /// 先加房间、后登录账号：没有账号时房间进等待队列，而不是报错。
    #[tokio::test]
    async fn rooms_without_accounts_wait_for_a_slot() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        assert!(runtime.rooms_view().unwrap().is_empty());

        // 完整链接、缺协议的链接、纯房间号都认。
        let room = runtime
            .add_room(
                "https://live.bilibili.com/527206?live_from=area",
                Some("  测试房间 ".into()),
            )
            .await
            .unwrap();
        assert_eq!(room.room_id, 527206);
        assert_eq!(room.source, room_source::LOCAL);
        assert!(room.enabled);
        assert_eq!(room.remark.as_deref(), Some("测试房间"));
        // 没有账号可分配：进等待队列。
        assert_eq!(room.phase, phase::WAITING_SLOT);
        assert_eq!(room.assigned_uid, None);
        assert_eq!(room.audio_subtitle_enabled, None);
        assert_eq!(
            runtime
                .add_room("live.bilibili.com/7", None)
                .await
                .unwrap()
                .room_id,
            7
        );
        assert_eq!(runtime.add_room(" 9 ", None).await.unwrap().room_id, 9);

        // 重复添加与乱填的输入都会被拒绝。
        assert!(matches!(
            runtime.add_room("527206", None).await,
            Err(RuntimeError::Conflict(_))
        ));
        for bad in [
            "",
            "abc",
            "0",
            "https://example.com/1",
            "ftp://live.bilibili.com/1",
        ] {
            assert!(is_invalid(runtime.add_room(bad, None).await), "{bad:?}");
        }

        let status = runtime.status_view().unwrap();
        assert!(status.running);
        assert_eq!(status.rooms_summary.total, 3);
        assert_eq!(status.rooms_summary.enabled, 3);
        assert_eq!(status.rooms_summary.waiting_slot, 3);
        assert_eq!(status.accounts_summary.total, 0);
        assert_eq!(status.hub.mode, "none");
    }

    #[tokio::test]
    async fn rooms_can_be_paused_resumed_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        runtime.add_room("7", None).await.unwrap();

        let room = runtime
            .update_room(7, patch(json!({ "enabled": false, "remark": "   " })))
            .unwrap();
        assert!(!room.enabled);
        assert_eq!(room.phase, phase::PAUSED);
        assert_eq!(room.remark, None);
        // 停用的房间不算在等待队列里。
        let status = runtime.status_view().unwrap();
        assert_eq!(status.rooms_summary.paused, 1);
        assert_eq!(status.rooms_summary.waiting_slot, 0);

        // 三态开关：true/false 单独指定，null 跟回全局设置，省略不动。
        let room = runtime
            .update_room(
                7,
                patch(json!({ "audio_subtitle_enabled": true, "ai_analysis_enabled": false })),
            )
            .unwrap();
        assert_eq!(room.audio_subtitle_enabled, Some(true));
        assert_eq!(room.ai_analysis_enabled, Some(false));
        let room = runtime
            .update_room(7, patch(json!({ "remark": "夜班" })))
            .unwrap();
        assert_eq!(room.audio_subtitle_enabled, Some(true));
        assert_eq!(room.remark.as_deref(), Some("夜班"));
        let room = runtime
            .update_room(
                7,
                patch(json!({ "audio_subtitle_enabled": null, "ai_analysis_enabled": null })),
            )
            .unwrap();
        assert_eq!(room.audio_subtitle_enabled, None);
        assert_eq!(room.ai_analysis_enabled, None);

        let room = runtime
            .update_room(7, patch(json!({ "enabled": true })))
            .unwrap();
        assert!(room.enabled);
        assert_eq!(room.phase, phase::WAITING_SLOT);

        assert!(is_not_found(runtime.update_room(99, patch(json!({})))));
        assert!(is_not_found(runtime.remove_room(99)));
        runtime.remove_room(7).unwrap();
        assert!(is_not_found(runtime.room_view(7)));
        assert!(is_not_found(runtime.remove_room(7)));
        // 删掉之后还能再加回来。
        runtime.add_room("7", None).await.unwrap();
        assert_eq!(rooms_by_id(&runtime).len(), 1);
    }

    #[tokio::test]
    async fn settings_mask_secrets_and_keep_them_on_empty_updates() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        let view = runtime
            .update_settings(settings_patch(json!({
                "server_url": "https://hub.example.com/",
                "node_token": "lln_2f8a1c9e7b3d4451",
                "account_capacity": 3,
                "pipeline": {
                    "audio_subtitle": {
                        "api_key": "sk-live-1234567890abcdef",
                        "model": "  gpt-4o-mini  ",
                        "skip_silence": false
                    }
                }
            })))
            .await
            .unwrap();
        assert_eq!(view.server_url.as_deref(), Some("https://hub.example.com"));
        assert!(view.token_configured);
        assert_eq!(view.token_masked.as_deref(), Some("lln_****4451"));
        assert!(view.pipeline.audio_subtitle.api_key_configured);
        assert_eq!(view.pipeline.audio_subtitle.model, "gpt-4o-mini");
        assert!(!view.pipeline.audio_subtitle.skip_silence);
        assert_eq!(view.account_capacity, 3);

        // 浏览器能拿到的任何形态里都没有明文密钥。
        let mut exposed = serde_json::to_string(&view).unwrap();
        exposed.push_str(&serde_json::to_string(&runtime.settings_view()).unwrap());
        exposed.push_str(&serde_json::to_string(&runtime.hub_status_view().unwrap()).unwrap());
        exposed.push_str(&serde_json::to_string(&runtime.status_view().unwrap()).unwrap());
        assert!(!exposed.contains("2f8a1c9e7b3d4451"));
        assert!(!exposed.contains("sk-live"));
        // 数据库里存的才是明文：上传、调用模型时要用。
        let stored = runtime.store.with(|store| store.settings()).unwrap();
        assert_eq!(stored.node_token.expose(), Some("lln_2f8a1c9e7b3d4451"));
        assert_eq!(
            stored.pipeline.audio_subtitle.api_key.expose(),
            Some("sk-live-1234567890abcdef")
        );

        // 省略或留空都表示「保留原值」：前端回传打码值或空框不会把密钥冲掉。
        let view = runtime
            .update_settings(settings_patch(json!({
                "node_token": "",
                "account_capacity": 5,
                "pipeline": { "audio_subtitle": { "api_key": "   " } }
            })))
            .await
            .unwrap();
        assert!(view.token_configured);
        assert_eq!(view.token_masked.as_deref(), Some("lln_****4451"));
        assert_eq!(view.account_capacity, 5);
        assert!(view.pipeline.audio_subtitle.api_key_configured);

        // 明确要清除才清除。
        let view = runtime
            .update_settings(settings_patch(json!({
                "clear_node_token": true,
                "pipeline": { "audio_subtitle": { "clear_api_key": true } }
            })))
            .await
            .unwrap();
        assert!(!view.token_configured);
        assert_eq!(view.token_masked, None);
        assert!(!view.pipeline.audio_subtitle.api_key_configured);
        let stored = runtime.store.with(|store| store.settings()).unwrap();
        assert!(!stored.node_token.is_set());
        assert!(!stored.pipeline.audio_subtitle.api_key.is_set());
    }

    #[test]
    fn startup_retires_only_the_old_bundled_summary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = SharedStore::open(dir.path())?;
        let mut saved = store.with(|db| db.settings())?;
        saved.pipeline.audio_subtitle.detect_songs = true;
        let ai = &mut saved.pipeline.ai_analysis;
        ai.enabled = true;
        ai.base_url = "local://summary".into();
        ai.model = "retired".into();
        ai.analysis_interval_secs = 180;
        store.with(|db| db.save_settings(&saved))?;
        let (mut migrated, _) =
            RecorderRuntime::seed(&store, dir.path(), &RuntimeOptions::default())?;
        let ai = &migrated.pipeline.ai_analysis;
        assert!(!ai.enabled && ai.base_url.is_empty() && ai.model.is_empty());
        assert_eq!(ai.analysis_interval_secs, 180);
        assert_eq!(
            migrated.pipeline.audio_subtitle,
            saved.pipeline.audio_subtitle
        );
        assert_eq!(store.with(|db| db.settings())?, migrated);

        let api = &mut migrated.pipeline.ai_analysis;
        api.enabled = true;
        api.base_url = "https://example.com/v1".into();
        api.model = "user-selected".into();
        api.api_key = Secret::from_raw("example-key");
        store.with(|db| db.save_settings(&migrated))?;
        let (restored, _) = RecorderRuntime::seed(&store, dir.path(), &RuntimeOptions::default())?;
        assert_eq!(restored, migrated);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_settings_are_rejected_without_saving() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        let before = runtime.settings();
        let rejected = [
            json!({ "server_url": "ftp://hub.example.com" }),
            // 明文 HTTP 只许回环地址：节点令牌不能明文过网。
            json!({ "server_url": "http://hub.example.com" }),
            json!({ "server_url": "https://user:pass@hub.example.com" }),
            json!({ "server_url": "not a url" }),
            json!({ "node_token": "lln_x\ny" }),
            json!({ "account_capacity": 0 }),
            json!({ "sync_interval_secs": 0 }),
            json!({ "sync_interval_secs": 90_000 }),
            json!({ "pipeline": { "audio_subtitle": { "provider": "whatever" } } }),
            json!({ "pipeline": { "audio_subtitle": { "chunk_secs": 0 } } }),
            json!({ "pipeline": { "audio_subtitle": { "language": " " } } }),
            json!({ "pipeline": { "ai_analysis": {
                "enabled": true, "base_url": "local://summary", "model": "retired"
            } } }),
            // 启用却没填基地址 / 模型。
            json!({ "pipeline": { "audio_subtitle": { "enabled": true } } }),
            json!({ "pipeline": { "ai_analysis": {
                "enabled": true, "base_url": "https://api.example.com/v1"
            } } }),
            json!({ "pipeline": { "ai_analysis": {
                "enabled": true, "base_url": "https://api.example.com/v1", "model": "x",
                "max_chat_tokens_per_session": 1
            } } }),
        ];
        for body in rejected {
            match runtime.update_settings(settings_patch(body.clone())).await {
                Err(RuntimeError::Invalid(message)) => {
                    assert!(!message.trim().is_empty(), "{body}");
                }
                Err(other) => panic!("{body}: expected Invalid, got {other:?}"),
                Ok(_) => panic!("{body}: should have been rejected"),
            }
        }
        // 任何一次失败都没有动到已保存的设置。
        assert_eq!(runtime.settings(), before);
        assert_eq!(
            runtime.store.with(|store| store.settings()).unwrap(),
            before
        );

        // 合法的：关着的时候允许基地址空着，回环明文地址也行。
        runtime
            .update_settings(settings_patch(json!({
                "server_url": " http://127.0.0.1:9 ",
                "pipeline": {
                    "audio_subtitle": {
                        "enabled": true, "base_url": "http://127.0.0.1:9000/v1", "model": "whisper-1"
                    },
                    "ai_analysis": { "enabled": false, "model": "" }
                }
            })))
            .await
            .unwrap();
        assert_eq!(
            runtime.settings().server_url.as_deref(),
            Some("http://127.0.0.1:9")
        );
    }

    /// 启动参数只是「种子」：控制台里保存过的设置优先，只补空着的字段。
    #[tokio::test]
    async fn startup_seeds_only_fill_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(
            dir.path(),
            RuntimeOptions {
                server_url: Some("http://127.0.0.1:9".into()),
                node_token: Some("lln_seedtoken_0001".into()),
                rooms: vec![5, 6],
                account_capacity: Some(3),
                ..RuntimeOptions::default()
            },
        )
        .await;
        let settings = runtime.settings();
        assert_eq!(settings.server_url.as_deref(), Some("http://127.0.0.1:9"));
        assert_eq!(settings.node_token.expose(), Some("lln_seedtoken_0001"));
        assert_eq!(settings.account_capacity, 3);
        let rooms = rooms_by_id(&runtime);
        assert_eq!(rooms.keys().copied().collect::<Vec<_>>(), vec![5, 6]);
        assert!(rooms.values().all(|room| room.phase == phase::WAITING_SLOT));

        // 用户在控制台里改过的设置，下次启动不能被启动参数冲掉。
        runtime
            .update_settings(settings_patch(json!({ "account_capacity": 7 })))
            .await
            .unwrap();
        runtime
            .update_room(5, patch(json!({ "enabled": false })))
            .unwrap();
        drop(runtime);

        let runtime = start(
            dir.path(),
            RuntimeOptions {
                server_url: Some("http://127.0.0.1:19".into()),
                node_token: Some("lln_other_token".into()),
                rooms: vec![5, 6, 8],
                account_capacity: Some(9),
                ..RuntimeOptions::default()
            },
        )
        .await;
        let settings = runtime.settings();
        // `--account-capacity` 是显式覆盖；其它只补空位。
        assert_eq!(settings.account_capacity, 9);
        assert_eq!(settings.server_url.as_deref(), Some("http://127.0.0.1:9"));
        assert_eq!(settings.node_token.expose(), Some("lln_seedtoken_0001"));
        let rooms = rooms_by_id(&runtime);
        let enabled: Vec<(u64, bool)> =
            rooms.iter().map(|(id, room)| (*id, room.enabled)).collect();
        assert_eq!(enabled, vec![(5, false), (6, true), (8, true)]);
    }

    #[tokio::test]
    async fn hub_default_rooms_are_merged_and_stay_deleted_once_removed() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        // 用户自己加的房间：中心站后来也下发了同一个，不能动用户的设置。
        let mine = runtime.add_room("30", None).await.unwrap().room_id;
        runtime
            .update_room(mine, patch(json!({ "remark": "我的备注" })))
            .unwrap();

        let merged = runtime
            .apply_default_rooms(&[
                default_room(21, true, Some("主房间")),
                default_room(22, true, None),
                default_room(30, false, Some("中心站的备注")),
            ])
            .unwrap();
        assert_eq!(merged, 2);
        let rooms = rooms_by_id(&runtime);
        assert_eq!(rooms[&21].source, room_source::HUB);
        assert_eq!(rooms[&21].remark.as_deref(), Some("主房间"));
        assert_eq!(rooms[&21].phase, phase::WAITING_SLOT);
        assert_eq!(rooms[&22].remark, None);
        assert_eq!(rooms[&30].source, room_source::LOCAL);
        assert!(rooms[&30].enabled);
        assert_eq!(rooms[&30].remark.as_deref(), Some("我的备注"));

        // 再同步：中心站停用的房间跟着停用，备注也以中心站为准。
        runtime
            .apply_default_rooms(&[default_room(21, false, None), default_room(22, true, None)])
            .unwrap();
        let room = runtime.room_view(21).unwrap();
        assert_eq!(room.phase, phase::PAUSED);
        assert_eq!(room.remark, None);

        // 删掉中心站下发的房间：之后的同步不再把它加回来。
        runtime.remove_room(21).unwrap();
        runtime
            .apply_default_rooms(&[default_room(21, true, None), default_room(22, true, None)])
            .unwrap();
        assert!(runtime
            .store
            .with(|store| store.managed_room(21))
            .unwrap()
            .is_none());
        // 手动加回来之后，就按用户的意思留着。
        runtime.add_room("21", None).await.unwrap();
        runtime
            .apply_default_rooms(&[default_room(21, false, None)])
            .unwrap();
        let room = runtime.room_view(21).unwrap();
        assert!(room.enabled);
        assert_eq!(room.source, room_source::LOCAL);
    }

    #[tokio::test]
    async fn hub_operations_explain_what_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        let outcome = runtime.test_hub().await.unwrap();
        assert!(!outcome.ok);
        assert!(outcome.message.contains("尚未配置中心站地址"));
        let outcome = runtime.sync_default_rooms().await.unwrap();
        assert!(!outcome.ok);
        assert!(outcome.message.contains("尚未配置中心站地址"));
        assert!(is_invalid(runtime.flush_now().await));

        // 配了地址但没配令牌：拉不了默认房间。
        runtime
            .update_settings(settings_patch(
                json!({ "server_url": "http://127.0.0.1:9" }),
            ))
            .await
            .unwrap();
        let outcome = runtime.sync_default_rooms().await.unwrap();
        assert!(!outcome.ok);
        assert!(outcome.message.contains("节点令牌"));
        let view = runtime.hub_status_view().unwrap();
        assert_eq!(view.mode, "server");
        assert_eq!(view.server_url.as_deref(), Some("http://127.0.0.1:9"));
        assert_eq!(view.socket_path, None);
        assert!(!view.token_configured);
        assert_eq!(view.token_masked, None);
        assert_eq!(view.default_rooms_count, 0);
    }

    #[tokio::test]
    async fn cookie_accounts_are_validated_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        // 空的、缺字段的 Cookie 直接拒绝，不联网。
        let error = runtime.add_cookie_account("   ").await.unwrap_err();
        assert!(
            matches!(&error, RuntimeError::Invalid(message) if message.contains("不能为空")),
            "{error:?}"
        );
        let error = runtime
            .add_cookie_account("SESSDATA=abc")
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RuntimeError::Invalid(message) if message.contains("bili_jct")),
            "{error:?}"
        );
        let error = runtime
            .add_cookie_account("bili_jct=abc")
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RuntimeError::Invalid(message) if message.contains("SESSDATA")),
            "{error:?}"
        );
        assert!(runtime.accounts_view().unwrap().accounts.is_empty());
        assert!(is_not_found(runtime.remove_account(1)));
        assert!(matches!(
            runtime.recheck_account(1).await,
            Err(RuntimeError::NotFound(_))
        ));
        assert!(runtime.poll_qr_login("nope").is_none());
    }

    #[test]
    fn cookie_imports_register_known_accounts_and_queue_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let store = SharedStore::open(dir.path()).unwrap();
        let cookie_file = dir.path().join("cookies").join("a.txt");
        let mut pending = Vec::new();

        // 空文件是错误，但不会打断启动。
        assert!(import_cookie_text(
            &store,
            "  \n",
            &cookie_file,
            account_source::CONFIG,
            &mut pending
        )
        .is_err());
        assert!(pending.is_empty());

        // 带 DedeUserID 的：不用联网就能登记，状态是「待校验」。
        import_cookie_text(
            &store,
            "SESSDATA=abc%2Cdef; bili_jct=1234; DedeUserID=12345; DedeUserID__ckMd5=x",
            &cookie_file,
            account_source::CONFIG,
            &mut pending,
        )
        .unwrap();
        assert!(pending.is_empty());
        let account = store
            .with(|store| store.managed_account(12345))
            .unwrap()
            .expect("account is registered");
        assert_eq!(account.status, AccountStatus::Unverified);
        assert_eq!(account.source, account_source::CONFIG);
        assert_eq!(account.cookie_file, cookie_file);
        assert_eq!(account.username, "");

        // 没写 uid 的：留给联网校验。
        import_cookie_text(
            &store,
            "SESSDATA=abc; bili_jct=def",
            &cookie_file,
            account_source::DISCOVERED,
            &mut pending,
        )
        .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].cookie_file, cookie_file);
        assert_eq!(pending[0].source, account_source::DISCOVERED);

        // 已登记的账号不会被换个来源再登记一遍。
        import_cookie_text(
            &store,
            "SESSDATA=zzz; bili_jct=yyy; DedeUserID=12345",
            &cookie_file,
            account_source::DISCOVERED,
            &mut pending,
        )
        .unwrap();
        let account = store
            .with(|store| store.managed_account(12345))
            .unwrap()
            .unwrap();
        assert_eq!(account.source, account_source::CONFIG);

        // 用户删过的账号不再自动加回来。
        store
            .with(|store| {
                store.delete_managed_account(12345)?;
                store.tombstone_account(12345)
            })
            .unwrap();
        import_cookie_text(
            &store,
            "SESSDATA=abc; bili_jct=def; DedeUserID=12345",
            &cookie_file,
            account_source::CONFIG,
            &mut pending,
        )
        .unwrap();
        assert!(store
            .with(|store| store.managed_account(12345))
            .unwrap()
            .is_none());
    }

    #[test]
    fn existing_cookie_files_in_the_state_directory_are_discovered() {
        let dir = tempfile::tempdir().unwrap();
        let store = SharedStore::open(dir.path()).unwrap();
        fs::create_dir_all(dir.path().join("cookies")).unwrap();
        fs::write(
            dir.path().join("cookies").join("uid-1.txt"),
            "SESSDATA=a; bili_jct=b; DedeUserID=1",
        )
        .unwrap();
        // 不是 Cookie 的文件不碰。
        fs::write(dir.path().join("cookies").join("notes.md"), "not a cookie").unwrap();
        fs::write(
            dir.path().join("cookies").join("old.txt"),
            "SESSDATA=a; bili_jct=b",
        )
        .unwrap();
        // 旧版 `login --out` 留下的文件。
        fs::write(
            dir.path().join("bili-cookie.txt"),
            "SESSDATA=c; bili_jct=d; DedeUserID=2",
        )
        .unwrap();

        let mut pending = Vec::new();
        discover_cookie_files(&store, dir.path(), &mut pending).unwrap();
        // 只有没写 uid 的那个要联网校验。
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].cookie_file,
            dir.path().join("cookies").join("old.txt")
        );
        for uid in [1, 2] {
            let account = store
                .with(|store| store.managed_account(uid))
                .unwrap()
                .unwrap();
            assert_eq!(account.status, AccountStatus::Unverified);
            assert_eq!(account.source, account_source::DISCOVERED);
        }
    }

    /// AI 分析按配置间隔聚合触发：不会因为每 60 秒产出一批字幕就分析一次。
    #[test]
    fn ai_analysis_runs_on_the_configured_interval_not_on_every_chunk() {
        let mut status = RoomPipelineStatus::new("42");
        let live_start_ms = 1_800_000_000_000i64;
        let interval_ms = 300_000i64;
        // 刚开播（还没有任何分析）：未满 5 分钟不触发，即使已持续产出字幕。
        status.last_analysis_at_ms = None;
        assert!(!ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 59_000,
            interval_ms
        ));
        assert!(!ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 299_999,
            interval_ms
        ));
        assert!(ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 300_000,
            interval_ms
        ));
        // 上一轮完成后水位落在窗口截止：下一轮同样要等满间隔。
        // 4 小时直播最多约 48 次调用，而不是按分片 240 次 / 按字幕条数千次。
        status.last_analysis_at_ms = Some(live_start_ms + 300_000);
        assert!(!ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 360_000,
            interval_ms
        ));
        assert!(!ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 599_999,
            interval_ms
        ));
        assert!(ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 600_000,
            interval_ms
        ));
        // 调大间隔后按新间隔重新计算。
        assert!(!ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 600_000,
            600_000
        ));
        assert!(ai_analysis_due(
            &status,
            live_start_ms,
            live_start_ms + 900_000,
            600_000
        ));
    }

    /// 手动解析窗口覆盖到最后一条字幕之后的弹幕，一直到现在。
    #[test]
    fn analysis_window_covers_trailing_danmaku_up_to_now() {
        let live_start = 1_800_000_000_000i64;
        let now = live_start + 120_000;
        let subtitles = vec![
            SubtitleSegment::new(live_start + 10_000, live_start + 12_000, "第一句"),
            SubtitleSegment::new(live_start + 50_000, live_start + 52_000, "最后一句"),
        ];
        assert_eq!(
            analysis_window(&subtitles, now, live_start),
            (live_start + 10_000, now)
        );
        // 没有字幕：回退到最近 5 分钟。
        assert_eq!(analysis_window(&[], now, live_start), (live_start, now));
        let later = live_start + 600_000;
        assert_eq!(
            analysis_window(&[], later, live_start),
            (later - 300_000, later)
        );
        // 窗口不早于开播锚点。
        let early = live_start + 100_000;
        assert_eq!(analysis_window(&[], early, live_start), (live_start, early));
    }

    /// 按弹幕条数触发：达到阈值即触发；0 表示关闭条数触发、只走时间间隔。
    #[test]
    fn ai_analysis_triggers_when_danmaku_count_reaches_threshold() {
        assert!(!ai_analysis_by_count(0, 100));
        assert!(!ai_analysis_by_count(99, 100));
        assert!(ai_analysis_by_count(100, 100));
        assert!(ai_analysis_by_count(105, 100));
        // 阈值 1：第一条弹幕就触发。
        assert!(ai_analysis_by_count(1, 1));
        // 0 关闭条数触发：哪怕新增上万条也只看时间间隔。
        assert!(!ai_analysis_by_count(10_000, 0));
    }

    // ------------------------------------------------------------------
    // 采集与分析解耦
    // ------------------------------------------------------------------

    fn fake_chunk(dir: &Path, start_ms: i64) -> CapturedChunk {
        let temp = TempAudioFile::new(dir, "mp3");
        fs::write(temp.path(), b"fake-audio").unwrap();
        let audio = asr::CapturedAudioChunk {
            path: temp.path().to_path_buf(),
            duration_ms: 60_000,
            speech_spans: Vec::new(),
            silent: false,
        };
        CapturedChunk::new(temp, audio, start_ms)
    }

    struct FakeCaptureSource {
        remaining: usize,
        produced: Arc<std::sync::atomic::AtomicUsize>,
        dir: PathBuf,
        base_ms: i64,
    }

    impl CaptureSource for FakeCaptureSource {
        fn next_chunk(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<CapturedChunk>, AsrRunError>> + Send + '_>>
        {
            Box::pin(async move {
                if self.remaining == 0 {
                    return Ok(None);
                }
                let index = self.produced.load(std::sync::atomic::Ordering::SeqCst);
                self.remaining -= 1;
                self.produced
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let chunk = fake_chunk(&self.dir, self.base_ms + index as i64 * 60_000);
                Ok(Some(chunk))
            })
        }
    }

    /// 分析侧被 ASR/AI 卡住（不消费队列）时，采集仍要连续产出分片；
    /// 队列满时丢最旧的分片，最新音频保留且时间轴不因排队/等待漂移。
    #[tokio::test]
    async fn capture_keeps_running_while_analysis_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let audio_dir = dir.path().join("audio-tmp");
        fs::create_dir_all(&audio_dir).unwrap();
        let base_ms = 1_800_000_000_000i64;
        let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let queue = CaptureQueue::new(2);
        let source = FakeCaptureSource {
            remaining: 5,
            produced: Arc::clone(&produced),
            dir: audio_dir.clone(),
            base_ms,
        };
        let worker = tokio::spawn(capture_worker_loop(source, Arc::clone(&queue)));

        // 分析侧完全不调用 recv（等价于正阻塞在慢 ASR/AI 请求上）：
        // 采集侧不被阻塞，5 个分片全部产出、队列保留最新 2 个。
        let produced_all = tokio::time::timeout(Duration::from_secs(1), async {
            while produced.load(Ordering::SeqCst) < 5 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(produced_all.is_ok(), "capture must not wait for analysis");
        tokio::time::timeout(Duration::from_secs(1), worker)
            .await
            .expect("worker should finish")
            .unwrap();
        assert_eq!(
            produced.load(Ordering::SeqCst),
            5,
            "采集在分析阻塞期间仍应产出全部分片"
        );
        assert_eq!(queue.dropped_chunks(), 3);
        // 被队列淘汰的旧分片临时文件已清理，只剩队列里两个。
        assert_eq!(fs::read_dir(&audio_dir).unwrap().count(), 2);

        // 模拟 ASR 等待一段时间后才回来消费：时间轴仍是采集时定下的值。
        tokio::time::sleep(Duration::from_millis(50)).await;
        let first = match queue.recv().await.expect("queued chunk") {
            CaptureEvent::Chunk(chunk) => chunk,
            CaptureEvent::Failed(_) => panic!("unexpected failure event"),
        };
        assert_eq!(first.start_ms, base_ms + 3 * 60_000);
        assert_eq!(first.end_ms, base_ms + 3 * 60_000 + 60_000);
        let second = match queue.recv().await.expect("queued chunk") {
            CaptureEvent::Chunk(chunk) => chunk,
            CaptureEvent::Failed(_) => panic!("unexpected failure event"),
        };
        assert_eq!(second.start_ms, base_ms + 4 * 60_000);
        assert_eq!(second.end_ms, base_ms + 4 * 60_000 + 60_000);
        // 队列关且消费完：recv 返回 None。
        assert!(queue.recv().await.is_none());
        drop(first);
        drop(second);
        assert_eq!(
            fs::read_dir(&audio_dir).unwrap().count(),
            0,
            "消费或丢弃后临时音频文件应全部清理"
        );
    }

    struct FailingCaptureSource {
        chunk: Option<CapturedChunk>,
    }

    impl CaptureSource for FailingCaptureSource {
        fn next_chunk(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<Option<CapturedChunk>, AsrRunError>> + Send + '_>>
        {
            Box::pin(async move {
                if let Some(chunk) = self.chunk.take() {
                    return Ok(Some(chunk));
                }
                Err(AsrRunError::Retry("stream ended".to_string()))
            })
        }
    }

    /// 采集先成功交付已抓好的分片再失败时，分析侧要先拿到该分片，再收到错误。
    #[tokio::test]
    async fn capture_failure_is_queued_after_already_captured_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let queue = CaptureQueue::new(4);
        let source = FailingCaptureSource {
            chunk: Some(fake_chunk(dir.path(), 1_800_000_000_000)),
        };
        capture_worker_loop(source, Arc::clone(&queue)).await;
        match queue.recv().await.expect("chunk delivered before failure") {
            CaptureEvent::Chunk(chunk) => assert_eq!(chunk.start_ms, 1_800_000_000_000),
            CaptureEvent::Failed(_) => panic!("chunk should arrive before failure"),
        }
        match queue.recv().await.expect("failure delivered") {
            CaptureEvent::Failed(AsrRunError::Retry(message)) => {
                assert_eq!(message, "stream ended")
            }
            other => panic!(
                "expected failure event, got {}",
                if matches!(other, CaptureEvent::Chunk(_)) {
                    "chunk"
                } else {
                    "skip"
                }
            ),
        }
        assert!(queue.recv().await.is_none());
    }

    /// 消费侧先阻塞等待，采集入队要唤醒它，而不是一直睡到删队。
    #[tokio::test]
    async fn capture_queue_wakes_a_waiting_consumer() {
        let dir = tempfile::tempdir().unwrap();
        let queue = CaptureQueue::new(1);
        let consumer = {
            let queue = Arc::clone(&queue);
            tokio::spawn(async move { queue.recv().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        queue.push_chunk(fake_chunk(dir.path(), 1_800_000_000_000));
        let received = tokio::time::timeout(Duration::from_secs(1), consumer)
            .await
            .expect("consumer should be woken")
            .unwrap()
            .expect("event");
        match received {
            CaptureEvent::Chunk(chunk) => assert_eq!(chunk.start_ms, 1_800_000_000_000),
            CaptureEvent::Failed(_) => panic!("expected chunk"),
        }
        queue.close();
    }

    #[test]
    fn local_asr_validation_does_not_require_remote_endpoint_fields() {
        let dir = tempfile::tempdir().unwrap();
        let ffmpeg_name = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        let ffmpeg = dir.path().join(ffmpeg_name);
        fs::write(&ffmpeg, b"fake").unwrap();
        let mut cfg = AudioSubtitleConfig {
            enabled: true,
            provider: PROVIDER_LOCAL_SHERPA.to_string(),
            base_url: String::new(),
            model: String::new(),
            local_model_dir: "D:/models/sherpa-onnx-zh".to_string(),
            ffmpeg_path: ffmpeg.to_string_lossy().to_string(),
            ..AudioSubtitleConfig::default()
        };
        assert!(validate_asr_config(&cfg).is_ok());

        cfg.local_model_dir.clear();
        match validate_asr_config(&cfg).unwrap_err() {
            AsrRunError::Skip(message) => assert!(message.contains("local_model_dir")),
            other => panic!("unexpected error: {other:?}"),
        }

        cfg.local_model_dir = "D:/models/sherpa-onnx-zh".to_string();
        cfg.ffmpeg_path = dir
            .path()
            .join("missing-ffmpeg")
            .to_string_lossy()
            .to_string();
        match validate_asr_config(&cfg).unwrap_err() {
            AsrRunError::Skip(message) => assert!(message.contains("ffmpeg")),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[tokio::test]
    async fn settings_accept_local_model_provider_and_expose_directory() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = start(dir.path(), RuntimeOptions::default()).await;
        runtime
            .update_settings(settings_patch(json!({
                "pipeline": {
                    "audio_subtitle": {
                        "enabled": true,
                        "provider": "local_sherpa",
                        "base_url": "",
                        "model": "",
                        "local_model_dir": "  D:/models/sherpa-onnx-zh  "
                    }
                }
            })))
            .await
            .unwrap();
        let view = runtime.settings_view();
        assert_eq!(view.pipeline.audio_subtitle.provider, "local_sherpa");
        assert_eq!(
            view.pipeline.audio_subtitle.local_model_dir,
            "D:/models/sherpa-onnx-zh"
        );
    }

    #[test]
    fn merge_room_metadata_preserves_existing_values_on_partial_refresh() {
        let mut room = ManagedRoom {
            room_id: 100,
            source: room_source::LOCAL.to_string(),
            enabled: true,
            remark: None,
            streamer_uid: Some("42".to_string()),
            streamer_name: Some("旧昵称".to_string()),
            title: Some("旧标题".to_string()),
            avatar_url: Some("https://i0.hdslb.com/old-avatar.jpg".to_string()),
            cover_url: Some("https://i0.hdslb.com/old-cover.jpg".to_string()),
            guild: Some(Some("旧公会".to_string())),
            audio_subtitle_enabled: None,
            ai_analysis_enabled: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        merge_room_metadata(
            &mut room,
            RoomMetadata {
                streamer_uid: None,
                streamer_name: Some("   ".to_string()),
                title: Some("新标题".to_string()),
                avatar_url: Some(String::new()),
                cover_url: None,
                guild: Some(None),
            },
        );
        assert_eq!(room.streamer_uid.as_deref(), Some("42"));
        assert_eq!(room.streamer_name.as_deref(), Some("旧昵称"));
        assert_eq!(room.title.as_deref(), Some("新标题"));
        assert_eq!(
            room.avatar_url.as_deref(),
            Some("https://i0.hdslb.com/old-avatar.jpg")
        );
        assert_eq!(
            room.cover_url.as_deref(),
            Some("https://i0.hdslb.com/old-cover.jpg")
        );
        assert_eq!(
            room.guild.as_ref().and_then(|g| g.as_deref()),
            Some("旧公会")
        );

        merge_room_metadata(
            &mut room,
            RoomMetadata {
                streamer_uid: Some("99".to_string()),
                streamer_name: Some("新昵称".to_string()),
                title: None,
                avatar_url: Some("https://i0.hdslb.com/new-avatar.jpg".to_string()),
                cover_url: Some("https://i0.hdslb.com/new-cover.jpg".to_string()),
                guild: Some(Some("新公会".to_string())),
            },
        );
        assert_eq!(room.streamer_uid.as_deref(), Some("99"));
        assert_eq!(room.streamer_name.as_deref(), Some("新昵称"));
        assert_eq!(room.title.as_deref(), Some("新标题"));
        assert_eq!(
            room.avatar_url.as_deref(),
            Some("https://i0.hdslb.com/new-avatar.jpg")
        );
        assert_eq!(
            room.cover_url.as_deref(),
            Some("https://i0.hdslb.com/new-cover.jpg")
        );
        assert_eq!(
            room.guild.as_ref().and_then(|g| g.as_deref()),
            Some("新公会")
        );
    }
}
