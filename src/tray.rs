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
/// 与万象台 / 控制台 favicon 同一份 LiveLoom 标记：品牌蓝圆角方块上
/// 五根微微倾斜的白色竖条，中间最高、向两侧渐淡。四周留一圈透明边：
/// 小尺寸图标贴边会显得很挤。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn icon_pixels(size: u32) -> Vec<u8> {
    /// 每个像素采样的子样本数（每边）。
    const SAMPLES: u32 = 4;

    let size_f = size as f32;
    // 透明边占 1/16，剩下的区域映射到 32×32 的 favicon 画布。
    let margin = size_f / 16.0;
    let tile = size_f - margin * 2.0;

    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // 预乘 alpha 累加，最后再换回直通 alpha。
            let mut sum = [0.0f32; 4];
            for sample_y in 0..SAMPLES {
                for sample_x in 0..SAMPLES {
                    let px = x as f32 + (sample_x as f32 + 0.5) / SAMPLES as f32;
                    let py = y as f32 + (sample_y as f32 + 0.5) / SAMPLES as f32;
                    let (color, alpha) = sample_icon(px, py, margin, tile);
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

/// 五根竖条在 24×24 BrandMark 坐标系里的位置与不透明度。
/// 与 `web/src/components/BrandMark.tsx` / `favicon.svg` 同源。
#[cfg_attr(not(windows), allow(dead_code))]
const BARS: [(f32, f32, f32, f32, f32); 5] = [
    (2.4, 5.0, 7.0, 17.0, 0.45),
    (6.55, 9.15, 4.0, 20.0, 0.7),
    (10.7, 13.3, 1.0, 23.0, 1.0),
    (14.85, 17.45, 4.0, 20.0, 0.7),
    (19.0, 21.6, 7.0, 17.0, 0.45),
];

/// 32×32 画布内某一点的颜色与覆盖率（0–1）。圆角方块外完全透明。
#[cfg_attr(not(windows), allow(dead_code))]
fn sample_icon(px: f32, py: f32, margin: f32, tile: f32) -> ([f32; 3], f32) {
    const BACKGROUND: [f32; 3] = [0.0431, 0.5176, 0.9961]; // #0b84fe
    const WHITE: [f32; 3] = [1.0, 1.0, 1.0];
    // favicon 的 transform：在 32×32 画布里把 24×24 的条组放大 1.1 并居中，
    // 再绕 (12, 12) 斜切 -8°。下面按逆变换把采样点转回条组坐标。
    let inv_scale = 1.0 / 1.1;
    let offset = (32.0 - 24.0 * 1.1) / 2.0; // 2.8
    let skew_tan = (-8.0_f32).to_radians().tan();

    // 归一化到 32×32 favicon 画布。
    let u = (px - margin) / tile * 32.0;
    let v = (py - margin) / tile * 32.0;

    // 圆角半径 8（25%）：四个角用圆弧判断。
    const HALF: f32 = 16.0;
    const RADIUS: f32 = 8.0;
    let dx = (u - HALF).abs();
    let dy = (v - HALF).abs();
    let inside = if u < 0.0 || u > 32.0 || v < 0.0 || v > 32.0 {
        false
    } else if dx > HALF - RADIUS && dy > HALF - RADIUS {
        let cx = dx - (HALF - RADIUS);
        let cy = dy - (HALF - RADIUS);
        cx * cx + cy * cy <= RADIUS * RADIUS
    } else {
        true
    };
    if !inside {
        return (BACKGROUND, 0.0);
    }

    // 逆变换：32×32 → 24×24 条组坐标。
    let by = (v - offset) * inv_scale;
    let bx = (u - offset) * inv_scale - (by - 12.0) * skew_tan;

    for &(x0, x1, y0, y1, opacity) in &BARS {
        if bx >= x0 && bx <= x1 && by >= y0 && by <= y1 {
            let blend = |base: f32, top: f32| base * (1.0 - opacity) + top * opacity;
            return (
                [
                    blend(BACKGROUND[0], WHITE[0]),
                    blend(BACKGROUND[1], WHITE[1]),
                    blend(BACKGROUND[2], WHITE[2]),
                ],
                1.0,
            );
        }
    }
    (BACKGROUND, 1.0)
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
        // 正中心落在最高那根白条上：纯白、不透明。
        assert_eq!(pixel(16, 16), [255, 255, 255, 255]);
        // 靠左上角在圆角方块内、且不在条上：品牌蓝 #0b84fe。
        assert_eq!(pixel(4, 4), [11, 132, 254, 255]);
        // 最左侧条（不透明度 0.45）：白色以 0.45 叠在品牌蓝上。
        let left_bar = pixel(8, 16);
        assert_eq!(left_bar[3], 255);
        assert!((left_bar[0] as i32 - 121).abs() <= 2, "{left_bar:?}");
        assert!((left_bar[1] as i32 - 187).abs() <= 2, "{left_bar:?}");
        assert!((left_bar[2] as i32 - 254).abs() <= 2, "{left_bar:?}");
    }

    #[test]
    fn brand_mark_is_centered_and_skewed_like_the_favicon() {
        // 画布坐标直接抽样：中心 (16,16) 在中央白条上。
        let (center, alpha) = sample_icon(16.0, 16.0, 0.0, 32.0);
        assert_eq!(alpha, 1.0);
        assert_eq!(center, [1.0, 1.0, 1.0]);
        // skewX(-8) 让顶部向右偏：(24×24 里的 (12, 1)) 落在 32×32 的 x≈17.7。
        let (top_bar, alpha) = sample_icon(17.7, 4.2, 0.0, 32.0);
        assert_eq!(alpha, 1.0);
        assert_eq!(top_bar, [1.0, 1.0, 1.0]);
        // 方块之外与圆角外侧透明。
        assert_eq!(sample_icon(-1.0, 16.0, 0.0, 32.0).1, 0.0);
        assert_eq!(sample_icon(1.0, 1.0, 0.0, 32.0).1, 0.0);
    }
}
