//! 命令行：子命令定义与各自的执行流程。
//!
//! 放在库里而不是 `main.rs` 里，是为了集成测试能直接构造、解析命令行，
//! 并复用 `load_cookie_text` 这些纯逻辑。`main.rs` 只剩一行调用。
//!
//! 不带子命令时执行 [`Action::Serve`]：双击可执行文件就能用——启动 Web
//! 控制台（Windows 下带系统托盘），账号、房间、中心站都可以在控制台里配。

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::Value;
use tracing::{info, warn};

use crate::capture::{Capture, Phase};
use crate::hub::HubEndpoint;
use crate::pipeline::Secret;
use crate::runtime::{room_loop, RecorderRuntime, RoomExit, RuntimeOptions};
use crate::scheduler;
use crate::store::{write_private_file, SharedStore, Store};
use crate::uploader::Uploader;
use crate::{bilibili, logs, web};

#[derive(Debug, Parser)]
#[command(about = "LiveLoom headless Bilibili text recorder")]
pub struct Cli {
    /// Directory for the local text archive, unresolved records and durable upload queue.
    #[arg(long, default_value = "recorder-data", global = true)]
    pub state: PathBuf,
    /// File containing a Bilibili cookie. Falls back to LIVELOOM_BILI_COOKIE.
    ///
    /// Recording requires a logged-in account: anonymous connections get degraded
    /// payloads (no uid, masked usernames, missing timestamps).
    #[arg(long, global = true)]
    pub bili_cookie_file: Option<PathBuf>,
    /// 要执行的命令。省略时等于 `serve`。
    #[command(subcommand)]
    pub action: Option<Action>,
}

#[derive(Debug, Subcommand)]
pub enum Action {
    /// 启动 Web 控制台并常驻录制（不带子命令时的默认命令）。
    Serve {
        /// 控制台监听地址。
        #[arg(long, default_value = "127.0.0.1", env = "LIVELOOM_HOST")]
        host: String,
        /// 控制台监听端口。
        #[arg(long, default_value_t = web::DEFAULT_PORT, env = "LIVELOOM_PORT")]
        port: u16,
        /// 启动后用默认浏览器打开控制台。
        #[arg(long)]
        open: bool,
        /// 启用系统托盘（仅 Windows，默认已启用）。
        #[arg(long, conflicts_with = "no_tray")]
        tray: bool,
        /// 禁用系统托盘（仅 Windows）。
        #[arg(long)]
        no_tray: bool,
        /// 控制台访问密码。设置后需要登录才能操作。
        #[arg(long, env = "LIVELOOM_CONSOLE_PASSWORD")]
        console_password: Option<String>,
        /// 中心站地址（HTTPS，或回环地址的 HTTP）。只在还没保存过时作为初始值。
        #[arg(long, env = "LIVELOOM_SERVER_URL")]
        server: Option<String>,
        /// 中心站 Unix socket 路径。只在还没保存过时作为初始值。
        #[arg(long, env = "LIVELOOM_INGEST_SOCKET")]
        socket: Option<PathBuf>,
        /// 要录制的房间号，可重复。只在还没保存过时作为初始房间。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        room: Vec<u64>,
        /// 多账号多房间配置文件（TOML），导入其中的账号与房间，不覆盖已有的。
        #[arg(long)]
        config: Option<PathBuf>,
        /// 单账号最多同时连几个房间。
        #[arg(long)]
        account_capacity: Option<usize>,
    },
    /// Log in a Bilibili account by scanning a QR code, saving the cookie to a file.
    Login {
        /// Where to write the cookie. Defaults to <state>/bili-cookie.txt.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Record one or more rooms until Ctrl+C.
    ///
    /// `--room` 可重复传多个房间；也可以用 `--config` 指定配置文件，
    /// 在其中声明多个账号与多个房间，由调度器分配。
    Capture {
        /// 要录制的房间号，可重复。
        #[arg(long, env = "LIVELOOM_RECORDER_ROOM", value_parser = clap::value_parser!(u64).range(1..))]
        room: Vec<u64>,
        /// 多账号多房间配置文件（TOML）。与 --room 互斥。
        #[arg(long, conflicts_with = "room")]
        config: Option<PathBuf>,
        /// 单账号最多同时连几个房间（仅 --config 生效，默认 3）
        #[arg(long)]
        account_capacity: Option<usize>,
        #[command(flatten)]
        upload: UploadTarget,
    },
    /// 从本地录播生成歌曲候选时间轴，输出 JSON。
    DetectSongs(crate::singing::Options),
    /// Replay raw Bilibili commands and connection evidence from a JSONL file.
    Replay {
        #[arg(long)]
        input: PathBuf,
    },
    /// Upload queued data with LIVELOOM_NODE_TOKEN. Successful batches stay in the local archive.
    Flush {
        #[command(flatten)]
        upload: UploadTarget,
    },
    /// Print capture and upload status as JSON.
    Status,
}

#[derive(Args, Debug)]
pub struct UploadTarget {
    /// HTTPS server or loopback HTTP server.
    #[arg(long, conflicts_with = "socket")]
    pub server: Option<String>,
    /// Unix socket exposed by the LiveLoom API in a shared Docker volume.
    #[arg(long)]
    pub socket: Option<PathBuf>,
}

impl UploadTarget {
    /// 把命令行里的上传目标变成上传器。
    ///
    /// 两样都没给返回 `Ok(None)`：不上传，只本地落盘。节点令牌取自
    /// `LIVELOOM_NODE_TOKEN`。
    pub fn uploader(&self) -> Result<Option<Uploader>> {
        let endpoint = match (&self.server, &self.socket) {
            (Some(server), _) => Some(HubEndpoint::server(server)?),
            (None, Some(socket)) => Some(socket_endpoint(socket.clone())?),
            (None, None) => return Ok(None),
        };
        let token = Secret::new(std::env::var("LIVELOOM_NODE_TOKEN").ok());
        Ok(Some(Uploader::for_endpoint(
            endpoint.context("unreachable: an endpoint was selected above")?,
            token,
        )?))
    }
}

#[cfg(unix)]
fn socket_endpoint(path: PathBuf) -> Result<HubEndpoint> {
    HubEndpoint::unix_socket(path)
}

#[cfg(not(unix))]
fn socket_endpoint(_path: PathBuf) -> Result<HubEndpoint> {
    bail!("--socket requires a Unix runtime")
}

pub fn lock_file(state: &Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join("capture.lock"))?)
}

pub fn writer_lock(state: &Path) -> Result<File> {
    fs::create_dir_all(state)?;
    let lock = lock_file(state)?;
    lock.try_lock()
        .context("another capture/replay process is using this state directory")?;
    Ok(lock)
}

/// 读取录制所需的 B 站凭据。
///
/// 只校验字段齐全；Cookie 是否真的有效由 `Session::connect` 用 nav 接口确认。
/// 未配置时直接报错退出——匿名录制的数据不满足跨节点去重的前提。
/// 读 Cookie 原文：优先用文件，其次环境变量。
pub fn load_cookie_text(cookie_file: Option<&Path>) -> Result<String> {
    let raw = match cookie_file {
        Some(path) => fs::read_to_string(path)
            .with_context(|| format!("读取 B 站 Cookie 文件失败：{}", path.display()))?,
        None => std::env::var("LIVELOOM_BILI_COOKIE").unwrap_or_default(),
    };
    let raw = raw.trim().to_string();
    ensure!(
        !raw.is_empty(),
        "录制需要 B 站账号：请设置 LIVELOOM_BILI_COOKIE，或用 --bili-cookie-file 指定 Cookie 文件"
    );
    Ok(raw)
}

/// 扫码登录：终端打印二维码，轮询到成功后把 Cookie 写到 `path`。
///
/// 同时把二维码存成 PNG（`<out 所在目录>/login-qr.png`）：终端里的二维码不方便
/// 用手机扫，打开图片更可靠。二维码内容是 B 站 TV 登录链接。
pub async fn login_and_save(path: PathBuf) -> Result<()> {
    let qr = danmaku_kit::bili::login::request_tv_qr(bilibili::USER_AGENT)
        .await
        .map_err(|error| anyhow!("{error}"))?;

    println!("用哔哩哔哩 App 扫描下面的二维码：\n");
    let png = path.with_file_name("login-qr.png");
    match save_qr_png(&qr.url, &png) {
        Ok(()) => println!("二维码图片：{}\n", png.display()),
        Err(error) => eprintln!("（二维码图片保存失败：{error}，请扫终端里的码）\n"),
    }
    print_qr(&qr.url)?;
    println!("\n链接：{}", qr.url);
    println!("等待扫码…（Ctrl+C 取消）\n");

    // 轮询直到成功或过期。B 站建议 2 秒一次，过期一般 180 秒。
    let deadline = std::time::Instant::now() + Duration::from_secs(180);
    // 只在状态变化时打印，避免每 2 秒刷屏。
    let mut last_status = String::new();
    loop {
        if std::time::Instant::now() > deadline {
            bail!("二维码已过期，请重新运行 login");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let polled = danmaku_kit::bili::login::poll_tv_qr(bilibili::USER_AGENT, &qr.auth_code)
            .await
            .map_err(|error| anyhow!("{error}"))?;

        use danmaku_kit::bili::login::QrPollResult;
        let success = match polled {
            QrPollResult::Pending { message } => {
                if message != last_status {
                    println!("{message}");
                    last_status = message;
                }
                continue;
            }
            QrPollResult::Scanned { message } => {
                if message != last_status {
                    println!("{message}");
                    last_status = message;
                }
                continue;
            }
            QrPollResult::Expired { .. } => bail!("二维码已过期，请重新运行 login"),
            QrPollResult::Success(success) => *success,
        };

        // 只写 cookie 本体：文件里不放 access_token，避免凭据扩散。
        write_private_file(&path, &success.cookie)?;
        println!("\n登录成功：uid={} 昵称={}", success.uid, success.username);
        println!("Cookie 已写入 {}", path.display());
        println!(
            "下一步：liveloom-recorder --state {} --bili-cookie-file {} capture --room <房间号>",
            path.parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| ".".into()),
            path.display()
        );
        return Ok(());
    }
}

/// 在终端渲染二维码。用半块字符让正方形模块在等宽字体里看起来正常。
fn print_qr(content: &str) -> Result<()> {
    use qrcode::QrCode;
    let code =
        QrCode::new(content.as_bytes()).map_err(|error| anyhow!("生成二维码失败：{error}"))?;
    let rendered = code
        .render::<char>()
        .quiet_zone(true)
        .module_dimensions(2, 1)
        .dark_color('█')
        .light_color(' ')
        .build();
    println!("{rendered}");
    Ok(())
}

/// 把二维码存成 PNG，留给手机扫码用。
fn save_qr_png(content: &str, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bilibili::qr_png(content, 8)?)
        .map_err(|error| anyhow!("保存二维码图片失败：{error}"))
}

pub fn read_status(store: &Store, state: &Path) -> Result<Value> {
    let lock = lock_file(state)?;
    let inactive = match lock.try_lock() {
        Ok(()) => true,
        Err(fs::TryLockError::WouldBlock) => false,
        Err(fs::TryLockError::Error(error)) => return Err(error.into()),
    };
    let mut status = store.status()?;
    // 没有采集进程在跑时，把所有房间标成 stopped：它们可能是上次异常退出
    // 留下的状态，前端不该显示成「还在录」。
    if inactive {
        if let Some(rooms) = status["rooms"].as_array_mut() {
            for room in rooms {
                room["phase"] =
                    serde_json::to_value(Phase::Stopped).unwrap_or_else(|_| "stopped".into());
                room["next_retry_at_ms"] = Value::Null;
            }
        }
    }
    Ok(status)
}

/// 执行解析好的命令行。
pub async fn run(cli: Cli) -> Result<()> {
    logs::init();
    let mut cli = cli;
    match cli.action.take() {
        None => serve(cli, ServeOverrides::default()).await,
        Some(Action::Serve {
            host,
            port,
            open,
            tray: _,
            no_tray,
            console_password,
            server,
            socket,
            room,
            config,
            account_capacity,
        }) => {
            let overrides = ServeOverrides {
                host,
                port,
                open,
                tray: !no_tray,
                console_password,
                server,
                socket,
                rooms: room,
                config,
                account_capacity,
            };
            serve(cli, overrides).await
        }
        Some(Action::DetectSongs(options)) => crate::singing::run(options),
        Some(action) => run_command(cli, action).await,
    }
}

/// `serve` 之外的一次性命令：跑完就退出。
async fn run_command(cli: Cli, action: Action) -> Result<()> {
    let store = Store::open(&cli.state)?;
    match action {
        Action::Status => println!("{}", read_status(&store, &cli.state)?),
        Action::Login { out } => {
            let path = out.unwrap_or_else(|| cli.state.join("bili-cookie.txt"));
            login_and_save(path).await?;
        }
        Action::Replay { input } => {
            let _lock = writer_lock(&cli.state)?;
            let mut capture = Capture::new(store);
            crate::capture::replay(&mut capture, &input)?;
            println!("{}", capture.store.status()?);
        }
        Action::Flush { upload } => {
            let shared = SharedStore::open(&cli.state)?;
            let uploaded = upload
                .uploader()?
                .context("flush requires --server or --socket")?
                .flush(&shared)
                .await?;
            println!("uploaded {uploaded} batches");
        }
        Action::Serve { .. } | Action::DetectSongs(_) => unreachable!("handled by `run`"),
        Action::Capture {
            room,
            config,
            account_capacity,
            upload,
        } => {
            let _lock = writer_lock(&cli.state)?;
            let cookie_file = cli.bili_cookie_file.clone();
            run_capture(
                &cli.state,
                cookie_file,
                room,
                config,
                account_capacity,
                upload,
            )
            .await?;
        }
    }
    Ok(())
}

/// `serve` 的全部可调项，由命令行 / 环境变量填好后交给 [`web::serve`]。
#[derive(Clone, Debug)]
pub struct ServeOverrides {
    pub host: String,
    pub port: u16,
    pub open: bool,
    pub tray: bool,
    pub console_password: Option<String>,
    pub server: Option<String>,
    pub socket: Option<PathBuf>,
    pub rooms: Vec<u64>,
    pub config: Option<PathBuf>,
    pub account_capacity: Option<usize>,
}

impl Default for ServeOverrides {
    fn default() -> Self {
        Self {
            host: web::DEFAULT_HOST.to_string(),
            port: web::DEFAULT_PORT,
            open: false,
            tray: true,
            console_password: None,
            server: None,
            socket: None,
            rooms: Vec::new(),
            config: None,
            account_capacity: None,
        }
    }
}

async fn serve(cli: Cli, overrides: ServeOverrides) -> Result<()> {
    let console_url = web::console_url(&overrides.host, overrides.port);
    // 控制台进程就是采集进程：同一时间只能有一个，否则两个进程会抢同一份队列。
    let _lock = writer_lock(&cli.state).with_context(|| {
        format!(
            "数据目录 {} 已被另一个 LiveLoom Recorder 进程占用。如果控制台已经在运行，请直接在浏览器打开 {console_url}；否则请先关闭那个进程",
            cli.state.display()
        )
    })?;
    info!(
        target: "liveloom_recorder::serve",
        "数据目录：{}",
        std::path::absolute(&cli.state)?.display()
    );
    let runtime = RecorderRuntime::start(
        &cli.state,
        RuntimeOptions {
            server_url: overrides.server.clone(),
            socket_path: overrides.socket.clone(),
            node_token: std::env::var("LIVELOOM_NODE_TOKEN").ok(),
            bili_cookie: std::env::var("LIVELOOM_BILI_COOKIE").ok(),
            bili_cookie_file: cli.bili_cookie_file.clone(),
            config: overrides.config.clone(),
            rooms: overrides.rooms.clone(),
            account_capacity: overrides.account_capacity,
            auto_update_checker: true,
            update_api_base: None,
        },
    )
    .await?;
    web::serve(
        runtime,
        web::ServeOptions {
            host: overrides.host,
            port: overrides.port,
            open: overrides.open,
            tray: overrides.tray,
            console_password: overrides.console_password,
        },
    )
    .await
}

/// `capture`：按配置起所有房间的录制任务 + 一个共享的上传任务，等 Ctrl+C。
async fn run_capture(
    state: &Path,
    cookie_file: Option<PathBuf>,
    rooms: Vec<u64>,
    config: Option<PathBuf>,
    account_capacity: Option<usize>,
    upload: UploadTarget,
) -> Result<()> {
    // 账号与房间清单：配置文件优先，否则用命令行单账号 + --room 列表。
    let (accounts, rooms, capacity) = match config {
        Some(path) => {
            let (accounts, rooms, file_capacity) = scheduler::load_config(&path)?;
            (accounts, rooms, account_capacity.unwrap_or(file_capacity))
        }
        None => {
            ensure!(
                !rooms.is_empty(),
                "至少需要一个 --room 或用 --config 指定配置"
            );
            // 单账号模式：Cookie 仍走原有来源（--bili-cookie-file / 环境变量）。
            let raw = load_cookie_text(cookie_file.as_deref())?;
            let tmp = state.join("bili-cookie.txt");
            write_private_file(&tmp, &raw)?;
            (
                vec![scheduler::Account {
                    uid: 0,
                    cookie_file: tmp,
                }],
                rooms,
                account_capacity.unwrap_or(scheduler::DEFAULT_ACCOUNT_CAPACITY),
            )
        }
    };

    // 逐个账号登录，拿到会话（含真实 uid 与 ws 鉴权所需 buvid）。
    let mut sessions = std::collections::HashMap::new();
    for account in &accounts {
        let raw = account.load_cookie()?;
        let mut credential =
            danmaku_kit::bili::credential::BiliCredential::from_cookie_str(raw.trim());
        credential.validate_for_send().map_err(|reason| {
            anyhow!(
                "Cookie 不完整（{}）：{reason}",
                account.cookie_file.display()
            )
        })?;
        danmaku_kit::bili::buvid::ensure_buvid(&mut credential);
        // 单个账号登录失败不终止整个进程：其余健康账号还能录。
        // 全部账号都失败时才报错（由后面的空会话检查兜底）。
        let login = match bilibili::Session::connect(credential).await {
            Ok(login) => login,
            Err(error) => {
                warn!(
                    "账号 {} 登录失败，跳过：{error:#}",
                    account.cookie_file.display()
                );
                continue;
            }
        };
        if login.uid != account.uid && account.uid != 0 {
            warn!(
                "警告：{} 实际登录 uid={}，与配置的 uid={} 不一致，以实际为准",
                account.cookie_file.display(),
                login.uid,
                account.uid
            );
        }
        // 用真实 uid 作键：同一份 Cookie 配了两次会合并成一个账号，
        // 必须显式报错而不是静默减少可用槽位。
        if sessions.contains_key(&login.uid) {
            anyhow::bail!(
                "账号 uid={} 重复登录：{} 与其它 Cookie 是同一个账号",
                login.uid,
                account.cookie_file.display()
            );
        }
        info!("已登录 B 站账号 uid={}，负责房间由调度器分配", login.uid);
        sessions.insert(login.uid, login);
    }

    ensure!(
        !sessions.is_empty(),
        "没有任何可用账号：所有 Cookie 都登录失败"
    );

    // 调度：房间尽量均摊到各账号。
    let account_list: Vec<scheduler::Account> = sessions
        .keys()
        .map(|uid| scheduler::Account {
            uid: *uid,
            cookie_file: PathBuf::new(),
        })
        .collect();
    let mut plan = scheduler::Scheduler::new(&account_list, capacity);
    let mut assignments: Vec<(u64, u64)> = Vec::new();
    // 容量不足的房间进等待队列，不丢弃：账号冷却结束或房间迁移腾出槽位后
    // 会重新分配（见下方的 migration 分支）。
    let mut waiting: Vec<u64> = Vec::new();
    for room in &rooms {
        match plan.assign(*room) {
            Some(uid) => assignments.push((*room, uid)),
            None => waiting.push(*room),
        }
    }
    if !waiting.is_empty() {
        warn!(
            "以下房间暂无可用账号，排队等待（{} 个账号 × 每号 {} 个连接 = {} 个槽位，共 {} 个房间）：{:?}",
            sessions.len(),
            capacity,
            sessions.len() * capacity,
            rooms.len(),
            waiting
        );
    }
    for account in sessions.keys() {
        let health = plan.health(*account);
        info!(
            "账号 {account} 负责房间 {:?}，状态 {}",
            plan.rooms_of(*account),
            match health {
                Some(scheduler::Health::Healthy) | None => "健康".to_string(),
                Some(scheduler::Health::Cooling { until, reason }) => format!(
                    "冷却中（{}s 后恢复，{reason}）",
                    until
                        .saturating_duration_since(std::time::Instant::now())
                        .as_secs()
                ),
                Some(scheduler::Health::Dead { reason }) => format!("已失效（{reason}）"),
            }
        );
    }

    if let Some(uploader) = upload.uploader()? {
        let upload_state = state.to_path_buf();
        tokio::spawn(async move {
            let upload_store = match SharedStore::open(&upload_state) {
                Ok(store) => store,
                Err(error) => {
                    warn!("upload: 打开本地队列失败：{error:#}");
                    return;
                }
            };
            loop {
                if let Err(e) = uploader.flush(&upload_store).await {
                    warn!("upload: {e}");
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
    }

    // 每个房间一个 task：失败互不影响。
    //
    // task 返回 `AccountFailure` 时把房间重新分配给还健康的账号——这正是
    // `Scheduler::mark_unhealthy` + `assign` 的用途。用一个 mpsc 收集退出信号，
    // 主循环据此决定是否重启该房间。
    let (exit_tx, mut exit_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, u64, RoomExit)>();

    /// 重新分配等待队列里的房间，返回仍然分不到槽位的那些。
    ///
    /// 每次账号失效/恢复都会调用：能分的立刻起 task，分不到的留到下次。
    fn rebalance(
        state: &Path,
        plan: &mut scheduler::Scheduler,
        sessions: &std::collections::HashMap<u64, bilibili::Session>,
        mut waiting: Vec<u64>,
        tasks: &mut Vec<tokio::task::JoinHandle<()>>,
        exit_tx: &tokio::sync::mpsc::UnboundedSender<(u64, u64, RoomExit)>,
    ) -> Vec<u64> {
        let mut still_waiting = Vec::new();
        waiting.sort_unstable();
        waiting.dedup();
        for room in waiting {
            match plan.assign(room) {
                Some(uid) => {
                    let Some(login) = sessions.get(&uid) else {
                        still_waiting.push(room);
                        continue;
                    };
                    info!("Room {room}: 分配到账号 {uid}");
                    tasks.push(spawn_room(state, login.clone(), room, uid, exit_tx.clone()));
                }
                None => still_waiting.push(room),
            }
        }
        still_waiting
    }

    // 启动一个房间（把 spawn 逻辑抽出来，迁移时复用）。
    fn spawn_room(
        state: &Path,
        login: bilibili::Session,
        room: u64,
        uid: u64,
        exit_tx: tokio::sync::mpsc::UnboundedSender<(u64, u64, RoomExit)>,
    ) -> tokio::task::JoinHandle<()> {
        let state = state.to_path_buf();
        tokio::spawn(async move {
            let exit = match room_loop(state, login, room).await {
                Ok(exit) => exit,
                Err(error) => {
                    warn!("Room {room}: 任务异常退出：{error:#}");
                    return;
                }
            };
            let _ = exit_tx.send((room, uid, exit));
        })
    }

    let mut tasks = Vec::new();
    for (room, uid) in assignments {
        let Some(login) = sessions.get(&uid) else {
            continue;
        };
        tasks.push(spawn_room(state, login.clone(), room, uid, exit_tx.clone()));
    }

    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal?,
        _ = async {
            // 监听房间任务退出：账号失效时把房间迁到别的账号并重启。
            while let Some((room, uid, exit)) = exit_rx.recv().await {
                match exit {
                    RoomExit::AccountFailure(failure) => {
                        let retry = failure.cooldown();
                        warn!(
                            "账号 {uid} 失败（{failure:?}，{}），开始迁移房间 {room}",
                            match retry {
                                Some(after) => format!("冷却 {}s 后恢复", after.as_secs()),
                                None => "需重新登录".into(),
                            }
                        );
                        let orphans = plan.mark_unhealthy(uid, format!("{failure:?}"), retry);
                        // 该账号名下所有房间一起进等待队列：逐个尝试重新分配，
                        // 没分到的留在这里等下一次腾出槽位。
                        waiting.extend(orphans);
                        // 顺手把冷却已到期的账号恢复回来。
                        waiting = rebalance(state, &mut plan, &sessions, waiting, &mut tasks, &exit_tx);
                    }
                }
            }
        } => {}
    }
    info!("收到停止信号，结束所有房间的采集");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_delays_grow_and_stay_within_bounds() {
        use crate::runtime::reconnect_delay;
        // 退避要单调增长、封顶，并带 ±20% 抖动打散多房间的同时重连。
        for attempt in 0..6u32 {
            let base = 5u64 * 2_u64.pow(attempt.min(4));
            let base = base.min(60) * 1000;
            let actual = reconnect_delay(attempt).as_millis() as u64;
            assert!(
                actual >= base * 80 / 100 && actual <= base * 120 / 100,
                "attempt {attempt}: {actual}ms 超出 {base}ms 的 ±20%"
            );
        }
        // 上限 60 秒
        assert!(reconnect_delay(u32::MAX).as_secs() <= 72);
    }

    #[test]
    fn missing_bili_credential_is_rejected() {
        // 匿名录制会被 B 站降级：不推 uid、昵称打码、部分事件缺时间。
        // 所以凭据是硬性要求，缺失必须直接失败而不是静默降级。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.txt");
        fs::write(&path, "   ").unwrap();
        assert!(load_cookie_text(Some(&path)).is_err());

        let missing = dir.path().join("absent.txt");
        assert!(load_cookie_text(Some(&missing)).is_err());
    }

    #[test]
    fn incomplete_bili_cookie_is_rejected() {
        // 只有 buvid 没有 SESSDATA/bili_jct：格式完整性校验应拦下。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.txt");
        fs::write(&path, "buvid3=xyz").unwrap();
        let raw = load_cookie_text(Some(&path)).unwrap();
        let credential = danmaku_kit::bili::credential::BiliCredential::from_cookie_str(&raw);
        let error = credential.validate_for_send().unwrap_err();
        assert!(
            error.contains("SESSDATA"),
            "错误信息应指出缺哪个字段：{error}"
        );
    }

    #[test]
    fn complete_bili_cookie_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("full.txt");
        // SESSDATA 已经是百分号编码形态时原样保留，不重复编码。
        fs::write(&path, "SESSDATA=abc%2Cdef; bili_jct=token; DedeUserID=42").unwrap();
        let raw = load_cookie_text(Some(&path)).unwrap();
        let credential = danmaku_kit::bili::credential::BiliCredential::from_cookie_str(&raw);
        assert_eq!(credential.sessdata.as_deref(), Some("abc%2Cdef"));
        assert_eq!(credential.dede_user_id.as_deref(), Some("42"));
    }

    #[test]
    fn upload_targets_without_endpoint_upload_nothing() {
        let none = UploadTarget {
            server: None,
            socket: None,
        };
        assert!(none.uploader().unwrap().is_none());
        // 不合法的地址在构造时就报错，而不是等到发请求。
        let bad = UploadTarget {
            server: Some("http://example.com".into()),
            socket: None,
        };
        assert!(bad.uploader().is_err());
    }
}
