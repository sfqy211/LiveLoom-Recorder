//! 系统托盘（仅 Windows）。
//!
//! 双击启动的用户没有一个一直开着的终端可以按 Ctrl+C：托盘图标给他们两个
//! 入口——「打开控制台」和「退出」。左键单击图标也直接打开控制台。
//!
//! 托盘图标不依赖任何外部 `.ico` 文件：像素由 [`icon_pixels`] 算出来。
//! 托盘相关的依赖（tray-icon / muda / windows-sys）只在 Windows 构建里存在，
//! Linux 容器镜像不会因此拉进 GTK、libxdo、libappindicator。
//!
//! 托盘需要一个 Win32 消息循环，它跑在专属线程上：建好图标后阻塞在
//! `GetMessageW`（不占 CPU），收到退出消息后销毁图标再退出线程。菜单与点击
//! 事件由 tray-icon 通过跨线程通道送出，两个常驻的分发线程负责把它们变成动作。

#[cfg(not(windows))]
use std::sync::Arc;
#[cfg(not(windows))]
use tokio::sync::Notify;

/// 托盘线程的句柄：`quit()` 让它收掉图标再退出。
///
/// 进程结束前要调用一次 `quit()`：不主动移除图标的话，任务栏会留下一个
/// 鼠标移上去才消失的「幽灵图标」。
#[cfg(windows)]
#[derive(Debug)]
pub struct TrayHandle {
    /// 托盘线程的系统线程号；0 表示没能初始化成功。
    thread_id: u32,
    /// 通知托盘线程退出的消息号（`RegisterWindowMessageW` 分配，保证唯一）。
    quit_message: u32,
    /// 托盘线程结束时发信号。
    done: std::sync::mpsc::Receiver<()>,
}

#[cfg(windows)]
impl TrayHandle {
    /// 通知托盘线程退出，并等它把图标收掉。
    ///
    /// 最多等 [`QUIT_TIMEOUT`]：不能让退出流程被托盘卡住。
    pub fn quit(self) {
        if self.thread_id != 0 {
            // SAFETY: 只是向本进程内的另一个线程投递一条消息，参数都是plain整数。
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
                    self.thread_id,
                    self.quit_message,
                    0,
                    0,
                );
            }
        }
        let _ = self.done.recv_timeout(platform::QUIT_TIMEOUT);
    }
}

/// 非 Windows 平台没有托盘：一个什么都不做的句柄。
#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct TrayHandle;

#[cfg(not(windows))]
impl TrayHandle {
    pub fn quit(self) {}
}

/// 用系统默认浏览器打开一个地址。
///
/// Windows 上先走 `open`，失败再用 `ShellExecuteW` 兜底；其它桌面平台用系统
/// 自带的打开命令。没有图形界面的环境（容器）里只记一条日志。
pub fn open_console(url: &str) {
    match open_url(url) {
        Ok(()) => {}
        Err(error) => {
            tracing::warn!("无法打开浏览器：{error}；请手动访问 {url}");
        }
    }
}

#[cfg(windows)]
fn open_url(url: &str) -> Result<(), String> {
    if open::that(url).is_ok() {
        return Ok(());
    }
    // `open` 在 Windows 上靠 `cmd /C start`，个别受限环境会被策略拦下：直接调 Shell。
    if platform::shell_open(url) {
        return Ok(());
    }
    Err("系统没有为 http 地址关联默认浏览器".to_string())
}

#[cfg(all(not(windows), target_os = "macos"))]
fn open_url(url: &str) -> Result<(), String> {
    launch("open", url)
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn open_url(url: &str) -> Result<(), String> {
    launch("xdg-open", url)
}

#[cfg(not(windows))]
fn launch(program: &str, url: &str) -> Result<(), String> {
    std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("{program} 启动失败：{error}"))
}

/// 创建系统托盘图标，菜单里有「打开控制台」与「退出」。
///
/// 「退出」通过 `shutdown` 通知主循环做优雅关闭。控制台地址固定是
/// `http://127.0.0.1:<port>`：托盘图标只在本机有意义。
///
/// # 非 Windows
///
/// 什么也不做，只在日志里写明控制台地址——容器与服务器上没有托盘可用。
#[cfg(not(windows))]
pub fn spawn_tray(port: u16, shutdown: Arc<Notify>) -> TrayHandle {
    let _ = shutdown;
    tracing::info!(
        target: "liveloom_recorder::tray",
        "当前平台没有系统托盘；控制台地址：http://127.0.0.1:{port}"
    );
    TrayHandle
}

/// 生成托盘图标的像素（RGBA，每个像素 4 字节，行优先，左上角起）。
///
/// 一块圆角方块，上面是三横三竖交织的「线」——织机上经纬交错的样子。
/// 四周留一圈透明边：小尺寸图标贴边会显得很挤。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn icon_pixels(size: u32) -> Vec<u8> {
    /// 每个像素采样的子样本数（每边）。
    const SAMPLES: u32 = 4;

    let size_f = size as f32;
    // 外面留 1/16 的透明边。
    let margin = size_f / 16.0;
    let (left, top) = (margin, margin);
    let (right, bottom) = (size_f - margin, size_f - margin);
    // 圆角半径取边长的 22%。
    let radius = size_f * 0.22;
    // 线画在 22%、50%、78% 三条等分线上，粗细为边长的 9%。
    let threads = [0.22, 0.50, 0.78];
    let thread_width = size_f * 0.09;

    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // 预乘 alpha 累加，最后再换回直通 alpha。
            let mut sum = [0.0f32; 4];
            for sample_y in 0..SAMPLES {
                for sample_x in 0..SAMPLES {
                    let px = x as f32 + (sample_x as f32 + 0.5) / SAMPLES as f32;
                    let py = y as f32 + (sample_y as f32 + 0.5) / SAMPLES as f32;
                    let (color, alpha) = sample_icon(
                        px,
                        py,
                        left,
                        top,
                        right,
                        bottom,
                        radius,
                        &threads,
                        thread_width,
                    );
                    sum[0] += color[0] * alpha;
                    sum[1] += color[1] * alpha;
                    sum[2] += color[2] * alpha;
                    sum[3] += alpha;
                }
            }
            let samples = (SAMPLES * SAMPLES) as f32;
            let coverage = sum[3] / samples;
            // 存直通 alpha：tray-icon 在 Windows 上会自己转成 BGRA。
            let channel = |index: usize| -> u8 {
                if coverage <= 0.0 {
                    0
                } else {
                    (sum[index] / samples / coverage * 255.0)
                        .round()
                        .clamp(0.0, 255.0) as u8
                }
            };
            rgba.extend_from_slice(&[
                channel(0),
                channel(1),
                channel(2),
                (coverage * 255.0).round().clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    rgba
}

/// 圆角方块内某一点的颜色与覆盖率（0–1）。方块外完全透明。
#[cfg_attr(not(windows), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn sample_icon(
    px: f32,
    py: f32,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    radius: f32,
    threads: &[f32],
    thread_width: f32,
) -> ([f32; 3], f32) {
    const BACKGROUND: [f32; 3] = [0.984, 0.447, 0.600];
    const HORIZONTAL: [f32; 3] = [1.000, 0.980, 0.949];
    const VERTICAL: [f32; 3] = [0.118, 0.133, 0.208];

    // 到方块边缘的有符号距离：负数在里面。四个圆角单独算。
    let corner_x = (left + radius - px).max(px - (right - radius));
    let corner_y = (top + radius - py).max(py - (bottom - radius));
    let inside = if corner_x > 0.0 && corner_y > 0.0 {
        // 圆角区域：到圆心的距离不超过半径。
        corner_x * corner_x + corner_y * corner_y <= radius * radius
    } else {
        px >= left && px <= right && py >= top && py <= bottom
    };
    if !inside {
        return (BACKGROUND, 0.0);
    }
    // 离哪条横线、哪条竖线最近。
    let nearest = |position: f32| -> (usize, f32) {
        threads
            .iter()
            .enumerate()
            .map(|(index, thread)| (index, (position - (left + thread * (right - left))).abs()))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or((0, f32::MAX))
    };
    let (row, distance_y) = nearest(py);
    let (column, distance_x) = nearest(px);
    let half = thread_width / 2.0;
    let on_horizontal = distance_y <= half;
    let on_vertical = distance_x <= half;
    let color = match (on_horizontal, on_vertical) {
        // 交点处轮流上下：这个交点横线压住竖线，下个交点换过来，这才是「织」。
        (true, true) if (row + column) % 2 == 0 => HORIZONTAL,
        (true, true) => VERTICAL,
        (true, false) => HORIZONTAL,
        (false, true) => VERTICAL,
        (false, false) => BACKGROUND,
    };
    (color, 1.0)
}

#[cfg(windows)]
mod platform {
    use super::TrayHandle;
    use std::{
        ffi::OsStr,
        os::windows::ffi::OsStrExt as _,
        ptr,
        sync::{mpsc, OnceLock, RwLock},
        time::Duration,
    };
    use tokio::sync::Notify;
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
        Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    };
    use windows_sys::Win32::{
        Foundation::HWND,
        System::Threading::GetCurrentThreadId,
        UI::{
            Shell::ShellExecuteW,
            WindowsAndMessaging::{
                DispatchMessageW, GetMessageW, PostThreadMessageW, RegisterWindowMessageW,
                TranslateMessage, MSG, SW_SHOWNORMAL,
            },
        },
    };

    /// 菜单项的标识。
    const MENU_OPEN: &str = "liveloom.open-console";
    const MENU_QUIT: &str = "liveloom.quit";
    const TOOLTIP: &str = "LiveLoom Recorder";
    /// 图标的固定身份。Windows 按它记住「这个图标是收纳还是常驻」，
    /// 换了版本、换了路径也不会丢。
    const TRAY_GUID: u128 = 0x9f3c_1a7e_52b4_4d8e_a6c1_7b2f_0d4e_5a61;
    /// 托盘线程退出前最多等多久。
    pub(super) const QUIT_TIMEOUT: Duration = Duration::from_secs(3);
    /// 托盘初始化（注册窗口类、创建图标）最多等多久。
    const READY_TIMEOUT: Duration = Duration::from_secs(10);

    /// 托盘菜单里能触发的动作。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum TrayAction {
        /// 打开控制台。
        Open,
        /// 退出程序。
        Quit,
    }

    /// 当前安装的动作处理函数。
    type TrayHandler = std::sync::Arc<dyn Fn(TrayAction) + Send + Sync>;

    /// 事件分发线程只起一次，动作交给「当前」的处理函数。
    static DISPATCHERS: OnceLock<()> = OnceLock::new();
    static HANDLER: RwLock<Option<TrayHandler>> = RwLock::new(None);

    /// 创建系统托盘图标，菜单里有「打开控制台」与「退出」。
    pub fn spawn_tray(port: u16, shutdown: std::sync::Arc<Notify>) -> TrayHandle {
        // 用系统分配的消息号通知托盘线程退出：不会和 tray-icon 自己的消息撞车。
        let quit_name: Vec<u16> = OsStr::new("LiveLoomRecorder.TrayQuit")
            .encode_wide()
            .chain(Some(0))
            .collect();
        let quit_message = unsafe { RegisterWindowMessageW(quit_name.as_ptr()) };
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("liveloom-tray".into())
            .spawn(move || {
                run_tray(port, shutdown, quit_message, &ready_tx);
                let _ = done_tx.send(());
            });
        if let Err(error) = spawned {
            tracing::warn!("无法启动托盘线程：{error}；控制台地址：http://127.0.0.1:{port}");
            // done_rx 永远等不到信号：给一个已经关掉的通道。
            return TrayHandle {
                thread_id: 0,
                quit_message,
                done: mpsc::channel().1,
            };
        }
        let thread_id = match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(thread_id)) => {
                tracing::info!(
                    target: "liveloom_recorder::tray",
                    "系统托盘已启动：左键打开控制台，右键弹出菜单"
                );
                thread_id
            }
            Ok(Err(error)) => {
                tracing::warn!("系统托盘初始化失败：{error}；控制台地址：http://127.0.0.1:{port}");
                0
            }
            Err(_) => {
                tracing::warn!("系统托盘初始化超时；控制台地址：http://127.0.0.1:{port}");
                0
            }
        };
        TrayHandle {
            thread_id,
            quit_message,
            done: done_rx,
        }
    }

    /// 托盘线程的主体：建图标、起分发线程、跑消息循环，最后收掉图标。
    ///
    /// 图标的隐藏窗口属于创建它的线程，所以消息循环与销毁都必须在同一线程上。
    fn run_tray(
        port: u16,
        shutdown: std::sync::Arc<Notify>,
        quit_message: u32,
        ready: &mpsc::Sender<Result<u32, String>>,
    ) {
        let thread_id = unsafe { GetCurrentThreadId() };
        let tray = match build_tray(port, shutdown, thread_id, quit_message) {
            Ok(tray) => tray,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let _ = ready.send(Ok(thread_id));
        ensure_dispatchers();
        pump_messages(quit_message);
        // 离开消息循环：drop 托盘图标（移除图标并销毁隐藏窗口）。
        drop(tray);
    }

    /// 创建托盘图标与菜单，并把菜单动作接到 `shutdown` 上。
    fn build_tray(
        port: u16,
        shutdown: std::sync::Arc<Notify>,
        thread_id: u32,
        quit_message: u32,
    ) -> Result<tray_icon::TrayIcon, String> {
        let icon = Icon::from_rgba(super::icon_pixels(32), 32, 32)
            .map_err(|error| format!("生成托盘图标失败：{error}"))?;
        let menu = Menu::new();
        let open = MenuItem::with_id(MENU_OPEN, "打开控制台", true, None);
        let quit = MenuItem::with_id(MENU_QUIT, "退出", true, None);
        menu.append_items(&[&open, &PredefinedMenuItem::separator(), &quit])
            .map_err(|error| format!("创建托盘菜单失败：{error}"))?;
        let tray = TrayIconBuilder::new()
            .with_tooltip(TOOLTIP)
            .with_icon(icon)
            .with_menu(Box::new(menu))
            // 左键直接打开控制台，右键才弹菜单。
            .with_menu_on_left_click(false)
            .with_guid(TRAY_GUID)
            .build()
            .map_err(|error| format!("创建托盘图标失败：{error}"))?;
        *HANDLER
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(std::sync::Arc::new(move |action| match action {
                TrayAction::Open => {
                    super::open_console(&format!("http://127.0.0.1:{port}"));
                }
                TrayAction::Quit => {
                    // 先通知主循环做优雅关闭，再让自己退出消息循环、收掉图标。
                    shutdown.notify_one();
                    // SAFETY: 向本进程内的托盘线程投递一条消息，参数都是普通整数。
                    unsafe {
                        PostThreadMessageW(thread_id, quit_message, 0, 0);
                    }
                }
            }));
        Ok(tray)
    }

    /// 阻塞式消息循环。收到 `quit_message` 或 `WM_QUIT` 时返回。
    fn pump_messages(quit_message: u32) {
        let mut message: MSG = unsafe { std::mem::zeroed() };
        loop {
            // 返回值：-1 出错，0 表示 WM_QUIT，其它表示取到一条消息。
            // SAFETY: 参数都是有效的出参指针与过滤范围。
            let status = unsafe { GetMessageW(&mut message, HWND::default(), 0, 0) };
            if status <= 0 || message.message == quit_message {
                break;
            }
            // SAFETY: message 是刚由 GetMessageW 填好的合法消息。
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    /// 起两个常驻线程，把菜单与点击事件翻译成动作。整个进程只起一次。
    fn ensure_dispatchers() {
        DISPATCHERS.get_or_init(|| {
            let spawn = |name: &str, body: Box<dyn FnOnce() + Send + 'static>| {
                if let Err(error) = std::thread::Builder::new().name(name.into()).spawn(body) {
                    tracing::warn!("无法启动托盘事件线程：{error}");
                }
            };
            spawn(
                "liveloom-tray-menu",
                Box::new(|| {
                    // 通道断了（发送端全没了）就退出线程。
                    while let Ok(event) = MenuEvent::receiver().recv() {
                        let action = match event.id().0.as_str() {
                            MENU_OPEN => Some(TrayAction::Open),
                            MENU_QUIT => Some(TrayAction::Quit),
                            _ => None,
                        };
                        if let Some(action) = action {
                            dispatch(action);
                        }
                    }
                }),
            );
            spawn(
                "liveloom-tray-clicks",
                Box::new(|| {
                    // 通道断了（发送端全没了）就退出线程。
                    while let Ok(event) = TrayIconEvent::receiver().recv() {
                        // 双击的第一次单击已经打开了控制台，这里不再处理 DoubleClick。
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            dispatch(TrayAction::Open);
                        }
                    }
                }),
            );
        });
    }

    fn dispatch(action: TrayAction) {
        // 先把处理函数克隆出来再调用：不能在持锁状态下跑它。
        let handler = HANDLER
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(handler) = handler {
            handler(action);
        }
    }

    /// 直接调 Shell 打开一个地址。成功时返回 true。
    pub fn shell_open(url: &str) -> bool {
        let operation: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
        // SAFETY: 两个字符串都以 NUL 结尾；其余参数为空指针，表示用默认值。
        let result = unsafe {
            ShellExecuteW(
                HWND::default(),
                operation.as_ptr(),
                target.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // Shell 的约定：返回值大于 32 表示成功。
        result as isize > 32
    }
}

#[cfg(windows)]
pub use platform::spawn_tray;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_pixels_have_the_right_shape_and_transparent_corners() {
        let size = 32;
        let rgba = icon_pixels(size);
        assert_eq!(rgba.len(), (size * size * 4) as usize);
        let pixel = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * size as usize + x) * 4;
            rgba[offset..offset + 4].try_into().unwrap()
        };
        // 四个角在留白里：完全透明。
        for (x, y) in [(0, 0), (31, 0), (0, 31), (31, 31)] {
            assert_eq!(pixel(x, y)[3], 0, "角 ({x}, {y}) 应该是透明的");
        }
        // 正中心不透明，且是某条线或背景的颜色（三者都是不透明的纯色）。
        let center = pixel(16, 16);
        assert_eq!(center[3], 255);
        // 中间那条竖线（x = 50%）在没有横线的位置应该是深蓝。
        let vertical = pixel(16, 10);
        assert_eq!(vertical, [30, 34, 53, 255]);
        // 中间那条横线在没有竖线的位置应该是米白。
        let horizontal = pixel(10, 16);
        assert_eq!(horizontal, [255, 250, 242, 255]);
        // 既不在横线上也不在竖线上：背景粉。
        let background = pixel(12, 4);
        assert_eq!(background, [251, 114, 153, 255]);
    }

    #[test]
    fn threads_alternate_over_and_under_at_intersections() {
        let size = 100.0;
        let (left, top, right, bottom) = (0.0, 0.0, size, size);
        let threads = [0.22, 0.50, 0.78];
        let width = 9.0;
        let at =
            |x: f32, y: f32| sample_icon(x, y, left, top, right, bottom, 22.0, &threads, width);
        let horizontal = [1.0, 0.980, 0.949];
        let vertical = [0.118, 0.133, 0.208];
        // (0,0) 号交点：横线在上面；(0,1) 号交点：竖线在上面。
        assert_eq!(at(22.0, 22.0).0, horizontal);
        assert_eq!(at(50.0, 22.0).0, vertical);
        assert_eq!(at(78.0, 22.0).0, horizontal);
        assert_eq!(at(22.0, 50.0).0, vertical);
        // 方块之外透明。
        assert_eq!(at(-1.0, 5.0).1, 0.0);
        assert_eq!(at(5.0, 101.0).1, 0.0);
    }
}
