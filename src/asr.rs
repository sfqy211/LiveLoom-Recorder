//! OpenAI 兼容的转写 / 对话客户端，以及直播音频的 ffmpeg 切块。
//!
//! 两部分：
//!
//! 1. **模型客户端** [`OpenAiModelClient`]：`/audio/transcriptions` 与
//!    `/chat/completions`。`multipart/form-data` 由 [`build_multipart`] 手工拼，
//!    不依赖 reqwest 的 `multipart` 特性；429 / 5xx / 超时按退避重试（遵守
//!    `Retry-After`），400 / 401 / 403 / 404 / 413 不重试；响应体有上限，
//!    异常上游撑不爆内存；错误信息里出现的 API key 一律换成掩码。
//! 2. **音频切块** [`capture_audio_chunk`]：ffmpeg 从直播流里抓一段音频
//!    （16 kHz 单声道 48 kbps MP3），顺手用 `silencedetect` 找出静音区间。
//!    整块几乎没有声音的分片就不送去转写，省额度也省时间。
//! 3. **本地识别音频辅助**：把分片 MP3 解码成 16 kHz 单声道 f32
//!    （[`decode_audio_file_to_mono16k`]），以及供本地流式模型使用的连续 PCM 流
//!    （[`start_pcm_stream`]）。
//!
//! 分片抓取用 `std::process` 起 ffmpeg，由 [`FfmpegChild`] 在析构时兜底杀掉并
//! 回收；连续 PCM 流用 tokio 的 process 特性起子进程，析构时 `kill_on_drop`。
//! 硬超时、任务被取消都不会留下僵尸进程。分片逻辑与 `biliup` 的
//! `auto_clip/audio.rs` 同源（静音判定、切块区间）。

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, Command, Stdio},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::StatusCode;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use tracing::warn;

use crate::pipeline::{AiAnalysisConfig, AudioSubtitleConfig, Secret, SubtitleSegment};

// ---------------------------------------------------------------------------
// 静音检测与切块区间
// ---------------------------------------------------------------------------

/// 音频低于这个音量、且持续这么久，算静音。
///
/// 这是能量阈值，不是真正的人声检测：背景音乐、游戏音效不会被当成静音。
pub const SILENCE_FILTER: &str = "silencedetect=noise=-35dB:d=2";
/// 语音区间两侧各留一点静音，免得切掉字头字尾。
pub const PAD_MS: i64 = 300;
/// 整块语音加起来不足这个时长的分片算「静音分片」，不送转写。
pub const SILENT_CHUNK_MAX_SPEECH_MS: i64 = 500;
/// 区间边界对齐到 10 ms（一帧音频）。
const FRAME_MS: i64 = 10;

/// 段内时间区间 `[from_ms, to_ms)`，相对音频块起点。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub from_ms: i64,
    pub to_ms: i64,
}

impl Span {
    pub fn new(from_ms: i64, to_ms: i64) -> Self {
        Self { from_ms, to_ms }
    }

    pub fn len_ms(&self) -> i64 {
        (self.to_ms - self.from_ms).max(0)
    }
}

/// 解析 `silencedetect` 的输出。
///
/// 最后一段静音一直到结尾、ffmpeg 没报 `silence_end` 时补到 `duration_ms`；
/// 超出音频时长的部分一并截掉。
pub fn parse_silences(stderr: &str, duration_ms: i64) -> Vec<Span> {
    let mut silences = Vec::new();
    let mut start = None;
    for line in stderr.lines() {
        if let Some(at) = number_after(line, "silence_start:") {
            start = Some(at);
        } else if let Some(end) = number_after(line, "silence_end:") {
            let from = start.take().unwrap_or(0);
            silences.push(Span::new(
                from.clamp(0, duration_ms),
                end.clamp(0, duration_ms),
            ));
        }
    }
    if let Some(from) = start {
        silences.push(Span::new(from.clamp(0, duration_ms), duration_ms));
    }
    silences.retain(|span| span.len_ms() > 0);
    silences
}

/// `…silence_start: 12.0233` → 12023（毫秒）。
fn number_after(line: &str, label: &str) -> Option<i64> {
    let rest = &line[line.find(label)? + label.len()..];
    let value: f64 = rest.split_whitespace().next()?.parse().ok()?;
    Some((value * 1000.0).round() as i64)
}

/// 静音以外的部分，两侧各留 `pad_ms`，对齐到 10 ms 一帧。
///
/// 相邻或重叠的语音区间会合并：两段静音之间只隔 0.4 秒，不该切成两条。
pub fn speech_spans(silences: &[Span], duration_ms: i64, pad_ms: i64) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    let mut from = 0;
    let mut push = |raw_from: i64, raw_to: i64| {
        if raw_to <= raw_from {
            return;
        }
        let span = Span::new(
            floor_frame((raw_from - pad_ms).max(0)),
            ceil_frame((raw_to + pad_ms).min(duration_ms)),
        );
        match spans.last_mut() {
            Some(last) if span.from_ms <= last.to_ms => last.to_ms = last.to_ms.max(span.to_ms),
            _ => spans.push(span),
        }
    };
    for silence in silences {
        push(from, silence.from_ms);
        from = from.max(silence.to_ms);
    }
    push(from, duration_ms);
    spans
}

fn floor_frame(ms: i64) -> i64 {
    ms / FRAME_MS * FRAME_MS
}

fn ceil_frame(ms: i64) -> i64 {
    (ms + FRAME_MS - 1) / FRAME_MS * FRAME_MS
}

/// 整块是否算静音：语音区间加起来不足 [`SILENT_CHUNK_MAX_SPEECH_MS`]。
pub fn is_chunk_silent(speech_spans: &[Span]) -> bool {
    let speech_ms: i64 = speech_spans.iter().map(Span::len_ms).sum();
    speech_ms < SILENT_CHUNK_MAX_SPEECH_MS
}

// ---------------------------------------------------------------------------
// multipart/form-data
// ---------------------------------------------------------------------------

/// 手工拼一个 `multipart/form-data` 请求体，返回 `(boundary, body)`。
///
/// 不依赖 reqwest 的 `multipart` 特性（本 crate 没开，也就不必为它多拉一堆
/// 依赖）：格式就是 RFC 2046 规定的那几行。字段名、文件名里的引号和换行按
/// WHATWG 的规则转义成 `%22` / `%0D` / `%0A`，字段的值原样写进去。
///
/// boundary 是随机 UUID；万一它恰好出现在载荷里（概率可以忽略），会重新生成，
/// 保证按 boundary 切分时不会把音频切开。
pub fn build_multipart(
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    content_type: &str,
    bytes: &[u8],
) -> (String, Vec<u8>) {
    loop {
        let boundary = format!("liveloom-{}", uuid::Uuid::new_v4().simple());
        // 碰撞检查必须针对原始载荷，不能对拼好的 body 做 `contains`——
        // body 里本来就有 `--{boundary}` 分隔符，那样会永远命中而无限循环。
        let needle = boundary.as_bytes();
        let collides = fields.iter().any(|(name, value)| {
            contains(name.as_bytes(), needle) || contains(value.as_bytes(), needle)
        }) || contains(file_field.as_bytes(), needle)
            || contains(filename.as_bytes(), needle)
            || contains(content_type.as_bytes(), needle)
            || contains(bytes, needle);
        if collides {
            continue;
        }
        let mut body = Vec::with_capacity(bytes.len() + 512);
        for (name, value) in fields {
            push_part(&mut body, &boundary, name, None, None, value.as_bytes());
        }
        push_part(
            &mut body,
            &boundary,
            file_field,
            Some(filename),
            Some(content_type),
            bytes,
        );
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        return (boundary, body);
    }
}

fn push_part(
    body: &mut Vec<u8>,
    boundary: &str,
    name: &str,
    filename: Option<&str>,
    content_type: Option<&str>,
    value: &[u8],
) {
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    let mut disposition = format!(
        "Content-Disposition: form-data; name=\"{}\"",
        escape_form_text(name)
    );
    if let Some(filename) = filename {
        disposition.push_str(&format!("; filename=\"{}\"", escape_form_text(filename)));
    }
    body.extend_from_slice(disposition.as_bytes());
    body.extend_from_slice(b"\r\n");
    if let Some(content_type) = content_type {
        body.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
    }
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(value);
    body.extend_from_slice(b"\r\n");
}

/// 表单字段名 / 文件名里的 `"`、CR、LF 按 WHATWG 的规则转义。
fn escape_form_text(text: &str) -> String {
    text.replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

// ---------------------------------------------------------------------------
// token 估算
// ---------------------------------------------------------------------------

/// 粗估一段文字的 token 数：按 1.5 个字符折 1 个 token。
///
/// 中英混排的 JSON 大致落在这个比例附近。它只用于预算和「服务没报 usage」时的
/// 兜底，宁可高估：纯英文实际约 4 字符一个 token，这里会多算一倍多。
pub fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).saturating_mul(2).div_ceil(3)
}

// ---------------------------------------------------------------------------
// 接口地址
// ---------------------------------------------------------------------------

/// 一个 OpenAI 兼容服务上的一个模型。
///
/// `base_url` 形如 `https://api.openai.com/v1`（末尾带不带斜杠都行）。
/// `api_key` 用 [`Secret`] 包装：不实现 `Serialize`，`Debug` 只输出打码值，
/// 错误信息里出现的原始 key 也会被 [`Self::scrub`] 换掉。
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub base_url: String,
    pub api_key: Secret,
    pub model: String,
}

impl Endpoint {
    /// 规范化基地址（去掉首尾空白与末尾的斜杠）。
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim().trim_end_matches('/').to_string(),
            api_key: Secret::default(),
            model: model.into().trim().to_string(),
        }
    }

    pub fn with_key(mut self, api_key: Secret) -> Self {
        self.api_key = api_key;
        self
    }

    /// `{base_url}{path}`，`path` 以 `/` 开头。
    /// 若 `base_url` 已是完整的 `/chat/completions` 地址，不再重复拼接。
    fn url(&self, path: &str) -> String {
        if path == CHAT_PATH && self.base_url.ends_with(CHAT_PATH) {
            self.base_url.clone()
        } else {
            format!("{}{}", self.base_url, path)
        }
    }

    /// 是否为 OpenCode 系接口（需要 `x-opencode-session` 请求头）。
    pub fn is_opencode_target(&self) -> bool {
        let lower_url = self.base_url.trim().to_ascii_lowercase();
        let lower_model = self.model.trim().to_ascii_lowercase();
        lower_url.contains("opencode.ai")
            || lower_model.starts_with("opencode-go/")
            || lower_model.starts_with("opencode/")
    }

    /// 给人看的地址：不带查询串和片段（那里可能夹着 key）。
    fn display_url(&self, path: &str) -> String {
        redact_urls(&self.url(path))
    }

    /// `scheme://host[:port]`，解析不了就原样返回基地址。
    fn host(&self) -> String {
        reqwest::Url::parse(&self.base_url)
            .ok()
            .map(|url| {
                let mut host = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
                if let Some(port) = url.port() {
                    host.push_str(&format!(":{port}"));
                }
                host
            })
            .unwrap_or_else(|| self.base_url.clone())
    }

    /// 把文本里原样出现的 key 换成掩码：有的服务会在 401 的响应体里回显 key。
    pub fn scrub(&self, text: &str) -> String {
        match self.api_key.expose() {
            Some(key) if !key.is_empty() => text.replace(key, &mask_key(key)),
            _ => text.to_string(),
        }
    }

    /// 地址必须是 http(s)，且不带用户名密码。
    fn validate(&self, call: Call) -> Result<(), ModelError> {
        let valid = reqwest::Url::parse(&self.base_url).is_ok_and(|parsed| {
            matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none()
        });
        if valid {
            Ok(())
        } else {
            Err(ModelError::new(
                ModelErrorKind::BadRequest,
                call,
                format!(
                    "接口地址不对：{}（应形如 https://api.example.com/v1）",
                    redact_urls(&self.base_url)
                ),
            ))
        }
    }
}

fn mask_key(key: &str) -> String {
    crate::pipeline::mask_secret(key)
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("base_url", &redact_urls(&self.base_url))
            .field("api_key", &self.api_key.masked())
            .field("model", &self.model)
            .finish()
    }
}

impl From<&AudioSubtitleConfig> for Endpoint {
    fn from(config: &AudioSubtitleConfig) -> Self {
        Self {
            base_url: config.base_url.trim().trim_end_matches('/').to_string(),
            api_key: config.api_key.clone(),
            model: config.model.trim().to_string(),
        }
    }
}

impl From<&AiAnalysisConfig> for Endpoint {
    fn from(config: &AiAnalysisConfig) -> Self {
        Self {
            base_url: config.base_url.trim().trim_end_matches('/').to_string(),
            api_key: config.api_key.clone(),
            model: config.model.trim().to_string(),
        }
    }
}

/// 把文本里网址的查询串和片段去掉。ffmpeg 的报错常把带签名参数的推流地址
/// 整个复述出来，那些参数不该进日志。
pub fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let (before, tail) = rest.split_at(index);
        out.push_str(before);
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let (url, after) = tail.split_at(end);
        out.push_str(url.split(['?', '#']).next().unwrap_or(url));
        rest = after;
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// 客户端参数与错误
// ---------------------------------------------------------------------------

/// 模型接口成功响应体的最大字节数，防止异常上游无界流式响应耗尽内存。
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// 非 2xx 响应最多读这么多字节，供错误信息摘录。
const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;
/// 错误信息里最多带多少字的响应体。
const DETAIL_CHARS: usize = 300;

/// 客户端参数。重试次数 = `backoff` 的长度。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientOptions {
    pub connect_timeout: Duration,
    /// 一次转写（含读响应）最长多久。
    pub asr_timeout: Duration,
    /// 一次对话（含读响应）最长多久。
    pub chat_timeout: Duration,
    /// 第 n 次重试前至少等这么久；服务给的 `Retry-After` 更长时按它。
    pub backoff: Vec<Duration>,
    /// `Retry-After` 超过这个值就不等了，直接报限流。
    pub max_retry_after: Duration,
    /// 单次成功响应允许缓冲的最大字节数。
    pub max_response_bytes: usize,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            asr_timeout: Duration::from_secs(120),
            chat_timeout: Duration::from_secs(90),
            backoff: vec![
                Duration::from_secs(5),
                Duration::from_secs(20),
                Duration::from_secs(60),
            ],
            max_retry_after: Duration::from_secs(120),
            max_response_bytes: MAX_RESPONSE_BYTES,
        }
    }
}

/// 出错的是哪一类请求，决定提示里说哪个端点、哪个配置项。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Call {
    Chat,
    Transcription,
    /// `GET /models`，连通性探测用。
    Models,
}

impl Call {
    fn path(self) -> &'static str {
        match self {
            Call::Chat => "/chat/completions",
            Call::Transcription => "/audio/transcriptions",
            Call::Models => "/models",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorKind {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    PayloadTooLarge,
    RateLimited,
    Server,
    Timeout,
    Connect,
    /// 2xx 但内容不是预期的 JSON，或响应体超过上限。
    BadResponse,
}

impl ModelErrorKind {
    /// 值得再试一次的：限流、服务端出错、超时、连不上。
    pub fn retryable(self) -> bool {
        matches!(
            self,
            ModelErrorKind::RateLimited
                | ModelErrorKind::Server
                | ModelErrorKind::Timeout
                | ModelErrorKind::Connect
        )
    }
}

/// 调用失败的原因。`Display` 就是给用户看的那句话（key 已打码）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ModelError {
    pub kind: ModelErrorKind,
    pub call: Call,
    /// HTTP 状态；超时、连不上时没有。
    pub status: Option<u16>,
    /// 服务要求多少秒后再试（429 / 503 时）。
    pub retry_after_secs: Option<u64>,
    /// 能照着做的说明。
    pub message: String,
    /// 响应体开头，或底层错误。
    pub detail: Option<String>,
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(status) = self.status {
            write!(f, "（HTTP {status}）")?;
        }
        if let Some(detail) = &self.detail {
            write!(f, "：{detail}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ModelError {}

impl ModelError {
    fn new(kind: ModelErrorKind, call: Call, message: String) -> Self {
        Self {
            kind,
            call,
            status: None,
            retry_after_secs: None,
            message,
            detail: None,
        }
    }

    fn with_detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail.filter(|text| !text.trim().is_empty());
        self
    }

    /// 值得重试的失败：限流、服务端出错、超时、连不上。
    pub fn retryable(&self) -> bool {
        self.kind.retryable()
    }

    /// 按 HTTP 状态翻译成给用户看的一句话。
    fn from_status(
        call: Call,
        endpoint: &Endpoint,
        status: StatusCode,
        retry_after: Option<Duration>,
        body: &str,
    ) -> Self {
        let code = status.as_u16();
        let url = endpoint.display_url(call.path());
        let model = &endpoint.model;
        let (kind, message) = match status.as_u16() {
            300..=399 => (
                ModelErrorKind::BadRequest,
                format!(
                    "服务返回了重定向，为防止泄露 API key 没有自动跟随：请把接口地址改成最终地址（请求的是 {url}）"
                ),
            ),
            401 => (
                ModelErrorKind::Unauthorized,
                "API key 无效或已过期：检查 key 有没有填错、是不是这个服务的 key".to_string(),
            ),
            403 => (
                ModelErrorKind::Forbidden,
                format!(
                    "这个 key 没有权限使用模型 {model}：到服务商后台确认权限、余额或地区限制"
                ),
            ),
            404 => (
                ModelErrorKind::NotFound,
                format!(
                    "地址或模型不存在：确认接口地址一般以 /v1 结尾（请求的是 {url}），模型名 {model} 拼写正确，且这个服务提供{}",
                    call.path()
                ),
            ),
            413 => (
                ModelErrorKind::PayloadTooLarge,
                match call {
                    Call::Transcription => {
                        "音频太大，服务拒收：换支持更大文件的转写服务，或调小分片时长".to_string()
                    }
                    _ => "请求太大，服务拒收：减少一次送去的内容".to_string(),
                },
            ),
            429 => (
                ModelErrorKind::RateLimited,
                match retry_after {
                    Some(wait) => format!(
                        "请求被限流或额度用完，服务要求 {} 秒后再试；经常出现时到服务商后台提高配额",
                        wait.as_secs()
                    ),
                    None => "请求被限流或额度用完：稍后再试；经常出现时到服务商后台提高配额"
                        .to_string(),
                },
            ),
            500..=599 => (
                ModelErrorKind::Server,
                "服务端出错：稍后再试；一直这样就联系服务商或换一个接口地址".to_string(),
            ),
            _ => (
                ModelErrorKind::BadRequest,
                format!(
                    "服务拒绝了这个请求：按下面的返回内容检查模型 {model} 是否支持这种调用"
                ),
            ),
        };
        let mut error =
            Self::new(kind, call, message).with_detail(Some(snippet(&redact(endpoint, body))));
        error.status = Some(code);
        error.retry_after_secs = retry_after.map(|wait| wait.as_secs());
        error
    }

    fn from_transport(
        call: Call,
        endpoint: &Endpoint,
        timeout: Duration,
        error: &reqwest::Error,
    ) -> Self {
        let (kind, message) = if error.is_timeout() {
            (
                ModelErrorKind::Timeout,
                format!(
                    "请求超时（{} 秒内没有完成）：检查网络和接口地址，或调大超时",
                    timeout.as_secs()
                ),
            )
        } else if error.is_builder() {
            (
                ModelErrorKind::BadRequest,
                format!(
                    "接口地址不对：{}（应形如 https://api.example.com/v1）",
                    endpoint.display_url("")
                ),
            )
        } else {
            (
                ModelErrorKind::Connect,
                format!("连不上 {}：检查接口地址、网络和代理", endpoint.host()),
            )
        };
        Self::new(kind, call, message).with_detail(Some(redact(endpoint, &error_chain(error))))
    }

    fn bad_response(call: Call, what: &str, body: &str) -> Self {
        Self::new(
            ModelErrorKind::BadResponse,
            call,
            format!("返回的内容不是预期的格式（{what}）：确认接口地址指向 OpenAI 兼容接口"),
        )
        .with_detail(Some(snippet(body)))
    }

    fn oversized(call: Call, max_bytes: usize) -> Self {
        Self::new(
            ModelErrorKind::BadResponse,
            call,
            format!(
                "模型返回的响应体超过上限（最大 {max_bytes} 字节）：确认接口地址指向 OpenAI 兼容接口"
            ),
        )
    }

    fn client(call: Call, endpoint: &Endpoint, error: reqwest::Error) -> Self {
        Self::from_transport(call, endpoint, Duration::ZERO, &error)
    }
}

/// 400 / 422 且响应里提到了这些可选参数：说明服务不认这个参数，而不是别的问题。
fn rejects_option(error: &ModelError, words: &[&str]) -> bool {
    matches!(error.status, Some(400) | Some(422)) && {
        let Some(detail) = &error.detail else {
            return false;
        };
        let detail = detail.to_lowercase();
        words.iter().any(|word| detail.contains(word))
    }
}

/// 响应体开头的 [`DETAIL_CHARS`] 个字，多了加省略号。
fn snippet(text: &str) -> String {
    let text = text.trim();
    let mut out: String = text.chars().take(DETAIL_CHARS).collect();
    if text.chars().count() > DETAIL_CHARS {
        out.push('…');
    }
    out
}

/// key 打码 + 网址去掉查询串。
fn redact(endpoint: &Endpoint, text: &str) -> String {
    redact_urls(&endpoint.scrub(text))
}

fn error_chain(error: &reqwest::Error) -> String {
    let mut text = redact_urls(&error.to_string());
    let mut source = std::error::Error::source(error);
    // 链不会很长；设个上限只是防御。
    for _ in 0..4 {
        let Some(cause) = source else { break };
        let text_part = redact_urls(&cause.to_string());
        if !text_part.is_empty() && !text.ends_with(&text_part) {
            text.push('：');
            text.push_str(&text_part);
        }
        source = cause.source();
    }
    text
}

// ---------------------------------------------------------------------------
// 客户端
// ---------------------------------------------------------------------------

const CHAT_PATH: &str = "/chat/completions";
const TRANSCRIPTION_PATH: &str = "/audio/transcriptions";
const MODELS_PATH: &str = "/models";
/// 对话请求的温度：分析要稳定，不要发挥。
pub const CHAT_TEMPERATURE: f32 = 0.2;
/// 送转写的音频在 multipart 里的文件名与类型。
pub const AUDIO_FILENAME: &str = "chunk.mp3";
pub const AUDIO_CONTENT_TYPE: &str = "audio/mpeg";
/// 连通性探测时的输出上限与提示词：够回一个 `{"ok": true}` 就行。
const PROBE_MAX_TOKENS: u64 = 16;
const PROBE_SYSTEM_PROMPT: &str =
    "你是连通性测试的应答器。只输出一个 JSON 对象，不要输出其它任何文字。";
const PROBE_USER_PROMPT: &str = r#"请原样返回这个 JSON 对象：{"ok": true}"#;

/// whisper 官方判幻觉的默认阈值：`no_speech_prob` 高、`avg_logprob` 又低的分段
/// 基本是背景音乐上编出来的文字。
const HALLUCINATION_NO_SPEECH_PROB: f32 = 0.6;
const HALLUCINATION_AVG_LOGPROB: f32 = -1.0;

/// 这个服务不认的可选参数（按位记），试出来之后后续请求直接不带。
const NO_JSON_MODE: u8 = 1;
const NO_TEMPERATURE: u8 = 1 << 1;
const NO_MAX_TOKENS: u8 = 1 << 2;

/// 是否按退避重试。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Retries {
    Backoff,
    /// 探测用：一次定成败，不让用户在「测试连接」上等一分钟。
    Never,
}

/// 请求 OpenAI 兼容接口的客户端：转写、对话、连通性探测。
///
/// 不跟随重定向：接口地址是用户显式配置的，跳转只会把 API key 发往别处。
pub struct OpenAiModelClient {
    endpoint: Endpoint,
    http: reqwest::Client,
    options: ClientOptions,
    unsupported: AtomicU8,
}

impl fmt::Debug for OpenAiModelClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiModelClient")
            .field("endpoint", &self.endpoint)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// 转写结果。
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptionResult {
    /// 已换算到场次时间轴上的字幕分段。
    pub segments: Vec<SubtitleSegment>,
    /// 服务给出的整段文字（没给时是各分段拼起来的）。
    pub text: String,
    /// 是否带分句时间戳；`false` 表示整块文字记在块的起止上。
    pub segmented: bool,
    pub language: Option<String>,
}

/// 对话回复。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatJsonReply {
    pub content: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// `false` 表示服务没报 usage，上面的数字是按字符数估的。
    pub usage_reported: bool,
    /// `false` 表示服务不支持 JSON 模式，是去掉 `response_format` 后重试成功的。
    pub json_mode: bool,
}

/// 连通性探测的结果；`ok` 为 `false` 时 `message` 里是原因。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProbeResult {
    pub ok: bool,
    pub message: String,
    pub latency_ms: u64,
    pub model: String,
    /// 服务是否接受 JSON 模式（`response_format = json_object`）。
    pub json_mode: bool,
    pub reply: Option<String>,
    pub total_tokens: Option<u64>,
}

impl OpenAiModelClient {
    /// 按接口地址与参数建客户端。建不出 HTTP 客户端（比如系统代理配置读不了）才算失败。
    pub fn new(endpoint: Endpoint, options: ClientOptions) -> Result<Self, ModelError> {
        let http = reqwest::Client::builder()
            .connect_timeout(options.connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| ModelError::client(Call::Chat, &endpoint, error))?;
        Ok(Self {
            endpoint,
            http,
            options,
            unsupported: AtomicU8::new(0),
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn options(&self) -> &ClientOptions {
        &self.options
    }

    /// 转写一块音频，返回换算到场次时间轴上的字幕分段。
    ///
    /// 分段的相对秒数落在 `[chunk_start_ms, chunk_end_ms]` 内：越界的截到窗口
    /// 边界，并保证 `end_ms > start_ms`。先要 `verbose_json` 的分句时间戳；
    /// 服务不认这个格式、只给整段 `text` 时，整块文字记成一条覆盖整个窗口的字幕。
    ///
    /// `language` 为空时不传语言提示，由服务自己判断。
    pub async fn transcribe(
        &self,
        audio_bytes: Vec<u8>,
        filename: &str,
        language: &str,
        chunk_start_ms: i64,
        chunk_end_ms: i64,
    ) -> Result<TranscriptionResult, ModelError> {
        if chunk_end_ms <= chunk_start_ms {
            return Err(ModelError::new(
                ModelErrorKind::BadRequest,
                Call::Transcription,
                "转写的时间窗口不合法：chunk_end_ms 必须大于 chunk_start_ms".to_string(),
            ));
        }
        if audio_bytes.is_empty() {
            return Err(ModelError::new(
                ModelErrorKind::BadRequest,
                Call::Transcription,
                "要转写的音频是空的".to_string(),
            ));
        }
        let language = language.trim();
        let model = self.endpoint.model.as_str();
        let mut response_format = "verbose_json";
        loop {
            let mut fields: Vec<(&str, &str)> =
                vec![("model", model), ("response_format", response_format)];
            if !language.is_empty() {
                fields.push(("language", language));
            }
            let fields = fields;
            let result = self
                .send(
                    Call::Transcription,
                    self.options.asr_timeout,
                    Retries::Backoff,
                    || {
                        let (boundary, body) = build_multipart(
                            &fields,
                            "file",
                            filename,
                            AUDIO_CONTENT_TYPE,
                            &audio_bytes,
                        );
                        Ok(self
                            .http
                            .post(self.endpoint.url(TRANSCRIPTION_PATH))
                            .header(
                                reqwest::header::CONTENT_TYPE,
                                format!("multipart/form-data; boundary={boundary}"),
                            )
                            .body(body))
                    },
                )
                .await;
            match result {
                // 服务不认 verbose_json：退回 json，此时只有整段文字。
                Err(error)
                    if response_format == "verbose_json"
                        && rejects_option(&error, &["response_format", "verbose_json"]) =>
                {
                    warn!(
                        base_url = %self.endpoint.display_url(""),
                        model,
                        "转写服务不支持 verbose_json，改用 json 重试"
                    );
                    response_format = "json";
                }
                other => {
                    return other.and_then(|text| {
                        parse_transcription(&text, language, chunk_start_ms, chunk_end_ms)
                    });
                }
            }
        }
    }

    /// 发一次对话，要求模型只回 JSON。
    ///
    /// 请求带 `response_format = json_object`。服务返回 400 且提到这个参数
    /// （不少本地 Ollama / vLLM、老网关不认）时自动去掉它重试一次，并记住这个
    /// 服务不认它，后续请求不再带。`temperature` 与 `max_tokens` 同理：推理型
    /// 模型常拒绝非默认温度。
    ///
    /// 回复里的 token 用量优先取服务的 `usage`；没报时按字符数估。
    pub async fn chat_json(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: Option<u64>,
    ) -> Result<ChatJsonReply, ModelError> {
        self.chat(system_prompt, user_prompt, max_tokens, Retries::Backoff)
            .await
    }

    async fn chat(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        max_tokens: Option<u64>,
        retries: Retries,
    ) -> Result<ChatJsonReply, ModelError> {
        let mut unsupported = self.unsupported.load(Ordering::Relaxed);
        loop {
            let json_mode = unsupported & NO_JSON_MODE == 0;
            let temperature = (unsupported & NO_TEMPERATURE == 0).then_some(CHAT_TEMPERATURE);
            let max_tokens = if unsupported & NO_MAX_TOKENS == 0 {
                max_tokens
            } else {
                None
            };
            let mut body = json!({
                "model": self.endpoint.model,
                "messages": [
                    {"role": "system", "content": system_prompt},
                    {"role": "user", "content": user_prompt},
                ],
            });
            if let Some(temperature) = temperature {
                body["temperature"] = json!(temperature);
            }
            if json_mode {
                body["response_format"] = json!({"type": "json_object"});
            }
            if let Some(max_tokens) = max_tokens {
                body["max_tokens"] = json!(max_tokens);
            }

            let reply = self
                .send(Call::Chat, self.options.chat_timeout, retries, || {
                    Ok(self.http.post(self.endpoint.url(CHAT_PATH)).json(&body))
                })
                .await
                .and_then(|text| parse_chat_reply(&text, system_prompt, user_prompt));
            match reply {
                Err(error) => {
                    let dropped = if json_mode
                        && rejects_option(&error, &["response_format", "json_object"])
                    {
                        NO_JSON_MODE
                    } else if temperature.is_some() && rejects_option(&error, &["temperature"]) {
                        NO_TEMPERATURE
                    } else if max_tokens.is_some() && rejects_option(&error, &["max_tokens"]) {
                        NO_MAX_TOKENS
                    } else {
                        return Err(error);
                    };
                    warn!(
                        base_url = %self.endpoint.display_url(""),
                        model = %self.endpoint.model,
                        "对话服务不接受一个可选参数，去掉后重试"
                    );
                    unsupported |= dropped;
                    self.unsupported.store(unsupported, Ordering::Relaxed);
                }
                Ok(mut reply) => {
                    reply.json_mode = json_mode;
                    return Ok(reply);
                }
            }
        }
    }

    /// 探测对话接口：发一条极小的请求（`max_tokens = 16`，让它回 `{"ok": true}`）。
    ///
    /// 不做退避重试——「测试连接」的按钮不该让用户等一分钟。
    pub async fn probe_chat(&self) -> Result<ProbeResult, ModelError> {
        let started = Instant::now();
        let reply = self
            .chat(
                PROBE_SYSTEM_PROMPT,
                PROBE_USER_PROMPT,
                Some(PROBE_MAX_TOKENS),
                Retries::Never,
            )
            .await?;
        let model = self.endpoint.model.clone();
        let json_note = if reply.json_mode {
            ""
        } else {
            "（不支持 JSON 模式，分析时将从回复里提取 JSON）"
        };
        let usage_note = if reply.usage_reported {
            ""
        } else {
            "；服务未报告 token 用量，将按字符数估算"
        };
        Ok(ProbeResult {
            ok: true,
            message: format!("模型 {model} 可用{json_note}{usage_note}"),
            latency_ms: elapsed_ms(started),
            model,
            json_mode: reply.json_mode,
            reply: Some(reply.content.chars().take(200).collect()),
            total_tokens: Some(reply.total_tokens),
        })
    }

    /// [`Self::probe_chat`] 的结果，失败时把原因放进 `message`，不返回 `Err`。
    pub async fn probe_chat_report(&self) -> ProbeResult {
        let started = Instant::now();
        match self.probe_chat().await {
            Ok(result) => result,
            Err(error) => ProbeResult {
                ok: false,
                message: error.to_string(),
                latency_ms: elapsed_ms(started),
                model: self.endpoint.model.clone(),
                json_mode: false,
                reply: None,
                total_tokens: None,
            },
        }
    }

    /// 转写服务的连通性与鉴权检查：`GET {base_url}/models`。
    ///
    /// 返回状态码：2xx 说明可达且（如果配了 key）key 被接受；**404 也算可达**，
    /// 不少自建 whisper 服务没有 `/models`，原样返回由调用方决定要不要提示。
    /// 401 / 403、其它状态码、连不上都是 `Err`。
    pub async fn probe_asr_endpoint(&self) -> Result<u16, ModelError> {
        self.endpoint.validate(Call::Models)?;
        let timeout = self.options.chat_timeout;
        let mut request = self
            .http
            .get(self.endpoint.url(MODELS_PATH))
            .timeout(timeout);
        if let Some(key) = self.endpoint.api_key.expose() {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(|error| {
            ModelError::from_transport(Call::Models, &self.endpoint, timeout, &error)
        })?;
        let status = response.status();
        // 服务可达，只是没有 /models：不必读响应体。
        if status == StatusCode::NOT_FOUND {
            return Ok(404);
        }
        let retry_after = retry_after(response.headers());
        let body = read_bounded(
            response,
            Call::Models,
            &self.endpoint,
            timeout,
            MAX_ERROR_RESPONSE_BYTES,
            true,
        )
        .await?;
        if status.is_success() {
            return Ok(status.as_u16());
        }
        Err(ModelError::from_status(
            Call::Models,
            &self.endpoint,
            status,
            retry_after,
            &body,
        ))
    }

    /// 构造模型列表端点候选：base 已带版本段时拼 `/models`，否则优先 `/v1/models`；
    /// 兼容 Anthropic 子路径与 `/chat/completions` 全路径。保持顺序去重。
    pub async fn fetch_models(&self) -> Result<Vec<String>, ModelError> {
        self.endpoint.validate(Call::Models)?;
        let candidates = build_models_url_candidates(&self.endpoint.base_url);
        if candidates.is_empty() {
            return Err(ModelError::new(
                ModelErrorKind::BadRequest,
                Call::Models,
                "尚未填写接口地址（Base URL）".to_string(),
            ));
        }
        let timeout = self.options.chat_timeout;
        let mut last_error: Option<ModelError> = None;
        for url in &candidates {
            let mut request = self.http.get(url).timeout(timeout);
            if let Some(key) = self.endpoint.api_key.expose() {
                request = request.bearer_auth(key);
            }
            if self.endpoint.is_opencode_target() {
                request = request.header("x-opencode-session", "liveloom-recorder-models");
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    return Err(ModelError::from_transport(
                        Call::Models,
                        &self.endpoint,
                        timeout,
                        &error,
                    ));
                }
            };
            let status = response.status();
            let retry_after = retry_after(response.headers());
            let limit = if status.is_success() {
                self.options.max_response_bytes
            } else {
                MAX_ERROR_RESPONSE_BYTES
            };
            let body = read_bounded(
                response,
                Call::Models,
                &self.endpoint,
                timeout,
                limit,
                !status.is_success(),
            )
            .await?;
            if status.is_success() {
                let payload: Value = serde_json::from_str(&body).map_err(|_| {
                    ModelError::bad_response(Call::Models, "不是合法的 JSON", &body)
                })?;
                return Ok(parse_model_ids(&payload));
            }
            let error = ModelError::from_status(
                Call::Models,
                &self.endpoint,
                status,
                retry_after,
                &body,
            );
            last_error = Some(error);
            if status != StatusCode::NOT_FOUND && status != StatusCode::METHOD_NOT_ALLOWED {
                break;
            }
        }
        Err(last_error.unwrap_or_else(|| {
            ModelError::new(
                ModelErrorKind::NotFound,
                Call::Models,
                "未找到可用的模型列表接口".to_string(),
            )
        }))
    }

    /// 发请求并按规则重试，返回 2xx 的响应体。
    ///
    /// `build` 每次重试都会重新调用：请求体不能复用，得重新拼。
    async fn send(
        &self,
        call: Call,
        timeout: Duration,
        retries: Retries,
        build: impl Fn() -> Result<reqwest::RequestBuilder, ModelError>,
    ) -> Result<String, ModelError> {
        self.endpoint.validate(call)?;
        let mut attempt = 0;
        loop {
            let mut request = build()?.timeout(timeout);
            // 只在配了 key 时带 Authorization：本地服务常不带。
            if let Some(key) = self.endpoint.api_key.expose() {
                request = request.bearer_auth(key);
            }
            if self.endpoint.is_opencode_target() {
                let session_id = if call == Call::Models {
                    "liveloom-recorder-models".to_string()
                } else {
                    static OPENCODE_SESSION_SEQ: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let seq = OPENCODE_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
                    format!("liveloom-recorder-{seq}")
                };
                request = request.header("x-opencode-session", session_id);
            }
            let (error, retry_after) = match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    let retry_after = retry_after(response.headers());
                    let location = location_hint(response.headers());
                    let success = status.is_success();
                    let limit = if success {
                        self.options.max_response_bytes
                    } else {
                        MAX_ERROR_RESPONSE_BYTES
                    };
                    match read_bounded(response, call, &self.endpoint, timeout, limit, !success)
                        .await
                    {
                        Ok(body) => {
                            if success {
                                return Ok(body);
                            }
                            let detail = if body.trim().is_empty() {
                                location
                            } else {
                                redact(&self.endpoint, &body)
                            };
                            (
                                ModelError::from_status(
                                    call,
                                    &self.endpoint,
                                    status,
                                    retry_after,
                                    &detail,
                                ),
                                retry_after,
                            )
                        }
                        Err(error) => (error, retry_after),
                    }
                }
                Err(error) => (
                    ModelError::from_transport(call, &self.endpoint, timeout, &error),
                    None,
                ),
            };
            // 不值得重试的（400 / 401 / 403 / 404 / 413、2xx 但内容不对）：重发多少次都一样。
            if !error.kind.retryable() || retries == Retries::Never {
                return Err(error);
            }
            let Some(backoff) = self.options.backoff.get(attempt).copied() else {
                return Err(error);
            };
            // 服务要求等得比 `max_retry_after` 还久：不干等，直接报限流。
            if retry_after.is_some_and(|wait| wait > self.options.max_retry_after) {
                return Err(error);
            }
            let wait = retry_after.map_or(backoff, |wait| wait.max(backoff));
            warn!(
                base_url = %self.endpoint.display_url(call.path()),
                model = %self.endpoint.model,
                status = ?error.status,
                kind = ?error.kind,
                wait_ms = wait.as_millis() as u64,
                "模型接口调用失败，稍后重试"
            );
            tokio::time::sleep(wait).await;
            attempt += 1;
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// `Retry-After`：秒数或 HTTP 日期。
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let secs = (at.timestamp() - chrono::Utc::now().timestamp()).max(0);
    Some(Duration::from_secs(secs as u64))
}

/// 3xx 的 `Location`，响应体为空时用它解释「跳到哪了」。
fn location_hint(headers: &HeaderMap) -> String {
    headers
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(|location| format!("Location: {}", redact_urls(location.trim())))
        .unwrap_or_default()
}

/// 有上限地读响应体。
///
/// 超过 `max_bytes` 时：`truncate` 为 `true` 就只留前 `max_bytes` 字节（错误响应
/// 只用于摘录），否则报错（成功响应超过上限说明对端不对劲）。
async fn read_bounded(
    mut response: reqwest::Response,
    call: Call,
    endpoint: &Endpoint,
    timeout: Duration,
    max_bytes: usize,
    truncate: bool,
) -> Result<String, ModelError> {
    let too_large = || {
        Err::<(), ModelError>(ModelError::oversized(
            call,
            if truncate {
                MAX_ERROR_RESPONSE_BYTES
            } else {
                max_bytes
            },
        ))
    };
    if !truncate
        && response
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
    {
        return too_large().map(|_| String::new());
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ModelError::from_transport(call, endpoint, timeout, &error))?
    {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            if truncate {
                let remain = max_bytes.saturating_sub(bytes.len());
                bytes.extend_from_slice(&chunk[..remain]);
                break;
            }
            return too_large().map(|_| String::new());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

const NON_CHAT_ENDPOINT_TYPES: &[&str] =
    &["image-generation", "openai-video", "embeddings", "jina-rerank"];
const NON_CHAT_MODEL_TYPES: &[&str] = &[
    "image",
    "image-generation",
    "embedding",
    "embeddings",
    "rerank",
    "video",
    "audio",
    "moderation",
];

fn strip_compat_suffix(base_url: &str) -> Option<&str> {
    const SUFFIXES: &[&str] = &[
        "/api/claudecode",
        "/api/anthropic",
        "/apps/anthropic",
        "/api/coding",
        "/claudecode",
        "/anthropic",
        "/step_plan",
        "/coding",
        "/claude",
    ];
    SUFFIXES.iter().find_map(|suffix| base_url.strip_suffix(*suffix))
}

/// 构造模型列表端点候选：base 已带版本段时拼 `/models`，否则优先 `/v1/models`；
/// 兼容 Anthropic 子路径与 `/chat/completions` 全路径。保持顺序去重。
pub fn build_models_url_candidates(base_url: &str) -> Vec<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    let base = trimmed
        .strip_suffix("/chat/completions")
        .unwrap_or(trimmed);
    let last_segment = base.rsplit('/').next().unwrap_or("");
    let is_version = last_segment
        .strip_prefix('v')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    if is_version {
        candidates.push(format!("{base}/models"));
        if !base.ends_with("/v1") {
            candidates.push(format!("{base}/v1/models"));
        }
    } else {
        candidates.push(format!("{base}/v1/models"));
        candidates.push(format!("{base}/models"));
    }

    if let Some(root) = strip_compat_suffix(base) {
        let root = root.trim_end_matches('/');
        if !root.is_empty() && root.contains("://") {
            candidates.push(format!("{root}/v1/models"));
            candidates.push(format!("{root}/models"));
        }
    }

    let mut unique = Vec::with_capacity(candidates.len());
    for url in candidates {
        if !unique.contains(&url) {
            unique.push(url);
        }
    }
    unique
}

fn is_non_chat_model_entry(entry: &Value) -> bool {
    if let Some(types) = entry.get("supported_endpoint_types").and_then(Value::as_array) {
        if let Some(first) = types.first().and_then(Value::as_str) {
            if NON_CHAT_ENDPOINT_TYPES.contains(&first) {
                return true;
            }
        }
    }
    if let Some(kind) = entry.get("type").and_then(Value::as_str) {
        let kind = kind.trim().to_ascii_lowercase();
        if NON_CHAT_MODEL_TYPES.contains(&kind.as_str()) {
            return true;
        }
    }
    false
}

/// 从 `/models` 响应体中提取可用的对话模型 ID（兼容 `data[]` 与 `models[]`），去重并排序。
pub fn parse_model_ids(payload: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let mut push = |id: Option<&str>| {
        if let Some(id) = id.map(str::trim).filter(|id| !id.is_empty()) {
            let id = id.strip_prefix("models/").unwrap_or(id);
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_string());
            }
        }
    };
    if let Some(data) = payload.get("data").and_then(Value::as_array) {
        for entry in data {
            if is_non_chat_model_entry(entry) {
                continue;
            }
            push(entry.get("id").and_then(Value::as_str));
        }
    }
    if let Some(models) = payload.get("models").and_then(Value::as_array) {
        for entry in models {
            if let Some(id) = entry
                .get("slug")
                .and_then(Value::as_str)
                .or_else(|| entry.get("id").and_then(Value::as_str))
                .or_else(|| entry.get("name").and_then(Value::as_str))
            {
                push(Some(id));
            }
        }
    }
    ids.sort();
    ids
}

/// 解析转写服务的 2xx 响应体。
///
/// 两种形态都认：`verbose_json` 的 `segments[]`（带分句时间戳），以及只有
/// `text` 的普通 `json`。
pub fn parse_transcription(
    response_json: &str,
    requested_language: &str,
    chunk_start_ms: i64,
    chunk_end_ms: i64,
) -> Result<TranscriptionResult, ModelError> {
    #[derive(Deserialize)]
    struct RawSegment {
        #[serde(default, deserialize_with = "lenient_f64")]
        start: Option<f64>,
        #[serde(default, deserialize_with = "lenient_f64")]
        end: Option<f64>,
        #[serde(default, deserialize_with = "lenient_string")]
        text: Option<String>,
        #[serde(default, deserialize_with = "lenient_f32")]
        avg_logprob: Option<f32>,
        #[serde(default, deserialize_with = "lenient_f32")]
        no_speech_prob: Option<f32>,
    }
    #[derive(Deserialize)]
    struct Response {
        #[serde(default, deserialize_with = "lenient_string")]
        text: Option<String>,
        #[serde(default)]
        segments: Option<Vec<RawSegment>>,
        #[serde(default, deserialize_with = "lenient_string")]
        language: Option<String>,
    }

    let parsed: Response = serde_json::from_str(response_json).map_err(|_| {
        ModelError::bad_response(Call::Transcription, "不是合法的 JSON", response_json)
    })?;
    let language = if requested_language.is_empty() {
        parsed
            .language
            .as_deref()
            .map(str::trim)
            .filter(|language| !language.is_empty())
            .map(str::to_string)
    } else {
        Some(requested_language.to_string())
    };
    let text_of = |text: &Option<String>| {
        text.as_deref()
            .map(crate::local_asr::sanitize_asr_text)
            .filter(|text| !text.is_empty())
    };
    let (segments, text, segmented) = match parsed.segments {
        Some(raw_segments) => {
            let mut segments = Vec::with_capacity(raw_segments.len());
            for raw in raw_segments {
                let Some(text) = text_of(&raw.text) else {
                    continue;
                };
                if let (Some(no_speech), Some(logprob)) = (raw.no_speech_prob, raw.avg_logprob) {
                    // 背景音乐上编出来的文字：丢掉，不进字幕。
                    if no_speech > HALLUCINATION_NO_SPEECH_PROB
                        && logprob < HALLUCINATION_AVG_LOGPROB
                    {
                        continue;
                    }
                }
                let start_s = raw.start.filter(|value| value.is_finite()).unwrap_or(0.0);
                let end_s = raw
                    .end
                    .filter(|value| value.is_finite())
                    .unwrap_or(start_s)
                    .max(start_s);
                // 起点最多到窗口内最后一毫秒，终点至少比起点多一毫秒：
                // 这样截出来的分段一定满足 start_ms < end_ms <= chunk_end_ms。
                let start_ms =
                    offset_ms(start_s, chunk_start_ms).clamp(chunk_start_ms, chunk_end_ms - 1);
                let end_ms = offset_ms(end_s, chunk_start_ms)
                    .clamp(start_ms.saturating_add(1), chunk_end_ms);
                let mut segment = SubtitleSegment::new(start_ms, end_ms, text);
                segment.language = language.clone();
                // 平均对数概率取指数，落在 (0, 1]：越高越确定。
                segment.confidence = raw
                    .avg_logprob
                    .filter(|logprob| logprob.is_finite())
                    .map(|logprob| logprob.exp().clamp(0.0, 1.0));
                segments.push(segment);
            }
            let text = text_of(&parsed.text).unwrap_or_else(|| {
                segments
                    .iter()
                    .map(|segment| segment.text.as_str())
                    .collect::<Vec<_>>()
                    .join("")
            });
            (segments, text, true)
        }
        // 没有分句时间戳：整块文字记成一条覆盖整个窗口的字幕。
        // 若响应包含 `text` 但剥离控制标签后为空（如 `{"text":"<|nospeech|>"}`），返回空结果。
        None => {
            if parsed.text.is_none() {
                return Err(ModelError::bad_response(
                    Call::Transcription,
                    "没有 text 也没有 segments",
                    response_json,
                ));
            }
            let text = text_of(&parsed.text);
            let mut segments = Vec::new();
            if let Some(text) = &text {
                let mut segment = SubtitleSegment::new(chunk_start_ms, chunk_end_ms, text.clone());
                segment.language = language.clone();
                segments.push(segment);
            }
            (segments, text.unwrap_or_default(), false)
        }
    };
    Ok(TranscriptionResult {
        segments,
        text,
        segmented,
        language,
    })
}

/// 相对秒数 → 场次时间轴上的毫秒。非有限值按 0 处理，溢出时饱和。
fn offset_ms(seconds: f64, chunk_start_ms: i64) -> i64 {
    if seconds.is_finite() {
        chunk_start_ms.saturating_add((seconds.max(0.0) * 1000.0).round() as i64)
    } else {
        chunk_start_ms
    }
}

/// 解析对话接口的 2xx 响应体。
fn parse_chat_reply(
    response_json: &str,
    system_prompt: &str,
    user_prompt: &str,
) -> Result<ChatJsonReply, ModelError> {
    #[derive(Deserialize)]
    struct Response {
        #[serde(default)]
        choices: Vec<Choice>,
        #[serde(default)]
        usage: Option<Value>,
    }
    #[derive(Deserialize)]
    struct Choice {
        #[serde(default)]
        message: Option<Message>,
        #[serde(default, deserialize_with = "lenient_string")]
        finish_reason: Option<String>,
    }
    #[derive(Deserialize)]
    struct Message {
        #[serde(default)]
        content: Option<Value>,
    }

    let parsed: Response = serde_json::from_str(response_json)
        .map_err(|_| ModelError::bad_response(Call::Chat, "不是合法的 JSON", response_json))?;
    let choice = parsed
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| ModelError::bad_response(Call::Chat, "choices 为空", response_json))?;
    let content = choice
        .message
        .and_then(|message| message.content)
        .and_then(|value| content_text(&value))
        .filter(|content| !content.trim().is_empty());
    let Some(content) = content else {
        let truncated = choice.finish_reason.as_deref() == Some("length");
        let what = if truncated {
            "回复被截断（finish_reason = length）：调大 max_tokens，或换一个输出上限更大的模型"
        } else {
            "choices 里没有文字"
        };
        return Err(ModelError::bad_response(Call::Chat, what, response_json));
    };
    let usage = parsed.usage.as_ref().and_then(parse_usage);
    let (prompt_tokens, completion_tokens, total_tokens, usage_reported) = match usage {
        Some(usage) => (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.total_tokens,
            true,
        ),
        None => {
            // 本地模型常不报 usage：按字符数估，预算检查才有东西可算。
            let prompt =
                estimate_tokens(system_prompt).saturating_add(estimate_tokens(user_prompt));
            let completion = estimate_tokens(&content);
            (prompt, completion, prompt.saturating_add(completion), false)
        }
    };
    Ok(ChatJsonReply {
        content,
        prompt_tokens,
        completion_tokens,
        total_tokens,
        usage_reported,
        json_mode: true,
    })
}

struct TokenUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

/// 读 `usage`；没有、或者全为 0 时返回 `None`（交给调用方估算）。
fn parse_usage(value: &Value) -> Option<TokenUsage> {
    let read = |key: &str| {
        value.get(key).and_then(|value| match value {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.trim().parse().ok(),
            _ => None,
        })
    };
    let prompt_tokens = read("prompt_tokens")?;
    let completion_tokens = read("completion_tokens")?;
    let total_tokens =
        read("total_tokens").unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));
    let usage = TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
    };
    (usage.total_tokens > 0).then_some(usage)
}

/// `message.content` 通常是字符串；有的网关回的是分段数组。
fn content_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let text = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// 接受数字、数字字符串或 null；其它类型（以及 NaN / 无穷）当作没有。
fn lenient_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|number| number.is_finite()))
}

fn lenient_f32<'de, D>(deserializer: D) -> Result<Option<f32>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(lenient_f64(deserializer)?.map(|number| number as f32))
}

/// 接受字符串、数字、布尔，或 null / 缺省。
fn lenient_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(Value::String(text)) => Some(text),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Bool(flag)) => Some(flag.to_string()),
        _ => None,
    })
}

// ---------------------------------------------------------------------------
// ffmpeg 音频切块
// ---------------------------------------------------------------------------

/// ffmpeg 的 stderr 只保留最后这么多字节，供报错时摘录。
const STDERR_TAIL_BYTES: usize = 64 * 1024;
/// 单行 stderr 最多读这么多字节：流元数据里可能有很长的单行，不能让它撑爆内存。
const STDERR_LINE_BYTES: u64 = 16 * 1024;
/// 最多记下多少条 `silencedetect` 的行。
const MAX_SILENCE_LINES: usize = 10_000;
/// 轮询 ffmpeg 是否结束的间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// ffmpeg 退出后，等 stderr 读完的宽限。
const STDERR_DRAIN_GRACE: Duration = Duration::from_secs(2);
/// 硬超时 = 分片时长 + 这段宽限。直播流是按实时来的，抓 60 秒音频至少要 60 秒。
pub const HARD_TIMEOUT_GRACE_SECS: u64 = 30;
/// 请求头拼在一起最长多少字节（Windows 命令行上限 32K 字符）。
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// 输出是 48 kbps 的 MP3：每毫秒 6 字节，用于在 ffmpeg 没报进度时估算时长。
const OUTPUT_BYTES_PER_MS: f64 = 6.0;

/// 一次音频切块请求。
#[derive(Clone, PartialEq, Eq)]
pub struct AudioCaptureRequest {
    pub stream_url: String,
    /// 拉流要带的请求头（`User-Agent`、`Referer`、`Cookie` 等）。
    pub headers: BTreeMap<String, String>,
    /// ffmpeg 可执行文件；`ffmpeg` 表示从 `PATH` 找。
    pub ffmpeg_path: String,
    /// 抓多长的音频（秒）。
    pub chunk_secs: u64,
    /// 是否顺带做静音检测（`silencedetect` 滤镜）。
    pub skip_silence: bool,
    /// 输出的 MP3 路径。
    pub output_path: PathBuf,
}

impl AudioCaptureRequest {
    /// 常用默认值的请求：从 `PATH` 找 ffmpeg、带静音检测、不带请求头。
    pub fn new(
        stream_url: impl Into<String>,
        output_path: impl Into<PathBuf>,
        chunk_secs: u64,
    ) -> Self {
        Self {
            stream_url: stream_url.into(),
            headers: BTreeMap::new(),
            ffmpeg_path: "ffmpeg".to_string(),
            chunk_secs,
            skip_silence: true,
            output_path: output_path.into(),
        }
    }
}

/// 手写 Debug：拉流地址带着签名参数、请求头里可能有 Cookie，不能原样进日志。
impl fmt::Debug for AudioCaptureRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AudioCaptureRequest")
            .field("stream_url", &redact_urls(&self.stream_url))
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("ffmpeg_path", &self.ffmpeg_path)
            .field("chunk_secs", &self.chunk_secs)
            .field("skip_silence", &self.skip_silence)
            .field("output_path", &self.output_path)
            .finish()
    }
}

/// 抓出来的一段音频与它的静音表。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedAudioChunk {
    pub path: PathBuf,
    /// 实际抓到的音频时长；流提前结束时会比分片时长短。
    pub duration_ms: i64,
    /// 语音区间，相对音频块起点。没开静音检测时是覆盖整块的一个区间。
    pub speech_spans: Vec<Span>,
    /// 整块几乎没有声音：可以不送转写。
    pub silent: bool,
}

impl CapturedAudioChunk {
    pub fn speech_ms(&self) -> i64 {
        self.speech_spans.iter().map(Span::len_ms).sum()
    }

    /// 读出音频内容。
    pub fn read(&self) -> std::io::Result<Vec<u8>> {
        std::fs::read(&self.path)
    }
}

/// 切块失败的原因。
#[derive(Debug)]
pub enum AudioCaptureError {
    /// 请求本身不合法：地址为空、分片时长为 0、请求头带换行……
    InvalidRequest(String),
    /// 按配置找不到 ffmpeg。
    FfmpegNotFound(String),
    /// 启动 ffmpeg 失败。
    Spawn(std::io::Error),
    /// ffmpeg 以失败状态退出，或者什么都没输出。`detail` 是 stderr 末尾的摘录。
    Ffmpeg {
        exit_code: Option<i32>,
        detail: String,
    },
    /// 超过硬超时仍未结束，已被强制结束。
    TimedOut {
        limit: Duration,
    },
    Io(std::io::Error),
}

impl fmt::Display for AudioCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioCaptureError::InvalidRequest(message) => {
                write!(f, "音频切块请求不合法：{message}")
            }
            AudioCaptureError::FfmpegNotFound(path) => write!(
                f,
                "找不到 ffmpeg（{path}）：安装 ffmpeg，或在设置里填写 ffmpeg_path"
            ),
            AudioCaptureError::Spawn(error) => write!(f, "无法启动 ffmpeg：{error}"),
            AudioCaptureError::Ffmpeg { exit_code, detail } => match exit_code {
                Some(code) => write!(f, "ffmpeg 异常退出（exit {code}）：{detail}"),
                None => write!(f, "ffmpeg 没有产生音频：{detail}"),
            },
            AudioCaptureError::TimedOut { limit } => write!(
                f,
                "ffmpeg 超过 {} 秒仍未结束，已强制结束：直播流可能卡住了",
                limit.as_secs()
            ),
            AudioCaptureError::Io(error) => write!(f, "读写音频文件出错：{error}"),
        }
    }
}

impl std::error::Error for AudioCaptureError {}

impl From<std::io::Error> for AudioCaptureError {
    fn from(error: std::io::Error) -> Self {
        AudioCaptureError::Io(error)
    }
}

/// 一个临时的音频文件，析构时自动删除。
///
/// 分片音频只在送转写那一刻有用，转写完就该消失。用它包住路径，早退、出错、
/// 任务被取消都不会在磁盘上留下残片。真要保留时用 [`Self::into_path`] 放弃所有权。
pub struct TempAudioFile {
    path: PathBuf,
    keep: bool,
}

impl TempAudioFile {
    /// 在 `directory` 下预留一个随机文件名的路径（此时还没有创建文件）。
    pub fn new(directory: impl AsRef<Path>, extension: &str) -> Self {
        let extension = extension.trim_start_matches('.');
        Self {
            path: directory.as_ref().join(format!(
                "liveloom-audio-{}.{}",
                uuid::Uuid::new_v4().simple(),
                extension
            )),
            keep: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> std::io::Result<Vec<u8>> {
        std::fs::read(&self.path)
    }

    /// 放弃所有权：文件留下来，析构时不再删除。
    pub fn into_path(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

impl Drop for TempAudioFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl fmt::Debug for TempAudioFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TempAudioFile")
            .field("path", &self.path)
            .finish()
    }
}

/// 从直播流里抓一段音频。
///
/// ffmpeg 以 `-t chunk_secs` 抓取、转成 16 kHz 单声道 48 kbps 的 MP3 写到
/// `output_path`；开了静音检测时顺带找出语音区间。硬超时是
/// 「分片时长 + [`HARD_TIMEOUT_GRACE_SECS`] 秒」：直播流卡住时 ffmpeg 会被
/// 强制结束并返回 [`AudioCaptureError::TimedOut`]，不会僵在那里。
pub async fn capture_audio_chunk(
    req: &AudioCaptureRequest,
) -> Result<CapturedAudioChunk, AudioCaptureError> {
    let hard_timeout = Duration::from_secs(req.chunk_secs.saturating_add(HARD_TIMEOUT_GRACE_SECS));
    capture_audio_chunk_with_timeout(req, hard_timeout).await
}

/// [`capture_audio_chunk`]，但硬超时由调用方给（测试用短超时）。
pub async fn capture_audio_chunk_with_timeout(
    req: &AudioCaptureRequest,
    hard_timeout: Duration,
) -> Result<CapturedAudioChunk, AudioCaptureError> {
    validate_request(req)?;
    let headers = build_ffmpeg_headers(&req.headers)?;
    if let Some(parent) = req.output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let max_duration_ms = i64::try_from(req.chunk_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    let result = run_ffmpeg(req, &headers, hard_timeout).await;
    let snapshot = match result {
        Ok(snapshot) => snapshot,
        Err(error) => {
            // 半截文件没有用：别留在磁盘上冒充一段音频。
            let _ = std::fs::remove_file(&req.output_path);
            return Err(error);
        }
    };
    finish_chunk(req, snapshot, max_duration_ms)
}

fn validate_request(req: &AudioCaptureRequest) -> Result<(), AudioCaptureError> {
    if req.stream_url.trim().is_empty() {
        return Err(AudioCaptureError::InvalidRequest(
            "stream_url 不能为空".to_string(),
        ));
    }
    if req.chunk_secs == 0 {
        return Err(AudioCaptureError::InvalidRequest(
            "chunk_secs 至少为 1 秒".to_string(),
        ));
    }
    if req.output_path.as_os_str().is_empty() {
        return Err(AudioCaptureError::InvalidRequest(
            "output_path 不能为空".to_string(),
        ));
    }
    Ok(())
}

/// 把请求头拼成 ffmpeg `-headers` 的值（每行 `Key: Value\r\n`）。
///
/// 名称必须是合法的 HTTP 字段名，值里不能有 CR / LF / NUL：否则一行请求头能
/// 被拆成多行，往拉流请求里塞任意的头。有问题直接拒绝整个请求，而不是悄悄
/// 丢掉那个头——少一个 `Referer` 拉到的可能是 403。
pub fn build_ffmpeg_headers(
    headers: &BTreeMap<String, String>,
) -> Result<String, AudioCaptureError> {
    let mut out = String::new();
    for (name, value) in headers {
        let valid_name = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte));
        if !valid_name {
            return Err(AudioCaptureError::InvalidRequest(format!(
                "请求头名称不合法：{name}"
            )));
        }
        if value
            .chars()
            .any(|character| matches!(character, '\r' | '\n' | '\0'))
        {
            return Err(AudioCaptureError::InvalidRequest(format!(
                "请求头 {name} 的值不能包含换行"
            )));
        }
        if out.len() + name.len() + value.len() > MAX_HEADER_BYTES {
            return Err(AudioCaptureError::InvalidRequest(format!(
                "请求头总长度超过 {MAX_HEADER_BYTES} 字节"
            )));
        }
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    Ok(out)
}

/// 按与 `pipeline::detect_ffmpeg` 相同的规则找出 ffmpeg，并补成绝对路径。
fn resolve_executable(ffmpeg_path: &str) -> Result<PathBuf, AudioCaptureError> {
    let path = crate::pipeline::resolve_ffmpeg(ffmpeg_path)
        .ok_or_else(|| AudioCaptureError::FfmpegNotFound(ffmpeg_path.trim().to_string()))?;
    if path.is_absolute() {
        Ok(path)
    } else {
        // 显式的相对路径按当前工作目录补全，之后无论从哪启动都指同一个文件。
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(AudioCaptureError::Io)
    }
}

/// ffmpeg 的命令行参数。
fn ffmpeg_args(req: &AudioCaptureRequest, headers: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-nostdin", "-hide_banner", "-nostats", "-loglevel", "info"]
        .map(OsString::from)
        .to_vec();
    if !headers.is_empty() {
        args.push("-headers".into());
        args.push(headers.into());
    }
    args.push("-i".into());
    args.push(req.stream_url.as_str().into());
    args.push("-t".into());
    args.push(req.chunk_secs.to_string().into());
    args.extend(["-vn", "-sn", "-dn", "-map", "0:a:0"].map(OsString::from));
    if req.skip_silence {
        args.push("-af".into());
        args.push(SILENCE_FILTER.into());
    }
    args.extend(
        [
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "48k",
            "-f",
            "mp3",
            "-y",
        ]
        .map(OsString::from),
    );
    args.push(req.output_path.as_os_str().to_owned());
    args
}

/// 托管 ffmpeg 子进程：正常路径 `try_wait` 收尸；超时、出错或 Future 被取消
/// 时由析构函数兜底 `kill` + `wait`，绝不在系统里留下僵尸进程。
struct FfmpegChild {
    child: Child,
    reaped: bool,
}

impl FfmpegChild {
    fn spawn(command: &mut Command) -> Result<Self, AudioCaptureError> {
        let child = command.spawn().map_err(AudioCaptureError::Spawn)?;
        Ok(Self {
            child,
            reaped: false,
        })
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    fn kill_and_reap(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

impl Drop for FfmpegChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// 从 stderr 线程收回来的有限数据。
#[derive(Default)]
struct StderrCapture {
    /// stderr 末尾若干字节，出错时摘录给用户看。
    tail: String,
    /// 只含 `silence_start` / `silence_end` 的行，给 `parse_silences` 用。
    silences: String,
}

/// 读 ffmpeg 的 stderr：只保留末尾 [`STDERR_TAIL_BYTES`] 和最多
/// [`MAX_SILENCE_LINES`] 行静音标记，单行长度也封顶，避免异常上游的长行撑爆内存。
fn read_stderr_bounded(stderr: ChildStderr) -> StderrCapture {
    let mut reader = BufReader::new(stderr);
    let mut buf = [0_u8; 4096];
    let mut tail: Vec<u8> = Vec::new();
    let mut line: Vec<u8> = Vec::new();
    let mut truncating_line = false;
    let mut silences = String::new();
    let mut silence_lines = 0usize;

    let mut flush_line = |line: &mut Vec<u8>, truncating: &mut bool| {
        if !line.is_empty() || *truncating {
            let text = String::from_utf8_lossy(line);
            let is_silence = text.contains("silence_start:") || text.contains("silence_end:");
            if is_silence && silence_lines < MAX_SILENCE_LINES {
                silences.push_str(&text);
                silences.push('\n');
                silence_lines += 1;
            }
        }
        line.clear();
        *truncating = false;
    };

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > STDERR_TAIL_BYTES {
                    let excess = tail.len() - STDERR_TAIL_BYTES;
                    tail.drain(..excess);
                }
                for &byte in &buf[..n] {
                    if byte == b'\n' {
                        flush_line(&mut line, &mut truncating_line);
                    } else if !truncating_line && (line.len() as u64) < STDERR_LINE_BYTES {
                        line.push(byte);
                    } else {
                        truncating_line = true;
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    flush_line(&mut line, &mut truncating_line);

    StderrCapture {
        tail: String::from_utf8_lossy(&tail).into_owned(),
        silences,
    }
}

/// ffmpeg 跑完后的原始结果。
struct FfmpegSnapshot {
    success: bool,
    exit_code: Option<i32>,
    stderr: String,
    silences: String,
}

impl FfmpegSnapshot {
    fn error_detail(&self) -> String {
        let cleaned = redact_urls(self.stderr.trim());
        if cleaned.is_empty() {
            "ffmpeg 没有输出错误信息".to_string()
        } else {
            cleaned
        }
    }
}

async fn run_ffmpeg(
    req: &AudioCaptureRequest,
    headers: &str,
    hard_timeout: Duration,
) -> Result<FfmpegSnapshot, AudioCaptureError> {
    let executable = resolve_executable(&req.ffmpeg_path)?;
    let mut command = Command::new(&executable);
    command
        .args(ffmpeg_args(req, headers))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Windows：后台常驻/托盘模式下不闪黑框。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = FfmpegChild::spawn(&mut command)?;
    let stderr = child.child.stderr.take();
    let reader = match stderr {
        Some(stderr) => {
            let handle = std::thread::Builder::new()
                .name("liveloom-ffmpeg-stderr".to_string())
                .spawn(move || read_stderr_bounded(stderr))
                .map_err(AudioCaptureError::Io);
            match handle {
                Ok(handle) => Some(handle),
                Err(error) => {
                    child.kill_and_reap();
                    return Err(error);
                }
            }
        }
        None => None,
    };

    let deadline = Instant::now() + hard_timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    child.kill_and_reap();
                    if let Some(reader) = reader {
                        let _ = join_with_grace(reader, STDERR_DRAIN_GRACE);
                    }
                    return Err(AudioCaptureError::TimedOut {
                        limit: hard_timeout,
                    });
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Err(error) => {
                child.kill_and_reap();
                if let Some(reader) = reader {
                    let _ = join_with_grace(reader, STDERR_DRAIN_GRACE);
                }
                return Err(AudioCaptureError::Io(error));
            }
        }
    };

    let captured = reader
        .map(|reader| join_with_grace(reader, STDERR_DRAIN_GRACE))
        .unwrap_or_default();
    Ok(FfmpegSnapshot {
        success: status.success(),
        exit_code: status.code(),
        stderr: captured.tail,
        silences: captured.silences,
    })
}

/// 在宽限期内等 stderr 线程收尾；超时就放弃等待（线程会随管道关闭自然结束）。
fn join_with_grace(
    reader: std::thread::JoinHandle<StderrCapture>,
    grace: Duration,
) -> StderrCapture {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("liveloom-ffmpeg-join".to_string())
        .spawn(move || {
            let _ = tx.send(reader.join().ok());
        });
    rx.recv_timeout(grace).ok().flatten().unwrap_or_default()
}

/// 把 ffmpeg 的产物整理成 [`CapturedAudioChunk`]。
fn finish_chunk(
    req: &AudioCaptureRequest,
    snapshot: FfmpegSnapshot,
    max_duration_ms: i64,
) -> Result<CapturedAudioChunk, AudioCaptureError> {
    if !snapshot.success {
        let _ = std::fs::remove_file(&req.output_path);
        return Err(AudioCaptureError::Ffmpeg {
            exit_code: snapshot.exit_code,
            detail: snapshot.error_detail(),
        });
    }
    let size = match std::fs::metadata(&req.output_path) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            return Err(AudioCaptureError::Ffmpeg {
                exit_code: snapshot.exit_code,
                detail: format!("未生成音频文件：{error}"),
            });
        }
    };
    if size == 0 {
        let _ = std::fs::remove_file(&req.output_path);
        return Err(AudioCaptureError::Ffmpeg {
            exit_code: snapshot.exit_code,
            detail: format!("{}（未生成音频数据）", snapshot.error_detail()),
        });
    }
    // 48 kbps MP3 每毫秒 6 字节；向上取整后截到分片上限。
    let estimated_ms = ((size as f64) / OUTPUT_BYTES_PER_MS).round() as i64;
    let duration_ms = estimated_ms.clamp(1, max_duration_ms.max(1));

    let (speech, silent) = if req.skip_silence {
        let silences = parse_silences(&snapshot.silences, duration_ms);
        let spans = speech_spans(&silences, duration_ms, PAD_MS);
        let silent = is_chunk_silent(&spans);
        (spans, silent)
    } else {
        (vec![Span::new(0, duration_ms)], false)
    };

    Ok(CapturedAudioChunk {
        path: req.output_path.clone(),
        duration_ms,
        speech_spans: speech,
        silent,
    })
}

// ---------------------------------------------------------------------------
// 本地识别音频辅助
// ---------------------------------------------------------------------------

/// 把一段音频文件解码成 16 kHz 单声道 f32 PCM（给本地离线模型用）。
///
/// 调用方应在 `spawn_blocking` 里调用，避免阻塞异步运行时。
pub fn decode_audio_file_to_mono16k(
    ffmpeg_path: &str,
    input: &Path,
) -> Result<Vec<f32>, AudioCaptureError> {
    let executable = resolve_executable(ffmpeg_path)?;
    let mut command = Command::new(executable);
    command
        .args(["-nostdin", "-hide_banner", "-nostats", "-loglevel", "error"])
        .arg("-i")
        .arg(input)
        .args([
            "-vn", "-sn", "-dn", "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "f32le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output().map_err(AudioCaptureError::Io)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail: String = redact_urls(stderr.trim()).chars().take(2_000).collect();
        return Err(AudioCaptureError::Ffmpeg {
            exit_code: output.status.code(),
            detail: if detail.is_empty() {
                "ffmpeg 没有输出错误信息".to_string()
            } else {
                detail
            },
        });
    }
    let mut samples = Vec::with_capacity(output.stdout.len() / 4);
    for chunk in output.stdout.chunks_exact(4) {
        samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Ok(samples)
}

/// 连续 PCM 流的拉流请求。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcmStreamRequest {
    pub stream_url: String,
    pub headers: BTreeMap<String, String>,
    pub ffmpeg_path: String,
}

impl PcmStreamRequest {
    pub fn new(stream_url: impl Into<String>, ffmpeg_path: impl Into<String>) -> Self {
        Self {
            stream_url: stream_url.into(),
            headers: BTreeMap::new(),
            ffmpeg_path: ffmpeg_path.into(),
        }
    }
}

fn pcm_ffmpeg_args(req: &PcmStreamRequest, headers: &str, stereo: bool) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-nostdin", "-hide_banner", "-nostats", "-loglevel", "error"]
        .map(OsString::from)
        .to_vec();
    if !headers.is_empty() {
        args.push("-headers".into());
        args.push(headers.into());
    }
    args.push("-i".into());
    args.push(req.stream_url.as_str().into());
    args.extend(
        [
            "-vn",
            "-sn",
            "-dn",
            "-map",
            "0:a:0",
            "-ac",
            if stereo { "2" } else { "1" },
            "-ar",
            "16000",
            "-f",
            "f32le",
            "pipe:1",
        ]
        .map(OsString::from),
    );
    args
}

/// 一条持续输出 16 kHz 单声道 f32 PCM 的 ffmpeg 子进程。
///
/// 模型流式识别直接消费 [`Self::read_samples`] 返回的采样；析构时子进程会被
/// 杀掉并回收，不会在直播流卡住或任务取消时留下后台进程。
pub struct PcmStream {
    child: tokio::process::Child,
    stdout: tokio::process::ChildStdout,
    stderr_tail: Arc<Mutex<Vec<u8>>>,
    stderr_task: tokio::task::JoinHandle<()>,
    pending: Vec<u8>,
}

impl fmt::Debug for PcmStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PcmStream").finish_non_exhaustive()
    }
}

impl Drop for PcmStream {
    fn drop(&mut self) {
        self.stderr_task.abort();
    }
}

/// 启动连续 PCM 拉流（16 kHz 单声道 f32le，通过 stdout 管道输出）。
pub async fn start_pcm_stream(req: &PcmStreamRequest) -> Result<PcmStream, AudioCaptureError> {
    start_pcm_channels(req, false).await
}
pub(crate) async fn start_pcm_channels(
    req: &PcmStreamRequest,
    stereo: bool,
) -> Result<PcmStream, AudioCaptureError> {
    if req.stream_url.trim().is_empty() {
        return Err(AudioCaptureError::InvalidRequest(
            "stream_url 不能为空".to_string(),
        ));
    }
    let headers = build_ffmpeg_headers(&req.headers)?;
    let executable = resolve_executable(&req.ffmpeg_path)?;
    let mut command = tokio::process::Command::new(executable);
    command
        .args(pcm_ffmpeg_args(req, &headers, stereo))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(AudioCaptureError::Spawn)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AudioCaptureError::Io(std::io::Error::other("ffmpeg stdout 不可用")))?;
    let stderr_tail = Arc::new(Mutex::new(Vec::new()));
    let stderr_task = match child.stderr.take() {
        Some(stderr) => {
            let tail = Arc::clone(&stderr_tail);
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut reader = stderr;
                let mut buf = [0_u8; 4096];
                loop {
                    match reader.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut guard =
                                tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard.extend_from_slice(&buf[..n]);
                            if guard.len() > STDERR_TAIL_BYTES {
                                let excess = guard.len() - STDERR_TAIL_BYTES;
                                guard.drain(..excess);
                            }
                        }
                    }
                }
            })
        }
        None => tokio::spawn(async {}),
    };
    Ok(PcmStream {
        child,
        stdout,
        stderr_tail,
        stderr_task,
        pending: Vec::new(),
    })
}

impl PcmStream {
    fn error_detail(&self) -> String {
        let guard = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cleaned = redact_urls(String::from_utf8_lossy(&guard).trim());
        if cleaned.is_empty() {
            "ffmpeg 没有输出错误信息".to_string()
        } else {
            cleaned
        }
    }

    /// 读下一批 PCM 采样。
    ///
    /// `idle_timeout` 内没有收到任何数据就终止子进程并返回超时错误；流正常
    /// 结束返回 `Ok(None)`，异常退出返回 [`AudioCaptureError::Ffmpeg`]。
    pub async fn read_samples(
        &mut self,
        max_bytes: usize,
        idle_timeout: Duration,
    ) -> Result<Option<Vec<f32>>, AudioCaptureError> {
        use tokio::io::AsyncReadExt;
        let max_bytes = max_bytes.max(4);
        let mut buf = vec![0_u8; max_bytes];
        let read = tokio::time::timeout(idle_timeout, self.stdout.read(&mut buf)).await;
        let n = match read {
            Err(_) => {
                let _ = self.child.kill().await;
                return Err(AudioCaptureError::TimedOut {
                    limit: idle_timeout,
                });
            }
            Ok(Err(error)) => return Err(AudioCaptureError::Io(error)),
            Ok(Ok(0)) => {
                let status = self.child.wait().await.map_err(AudioCaptureError::Io)?;
                if status.success() {
                    return Ok(None);
                }
                return Err(AudioCaptureError::Ffmpeg {
                    exit_code: status.code(),
                    detail: self.error_detail(),
                });
            }
            Ok(Ok(n)) => n,
        };
        let mut samples = Vec::new();
        push_f32le_pending(&mut self.pending, &buf[..n], &mut samples);
        Ok(Some(samples))
    }
}

/// 把可能被管道拆开的 f32le 字节流拼成采样。
fn push_f32le_pending(pending: &mut Vec<u8>, bytes: &[u8], out: &mut Vec<f32>) {
    pending.extend_from_slice(bytes);
    let complete = pending.len() / 4 * 4;
    for chunk in pending[..complete].chunks_exact(4) {
        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    pending.drain(..complete);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn test_client(port: u16, model: &str, key: &str) -> OpenAiModelClient {
        let endpoint = Endpoint::new(format!("http://127.0.0.1:{port}/v1"), model)
            .with_key(Secret::from_raw(key));
        let options = ClientOptions {
            connect_timeout: Duration::from_secs(2),
            asr_timeout: Duration::from_secs(5),
            chat_timeout: Duration::from_secs(5),
            backoff: vec![Duration::from_millis(10), Duration::from_millis(10)],
            max_retry_after: Duration::from_secs(2),
            max_response_bytes: 1024 * 1024,
        };
        OpenAiModelClient::new(endpoint, options).expect("mock client")
    }

    /// 起一个一次性的本地 HTTP 桩：按顺序对每次连接调用 `responses`。
    /// 返回监听端口和收集到的原始请求文本。
    type MockResponse = (u16, Vec<(String, String)>, String);

    fn mock_http(responses: Vec<MockResponse>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        std::thread::spawn(move || {
            for (status, headers, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            request.extend_from_slice(&chunk[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = find_bytes(&request, b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                    let head = String::from_utf8_lossy(&request[..pos]);
                                    for line in head.lines() {
                                        let lower = line.to_ascii_lowercase();
                                        if let Some(value) = lower.strip_prefix("content-length:") {
                                            content_length = value.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                            if let Some(end) = header_end {
                                if request.len() >= end + content_length {
                                    break;
                                }
                            } else if request.len() > 256 * 1024 {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                captured_clone
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).into_owned());
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let mut head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        });
        (port, captured)
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() || haystack.len() < needle.len() {
            return None;
        }
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn parses_silences_and_merges_speech_spans_with_padding() {
        let stderr = "[silencedetect @ 000] silence_start: 2.5\n\
                      [silencedetect @ 000] silence_end: 6.0 | silence_duration: 3.5\n\
                      [silencedetect @ 000] silence_start: 20.0\n";
        let silences = parse_silences(stderr, 30_000);
        assert_eq!(
            silences,
            vec![Span::new(2_500, 6_000), Span::new(20_000, 30_000)]
        );
        let speech = speech_spans(&silences, 30_000, PAD_MS);
        // [0, 2.8s] 与 [5.7s, 20.3s] 不相邻；第二段静音一直持续到结尾，没有第三段。
        assert_eq!(speech.len(), 2);
        assert_eq!(speech[0], Span::new(0, 2_800));
        assert_eq!(speech[1], Span::new(5_700, 20_300));
    }

    #[test]
    fn very_quiet_chunk_is_silent() {
        let span = vec![Span::new(0, 400)];
        assert!(is_chunk_silent(&span));
        let louder = vec![Span::new(0, 600)];
        assert!(!is_chunk_silent(&louder));
    }

    #[test]
    fn multipart_formats_fields_and_file() {
        let (boundary, body) = build_multipart(
            &[("model", "whisper-1")],
            "file",
            "chunk.mp3",
            "audio/mpeg",
            b"MP3",
        );
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(&format!("--{boundary}\r\n")));
        assert!(text.contains("name=\"model\"\r\n\r\nwhisper-1\r\n"));
        assert!(text.contains("name=\"file\"; filename=\"chunk.mp3\""));
        assert!(text.contains("Content-Type: audio/mpeg\r\n\r\nMP3\r\n"));
        assert!(text.ends_with(&format!("--{boundary}--\r\n")));
    }

    #[test]
    fn ffmpeg_headers_reject_crlf_injection() {
        let mut headers = BTreeMap::new();
        headers.insert(
            "Referer".to_string(),
            "https://live.bilibili.com\r\nX-Evil: 1".to_string(),
        );
        assert!(build_ffmpeg_headers(&headers).is_err());

        let mut bad_name = BTreeMap::new();
        bad_name.insert("Bad Name".to_string(), "ok".to_string());
        assert!(build_ffmpeg_headers(&bad_name).is_err());

        let mut ok = BTreeMap::new();
        ok.insert("User-Agent".to_string(), "UA".to_string());
        assert_eq!(build_ffmpeg_headers(&ok).unwrap(), "User-Agent: UA\r\n");
    }

    #[tokio::test]
    async fn transcribes_verbose_json_and_falls_back_to_plain_text() {
        let body = json!({
            "language": "zh",
            "text": "你好世界",
            "segments": [
                {"start": 0.0, "end": 1.5, "text": "你好"},
                {"start": 1.5, "end": 3.2, "text": "世界"}
            ]
        })
        .to_string();
        let (port, captured) = mock_http(vec![(200, vec![], body)]);
        let client = test_client(port, "whisper-1", "sk-test-key-123456");
        let result = client
            .transcribe(b"MP3".to_vec(), "chunk.mp3", "zh", 1_000_000, 1_010_000)
            .await
            .expect("verbose transcribe");
        assert!(result.segmented);
        assert_eq!(result.segments.len(), 2);
        assert_eq!(result.segments[0].start_ms, 1_000_000);
        assert_eq!(result.segments[0].end_ms, 1_001_500);
        assert_eq!(result.segments[0].text, "你好");
        assert_eq!(result.segments[1].start_ms, 1_001_500);
        assert_eq!(result.segments[1].end_ms, 1_003_200);
        assert_eq!(result.language.as_deref(), Some("zh"));
        let request = captured.lock().unwrap()[0].clone();
        assert!(request.contains("POST /v1/audio/transcriptions"));
        assert!(request.contains("Bearer sk-test-key-123456"));

        let fallback_body = json!({"text": "整段文字"}).to_string();
        let (port, _) = mock_http(vec![(200, vec![], fallback_body)]);
        let client = test_client(port, "whisper-1", "sk-test-key");
        let fallback = client
            .transcribe(b"MP3".to_vec(), "chunk.mp3", "zh", 5_000, 65_000)
            .await
            .expect("text fallback");
        assert!(!fallback.segmented);
        assert_eq!(fallback.segments.len(), 1);
        assert_eq!(fallback.segments[0].start_ms, 5_000);
        assert_eq!(fallback.segments[0].end_ms, 65_000);
        assert_eq!(fallback.segments[0].text, "整段文字");
    }

    #[tokio::test]
    async fn retries_on_429_and_scrubs_key_from_401_error() {
        let ok_body = json!({"text": "重试成功"}).to_string();
        let (port, captured) = mock_http(vec![
            (
                429,
                vec![("Retry-After".to_string(), "0".to_string())],
                "rate limited".to_string(),
            ),
            (200, vec![], ok_body),
        ]);
        let client = test_client(port, "whisper-1", "sk-secret-abcdef");
        let result = client
            .transcribe(b"MP3".to_vec(), "chunk.mp3", "zh", 0, 60_000)
            .await
            .expect("retry then success");
        assert_eq!(result.segments[0].text, "重试成功");
        assert_eq!(captured.lock().unwrap().len(), 2);

        let (port, _) = mock_http(vec![(401, vec![], "bad key sk-secret-abcdef".to_string())]);
        let client = test_client(port, "whisper-1", "sk-secret-abcdef");
        let error = client
            .transcribe(b"MP3".to_vec(), "chunk.mp3", "zh", 0, 60_000)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ModelErrorKind::Unauthorized);
        assert!(!error.to_string().contains("sk-secret-abcdef"));
        assert!(error.to_string().contains("****"));
    }

    #[tokio::test]
    async fn chat_json_drops_response_format_when_server_rejects_it() {
        let ok_body = json!({
            "choices": [{"message": {"content": "{\"ok\": true}"}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
        })
        .to_string();
        let (port, captured) = mock_http(vec![
            (400, vec![], "unknown field response_format".to_string()),
            (200, vec![], ok_body),
        ]);
        let client = test_client(port, "gpt-4o-mini", "sk-test-key");
        let reply = client.chat_json("system", "user", Some(16)).await.unwrap();
        assert_eq!(reply.content, "{\"ok\": true}");
        assert!(!reply.json_mode);
        assert_eq!(reply.total_tokens, 7);
        let requests = captured.lock().unwrap();
        assert!(requests[0].contains("response_format"));
        assert!(!requests[1].contains("response_format"));
    }

    #[tokio::test]
    async fn probe_asr_endpoint_treats_404_as_reachable_and_401_as_error() {
        let (port, _) = mock_http(vec![(404, vec![], "".to_string())]);
        let client = test_client(port, "whisper-1", "sk-test-key");
        assert_eq!(client.probe_asr_endpoint().await.unwrap(), 404);

        let (port, _) = mock_http(vec![(401, vec![], "unauthorized".to_string())]);
        let client = test_client(port, "whisper-1", "sk-test-key");
        assert!(client.probe_asr_endpoint().await.is_err());
    }

    #[test]
    fn temp_audio_file_cleans_up_unless_kept() {
        let dir = tempfile::tempdir().unwrap();
        let kept_path;
        {
            let file = TempAudioFile::new(dir.path(), "mp3");
            std::fs::write(file.path(), b"abc").unwrap();
            assert!(file.path().exists());
            kept_path = file.into_path();
        }
        assert!(kept_path.exists());

        let removed_path;
        {
            let file = TempAudioFile::new(dir.path(), "mp3");
            removed_path = file.path().to_path_buf();
            std::fs::write(&removed_path, b"abc").unwrap();
        }
        assert!(!removed_path.exists());
    }

    #[tokio::test]
    async fn capture_audio_chunk_times_out_on_stalled_stream() {
        if crate::pipeline::resolve_ffmpeg("ffmpeg").is_none() {
            return;
        }
        // 只接受连接、永远不回响应的本地桩：ffmpeg 会卡在读流上。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(3));
                drop(stream);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("chunk.mp3");
        let req = AudioCaptureRequest::new(format!("http://127.0.0.1:{port}/live.flv"), &output, 1);
        let error = capture_audio_chunk_with_timeout(&req, Duration::from_millis(800))
            .await
            .unwrap_err();
        assert!(matches!(error, AudioCaptureError::TimedOut { .. }));
        assert!(!output.exists(), "超时后不应留下半截音频文件");
        let _ = hold.join();
    }

    #[test]
    fn pcm_f32le_reader_handles_split_samples() {
        let input = [0.25_f32, -0.5, 1.0, 0.0];
        let bytes: Vec<u8> = input.iter().flat_map(|value| value.to_le_bytes()).collect();
        let mut pending = Vec::new();
        let mut out = Vec::new();
        // 第一次只读到 5 字节：一个完整采样 + 1 字节残留
        push_f32le_pending(&mut pending, &bytes[..5], &mut out);
        assert_eq!(out, vec![0.25]);
        assert_eq!(pending.len(), 1);
        // 第二次读完剩下的字节：残留 + 新字节拼成其余 3 个采样
        push_f32le_pending(&mut pending, &bytes[5..], &mut out);
        assert_eq!(out, vec![0.25, -0.5, 1.0, 0.0]);
        assert!(pending.is_empty());
    }

    #[test]
    fn pcm_stream_args_output_raw_16k_mono_f32() {
        let req = PcmStreamRequest::new("https://example.com/live.flv", "ffmpeg");
        let args: Vec<String> = pcm_ffmpeg_args(&req, "", false)
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        assert!(joined.contains("-ar 16000"));
        assert!(joined.contains("-ac 1"));
        assert!(joined.contains("-f f32le"));
        assert!(joined.contains("pipe:1"));
        assert!(!joined.contains("silencedetect"));
    }

    #[test]
    fn parse_transcription_sanitizes_control_tags_and_drops_empty_text() {
        let empty = parse_transcription(r#"{"text":"<|nospeech|>"}"#, "zh", 1_000, 5_000).unwrap();
        assert!(empty.segments.is_empty());
        assert_eq!(empty.text, "");

        let cleaned =
            parse_transcription(r#"{"text":"<|zh|><|NEUTRAL|>你好 <|BGM|> 世界"}"#, "zh", 1_000, 5_000)
                .unwrap();
        assert_eq!(cleaned.text, "你好 世界");
        assert_eq!(cleaned.segments.len(), 1);
        assert_eq!(cleaned.segments[0].text, "你好 世界");
    }

    #[test]
    fn endpoint_url_does_not_duplicate_chat_completions() {
        let ep = Endpoint::new("https://api.openai.com/v1/chat/completions/", "gpt-4o-mini");
        assert_eq!(ep.url(CHAT_PATH), "https://api.openai.com/v1/chat/completions");
        let ep2 = Endpoint::new("https://api.openai.com/v1", "gpt-4o-mini");
        assert_eq!(ep2.url(CHAT_PATH), "https://api.openai.com/v1/chat/completions");
    }

    #[test]
    fn build_models_url_candidates_covers_common_shapes() {
        assert_eq!(
            build_models_url_candidates("https://api.openai.com/v1"),
            vec!["https://api.openai.com/v1/models".to_string()]
        );
        assert_eq!(
            build_models_url_candidates("https://api.openai.com/v1/chat/completions"),
            vec!["https://api.openai.com/v1/models".to_string()]
        );
        assert_eq!(
            build_models_url_candidates("https://api.example.com"),
            vec![
                "https://api.example.com/v1/models".to_string(),
                "https://api.example.com/models".to_string(),
            ]
        );
        assert_eq!(
            build_models_url_candidates("https://open.bigmodel.cn/api/coding/paas/v4"),
            vec![
                "https://open.bigmodel.cn/api/coding/paas/v4/models".to_string(),
                "https://open.bigmodel.cn/api/coding/paas/v4/v1/models".to_string(),
            ]
        );
        assert_eq!(
            build_models_url_candidates("https://example.com/api/anthropic"),
            vec![
                "https://example.com/api/anthropic/v1/models".to_string(),
                "https://example.com/api/anthropic/models".to_string(),
                "https://example.com/v1/models".to_string(),
                "https://example.com/models".to_string(),
            ]
        );
    }

    #[test]
    fn parse_model_ids_filters_non_chat_and_dedups_sorted() {
        let payload = json!({
            "data": [
                {"id": "gpt-4o-mini"},
                {"id": "models/gemini-2.5-flash"},
                {"id": "text-embedding-3-small", "type": "embedding"},
                {"id": "flux-1", "supported_endpoint_types": ["image-generation"]},
                {"id": "gpt-4o-mini"}
            ],
            "models": [
                {"slug": "claude-sonnet-4"},
                {"name": "models/deepseek-chat"}
            ]
        });
        assert_eq!(
            parse_model_ids(&payload),
            vec![
                "claude-sonnet-4",
                "deepseek-chat",
                "gemini-2.5-flash",
                "gpt-4o-mini",
            ]
        );
    }

    #[tokio::test]
    async fn fetch_models_falls_back_on_404_and_sends_opencode_header() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                seen.push((first_line.clone(), req.to_ascii_lowercase()));
                if first_line.starts_with("GET /v1/models ") {
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).unwrap();
                } else {
                    let body = r#"{"data":[{"id":"opencode-go/model-a"},{"id":"opencode-go/model-b"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
            seen
        });
        let ep = Endpoint::new(format!("http://{addr}"), "opencode-go/test");
        let client = OpenAiModelClient::new(ep, ClientOptions::default()).unwrap();
        let models = client.fetch_models().await.unwrap();
        assert_eq!(models, vec!["opencode-go/model-a", "opencode-go/model-b"]);
        let seen = server.join().unwrap();
        assert!(seen[0].0.starts_with("GET /v1/models "));
        assert!(seen[1].0.starts_with("GET /models "));
        assert!(seen[0].1.contains("x-opencode-session: liveloom-recorder-models"));
    }
}
