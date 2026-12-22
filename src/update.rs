//! 自动更新：检查 GitHub Release、下载当前平台安装包、校验 SHA-256，
//! 下载完成后通过系统脚本替换可执行文件并重启节点。
//!
//! 仅 Windows（x64 便携包）与 Linux（x86_64 / aarch64 tar.gz）支持进程内更新；
//! Docker 容器内检测到后只提示用户拉取新镜像，不做自替换，避免容器退出后无法恢复。

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    fs,
    io::AsyncWriteExt,
    sync::{Mutex as AsyncMutex, Notify},
};
use tracing::{info, warn};

use crate::store::now_ms;

/// 默认的 GitHub API 地址；测试或镜像可通过环境变量覆盖。
pub const DEFAULT_UPDATE_API_BASE: &str = "https://api.github.com";
/// 发布仓库（workspace 的 `repository` 字段与此保持一致）。
pub const UPDATE_REPOSITORY: &str = "sfqy211/LiveLoom-Recorder";
/// 启动后首次自动检查前的等待时间，避免和节点启动抢资源。
pub const UPDATE_STARTUP_DELAY: Duration = Duration::from_secs(20);
/// 后台自动检查更新的间隔。
pub const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 单个更新包的大小上限，防止异常响应写满磁盘。
const MAX_UPDATE_BYTES: u64 = 512 * 1024 * 1024;
/// 发布说明最多展示多少字符。
const MAX_NOTES_CHARS: usize = 8_000;

/// 更新流程所处阶段，与控制台前端 TypeScript 联合类型一一对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    /// 还没有检查过。
    Idle,
    /// 正在请求发布信息。
    Checking,
    /// 当前已经是最新版本。
    UpToDate,
    /// 发现新版本，等待下载（或自动更新关闭时等待用户确认）。
    Available,
    /// 正在下载 / 校验更新包。
    Downloading,
    /// 更新包已就绪并启动替换脚本，进程即将退出重启。
    Installing,
    /// 最近一次操作失败，`message` 里有原因。
    Error,
}

/// 控制台「版本与自动更新」卡片展示的状态。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateStatus {
    pub current_version: String,
    pub phase: UpdatePhase,
    /// 最新发布版本（去掉前缀 `v`）；尚未检查时为 `None`。
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub release_notes: Option<String>,
    pub published_at: Option<String>,
    /// 匹配当前平台与架构的发布包名称。
    pub asset_name: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub checked_at_ms: Option<i64>,
    pub message: Option<String>,
    /// 当前运行环境（非容器且平台受支持）是否能在进程内完成自更新。
    pub self_update_supported: bool,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Clone, Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Clone, Debug)]
struct PendingUpdate {
    version: String,
    asset: GithubAsset,
}

struct SharedState {
    status: UpdateStatus,
    pending: Option<PendingUpdate>,
}

#[derive(Debug)]
struct DownloadOutcome {
    bytes: u64,
    #[allow(dead_code)]
    sha256: String,
}

/// 更新管理器：所有检查、下载与安装操作串行执行。
pub struct UpdateManager {
    state_dir: PathBuf,
    api_base: String,
    repo: String,
    current_version: String,
    self_update_supported: bool,
    api_client: Client,
    download_client: Client,
    state: Mutex<SharedState>,
    operation: AsyncMutex<()>,
    restart: Arc<Notify>,
    kick: Arc<Notify>,
}

impl UpdateManager {
    /// 按运行环境创建管理器；`api_base` 留空时用 GitHub 官方 API（可用 `LIVELOOM_UPDATE_API_BASE` 覆盖）。
    pub fn new(state_dir: &Path, api_base: Option<&str>) -> Self {
        let env_base = std::env::var("LIVELOOM_UPDATE_API_BASE")
            .ok()
            .filter(|value| !value.trim().is_empty());
        let base = api_base
            .map(str::to_string)
            .or(env_base)
            .unwrap_or_else(|| DEFAULT_UPDATE_API_BASE.to_string());
        let supported = platform_asset_suffix().is_some() && !in_container();
        Self::build(
            state_dir,
            &base,
            UPDATE_REPOSITORY,
            env!("CARGO_PKG_VERSION"),
            supported,
        )
    }

    fn build(
        state_dir: &Path,
        api_base: &str,
        repo: &str,
        current_version: &str,
        self_update_supported: bool,
    ) -> Self {
        let initial = initial_status(current_version, self_update_supported);
        Self {
            state_dir: state_dir.to_path_buf(),
            api_base: api_base.trim_end_matches('/').to_string(),
            repo: repo.to_string(),
            current_version: current_version.to_string(),
            self_update_supported,
            api_client: build_client(CHECK_TIMEOUT),
            download_client: build_client(DOWNLOAD_TIMEOUT),
            state: Mutex::new(SharedState {
                status: initial,
                pending: None,
            }),
            operation: AsyncMutex::new(()),
            restart: Arc::new(Notify::new()),
            kick: Arc::new(Notify::new()),
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.lock_state().status.clone()
    }

    pub fn self_update_supported(&self) -> bool {
        self.self_update_supported
    }

    /// 当前进程收到「更新已就绪，准备退出重启」信号时会被唤醒。
    pub fn restart_notify(&self) -> Arc<Notify> {
        self.restart.clone()
    }

    pub async fn wait_restart(&self) {
        self.restart.notified().await;
    }

    /// 唤醒后台自动检查循环（例如用户刚打开「自动更新」开关）。
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    pub async fn wait_kick(&self) {
        self.kick.notified().await;
    }

    /// 检查更新。`auto_apply` 为真且发现新版本时，会继续下载、校验并准备重启。
    pub async fn check(&self, auto_apply: bool) -> UpdateStatus {
        let _guard = self.operation.lock().await;
        self.check_locked(auto_apply).await
    }

    /// 立即下载并安装已知的新版本；如果还没检查过或当前无新版本，会先检查一次。
    pub async fn apply(&self) -> UpdateStatus {
        let _guard = self.operation.lock().await;
        {
            let state = self.lock_state();
            if state.status.phase == UpdatePhase::Installing {
                return state.status.clone();
            }
        }
        let pending = self.lock_state().pending.clone();
        if let Some(pending) = pending {
            if self.self_update_supported {
                return self.download_and_apply_locked(pending).await;
            }
        }
        self.check_locked(true).await
    }

    async fn check_locked(&self, auto_apply: bool) -> UpdateStatus {
        {
            let mut state = self.lock_state();
            if state.status.phase == UpdatePhase::Installing {
                return state.status.clone();
            }
            state.status.phase = UpdatePhase::Checking;
            state.status.message = Some("正在检查更新…".to_string());
            state.status.downloaded_bytes = 0;
            state.status.total_bytes = None;
            state.pending = None;
        }

        let url = format!("{}/repos/{}/releases/latest", self.api_base, self.repo);
        let release = match self.fetch_latest_release(&url).await {
            Ok(Some(release)) => release,
            Ok(None) => {
                let mut state = self.lock_state();
                state.pending = None;
                state.status = UpdateStatus {
                    current_version: self.current_version.clone(),
                    phase: UpdatePhase::UpToDate,
                    latest_version: None,
                    update_available: false,
                    release_url: Some(format!("https://github.com/{}/releases", self.repo)),
                    release_notes: None,
                    published_at: None,
                    asset_name: None,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    checked_at_ms: Some(now_ms()),
                    message: Some("发布仓库还没有可用版本（HTTP 404），暂无更新可安装".to_string()),
                    self_update_supported: self.self_update_supported,
                };
                return state.status.clone();
            }
            Err(error) => return self.fail_check(error),
        };
        let tag = release.tag_name.trim().to_string();
        let latest_version = normalize_version(&tag);
        if latest_version.is_empty() || parse_version(&latest_version).is_none() {
            return self.fail_check(format!("检查更新失败：发布标签 {tag:?} 不是合法的版本号"));
        }
        let checked_at_ms = Some(now_ms());
        let release_url = Some(release.html_url.clone().unwrap_or_else(|| {
            format!(
                "https://github.com/{}/releases/tag/{}",
                self.repo, release.tag_name
            )
        }));
        let release_notes = release
            .body
            .map(|body| truncate_chars(body, MAX_NOTES_CHARS))
            .filter(|body| !body.trim().is_empty());
        let published_at = release.published_at.clone();
        let update_available = is_newer_version(&latest_version, &self.current_version);
        let suffix = platform_asset_suffix();

        if !update_available {
            let mut state = self.lock_state();
            state.pending = None;
            state.status = UpdateStatus {
                current_version: self.current_version.clone(),
                phase: UpdatePhase::UpToDate,
                latest_version: Some(latest_version.clone()),
                update_available: false,
                release_url,
                release_notes,
                published_at,
                asset_name: None,
                downloaded_bytes: 0,
                total_bytes: None,
                checked_at_ms,
                message: Some(format!("当前已是最新版本 v{latest_version}")),
                self_update_supported: self.self_update_supported,
            };
            return state.status.clone();
        }

        let selected_asset = suffix.and_then(|suffix| {
            release
                .assets
                .iter()
                .find(|asset| asset.name.ends_with(suffix))
                .cloned()
        });
        let asset_name = selected_asset.as_ref().map(|asset| asset.name.clone());
        let total_bytes = selected_asset.as_ref().map(|asset| asset.size);
        let (phase, message, pending) = if suffix.is_none() {
            (
                UpdatePhase::Available,
                Some(
                    "发现新版本，但当前平台与架构没有对应的自动更新包，请前往发布页手动下载"
                        .to_string(),
                ),
                None,
            )
        } else if !self.self_update_supported {
            let reason = if in_container() {
                "发现新版本，但当前运行在 Docker 容器中，请拉取最新镜像更新"
            } else {
                "发现新版本，但当前环境不支持进程内自动更新，请前往发布页手动下载"
            };
            (UpdatePhase::Available, Some(reason.to_string()), None)
        } else if let Some(asset) = selected_asset {
            (
                UpdatePhase::Available,
                Some(format!("发现新版本 v{latest_version}")),
                Some(PendingUpdate {
                    version: latest_version.clone(),
                    asset,
                }),
            )
        } else {
            (
                UpdatePhase::Error,
                Some(format!(
                    "发现新版本 v{latest_version}，但发布页缺少当前平台的更新包（{}）",
                    suffix.unwrap_or("未知")
                )),
                None,
            )
        };
        {
            let mut state = self.lock_state();
            state.pending = pending;
            state.status = UpdateStatus {
                current_version: self.current_version.clone(),
                phase,
                latest_version: Some(latest_version.clone()),
                update_available: true,
                release_url,
                release_notes,
                published_at,
                asset_name,
                downloaded_bytes: 0,
                total_bytes,
                checked_at_ms,
                message,
                self_update_supported: self.self_update_supported,
            };
        }
        info!(
            target: "liveloom_recorder::update",
            "检测到新版本 v{latest_version}（当前 v{}）", self.current_version
        );
        if auto_apply && self.self_update_supported {
            let pending = self.lock_state().pending.clone();
            if let Some(pending) = pending {
                return self.download_and_apply_locked(pending).await;
            }
        }
        self.status()
    }

    fn fail_check(&self, message: String) -> UpdateStatus {
        warn!(target: "liveloom_recorder::update", "{message}");
        let mut state = self.lock_state();
        // 保留上一次检查到的最新版本信息与待安装包，网络抖动后可以直接重试。
        state.status.phase = UpdatePhase::Error;
        state.status.message = Some(message);
        state.status.checked_at_ms = Some(now_ms());
        state.status.downloaded_bytes = 0;
        state.status.clone()
    }

    fn set_error(&self, message: String) -> UpdateStatus {
        warn!(target: "liveloom_recorder::update", "{message}");
        let mut state = self.lock_state();
        state.status.phase = UpdatePhase::Error;
        state.status.message = Some(message);
        state.status.checked_at_ms = Some(now_ms());
        state.status.clone()
    }

    async fn fetch_latest_release(&self, url: &str) -> Result<Option<GithubRelease>, String> {
        let response = self
            .api_client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .map_err(|error| format!("检查更新失败：{}", friendly_reqwest_error(&error)))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| format!("检查更新失败：{}", friendly_reqwest_error(&error)))?;
        if !status.is_success() {
            let detail = github_error_message(&body);
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!("（{detail}）")
            };
            if status.as_u16() == 404 {
                return Ok(None);
            }
            if status.as_u16() == 403 && body.to_ascii_lowercase().contains("rate limit") {
                return Err("检查更新失败：GitHub API 请求过于频繁，请稍后再试".to_string());
            }
            return Err(format!(
                "检查更新失败：GitHub API 返回 HTTP {}{suffix}",
                status.as_u16()
            ));
        }
        serde_json::from_str::<GithubRelease>(&body)
            .map(Some)
            .map_err(|error| format!("检查更新失败：无法解析发布信息（{error}）"))
    }

    async fn download_and_apply_locked(&self, pending: PendingUpdate) -> UpdateStatus {
        if !self.self_update_supported {
            return self.status();
        }
        let Some(suffix) = platform_asset_suffix() else {
            return self.set_error("当前平台与架构不支持自动更新".to_string());
        };
        {
            let mut state = self.lock_state();
            state.status.phase = UpdatePhase::Downloading;
            state.status.downloaded_bytes = 0;
            state.status.total_bytes = if pending.asset.size > 0 {
                Some(pending.asset.size)
            } else {
                None
            };
            state.status.checked_at_ms = Some(now_ms());
            state.status.message = Some(format!(
                "正在下载 v{}（{}）…",
                pending.version, pending.asset.name
            ));
        }
        info!(
            target: "liveloom_recorder::update",
            "开始下载更新包 v{}：{}", pending.version, pending.asset.name
        );

        let updates_dir = self.state_dir.join("updates");
        if let Err(error) = tokio::fs::create_dir_all(&updates_dir).await {
            return self.set_error(format!("下载更新失败：无法创建更新目录（{error}）"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&updates_dir, std::fs::Permissions::from_mode(0o700));
        }
        let archive_path = updates_dir.join(format!("liveloom-recorder-update{suffix}"));
        let part_path = updates_dir.join(format!("liveloom-recorder-update{suffix}.part"));
        let _ = tokio::fs::remove_file(&part_path).await;

        let downloaded = match self.download_asset(&pending, &part_path).await {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                return self.set_error(format!("下载更新失败：{error}"));
            }
        };
        let _ = tokio::fs::remove_file(&archive_path).await;
        if let Err(error) = tokio::fs::rename(&part_path, &archive_path).await {
            let _ = tokio::fs::remove_file(&part_path).await;
            return self.set_error(format!("下载更新失败：无法保存更新包（{error}）"));
        }
        info!(
            target: "liveloom_recorder::update",
            "更新包下载完成：{} 字节，SHA-256 {}", downloaded.bytes, downloaded.sha256
        );

        if let Err(error) = self.spawn_apply_helper(&archive_path) {
            return self.set_error(format!("准备安装更新失败：{error:#}"));
        }
        {
            let mut state = self.lock_state();
            state.status.phase = UpdatePhase::Installing;
            state.status.message = Some(format!(
                "更新包 v{} 已下载并校验，正在重启服务并应用更新…",
                pending.version
            ));
            state.status.downloaded_bytes = state
                .status
                .total_bytes
                .unwrap_or(downloaded.bytes)
                .max(downloaded.bytes);
            state.pending = None;
        }
        info!(
            target: "liveloom_recorder::update",
            "更新 v{} 已就绪，即将优雅退出并重启", pending.version
        );
        self.restart.notify_one();
        self.status()
    }

    async fn download_asset(
        &self,
        pending: &PendingUpdate,
        part_path: &Path,
    ) -> Result<DownloadOutcome, String> {
        let mut response = self
            .download_client
            .get(&pending.asset.browser_download_url)
            .send()
            .await
            .map_err(|error| friendly_reqwest_error(&error))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("下载地址返回 HTTP {}", status.as_u16()));
        }
        let expected_size = if pending.asset.size > 0 {
            Some(pending.asset.size)
        } else {
            None
        };
        let total = expected_size.or_else(|| response.content_length());
        if let Some(total) = total {
            if total > MAX_UPDATE_BYTES {
                return Err(format!(
                    "更新包超过大小上限（{} MB）",
                    MAX_UPDATE_BYTES / 1024 / 1024
                ));
            }
            let mut state = self.lock_state();
            state.status.total_bytes = Some(total);
        }

        let mut file = fs::File::create(part_path)
            .await
            .map_err(|error| format!("无法创建临时文件：{error}"))?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        let stream_result: Result<(), String> = async {
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| friendly_reqwest_error(&error))?
            {
                downloaded = downloaded
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| "更新包过大".to_string())?;
                if downloaded > MAX_UPDATE_BYTES {
                    return Err(format!(
                        "更新包超过大小上限（{} MB）",
                        MAX_UPDATE_BYTES / 1024 / 1024
                    ));
                }
                file.write_all(&chunk)
                    .await
                    .map_err(|error| format!("写入更新包失败：{error}"))?;
                hasher.update(&chunk);
                self.lock_state().status.downloaded_bytes = downloaded;
            }
            file.flush()
                .await
                .map_err(|error| format!("写入更新包失败：{error}"))?;
            Ok(())
        }
        .await;
        drop(file);
        stream_result?;
        if let Some(expected) = expected_size {
            if downloaded != expected {
                return Err(format!(
                    "更新包大小不符：期望 {expected} 字节，实际 {downloaded} 字节"
                ));
            }
        }
        let sha256 = hex_encode(&hasher.finalize());
        if let Some(digest) = pending
            .asset
            .digest
            .as_deref()
            .map(str::trim)
            .filter(|digest| !digest.is_empty())
        {
            if let Some(expected) = digest.strip_prefix("sha256:") {
                let expected = expected.to_ascii_lowercase();
                if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err("更新包摘要格式不合法".to_string());
                }
                if sha256 != expected {
                    return Err("更新包 SHA-256 校验失败".to_string());
                }
            } else {
                warn!(
                    target: "liveloom_recorder::update",
                    "更新包摘要不是 SHA-256，跳过校验：{digest}"
                );
            }
        }
        Ok(DownloadOutcome {
            bytes: downloaded,
            sha256,
        })
    }

    fn spawn_apply_helper(&self, archive: &Path) -> Result<PathBuf> {
        let current_exe =
            clean_path(std::env::current_exe().context("无法定位当前可执行文件路径")?);
        let target_dir = current_exe
            .parent()
            .context("当前可执行文件没有所在目录")?
            .to_path_buf();
        ensure_directory_writable(&target_dir)?;
        let workdir = clean_path(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let args: Vec<std::ffi::OsString> = std::env::args_os()
            .skip(1)
            .filter(|arg| arg.as_os_str() != OsStr::new("--open"))
            .collect();
        let updates_dir = archive
            .parent()
            .context("更新包没有所在目录")?
            .to_path_buf();
        std::fs::create_dir_all(&updates_dir)
            .with_context(|| format!("无法创建更新目录 {}", updates_dir.display()))?;

        #[cfg(windows)]
        {
            let script_path = updates_dir.join("apply-update.ps1");
            std::fs::write(&script_path, WINDOWS_APPLY_SCRIPT)
                .with_context(|| format!("无法写入更新脚本 {}", script_path.display()))?;
            let manifest_path = updates_dir.join("apply-update.json");
            let manifest = WindowsApplyManifest {
                pid: std::process::id(),
                archive: clean_path(archive.to_path_buf())
                    .to_string_lossy()
                    .into_owned(),
                target: current_exe.to_string_lossy().into_owned(),
                workdir: workdir.to_string_lossy().into_owned(),
                args: args
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect(),
            };
            std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)
                .with_context(|| format!("无法写入更新清单 {}", manifest_path.display()))?;

            let mut command = std::process::Command::new(powershell_executable());
            command
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-WindowStyle",
                    "Hidden",
                    "-File",
                ])
                .arg(&script_path)
                .arg("-Manifest")
                .arg(&manifest_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.creation_flags(CREATE_NO_WINDOW);
            }
            let child = command.spawn().context("无法启动 PowerShell 更新脚本")?;
            info!(
                target: "liveloom_recorder::update",
                "已启动 Windows 更新脚本（PID {}）", child.id()
            );
            Ok(script_path)
        }

        #[cfg(unix)]
        {
            let _ = workdir;
            let script_path = updates_dir.join("apply-update.sh");
            std::fs::write(&script_path, UNIX_APPLY_SCRIPT)
                .with_context(|| format!("无法写入更新脚本 {}", script_path.display()))?;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("无法设置更新脚本权限 {}", script_path.display()))?;
            }
            let mut command = std::process::Command::new("/bin/sh");
            command
                .arg(&script_path)
                .arg(std::process::id().to_string())
                .arg(archive)
                .arg(&current_exe)
                .arg(&workdir)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            let child = command.spawn().context("无法启动更新脚本")?;
            info!(
                target: "liveloom_recorder::update",
                "已启动 Linux 更新脚本（PID {}）", child.id()
            );
            Ok(script_path)
        }

        #[cfg(not(any(windows, unix)))]
        {
            let _ = (workdir, args, archive);
            anyhow::bail!("当前操作系统不支持自动更新")
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, SharedState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn initial_status(current_version: &str, self_update_supported: bool) -> UpdateStatus {
    UpdateStatus {
        current_version: current_version.to_string(),
        phase: UpdatePhase::Idle,
        latest_version: None,
        update_available: false,
        release_url: None,
        release_notes: None,
        published_at: None,
        asset_name: None,
        downloaded_bytes: 0,
        total_bytes: None,
        checked_at_ms: None,
        message: None,
        self_update_supported,
    }
}

fn build_client(timeout: Duration) -> Client {
    Client::builder()
        .user_agent(concat!("LiveLoom-Recorder/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .unwrap_or_else(|_| Client::new())
}

/// 当前平台对应的发布包文件名后缀；不支持的平台返回 `None`。
pub fn platform_asset_suffix() -> Option<&'static str> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("-windows-x64-portable.zip")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("-linux-x86_64.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("-linux-aarch64.tar.gz")
    } else {
        None
    }
}

/// 是否运行在容器里：容器内不适合自替换可执行文件。
fn in_container() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/.dockerenv").exists()
            || std::env::var_os("LIVELOOM_CONTAINER")
                .is_some_and(|value| !value.is_empty() && value != "0")
            || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn normalize_version(input: &str) -> String {
    input
        .trim()
        .trim_start_matches(['v', 'V'])
        .trim()
        .to_string()
}

/// 解析 `X.Y` 或 `X.Y.Z`（忽略 `-pre` / `+build` 后缀）。
fn parse_version(input: &str) -> Option<(u64, u64, u64)> {
    let trimmed = normalize_version(input);
    let core = trimmed.split(['-', '+']).next().unwrap_or(&trimmed);
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = match parts.next() {
        Some(value) => value.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

fn friendly_reqwest_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "请求超时".to_string()
    } else if error.is_connect() {
        "无法连接更新服务器（请检查网络或代理设置）".to_string()
    } else if error.is_body() || error.is_decode() {
        "读取响应失败".to_string()
    } else {
        truncate_chars(error.to_string(), 200)
    }
}

fn github_error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(|message| message.as_str())
                .map(|message| truncate_chars(message.trim().to_string(), 160))
        })
        .unwrap_or_default()
}

fn truncate_chars(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let mut truncated: String = text.chars().take(max).collect();
    truncated.push('…');
    truncated
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 去掉 Windows `current_exe()` 可能带上的 `\\?\` 前缀，避免传给 PowerShell 时出现路径问题。
fn clean_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

fn ensure_directory_writable(dir: &Path) -> Result<()> {
    let probe = dir.join(format!(
        ".liveloom-update-probe-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .with_context(|| {
            format!(
                "当前账号无法写入程序目录 {}（可能需要管理员 / root 权限，或请手动下载更新）",
                dir.display()
            )
        });
    if result.is_ok() {
        let _ = std::fs::remove_file(&probe);
    }
    result.map(|_| ())
}

#[cfg(windows)]
fn powershell_executable() -> PathBuf {
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let candidate = system_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    if candidate.exists() {
        candidate
    } else {
        PathBuf::from("powershell.exe")
    }
}

#[cfg(windows)]
#[derive(Serialize)]
struct WindowsApplyManifest {
    pid: u32,
    archive: String,
    target: String,
    workdir: String,
    args: Vec<String>,
}

/// Linux 更新脚本：等旧进程退出 → 解压 → 原子替换可执行文件 → 以原参数重新启动。
#[cfg(unix)]
const UNIX_APPLY_SCRIPT: &str = r#"#!/bin/sh
set -u
if [ "$#" -lt 4 ]; then
  exit 1
fi
pid="$1"
archive="$2"
target="$3"
workdir="$4"
shift 4
log="${archive}.log"
exec >>"$log" 2>&1
echo "[$(date '+%Y-%m-%d %H:%M:%S')] applying update: target=$target archive=$archive"

# 等旧进程真正退出（最多 120 秒）；把僵尸状态也视为已退出。
i=0
while [ "$i" -lt 240 ]; do
  if ! kill -0 "$pid" 2>/dev/null; then
    break
  fi
  pstate=""
  if [ -r "/proc/$pid/stat" ]; then
    read -r _pid _comm pstate _rest < "/proc/$pid/stat" 2>/dev/null || true
  fi
  if [ "${pstate:-}" = "Z" ]; then
    break
  fi
  i=$((i + 1))
  sleep 0.5
done

stage="$(mktemp -d "${TMPDIR:-/tmp}/liveloom-update.XXXXXX")" || exit 1
cleanup() {
  rm -rf "$stage"
  rm -f "$archive"
}
trap cleanup EXIT

if ! tar -xzf "$archive" -C "$stage"; then
  echo "extract failed"
  exit 1
fi
newbin="$stage/liveloom-recorder"
if [ ! -f "$newbin" ]; then
  echo "update archive missing liveloom-recorder"
  exit 1
fi
# Stage each packaged asset next to its destination so readers never see a partial file.
install_dir="$(dirname "$target")"
for dir in models/zh models/ced models/zip ffmpeg/bin ffmpeg; do
  [ -d "$stage/$dir" ] || continue
  mkdir -p "$install_dir/$dir" || exit 1
  for file in "$stage/$dir/"*; do
    [ -f "$file" ] || continue
    dest="$install_dir/$dir/${file##*/}"
    cp -p "$file" "$dest.new.$$" && mv -f "$dest.new.$$" "$dest" || exit 1
  done
done
for notice in Audio-Notice.txt Apache-2.0.txt; do
  if [ -f "$stage/$notice" ]; then
    cp "$stage/$notice" "$install_dir/$notice" || exit 1
  fi
done
tmp="$target.new.$$"
old="$target.old.$$"
if ! cp -f "$newbin" "$tmp"; then
  echo "copy failed"
  rm -f "$tmp"
  exit 1
fi
chmod 755 "$tmp" || { rm -f "$tmp"; exit 1; }
if [ -e "$target" ]; then
  cp -p "$target" "$old" 2>/dev/null || true
fi
if ! mv -f "$tmp" "$target"; then
  echo "replace failed"
  rm -f "$tmp" "$old"
  exit 1
fi
rm -f "$old"
cd "$workdir" 2>/dev/null || cd /
nohup "$target" "$@" </dev/null >/dev/null 2>&1 &
echo "new process started"
"#;

/// Windows 更新脚本：等旧进程退出 → 解压 → 重试替换 exe → 以原参数隐藏启动新进程。
#[cfg(windows)]
const WINDOWS_APPLY_SCRIPT: &str = r#"param([Parameter(Mandatory=$true)][string]$Manifest)

$ErrorActionPreference = 'Stop'
$ManifestDir = Split-Path -Parent $Manifest
$LogPath = Join-Path $ManifestDir 'apply-update.log'

function Write-UpdateLog([string]$Message) {
  try {
    $line = "[{0}] {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $Message
    Add-Content -LiteralPath $LogPath -Value $line -Encoding UTF8
  } catch { }
}

function Quote-Argument([string]$Value) {
  if ($null -eq $Value -or $Value.Length -eq 0) { return '""' }
  if ($Value -notmatch '[\s"]') { return $Value }
  $sb = New-Object System.Text.StringBuilder
  [void]$sb.Append('"')
  $backslashes = 0
  foreach ($ch in $Value.ToCharArray()) {
    if ($ch -eq [char]'\') {
      $backslashes += 1
      continue
    }
    if ($ch -eq [char]'"') {
      [void]$sb.Append([char]'\', ($backslashes * 2 + 1))
      [void]$sb.Append([char]'"')
      $backslashes = 0
      continue
    }
    if ($backslashes -gt 0) {
      [void]$sb.Append([char]'\', $backslashes)
      $backslashes = 0
    }
    [void]$sb.Append($ch)
  }
  if ($backslashes -gt 0) {
    [void]$sb.Append([char]'\', ($backslashes * 2))
  }
  [void]$sb.Append('"')
  return $sb.ToString()
}

try {
  $cfg = Get-Content -LiteralPath $Manifest -Raw -Encoding UTF8 | ConvertFrom-Json
  $targetPid = [int]$cfg.pid
  $archive = [string]$cfg.archive
  $target = [string]$cfg.target
  $workdir = [string]$cfg.workdir
  Write-UpdateLog "start apply: target=$target pid=$targetPid"

  $deadline = (Get-Date).AddSeconds(120)
  while ((Get-Date) -lt $deadline) {
    $proc = Get-Process -Id $targetPid -ErrorAction SilentlyContinue
    if ($null -eq $proc) { break }
    Start-Sleep -Milliseconds 400
  }

  $stage = Join-Path ([System.IO.Path]::GetTempPath()) ('liveloom-update-' + [Guid]::NewGuid().ToString('N'))
  New-Item -ItemType Directory -Force -Path $stage | Out-Null
  try {
    Expand-Archive -LiteralPath $archive -DestinationPath $stage -Force
    $newExe = Join-Path $stage 'liveloom-recorder.exe'
    if (-not (Test-Path -LiteralPath $newExe)) { throw 'update archive missing liveloom-recorder.exe' }

    # Only replace packaged assets. Keep local recordings and custom models intact.
    $installDir = Split-Path -Parent $target
    foreach ($item in @('models\ced','models\zip','models\zh','ffmpeg','Audio-Notice.txt','Apache-2.0.txt')) {
      $source = Join-Path $stage $item
      if (Test-Path -LiteralPath $source) {
        $dest = Join-Path $installDir $item
        if (Test-Path -LiteralPath $source -PathType Container) {
          New-Item -ItemType Directory -Path $dest -Force | Out-Null
          Copy-Item -Path (Join-Path $source '*') -Destination $dest -Recurse -Force
        } else {
          Copy-Item -LiteralPath $source -Destination $dest -Force
        }
      }
    }

    $replaced = $false
    $lastError = $null
    for ($i = 0; $i -lt 90; $i++) {
      $tmp = "$target.new.$PID"
      try {
        Copy-Item -LiteralPath $newExe -Destination $tmp -Force
        Move-Item -LiteralPath $tmp -Destination $target -Force
        $replaced = $true
        break
      } catch {
        $lastError = $_.Exception.Message
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 500
      }
    }
    if (-not $replaced) { throw "replace binary failed: $lastError" }

    $quoted = @()
    foreach ($item in @($cfg.args)) {
      if ($null -ne $item) { $quoted += (Quote-Argument ([string]$item)) }
    }
    $argLine = $quoted -join ' '
    $startArgs = @{
      FilePath = $target
      WorkingDirectory = $workdir
      WindowStyle = 'Hidden'
    }
    if ($argLine.Length -gt 0) { $startArgs['ArgumentList'] = $argLine }
    Start-Process @startArgs | Out-Null
    Write-UpdateLog 'new process started'
  } finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $archive -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $Manifest -Force -ErrorAction SilentlyContinue
  }
} catch {
  Write-UpdateLog ("apply failed: " + $_.Exception.Message)
  exit 1
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task::JoinHandle,
    };

    fn test_manager(dir: &Path, api_base: &str, current_version: &str) -> UpdateManager {
        UpdateManager::build(
            dir,
            api_base,
            "sfqy211/LiveLoom-Recorder",
            current_version,
            true,
        )
    }

    /// 极简 HTTP mock：按顺序为每个连接返回一段固定响应。
    async fn spawn_http_mock(responses: Vec<(u16, Vec<u8>)>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            for (status, body) in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0u8; 4096];
                let mut head = Vec::new();
                loop {
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    head.extend_from_slice(&buffer[..read]);
                    if head.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let reason = if status == 200 { "OK" } else { "Error" };
                let response_head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(response_head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    fn release_json(
        tag: &str,
        asset_name: &str,
        asset_url: &str,
        asset_size: usize,
        digest: Option<&str>,
    ) -> Vec<u8> {
        let version = tag.trim_start_matches('v');
        let digest_field = digest
            .map(|digest| format!(r#", "digest": "{digest}""#))
            .unwrap_or_default();
        format!(
            r##"{{
              "tag_name": "{tag}",
              "html_url": "https://github.com/sfqy211/LiveLoom-Recorder/releases/tag/{tag}",
              "body": "更新内容\\n- 自动更新测试",
              "published_at": "2026-12-21T00:00:00Z",
              "assets": [
                {{
                  "name": "LiveLoom-Recorder-{version}-windows-x64-setup.exe",
                  "browser_download_url": "https://example.com/setup.exe",
                  "size": 10
                }},
                {{
                  "name": "{asset_name}",
                  "browser_download_url": "{asset_url}",
                  "size": {asset_size}{digest_field}
                }}
              ]
            }}"##
        )
        .into_bytes()
    }

    #[test]
    fn version_comparison_handles_prefix_and_prerelease() {
        assert!(is_newer_version("v0.2.0", "0.1.0"));
        assert!(is_newer_version("0.10.0", "0.9.9"));
        assert!(is_newer_version("0.2.0-rc.1", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "0.2.0"));
        assert!(!is_newer_version("not-a-version", "0.1.0"));
        assert_eq!(parse_version("v1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn selects_platform_asset_suffix() {
        let suffix = platform_asset_suffix().expect("supported test platform");
        assert!(suffix.starts_with('-'));
        let release = GithubRelease {
            tag_name: "v0.2.0".into(),
            html_url: None,
            body: None,
            published_at: None,
            assets: vec![GithubAsset {
                name: format!("LiveLoom-Recorder-0.2.0{suffix}"),
                browser_download_url: "http://127.0.0.1/asset".into(),
                size: 12,
                digest: None,
            }],
        };
        assert!(release
            .assets
            .iter()
            .any(|asset| asset.name.ends_with(suffix)));
    }

    #[test]
    fn initial_status_is_idle_and_reports_platform_support() {
        let dir = tempfile::tempdir().unwrap();
        let manager = UpdateManager::build(dir.path(), "http://127.0.0.1:1", "o/r", "0.1.0", false);
        let status = manager.status();
        assert_eq!(status.current_version, "0.1.0");
        assert_eq!(status.phase, UpdatePhase::Idle);
        assert!(!status.update_available);
        assert!(!status.self_update_supported);
    }

    #[tokio::test]
    async fn check_reports_available_update_and_matching_asset() {
        let dir = tempfile::tempdir().unwrap();
        let suffix = platform_asset_suffix().expect("supported test platform");
        let asset_name = format!("LiveLoom-Recorder-0.2.0{suffix}");
        let asset_url = "http://127.0.0.1:1/download";
        let body = release_json("v0.2.0", &asset_name, asset_url, 123, Some("sha256:00"));
        let (base, server) = spawn_http_mock(vec![(200, body)]).await;
        let manager = test_manager(dir.path(), &base, "0.1.0");
        let status = manager.check(false).await;
        server.abort();
        assert_eq!(status.phase, UpdatePhase::Available);
        assert!(status.update_available);
        assert_eq!(status.latest_version.as_deref(), Some("0.2.0"));
        assert_eq!(status.asset_name.as_deref(), Some(asset_name.as_str()));
        assert_eq!(status.total_bytes, Some(123));
        assert!(status
            .release_notes
            .as_deref()
            .unwrap()
            .contains("自动更新"));
        assert!(manager.lock_state().pending.is_some());
    }

    #[tokio::test]
    async fn check_reports_up_to_date_when_latest_is_not_newer() {
        let dir = tempfile::tempdir().unwrap();
        let suffix = platform_asset_suffix().expect("supported test platform");
        let asset_name = format!("LiveLoom-Recorder-0.1.0{suffix}");
        let body = release_json("v0.1.0", &asset_name, "http://127.0.0.1:1/x", 1, None);
        let (base, server) = spawn_http_mock(vec![(200, body)]).await;
        let manager = test_manager(dir.path(), &base, "0.1.0");
        let status = manager.check(true).await;
        server.abort();
        assert_eq!(status.phase, UpdatePhase::UpToDate);
        assert!(!status.update_available);
        assert!(status.asset_name.is_none());
        assert!(manager.lock_state().pending.is_none());
    }

    #[tokio::test]
    async fn check_treats_a_repository_without_releases_as_up_to_date() {
        let dir = tempfile::tempdir().unwrap();
        let (base, server) =
            spawn_http_mock(vec![(404, br#"{"message":"Not Found"}"#.to_vec())]).await;
        let manager = test_manager(dir.path(), &base, "0.1.0");
        let status = manager.check(true).await;
        server.abort();
        assert_eq!(status.phase, UpdatePhase::UpToDate);
        assert!(!status.update_available);
        assert!(status.latest_version.is_none());
        assert!(status
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("还没有可用版本"));
    }

    #[tokio::test]
    async fn check_surfaces_http_and_network_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (base, server) = spawn_http_mock(vec![(
            403,
            br#"{"message":"API rate limit exceeded"}"#.to_vec(),
        )])
        .await;
        let manager = test_manager(dir.path(), &base, "0.1.0");
        let status = manager.check(false).await;
        server.abort();
        assert_eq!(status.phase, UpdatePhase::Error);
        assert!(status
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("过于频繁"));
    }

    #[tokio::test]
    async fn download_verifies_sha256_and_reports_progress() {
        let dir = tempfile::tempdir().unwrap();
        let suffix = platform_asset_suffix().expect("supported test platform");
        let payload = b"fake-update-archive-bytes-for-testing".to_vec();
        let digest = format!("sha256:{}", hex_encode(&Sha256::digest(&payload)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asset_name = format!("LiveLoom-Recorder-0.2.0{suffix}");
        let asset_url = format!("http://127.0.0.1:{port}/asset");
        let release = release_json(
            "v0.2.0",
            &asset_name,
            &asset_url,
            payload.len(),
            Some(&digest),
        );
        let payload_clone = payload.clone();
        let server = tokio::spawn(async move {
            // 第一个请求：GitHub API 发布信息
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                release.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&release).await;
            let _ = socket.shutdown().await;
            // 第二个请求：更新包下载
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload_clone.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            // 分两段写入，确保进度按 chunk 累加。
            let mid = payload_clone.len() / 2;
            let _ = socket.write_all(&payload_clone[..mid]).await;
            let _ = socket.write_all(&payload_clone[mid..]).await;
            let _ = socket.shutdown().await;
        });
        let manager = test_manager(dir.path(), &format!("http://127.0.0.1:{port}"), "0.1.0");
        let status = manager.check(false).await;
        assert_eq!(status.phase, UpdatePhase::Available);
        let pending = manager.lock_state().pending.clone().unwrap();
        let part = dir.path().join("update.part");
        let outcome = manager.download_asset(&pending, &part).await.unwrap();
        server.abort();
        assert_eq!(outcome.bytes, payload.len() as u64);
        assert_eq!(std::fs::read(&part).unwrap(), payload);
        let status = manager.status();
        assert_eq!(status.downloaded_bytes, payload.len() as u64);
        assert_eq!(status.total_bytes, Some(payload.len() as u64));
    }

    #[tokio::test]
    async fn download_rejects_checksum_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let suffix = platform_asset_suffix().expect("supported test platform");
        let payload = b"tampered".to_vec();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let asset_name = format!("LiveLoom-Recorder-0.2.0{suffix}");
        let asset_url = format!("http://127.0.0.1:{port}/asset");
        let release = release_json(
            "v0.2.0",
            &asset_name,
            &asset_url,
            payload.len(),
            Some(&format!("sha256:{}", "0".repeat(64))),
        );
        let payload_clone = payload.clone();
        let server = tokio::spawn(async move {
            for body in [release, payload_clone] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            }
        });
        let manager = test_manager(dir.path(), &format!("http://127.0.0.1:{port}"), "0.1.0");
        manager.check(false).await;
        let pending = manager.lock_state().pending.clone().unwrap();
        let part = dir.path().join("update.part");
        let error = manager.download_asset(&pending, &part).await.unwrap_err();
        server.abort();
        assert!(error.contains("SHA-256"));
    }

    #[test]
    fn apply_scripts_contain_expected_steps() {
        #[cfg(unix)]
        {
            let script = UNIX_APPLY_SCRIPT;
            assert!(script.contains("tar -xzf"));
            assert!(script.contains("nohup \"$target\" \"$@\""));
            assert!(script.contains("mv -f \"$tmp\" \"$target\""));
            assert!(script.contains("kill -0"));
        }
        #[cfg(windows)]
        {
            let script = WINDOWS_APPLY_SCRIPT;
            assert!(script.contains("Expand-Archive"));
            assert!(script.contains("Start-Process"));
            assert!(script.contains("WindowStyle = 'Hidden'"));
            assert!(script.contains("Quote-Argument"));
            assert!(script.contains("liveloom-recorder.exe"));
        }
    }
}
