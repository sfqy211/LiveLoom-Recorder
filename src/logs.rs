//! 运行日志：终端与 Web 控制台共用同一条日志流。
//!
//! 所有日志都走 `tracing`，由两层订阅器分别落地：
//!
//! - 一层写到 stderr：终端、`docker logs`、双击启动的控制台窗口里都能看到；
//! - 一层写进环形缓冲区 [`LogBuffer`]：Web 控制台的「日志」页从这里读。
//!
//! danmaku-kit 这类第三方库用的是 `log` 宏而不是 `tracing`，所以这里顺手用
//! `LogTracer` 把 `log` 记录桥接进来——否则房间信息补全失败之类的告警只会在
//! 终端里一闪而过，控制台里根本看不到完整的错误链。
//!
//! 缓冲区只保留最近 500 条：它是「现在发生了什么」的观察窗口，不是日志归档。
//! 需要长期留存的日志请重定向 stderr。

use std::{
    collections::VecDeque,
    fmt,
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use tracing::{field::Visit, Event, Subscriber};
use tracing_subscriber::{
    layer::{Context, SubscriberExt},
    util::SubscriberInitExt,
    EnvFilter, Layer,
};

/// 控制台日志页保留的条数。
pub const DEFAULT_CAPACITY: usize = 500;

/// 默认过滤规则：自身与第三方库保持 info，连接层逐条连接的噪音降到 warn。
///
/// `RUST_LOG` 设置了就以它为准。
const DEFAULT_DIRECTIVES: &str = "info,hyper=warn,hyper_util=warn,reqwest=warn,rustls=warn,tungstenite=warn,tokio_tungstenite=warn,h2=warn";

/// 一条日志。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LogEntry {
    /// 单调递增的序号。客户端用上一页最后一条的 `seq` 作为下一页的 `after`。
    pub seq: u64,
    pub timestamp_ms: i64,
    /// `TRACE` / `DEBUG` / `INFO` / `WARN` / `ERROR`。
    pub level: String,
    /// 日志来源，通常是发日志的模块名。
    pub target: String,
    pub message: String,
}

struct Ring {
    entries: VecDeque<LogEntry>,
    next_seq: u64,
}

/// 线程安全的环形缓冲区。
///
/// 多个录制任务并发写、Web 请求并发读，用一把短临界区的互斥锁就够：
/// 每次写入只是 `push_back` 加一次可能的 `pop_front`。
pub struct LogBuffer {
    capacity: usize,
    ring: Mutex<Ring>,
}

impl LogBuffer {
    /// 容量至少为 1：容量为 0 的缓冲区会让 `since` 永远返回空，没有意义。
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            ring: Mutex::new(Ring {
                entries: VecDeque::new(),
                next_seq: 1,
            }),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 当前保留的条数（不超过容量）。
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 追加一条日志，返回它的序号。
    pub fn push(&self, level: &str, target: &str, message: impl Into<String>) -> u64 {
        let mut ring = self.lock();
        let seq = ring.next_seq;
        ring.next_seq += 1;
        ring.entries.push_back(LogEntry {
            seq,
            timestamp_ms: now_ms(),
            level: level.to_string(),
            target: target.to_string(),
            message: message.into(),
        });
        while ring.entries.len() > self.capacity {
            ring.entries.pop_front();
        }
        seq
    }

    /// 取序号大于 `after_seq` 的日志，最多 `limit` 条，按时间升序。
    ///
    /// `after_seq = 0` 即从头开始。旧日志被挤出缓冲区后序号会出现跳空，
    /// 客户端据此能知道中间丢了多少条。
    pub fn since(&self, after_seq: u64, limit: usize) -> Vec<LogEntry> {
        self.lock()
            .entries
            .iter()
            .filter(|entry| entry.seq > after_seq)
            .take(limit)
            .cloned()
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Ring> {
        // 日志线程 panic 不应该让后续日志全部失效：锁里的数据结构始终是完整的。
        self.ring
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl fmt::Debug for LogBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogBuffer")
            .field("capacity", &self.capacity)
            .field("len", &self.len())
            .finish()
    }
}

/// 当前 Unix 毫秒。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

static GLOBAL: OnceLock<Arc<LogBuffer>> = OnceLock::new();
static INSTALLED: OnceLock<()> = OnceLock::new();

/// 进程级日志缓冲区。
///
/// Web 控制台读的就是这一份；[`init`] 初始化订阅器时写入的也是它。
pub fn global() -> Arc<LogBuffer> {
    GLOBAL
        .get_or_init(|| Arc::new(LogBuffer::new(DEFAULT_CAPACITY)))
        .clone()
}

/// 初始化日志：stderr + 进程级缓冲区，并把 `log` 桥接进 `tracing`。
///
/// 可以重复调用，只有第一次生效。返回进程级缓冲区，供 Web 状态注入。
pub fn init() -> Arc<LogBuffer> {
    let buffer = global();
    INSTALLED.get_or_init(|| install(buffer.clone()));
    buffer
}

fn install(buffer: Arc<LogBuffer>) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_DIRECTIVES));
    let stderr = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_writer(std::io::stderr);
    let console = BufferLayer {
        buffer: buffer.clone(),
    };
    // 测试进程里可能已经装过全局订阅器，装不上就算了：缓冲区照常可用。
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stderr)
        .with(console)
        .try_init();
    let _ = tracing_log::LogTracer::init();

    // 任务 panic 默认只打到 stderr。也留一条到缓冲区，控制台里才看得到
    // 「某个房间为什么突然停了」。这里直接写缓冲区而不走 tracing，
    // 避免在 panic 钩子里再触发日志逻辑。
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        buffer.push("ERROR", "panic", info.to_string());
        previous(info);
    }));
}

/// 把 `tracing` 事件格式化后写进缓冲区。
struct BufferLayer {
    buffer: Arc<LogBuffer>,
}

impl<S> Layer<S> for BufferLayer
where
    S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let metadata = event.metadata();
        self.buffer.push(
            &metadata.level().to_string(),
            metadata.target(),
            visitor.finish(),
        );
    }
}

/// 把事件的字段拼成一行可读文本。
///
/// `message` 字段直接作为正文，其余字段以 `键=值` 追加在括号里：
/// `Room 527206: 连接断开 (room_id=527206)`。
#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

impl MessageVisitor {
    fn record_named(&mut self, name: &str, value: String) {
        if name == "message" {
            if !self.message.is_empty() {
                self.message.push(' ');
            }
            self.message.push_str(&value);
        } else {
            self.fields
                .push(format!("{}={}", name, redact(name, &value)));
        }
    }

    fn finish(self) -> String {
        if self.fields.is_empty() {
            self.message
        } else {
            format!("{} ({})", self.message, self.fields.join(" "))
        }
    }
}

impl Visit for MessageVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record_named(field.name(), value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        // `%` 格式化的值与字符串字面量走 Debug 时都不带引号（tracing 的约定），
        // 所以这里统一按 Debug 渲染，正文不会多出一对引号。
        self.record_named(field.name(), format!("{value:?}"));
    }
}

/// 日志字段里不该出现的凭据一律打码。
///
/// 这是一道兜底：日志会出现在浏览器里，可能被截图分享。正常代码不会把令牌
/// 写进日志，但字段名一旦是这些，就在这里直接抹掉，避免哪天顺手打进去。
fn redact(field: &str, value: &str) -> String {
    const SENSITIVE: [&str; 7] = [
        "cookie",
        "sessdata",
        "bili_jct",
        "token",
        "node_token",
        "api_key",
        "password",
    ];
    let lowered = field.to_ascii_lowercase();
    if SENSITIVE.contains(&lowered.as_str()) {
        "****".to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_newest_entries() {
        let buffer = LogBuffer::new(3);
        for i in 1..=5 {
            buffer.push("INFO", "test", format!("entry {i}"));
        }
        // 容量 3：只留最后三条，序号不回退。
        let entries = buffer.since(0, 100);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![3, 4, 5]
        );
        assert_eq!(entries[0].message, "entry 3");
        assert_eq!(buffer.len(), 3);
    }

    #[test]
    fn since_respects_cursor_and_limit() {
        let buffer = LogBuffer::new(100);
        for i in 1..=10 {
            buffer.push("INFO", "test", format!("entry {i}"));
        }
        // 游标之后按时间升序
        let page = buffer.since(7, 100);
        assert_eq!(
            page.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![8, 9, 10]
        );
        // limit 截断
        assert_eq!(buffer.since(0, 4).len(), 4);
        assert_eq!(buffer.since(0, 4)[3].seq, 4);
        // 已被挤出缓冲区的序号：跳空
        let small = LogBuffer::new(2);
        for i in 1..=6 {
            small.push("INFO", "test", format!("entry {i}"));
        }
        let entries = small.since(2, 100);
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![5, 6]
        );
        assert_eq!(small.since(6, 100).len(), 0);
    }

    #[test]
    fn entries_carry_level_target_and_timestamp() {
        let buffer = LogBuffer::new(10);
        let before = now_ms();
        buffer.push(
            "WARN",
            "liveloom_recorder::runtime",
            "房间 527206 等待可用账号",
        );
        let entry = &buffer.since(0, 10)[0];
        assert_eq!(entry.level, "WARN");
        assert_eq!(entry.target, "liveloom_recorder::runtime");
        assert_eq!(entry.message, "房间 527206 等待可用账号");
        assert!(entry.timestamp_ms >= before);
        // 序号从 1 开始，0 是合法的「从头读」游标。
        assert_eq!(entry.seq, 1);
    }

    #[test]
    fn capacity_of_zero_is_clamped_to_one() {
        let buffer = LogBuffer::new(0);
        assert_eq!(buffer.capacity(), 1);
        buffer.push("INFO", "test", "only");
        assert_eq!(buffer.since(0, 10).len(), 1);
    }

    #[test]
    fn concurrent_writers_keep_a_contiguous_sequence() {
        let buffer = Arc::new(LogBuffer::new(500));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let buffer = buffer.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        buffer.push("INFO", "test", "x");
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        // 8 × 200 条全部写过，序号连续；缓冲区只留最后 500 条。
        let entries = buffer.since(0, 1000);
        assert_eq!(entries.len(), 500);
        assert_eq!(entries[0].seq, 1_600 - 500 + 1);
        assert_eq!(entries[499].seq, 1_600);
        assert!(
            entries
                .windows(2)
                .all(|pair| pair[0].seq + 1 == pair[1].seq),
            "序号必须连续"
        );
    }

    #[test]
    fn visitor_formats_message_and_fields() {
        let mut visitor = MessageVisitor::default();
        visitor.record_named("message", "Room 527206: 连接断开".to_string());
        visitor.record_named("room_id", "527206".to_string());
        assert_eq!(visitor.finish(), "Room 527206: 连接断开 (room_id=527206)");

        // 没有任何字段的事件不会 panic，只是正文为空。
        assert_eq!(MessageVisitor::default().finish(), "");

        let mut plain = MessageVisitor::default();
        plain.record_named("message", "只有正文".to_string());
        assert_eq!(plain.finish(), "只有正文");
    }

    #[test]
    fn sensitive_fields_are_redacted() {
        let mut visitor = MessageVisitor::default();
        visitor.record_named("message", "settings updated".to_string());
        visitor.record_named("node_token", "lln_secret_value".to_string());
        visitor.record_named("room_id", "7".to_string());
        assert_eq!(
            visitor.finish(),
            "settings updated (node_token=**** room_id=7)"
        );
    }

    #[test]
    fn tracing_events_are_mirrored_into_the_buffer() {
        // 端到端走一遍 tracing → Layer → 缓冲区，确认字段与正文都被格式化。
        let buffer = Arc::new(LogBuffer::new(10));
        let layer = BufferLayer {
            buffer: buffer.clone(),
        };
        let subscriber = tracing_subscriber::registry().with(layer);
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::info!(
            target: "liveloom_recorder::runtime",
            room = 527206u64,
            "Room 527206: 分配到账号 42"
        );
        let entries = buffer.since(0, 10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].level, "INFO");
        assert_eq!(entries[0].target, "liveloom_recorder::runtime");
        assert_eq!(
            entries[0].message,
            "Room 527206: 分配到账号 42 (room=527206)"
        );
    }
}
