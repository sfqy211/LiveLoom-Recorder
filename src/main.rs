mod bilibili;
mod capture;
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
    /// Record public text anonymously until Ctrl+C.
    Capture {
        #[arg(long, env = "LIVELOOM_RECORDER_ROOM", value_parser = clap::value_parser!(u64).range(1..))]
        room: u64,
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
fn load_bili_credential(
    cookie_file: Option<&Path>,
) -> Result<danmaku_kit::bili::credential::BiliCredential> {
    let raw = match cookie_file {
        Some(path) => fs::read_to_string(path)
            .with_context(|| format!("读取 B 站 Cookie 文件失败：{}", path.display()))?,
        None => std::env::var("LIVELOOM_BILI_COOKIE").unwrap_or_default(),
    };
    let raw = raw.trim();
    ensure!(
        !raw.is_empty(),
        "录制需要 B 站账号：请设置 LIVELOOM_BILI_COOKIE，或用 --bili-cookie-file 指定 Cookie 文件"
    );
    let mut credential = danmaku_kit::bili::credential::BiliCredential::from_cookie_str(raw);
    credential
        .validate_for_send()
        .map_err(|reason| anyhow!("B 站 Cookie 不完整：{reason}"))?;
    // 扫码登录只返回 SESSDATA/bili_jct/DedeUserID 等 5 项，没有 buvid3。
    // `getDanmuInfo` 的风控要求带 buvid，缺了会返回 -352（ticket unavailable），
    // 所以这里补一个；有就保留原值。
    danmaku_kit::bili::buvid::ensure_buvid(&mut credential);
    Ok(credential)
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
        Action::Capture { room, upload } => {
            let _lock = writer_lock(&cli.state)?;
            let uploader = Uploader::new(upload)?;
            let credential = load_bili_credential(cli.bili_cookie_file.as_deref())?;
            let login = bilibili::Session::connect(credential).await?;
            eprintln!("已登录 B 站账号 uid={}", login.uid);
            let mut capture = Capture::new(store);
            capture.monitor(room)?;
            if let Some(uploader) = uploader {
                let mut upload_store = Store::open(&cli.state)?;
                tokio::spawn(async move {
                    loop {
                        if let Err(e) = uploader.flush(&mut upload_store).await {
                            eprintln!("upload: {e}");
                        }
                        tokio::time::sleep(Duration::from_secs(15)).await;
                    }
                });
            }
            let running = async {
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
                        let next_retry_at_ms =
                            chrono::Utc::now().timestamp_millis() + delay.as_millis() as i64;
                        capture.retrying(format!("{error:#}"), next_retry_at_ms)?;
                        eprintln!(
                            "Room {room}: {error:#}. Next retry in {}s.",
                            delay.as_secs()
                        );
                        consecutive_failures = consecutive_failures.saturating_add(1);
                    }
                    tokio::time::sleep(delay).await;
                }
            };
            tokio::select! {
                result = running => { let result: Result<()> = result; result?; },
                signal = tokio::signal::ctrl_c() => signal?,
            }
            capture.phase(Phase::Stopped)?;
        }
    }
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
        assert!(load_bili_credential(Some(&path)).is_err());

        let missing = dir.path().join("absent.txt");
        assert!(load_bili_credential(Some(&missing)).is_err());
    }

    #[test]
    fn incomplete_bili_cookie_is_rejected() {
        // 只有 buvid 没有 SESSDATA/bili_jct：格式完整性校验应拦下。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.txt");
        fs::write(&path, "buvid3=xyz").unwrap();
        let error = load_bili_credential(Some(&path)).unwrap_err().to_string();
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
        let credential = load_bili_credential(Some(&path)).unwrap();
        assert_eq!(credential.sessdata.as_deref(), Some("abc%2Cdef"));
        assert_eq!(credential.dede_user_id.as_deref(), Some("42"));
    }
}
