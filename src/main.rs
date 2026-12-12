mod bilibili;
mod capture;
mod scheduler;
mod store;

use anyhow::{anyhow, bail, ensure, Context, Result};
use capture::{Capture, Phase};
use clap::{Args, Parser, Subcommand};
use reqwest::{Client, Url};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};
use store::Store;

fn reconnect_delay(consecutive_failures: u32) -> Duration {
    let delay_seconds = 5 * 2_u64.pow(consecutive_failures.min(4));
    Duration::from_secs(delay_seconds.min(60))
}

#[derive(Parser)]
#[command(about = "LiveLoom headless Bilibili text recorder")]
struct Cli {
    /// Directory for the local text archive, unresolved records and durable upload queue.
    #[arg(long, default_value = "recorder-data", global = true)]
    state: PathBuf,
    /// File containing a Bilibili cookie. Falls back to LIVELOOM_BILI_COOKIE.
    ///
    /// Recording requires a logged-in account: anonymous connections get degraded
    /// payloads (no uid, masked usernames, missing timestamps).
    #[arg(long, global = true)]
    bili_cookie_file: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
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

#[derive(Args)]
struct UploadTarget {
    /// HTTPS server or loopback HTTP server.
    #[arg(long, conflicts_with = "socket")]
    server: Option<String>,
    /// Unix socket exposed by the LiveLoom API in a shared Docker volume.
    #[arg(long)]
    socket: Option<PathBuf>,
}

fn lock_file(state: &Path) -> Result<File> {
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join("capture.lock"))?)
}

fn writer_lock(state: &Path) -> Result<File> {
    fs::create_dir_all(state)?;
    let lock = lock_file(state)?;
    lock.try_lock()
        .context("another capture/replay process is using this state directory")?;
    Ok(lock)
}

fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Mozilla/5.0 LiveLoom-Recorder/0.1")
}

/// 读取录制所需的 B 站凭据。
///
/// 只校验字段齐全；Cookie 是否真的有效由 `Session::connect` 用 nav 接口确认。
/// 未配置时直接报错退出——匿名录制的数据不满足跨节点去重的前提。
/// 读 Cookie 原文：优先用文件，其次环境变量。
fn load_cookie_text(cookie_file: Option<&Path>) -> Result<String> {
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
async fn login_and_save(path: PathBuf) -> Result<()> {
    const USER_AGENT: &str = "Mozilla/5.0 LiveLoom-Recorder/0.1";
    let qr = danmaku_kit::bili::login::request_tv_qr(USER_AGENT)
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
        let polled = danmaku_kit::bili::login::poll_tv_qr(USER_AGENT, &qr.auth_code)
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
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, &success.cookie)
            .with_context(|| format!("写入 Cookie 文件失败：{}", path.display()))?;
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
    use qrcode::QrCode;
    let code =
        QrCode::new(content.as_bytes()).map_err(|error| anyhow!("生成二维码失败：{error}"))?;
    let image = code
        .render::<image::Luma<u8>>()
        .quiet_zone(true)
        .module_dimensions(8, 8)
        .build();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    image
        .save(path)
        .map_err(|error| anyhow!("保存二维码图片失败：{error}"))
}

fn read_status(store: &Store, state: &Path) -> Result<serde_json::Value> {
    let lock = lock_file(state)?;
    let inactive = match lock.try_lock() {
        Ok(()) => true,
        Err(fs::TryLockError::WouldBlock) => false,
        Err(fs::TryLockError::Error(error)) => return Err(error.into()),
    };
    let mut status = store.status()?;
    if inactive && status["capture"].is_object() {
        status["capture"]["phase"] = "stopped".into();
        status["capture"]["next_retry_at_ms"] = serde_json::Value::Null;
    }
    Ok(status)
}

struct Uploader {
    client: Client,
    url: Url,
    token: String,
}

impl Uploader {
    fn new(target: UploadTarget) -> Result<Option<Self>> {
        let (client, url) = if let Some(server) = target.server {
            (client_builder().build()?, Self::server_url(&server)?)
        } else if let Some(socket) = target.socket {
            Self::socket_client(socket)?
        } else {
            return Ok(None);
        };
        let token = std::env::var("LIVELOOM_NODE_TOKEN")
            .context("set LIVELOOM_NODE_TOKEN to the credential issued for this node")?;
        ensure!(
            !token.trim().is_empty(),
            "set LIVELOOM_NODE_TOKEN to the credential issued for this node"
        );
        Ok(Some(Self { client, url, token }))
    }

    #[cfg(unix)]
    fn socket_client(path: PathBuf) -> Result<(Client, Url)> {
        Ok((
            client_builder().unix_socket(path).no_proxy().build()?,
            Url::parse("http://localhost/api/v1/batches")?,
        ))
    }

    #[cfg(not(unix))]
    fn socket_client(_path: PathBuf) -> Result<(Client, Url)> {
        bail!("--socket requires a Unix runtime")
    }

    fn server_url(server: &str) -> Result<Url> {
        let mut url = Url::parse(server)?;
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "expected a server base URL"
        );
        ensure!(
            url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
            "use HTTPS or a loopback HTTP endpoint for node authentication"
        );
        url.set_path(&format!(
            "{}/api/v1/batches",
            url.path().trim_end_matches('/')
        ));
        Ok(url)
    }

    async fn flush(&self, store: &mut Store) -> Result<usize> {
        let result = self.send_batches(store).await;
        if let Err(error) = &result {
            // 发送失败要把在途标记清掉，否则这批永远不会被再次取走。
            store.release_inflight()?;
            store.upload_failed(&format!("{error:#}"))?;
        }
        result
    }

    async fn send_batches(&self, store: &mut Store) -> Result<usize> {
        let mut sent = 0;
        let mut rejected = 0;
        while let Some((id, body)) = store.next_batch()? {
            let status = self
                .client
                .post(self.url.clone())
                .bearer_auth(&self.token)
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?
                .status();
            if status.is_success() {
                store.acknowledged(&id)?;
                sent += 1;
            } else if status == reqwest::StatusCode::UNAUTHORIZED {
                bail!("Node credential rejected (401). Batch {id} retained for retry");
            } else if matches!(status.as_u16(), 400 | 409 | 410 | 413 | 422) {
                store.rejected(&id, status.as_u16())?;
                eprintln!("batch {id} rejected ({status}); retained in local archive");
                rejected += 1;
            } else {
                bail!("batch {id} upload returned {status}; retained for retry");
            }
        }
        ensure!(
            rejected == 0,
            "{rejected} rejected batches retained locally"
        );
        Ok(sent)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let store = Store::open(&cli.state)?;
    match cli.action {
        Action::Status => println!("{}", read_status(&store, &cli.state)?),
        Action::Login { out } => {
            let path = out.unwrap_or_else(|| cli.state.join("bili-cookie.txt"));
            login_and_save(path).await?;
        }
        Action::Replay { input } => {
            let _lock = writer_lock(&cli.state)?;
            let mut capture = Capture::new(store);
            capture::replay(&mut capture, &input)?;
            println!("{}", capture.store.status()?);
        }
        Action::Flush { upload } => {
            let mut store = store;
            println!(
                "uploaded {} batches",
                Uploader::new(upload)?
                    .context("flush requires --server or --socket")?
                    .flush(&mut store)
                    .await?
            );
        }
        Action::Capture { room, config, account_capacity, upload } => {
            let _lock = writer_lock(&cli.state)?;
            let cookie_file = cli.bili_cookie_file.clone();
            run_capture(
                &cli.state,
                cookie_file,
                store,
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

/// 一个房间的录制任务：连上、录、断了重连，直到收到 Ctrl+C。
///
/// 每个房间独立 task、独立 SQLite 连接。这样某个房间的 B 站连接出问题
/// （断流、被风控、房间不存在）只影响它自己，其它房间照常录。
#[derive(Debug)]
enum RoomExit {
    /// 账号失效，需要把这个房间迁给别的账号。
    AccountDead,
}

async fn room_loop(
    state: PathBuf,
    login: bilibili::Session,
    room: u64,
) -> Result<RoomExit> {
    // 每个 task 用自己的连接：rusqlite 的 Connection 不是 Sync，
    // 共享一个会给所有房间加锁，多房间就退化成串行了。
    let mut store = Store::open(&state)?;
    let mut capture = Capture::new(store);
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
            // 账号失效不能退避重试：换多久都一样，必须交给调度器迁走。
            if bilibili::is_account_dead(&error) {
                let next_retry_at_ms =
                    chrono::Utc::now().timestamp_millis() + delay.as_millis() as i64;
                capture.retrying(format!("账号失效：{error:#}"), next_retry_at_ms)?;
                eprintln!("Room {room}: 账号失效，交由调度器迁移");
                return Ok(RoomExit::AccountDead);
            }
            let next_retry_at_ms =
                chrono::Utc::now().timestamp_millis() + delay.as_millis() as i64;
            capture.retrying(format!("{error:#}"), next_retry_at_ms)?;
            eprintln!("Room {room}: {error:#}. Next retry in {}s.", delay.as_secs());
            consecutive_failures = consecutive_failures.saturating_add(1);
        }
        tokio::time::sleep(delay).await;
        // 释放连接，下一轮重新打开
        store = Store::open(&state)?;
        capture = Capture::new(store);
        capture.monitor(room)?;
    }
}

/// 起所有房间的录制任务 + 一个共享的上传任务，等 Ctrl+C。
async fn run_capture(
    state: &Path,
    cookie_file: Option<PathBuf>,
    _store: Store,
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
            ensure!(!rooms.is_empty(), "至少需要一个 --room 或用 --config 指定配置");
            // 单账号模式：Cookie 仍走原有来源（--bili-cookie-file / 环境变量）。
            let raw = load_cookie_text(cookie_file.as_deref())?;
            let tmp = state.join("bili-cookie.txt");
            fs::write(&tmp, raw)?;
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
        credential
            .validate_for_send()
            .map_err(|reason| anyhow!("Cookie 不完整（{}）：{reason}", account.cookie_file.display()))?;
        danmaku_kit::bili::buvid::ensure_buvid(&mut credential);
        // 单个账号登录失败不终止整个进程：其余健康账号还能录。
        // 全部账号都失败时才报错（由后面的空会话检查兜底）。
        let login = match bilibili::Session::connect(credential).await {
            Ok(login) => login,
            Err(error) => {
                eprintln!(
                    "账号 {} 登录失败，跳过：{error:#}",
                    account.cookie_file.display()
                );
                continue;
            }
        };
        if login.uid != account.uid && account.uid != 0 {
            eprintln!(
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
        eprintln!("已登录 B 站账号 uid={}，负责房间由调度器分配", login.uid);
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
    let mut blocked: Vec<u64> = Vec::new();
    for room in &rooms {
        match plan.assign(*room) {
            Some(uid) => assignments.push((*room, uid)),
            None => blocked.push(*room),
        }
    }
    if !blocked.is_empty() {
        eprintln!(
            "以下房间暂无可用账号（{} 个账号 × 每号 {} 个连接 = {} 个槽位，共 {} 个房间）：{:?}",
            sessions.len(),
            capacity,
            sessions.len() * capacity,
            rooms.len(),
            blocked
        );
    }
    for account in sessions.keys() {
        eprintln!("账号 {account} 负责房间：{:?}", plan.rooms_of(*account));
    }

    if let Some(uploader) = Uploader::new(upload)? {
        let upload_state = state.to_path_buf();
        tokio::spawn(async move {
            let mut upload_store = match Store::open(&upload_state) {
                Ok(store) => store,
                Err(error) => {
                    eprintln!("upload: 打开本地队列失败：{error:#}");
                    return;
                }
            };
            loop {
                if let Err(e) = uploader.flush(&mut upload_store).await {
                    eprintln!("upload: {e}");
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
    }

    // 每个房间一个 task：失败互不影响。
    //
    // task 返回 `AccountDead` 时把房间重新分配给还健康的账号——这正是
    // `Scheduler::mark_unhealthy` + `assign` 的用途。用一个 mpsc 收集退出信号，
    // 主循环据此决定是否重启该房间。
    let (exit_tx, mut exit_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, u64, RoomExit)>();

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
                    eprintln!("Room {room}: 任务异常退出：{error:#}");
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
                    RoomExit::AccountDead => {
                        eprintln!("账号 {uid} 失效，开始迁移房间 {room}");
                        plan.mark_unhealthy(uid);
                        // 该账号负责的其它房间也一并回收，它们会各自上报 AccountDead。
                        match plan.assign(room) {
                            Some(new_uid) => {
                                let Some(login) = sessions.get(&new_uid) else {
                                    eprintln!("Room {room}: 新账号 {new_uid} 无会话，跳过");
                                    continue;
                                };
                                eprintln!("Room {room}: 迁移到账号 {new_uid}");
                                tasks.push(spawn_room(
                                    state,
                                    login.clone(),
                                    room,
                                    new_uid,
                                    exit_tx.clone(),
                                ));
                            }
                            None => {
                                eprintln!(
                                    "Room {room}: 没有可用账号了（全部失效或已满容），已停止录制"
                                );
                                if let Ok(store) = Store::open(state) {
                                    let mut capture = Capture::new(store);
                                    let _ = capture.monitor(room);
                                    let _ = capture.phase(Phase::Stopped);
                                }
                            }
                        }
                    }
                }
            }
        } => {}
    }
    eprintln!("收到停止信号，结束所有房间的采集");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_delays_increase_and_cap_at_one_minute() {
        assert_eq!(
            (0..6)
                .map(|attempt| reconnect_delay(attempt).as_secs())
                .collect::<Vec<_>>(),
            [5, 10, 20, 40, 60, 60],
        );
        assert_eq!(reconnect_delay(u32::MAX), Duration::from_secs(60));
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
}
