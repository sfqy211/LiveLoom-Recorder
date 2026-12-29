//! Stage 2 流水线的配置与数据契约：音频转字幕 → 字幕 + 弹幕 AI 分析 → 上传。
//!
//! Stage 1 只落地三样东西，不实现转写与分析本身：
//!
//! 1. **配置**：[`AudioSubtitleConfig`] / [`AiAnalysisConfig`] / [`PipelineConfig`]。
//!    它们随其它运行时设置一起存进 SQLite，API 只返回「是否已配置」和打码后的值。
//! 2. **能力探测**：[`detect_ffmpeg`]。控制台据此显示 `ffmpeg_available`，
//!    用户不必等到真正开录才发现切音轨的工具没装。
//! 3. **上传产物**：[`SubtitleSegment`] / [`AiAnalysisReport`]，以及入队前的
//!    凭据自检 [`validate_artifact`]。中心站会拒绝任何夹带凭据的载荷，
//!    在本地拦下来才不会让 outbox 里堆满永远发不出去的批次。
//!
//! Stage 2 的引擎本身在 [`crate::asr`]（转写、切块）与 [`crate::analyzer`]
//! （字幕 + 弹幕分析）里；这里还放着它们之间交换的数据与运行时状态：
//!
//! 4. **字幕批次**：[`SubtitleBatch`]，一段窗口里的 [`SubtitleSegment`] 整件入队。
//! 5. **分析输入**：[`DanmakuContextItem`]，采集端留给 AI 分析的轻量弹幕上下文。
//!    定义在这个契约模块里，`crate::analyzer` 再导出，采集端与分析器都只依赖它。
//! 6. **运行时状态**：[`PipelineStageState`] / [`RoomPipelineStatus`]，控制台展示用，
//!    落在 `pipeline_status` 表里。
//!
//! 密钥一律用 [`Secret`] 包装。它**不实现** `Serialize`，`Debug` 输出打码：
//! 哪天有人顺手把配置结构体直接塞进 API 响应，编译器会先报错，而不是把
//! `api_key` 原样发到浏览器里。

use std::{
    fmt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// OpenAI 兼容的转写接口（`/audio/transcriptions`）。
pub const PROVIDER_OPENAI_COMPATIBLE: &str = "openai_compatible";
/// 本机部署的 whisper 服务（同样暴露 OpenAI 兼容接口）。
pub const PROVIDER_LOCAL_WHISPER: &str = "local_whisper";
/// 进程内嵌的本地 sherpa-onnx 模型（DeskRadio 同款模型目录）。
pub const PROVIDER_LOCAL_SHERPA: &str = "local_sherpa";

/// 分片时长的合法区间（秒）。
const CHUNK_SECS_RANGE: (u64, u64) = (10, 600);
/// 单场转写时长上限的合法区间（分钟）。
const MAX_ASR_MINUTES_RANGE: (u64, u64) = (1, 10_080);
/// 单场对话 token 上限的合法区间。
const MAX_CHAT_TOKENS_RANGE: (u64, u64) = (1_000, 10_000_000);
/// AI 自动分析间隔的合法区间（秒）。
const ANALYSIS_INTERVAL_RANGE: (u64, u64) = (30, 3_600);
/// 按新增弹幕条数触发 AI 分析的合法区间（0 表示关闭条数触发）。
const ANALYSIS_MIN_DANMAKU_RANGE: (u64, u64) = (0, 1_000);

// ---------------------------------------------------------------------------
// Secret
// ---------------------------------------------------------------------------

/// 不会意外泄露的密钥：不实现 `Serialize`，`Debug` 只输出打码值。
///
/// 空串与 `None` 等价：都表示「未配置」。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(Option<String>);

impl Secret {
    pub fn new(value: Option<String>) -> Self {
        Self(
            value
                .map(|raw| raw.trim().to_string())
                .filter(|trimmed| !trimmed.is_empty()),
        )
    }

    pub fn from_raw(value: &str) -> Self {
        Self::new(Some(value.to_string()))
    }

    pub fn is_set(&self) -> bool {
        self.0.is_some()
    }

    /// 取出明文。只在真正要用它发请求时调用，调用方负责不要把它写进日志或响应。
    pub fn expose(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// 打码后的值，供界面展示；未配置时为 `None`。
    pub fn masked(&self) -> Option<String> {
        self.0.as_deref().map(mask_secret)
    }
}

impl From<Option<String>> for Secret {
    fn from(value: Option<String>) -> Self {
        Self::new(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.masked() {
            Some(masked) => write!(f, "Secret({masked})"),
            None => write!(f, "Secret(<unset>)"),
        }
    }
}

/// 给密钥打码：保留可辨认的前缀与末 4 位，中间一律换成 `****`。
///
/// `lln_2f8a1c9e7b3d4451` → `lln_****4451`。前缀指开头 8 个字符内的第一个
/// `_`（含）之前的部分，没有就整个抹掉；太短的值连末 4 位也不留。
pub fn mask_secret(value: &str) -> String {
    const VISIBLE_SUFFIX: usize = 4;
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < VISIBLE_SUFFIX * 2 {
        return "****".to_string();
    }
    let suffix: String = chars[chars.len() - VISIBLE_SUFFIX..].iter().collect();
    let prefix: String = chars
        .iter()
        .take(8)
        .position(|character| *character == '_')
        .map(|index| chars[..=index].iter().collect())
        .unwrap_or_default();
    format!("{prefix}****{suffix}")
}

// ---------------------------------------------------------------------------
// 配置
// ---------------------------------------------------------------------------

/// 音频转字幕配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSubtitleConfig {
    pub enabled: bool,
    /// [`PROVIDER_OPENAI_COMPATIBLE`]、[`PROVIDER_LOCAL_WHISPER`] 或 [`PROVIDER_LOCAL_SHERPA`]。
    pub provider: String,
    /// OpenAI 兼容接口的基地址，例如 `https://api.openai.com/v1`。
    pub base_url: String,
    /// 存在本地数据库里，API 只返回 `api_key_configured`。
    pub api_key: Secret,
    pub model: String,
    /// 本地 sherpa-onnx 模型目录（provider = local_sherpa 时使用）。
    pub local_model_dir: String,
    /// X-ASR 自定义中文热词（仅对 X-ASR 模型生效）。
    pub x_asr_hotwords: Vec<String>,
    /// 音频语言提示，例如 `zh`。
    pub language: String,
    /// 送转写的分片时长（秒）。
    pub chunk_secs: u64,
    /// 跳过静音分片，省额度也省时间。
    pub skip_silence: bool,
    pub detect_songs: bool,
    /// 单场直播最多转写多少分钟的音频，防止忘关的直播把额度烧光。
    pub max_asr_minutes_per_session: u64,
    /// ffmpeg 可执行文件；`ffmpeg` 表示从 `PATH` 找。
    pub ffmpeg_path: String,
}

impl Default for AudioSubtitleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: PROVIDER_OPENAI_COMPATIBLE.to_string(),
            base_url: String::new(),
            api_key: Secret::default(),
            model: "whisper-1".to_string(),
            local_model_dir: String::new(),
            x_asr_hotwords: Vec::new(),
            language: "zh".to_string(),
            chunk_secs: 60,
            skip_silence: true,
            detect_songs: false,
            max_asr_minutes_per_session: 300,
            ffmpeg_path: "ffmpeg".to_string(),
        }
    }
}

/// AI 分析配置（字幕 + 弹幕上下文 → 场次总结）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiAnalysisConfig {
    pub enabled: bool,
    /// OpenAI 兼容接口的基地址。
    pub base_url: String,
    /// 存在本地数据库里，API 只返回 `api_key_configured`。
    pub api_key: Secret,
    pub model: String,
    /// 是否把弹幕作为上下文一起送给模型。
    pub include_danmaku_context: bool,
    /// 单场直播最多送多少 token 的对话，超过就截断。
    pub max_chat_tokens_per_session: u64,
    /// 自动分析间隔（秒）：累计这段时间的新字幕与弹幕后再调用一次模型，
    /// 避免每产出一点字幕就请求一次。
    pub analysis_interval_secs: u64,
    /// 按新增弹幕条数触发 AI 分析：自上次分析后累计的弹幕达到这么多条就立即
    /// 分析一次（与时间间隔任一满足即触发）；`0` 表示关闭条数触发，只用时间间隔。
    pub analysis_min_danmaku: u64,
}

impl Default for AiAnalysisConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            api_key: Secret::default(),
            model: String::new(),
            include_danmaku_context: true,
            max_chat_tokens_per_session: 300_000,
            analysis_interval_secs: 300,
            analysis_min_danmaku: 100,
        }
    }
}

/// 整条流水线的配置。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PipelineConfig {
    pub audio_subtitle: AudioSubtitleConfig,
    pub ai_analysis: AiAnalysisConfig,
}

impl PipelineConfig {
    /// 校验取值范围。返回给用户看的中文错误。
    pub fn validate(&self) -> Result<(), String> {
        self.audio_subtitle.validate()?;
        self.ai_analysis.validate()
    }
}

impl AudioSubtitleConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(
            self.provider.as_str(),
            PROVIDER_OPENAI_COMPATIBLE | PROVIDER_LOCAL_WHISPER | PROVIDER_LOCAL_SHERPA
        ) {
            return Err(format!(
                "provider 只能是 {PROVIDER_OPENAI_COMPATIBLE}、{PROVIDER_LOCAL_WHISPER} 或 {PROVIDER_LOCAL_SHERPA}"
            ));
        }
        if !in_range(self.chunk_secs, CHUNK_SECS_RANGE) {
            return Err(format!(
                "chunk_secs 必须在 {}–{} 秒之间",
                CHUNK_SECS_RANGE.0, CHUNK_SECS_RANGE.1
            ));
        }
        if !in_range(self.max_asr_minutes_per_session, MAX_ASR_MINUTES_RANGE) {
            return Err(format!(
                "max_asr_minutes_per_session 必须在 {}–{} 之间",
                MAX_ASR_MINUTES_RANGE.0, MAX_ASR_MINUTES_RANGE.1
            ));
        }
        let language = self.language.trim();
        if language.is_empty() || language.chars().count() > 16 {
            return Err("language 不能为空，且不能超过 16 个字符".to_string());
        }
        if self.x_asr_hotwords.len() > 200 {
            return Err("x_asr_hotwords 最多支持 200 个热词".to_string());
        }
        for word in &self.x_asr_hotwords {
            let trimmed = word.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 32 {
                return Err(format!(
                    "x_asr_hotwords 中存在无效热词：{word:?}（长度需在 1–32 个字符之间）"
                ));
            }
        }
        if self.enabled {
            if self.provider == PROVIDER_LOCAL_SHERPA {
                if self.local_model_dir.trim().is_empty() {
                    return Err("使用本地识别需要填写本地模型目录（local_model_dir）".to_string());
                }
            } else {
                if self.model.trim().is_empty() {
                    return Err("启用音频转字幕需要填写 model".to_string());
                }
                check_base_url("audio_subtitle.base_url", &self.base_url)?;
            }
        }
        Ok(())
    }
}

impl AiAnalysisConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !in_range(self.max_chat_tokens_per_session, MAX_CHAT_TOKENS_RANGE) {
            return Err(format!(
                "max_chat_tokens_per_session 必须在 {}–{} 之间",
                MAX_CHAT_TOKENS_RANGE.0, MAX_CHAT_TOKENS_RANGE.1
            ));
        }
        if !in_range(self.analysis_interval_secs, ANALYSIS_INTERVAL_RANGE) {
            return Err(format!(
                "analysis_interval_secs 必须在 {}–{} 秒之间",
                ANALYSIS_INTERVAL_RANGE.0, ANALYSIS_INTERVAL_RANGE.1
            ));
        }
        if !in_range(self.analysis_min_danmaku, ANALYSIS_MIN_DANMAKU_RANGE) {
            return Err(format!(
                "analysis_min_danmaku 必须在 {}–{} 之间（0 表示关闭按弹幕条数触发）",
                ANALYSIS_MIN_DANMAKU_RANGE.0, ANALYSIS_MIN_DANMAKU_RANGE.1
            ));
        }
        if self.enabled {
            if self.model.trim().is_empty() {
                return Err("启用 AI 分析需要填写 model".to_string());
            }
            check_base_url("ai_analysis.base_url", &self.base_url)?;
        }
        Ok(())
    }
}

fn in_range(value: u64, range: (u64, u64)) -> bool {
    (range.0..=range.1).contains(&value)
}

/// 启用某个能力时基地址必须是一个 http(s) 地址。
///
/// 这里只作出站请求，所以回环明文 `http://` 也允许：本地 whisper 服务、
/// 局域网内的自建网关都是常见部署。
fn check_base_url(field: &str, base_url: &str) -> Result<(), String> {
    let trimmed = base_url.trim();
    let parsed =
        reqwest::Url::parse(trimmed).map_err(|_| format!("{field} 不是合法的 URL：{trimmed}"))?;
    let valid = matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && trimmed.chars().all(|character| !character.is_control());
    if valid {
        Ok(())
    } else {
        Err(format!(
            "{field} 必须是不带用户名密码的 http/https 地址：{trimmed}"
        ))
    }
}

// ---------------------------------------------------------------------------
// 配置的落盘形态
// ---------------------------------------------------------------------------

// 落盘结构体缺字段时不能用 `bool`/`u64` 的零值：老库里没有这些列，
// 读回来应该等于 [`PipelineConfig::default`]，否则 skip_silence 会莫名变成 false。

fn default_true() -> bool {
    true
}

fn default_provider() -> String {
    AudioSubtitleConfig::default().provider
}

fn default_asr_model() -> String {
    AudioSubtitleConfig::default().model
}

fn default_language() -> String {
    AudioSubtitleConfig::default().language
}

fn default_chunk_secs() -> u64 {
    AudioSubtitleConfig::default().chunk_secs
}

fn default_max_asr_minutes() -> u64 {
    AudioSubtitleConfig::default().max_asr_minutes_per_session
}

fn default_ffmpeg_path() -> String {
    AudioSubtitleConfig::default().ffmpeg_path
}

fn default_max_chat_tokens() -> u64 {
    AiAnalysisConfig::default().max_chat_tokens_per_session
}

fn default_analysis_interval_secs() -> u64 {
    AiAnalysisConfig::default().analysis_interval_secs
}

fn default_analysis_min_danmaku() -> u64 {
    AiAnalysisConfig::default().analysis_min_danmaku
}

/// [`AudioSubtitleConfig`] 的落盘形态：密钥只在这里以明文出现，且只进数据库。
/// 新增字段一律带默认值，老库照常读回。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredAudioSubtitle {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_asr_model")]
    pub model: String,
    #[serde(default)]
    pub local_model_dir: String,
    #[serde(default)]
    pub x_asr_hotwords: Vec<String>,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_chunk_secs")]
    pub chunk_secs: u64,
    #[serde(default = "default_true")]
    pub skip_silence: bool,
    #[serde(default)]
    pub detect_songs: bool,
    #[serde(default = "default_max_asr_minutes")]
    pub max_asr_minutes_per_session: u64,
    #[serde(default = "default_ffmpeg_path")]
    pub ffmpeg_path: String,
}

/// [`AiAnalysisConfig`] 的落盘形态。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredAiAnalysis {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_true")]
    pub include_danmaku_context: bool,
    #[serde(default = "default_max_chat_tokens")]
    pub max_chat_tokens_per_session: u64,
    #[serde(default = "default_analysis_interval_secs")]
    pub analysis_interval_secs: u64,
    #[serde(default = "default_analysis_min_danmaku")]
    pub analysis_min_danmaku: u64,
}

/// [`PipelineConfig`] 的落盘形态。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredPipeline {
    #[serde(default)]
    pub audio_subtitle: StoredAudioSubtitle,
    #[serde(default)]
    pub ai_analysis: StoredAiAnalysis,
}

// 整段缺失（老库）时 `#[serde(default)]` 用的是这些 `Default`：
// 必须等于配置的默认值，而不是全零值。
impl Default for StoredAudioSubtitle {
    fn default() -> Self {
        AudioSubtitleConfig::default().into()
    }
}

impl Default for StoredAiAnalysis {
    fn default() -> Self {
        AiAnalysisConfig::default().into()
    }
}

impl Default for StoredPipeline {
    fn default() -> Self {
        PipelineConfig::default().into()
    }
}

impl From<AudioSubtitleConfig> for StoredAudioSubtitle {
    fn from(config: AudioSubtitleConfig) -> Self {
        Self {
            enabled: config.enabled,
            provider: config.provider,
            base_url: config.base_url,
            api_key: config.api_key.expose().map(str::to_string),
            model: config.model,
            local_model_dir: config.local_model_dir,
            x_asr_hotwords: config.x_asr_hotwords,
            language: config.language,
            chunk_secs: config.chunk_secs,
            skip_silence: config.skip_silence,
            detect_songs: config.detect_songs,
            max_asr_minutes_per_session: config.max_asr_minutes_per_session,
            ffmpeg_path: config.ffmpeg_path,
        }
    }
}

impl From<StoredAudioSubtitle> for AudioSubtitleConfig {
    fn from(stored: StoredAudioSubtitle) -> Self {
        Self {
            enabled: stored.enabled,
            provider: stored.provider,
            base_url: stored.base_url,
            api_key: Secret::new(stored.api_key),
            model: stored.model,
            local_model_dir: stored.local_model_dir,
            x_asr_hotwords: stored.x_asr_hotwords,
            language: stored.language,
            chunk_secs: stored.chunk_secs,
            skip_silence: stored.skip_silence,
            detect_songs: stored.detect_songs,
            max_asr_minutes_per_session: stored.max_asr_minutes_per_session,
            ffmpeg_path: stored.ffmpeg_path,
        }
    }
}

impl From<AiAnalysisConfig> for StoredAiAnalysis {
    fn from(config: AiAnalysisConfig) -> Self {
        Self {
            enabled: config.enabled,
            base_url: config.base_url,
            api_key: config.api_key.expose().map(str::to_string),
            model: config.model,
            include_danmaku_context: config.include_danmaku_context,
            max_chat_tokens_per_session: config.max_chat_tokens_per_session,
            analysis_interval_secs: config.analysis_interval_secs,
            analysis_min_danmaku: config.analysis_min_danmaku,
        }
    }
}

impl From<StoredAiAnalysis> for AiAnalysisConfig {
    fn from(stored: StoredAiAnalysis) -> Self {
        Self {
            enabled: stored.enabled,
            base_url: stored.base_url,
            api_key: Secret::new(stored.api_key),
            model: stored.model,
            include_danmaku_context: stored.include_danmaku_context,
            max_chat_tokens_per_session: stored.max_chat_tokens_per_session,
            analysis_interval_secs: stored.analysis_interval_secs,
            analysis_min_danmaku: stored.analysis_min_danmaku,
        }
    }
}

impl From<PipelineConfig> for StoredPipeline {
    fn from(config: PipelineConfig) -> Self {
        Self {
            audio_subtitle: config.audio_subtitle.into(),
            ai_analysis: config.ai_analysis.into(),
        }
    }
}

impl From<StoredPipeline> for PipelineConfig {
    fn from(stored: StoredPipeline) -> Self {
        Self {
            audio_subtitle: stored.audio_subtitle.into(),
            ai_analysis: stored.ai_analysis.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// outbox 类型
// ---------------------------------------------------------------------------

/// outbox 里一条待发数据的类型。
///
/// 上传器只取走自己认识的类型：字幕批次、AI 报告各有各的接口，不能混进
/// 弹幕批次的队列里发到 `/api/v1/batches`——那会被中心站当成非法载荷拒掉，
/// 数据却已经从队列里删了。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxKind {
    /// 弹幕事件批次（Stage 1）。
    Batch,
    /// 字幕分段批次（Stage 2）。
    SubtitleBatch,
    /// AI 分析报告（Stage 2）。
    AiAnalysis,
    Song,
}

impl OutboxKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OutboxKind::Batch => "batch",
            OutboxKind::SubtitleBatch => "subtitle_batch",
            OutboxKind::AiAnalysis => "ai_analysis",
            OutboxKind::Song => "song",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::from_str(value).ok()
    }
}

impl FromStr for OutboxKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "batch" => Ok(Self::Batch),
            "subtitle_batch" => Ok(Self::SubtitleBatch),
            "ai_analysis" => Ok(Self::AiAnalysis),
            "song" => Ok(Self::Song),
            other => Err(format!("unknown outbox kind: {other}")),
        }
    }
}

impl fmt::Display for OutboxKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Stage 2 上传产物
// ---------------------------------------------------------------------------

/// 一段字幕。时间一律 Unix 毫秒，和场次时间轴对齐。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubtitleSegment {
    pub start_ms: i64,
    /// 开区间右端点：`end_ms > start_ms`。
    pub end_ms: i64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    /// 0–1 的置信度，接口没给就不带。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    /// 产出方式，目前只有 [`Self::SOURCE_ASR`]。
    pub source: String,
}

impl SubtitleSegment {
    pub const SOURCE_ASR: &'static str = "asr";

    pub fn new(start_ms: i64, end_ms: i64, text: impl Into<String>) -> Self {
        Self {
            start_ms,
            end_ms,
            text: text.into(),
            language: None,
            speaker: None,
            confidence: None,
            source: Self::SOURCE_ASR.to_string(),
        }
    }

    /// 入队前的自检：时间合法、正文非空、不带凭据。
    pub fn validate(&self) -> Result<(), String> {
        if !danmaku_kit::timeline::is_valid_unix_millis(self.start_ms) {
            return Err(format!(
                "subtitle segment start_ms {} is not a valid Unix millisecond timestamp",
                self.start_ms
            ));
        }
        if self.end_ms <= self.start_ms || !danmaku_kit::timeline::is_valid_unix_millis(self.end_ms)
        {
            return Err(format!(
                "subtitle segment end_ms {} must be greater than start_ms {}",
                self.end_ms, self.start_ms
            ));
        }
        if self.text.trim().is_empty() {
            return Err("subtitle segment text must not be empty".to_string());
        }
        if self
            .confidence
            .is_some_and(|confidence| !(0.0..=1.0).contains(&confidence))
        {
            return Err("subtitle segment confidence must be within 0–1".to_string());
        }
        validate_artifact(self)
    }
}

/// AI 分析里的一条高光时刻。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalysisHighlight {
    /// Unix 毫秒，落在被分析场次的时间轴上。
    pub at_ms: i64,
    pub title: String,
    pub detail: String,
}

/// 一份 AI 分析报告，对应一个场次（或场次内的一段时间窗口）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiAnalysisReport {
    pub room_id: String,
    pub streamer_uid: String,
    /// 场次锚点：B 站 `live_time`，Unix 毫秒。中心站用它和主播 UID 算 session_id。
    pub live_start_ms: i64,
    /// 这份报告实际覆盖的时间窗口，Unix 毫秒。
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    pub provider: String,
    pub model: String,
    pub generated_at_ms: i64,
    pub summary: String,
    #[serde(default)]
    pub highlights: Vec<AnalysisHighlight>,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// 是否带上了弹幕上下文。没带时报告只代表语音内容，读的人得知道这一点。
    #[serde(default)]
    pub danmaku_context_included: bool,
    #[serde(default)]
    pub chat_tokens_used: u64,
}

impl AiAnalysisReport {
    /// 入队前的自检：场次身份齐全、时间合法、不带凭据。
    pub fn validate(&self) -> Result<(), String> {
        if self.room_id.trim().is_empty() || self.streamer_uid.trim().is_empty() {
            return Err("analysis report needs room_id and streamer_uid".to_string());
        }
        let times = [
            ("live_start_ms", self.live_start_ms),
            ("window_start_ms", self.window_start_ms),
            ("window_end_ms", self.window_end_ms),
            ("generated_at_ms", self.generated_at_ms),
        ];
        for (name, value) in times.iter() {
            if !danmaku_kit::timeline::is_valid_unix_millis(*value) {
                return Err(format!(
                    "analysis report {name} {value} is not a valid Unix millisecond timestamp"
                ));
            }
        }
        if self.window_end_ms <= self.window_start_ms {
            return Err(
                "analysis report window_end_ms must be greater than window_start_ms".to_string(),
            );
        }
        if self.model.trim().is_empty() || self.summary.trim().is_empty() {
            return Err("analysis report needs model and summary".to_string());
        }
        validate_artifact(self)
    }
}

/// 一批字幕分段：一个房间在一段时间窗口里的转写结果，整件入队、整件上传。
///
/// 与弹幕批次（`liveloom_contract::Batch`）平行的 Stage 2 产物，走自己的接口
/// `POST /api/v1/subtitles`。`batch_id` 同时是 outbox 里的行 id；时间一律 Unix
/// 毫秒，与场次时间轴对齐。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubtitleBatch {
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    pub batch_id: uuid::Uuid,
    pub room_id: String,
    pub streamer_uid: String,
    pub streamer_name: String,
    pub title: String,
    /// 场次锚点：B 站 `live_time`，Unix 毫秒。中心站用它和主播 UID 算 session_id。
    pub live_start_ms: i64,
    /// 这批字幕覆盖的时间窗口，Unix 毫秒。
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    pub segments: Vec<SubtitleSegment>,
}

impl SubtitleBatch {
    /// 入队前的自检：协议版本不超前、场次身份齐全、时间合法、分段逐条过关、不带凭据。
    pub fn validate(&self) -> Result<(), String> {
        if self.protocol_version > liveloom_contract::PROTOCOL_VERSION {
            return Err(format!(
                "subtitle batch protocol_version {} is newer than the supported {}",
                self.protocol_version,
                liveloom_contract::PROTOCOL_VERSION
            ));
        }
        if self.room_id.trim().is_empty() || self.streamer_uid.trim().is_empty() {
            return Err("subtitle batch needs room_id and streamer_uid".to_string());
        }
        let times = [
            ("live_start_ms", self.live_start_ms),
            ("window_start_ms", self.window_start_ms),
            ("window_end_ms", self.window_end_ms),
        ];
        for (name, value) in times.iter() {
            if !danmaku_kit::timeline::is_valid_unix_millis(*value) {
                return Err(format!(
                    "subtitle batch {name} {value} is not a valid Unix millisecond timestamp"
                ));
            }
        }
        if self.window_end_ms <= self.window_start_ms {
            return Err(
                "subtitle batch window_end_ms must be greater than window_start_ms".to_string(),
            );
        }
        if self.segments.is_empty() {
            return Err("subtitle batch needs at least one segment".to_string());
        }
        for (index, segment) in self.segments.iter().enumerate() {
            segment
                .validate()
                .map_err(|error| format!("subtitle segment {index}: {error}"))?;
        }
        validate_artifact(self)
    }
}

fn default_protocol_version() -> u32 {
    liveloom_contract::PROTOCOL_VERSION
}

/// 送给 AI 分析的一条弹幕上下文。
///
/// 分析器不直接碰 `danmaku_kit::DanmakuEvent`：归档事件字段很多，绝大多数对
/// 「观众在说什么」没有帮助，逐条序列化只会白白占掉 token。采集端在事件入库时
/// 顺手转成这个轻量结构，存进内存里的环形缓冲
/// [`crate::capture::RecentDanmaku`]，分析窗口时再按时间取出来。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DanmakuContextItem {
    /// 事件时间，Unix 毫秒，与字幕、场次在同一时间轴上。
    pub timestamp_ms: i64,
    /// 事件类型：`danmaku` / `superChat` / `gift` / `guard` …
    pub kind: String,
    pub username: String,
    pub content: String,
}

impl From<&danmaku_kit::DanmakuEvent> for DanmakuContextItem {
    fn from(event: &danmaku_kit::DanmakuEvent) -> Self {
        Self {
            // 共享事件的时间是 Unix 秒；不在合理区间（比如 0）时记 0，
            // 它自然落不进任何分析窗口。
            timestamp_ms: danmaku_kit::timeline::secs_to_millis(event.timestamp as i64)
                .unwrap_or_default(),
            kind: event.event_type.clone(),
            username: event.username.clone(),
            content: event.content.clone(),
        }
    }
}

/// 载荷里绝不允许出现的键名（全部小写比较）。
const CREDENTIAL_KEYS: [&str; 13] = [
    "cookie",
    "cookies",
    "sessdata",
    "bili_jct",
    "authorization",
    "access_token",
    "refresh_token",
    "api_key",
    "apikey",
    "node_token",
    "password",
    "secret",
    "x-api-key",
];

/// 递归查找载荷里第一个凭据键名，返回它。
///
/// 只匹配确切的键名，不做子串匹配：`token` 是红包/奖品事件的合法字段，
/// 不能因为名字里带 token 就拒绝整份产物。
pub fn find_credential_key(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => map.iter().find_map(|(key, nested)| {
            let lowered = key.to_ascii_lowercase();
            if CREDENTIAL_KEYS.contains(&lowered.as_str()) {
                Some(key.clone())
            } else {
                find_credential_key(nested)
            }
        }),
        Value::Array(items) => items.iter().find_map(find_credential_key),
        _ => None,
    }
}

/// 校验一份即将入队上传的产物：序列化成功，且没有夹带凭据。
///
/// 中心站会用同样的规则拒绝整批，本地先拦住，outbox 里才不会留下
/// 永远发不出去的行。
pub fn validate_artifact<T: Serialize + ?Sized>(artifact: &T) -> Result<(), String> {
    let value = serde_json::to_value(artifact)
        .map_err(|error| format!("artifact is not serializable: {error}"))?;
    match find_credential_key(&value) {
        Some(key) => Err(format!(
            "artifact must not carry credentials (found `{key}`)"
        )),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Stage 2 运行时状态
// ---------------------------------------------------------------------------

/// 某个房间的流水线此刻在做什么。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStageState {
    /// 没有在跑音频转字幕或 AI 分析。
    #[default]
    Idle,
    /// ffmpeg 正在抓取一段音频。
    CapturingAudio,
    /// 音频已送去转写，在等结果。
    Transcribing,
    /// 正在调用对话模型做分析。
    Analyzing,
    /// 上一轮出错了，原因在 [`RoomPipelineStatus::last_error`]。
    Error,
}

impl PipelineStageState {
    /// 落盘与接口里用的名字。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::CapturingAudio => "capturing_audio",
            Self::Transcribing => "transcribing",
            Self::Analyzing => "analyzing",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for PipelineStageState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个房间的流水线状态快照：控制台展示用，也落进 `pipeline_status` 表，
/// 重启后不用从零开始猜。
///
/// 所有字段都带 `default`：旧版本节点写下的行缺字段时照常读回。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomPipelineStatus {
    pub room_id: String,
    /// 这个房间的音频转字幕是否在跑（综合全局开关与房间覆盖）。
    #[serde(default)]
    pub audio_subtitle_active: bool,
    /// 这个房间的 AI 分析是否在跑。
    #[serde(default)]
    pub ai_analysis_active: bool,
    #[serde(default)]
    pub stage: PipelineStageState,
    /// 处理过的音频分片数（含跳过静音的）。
    #[serde(default)]
    pub chunks_processed: u64,
    /// 因静音而没送转写的分片数。
    #[serde(default)]
    pub chunks_skipped_silence: u64,
    /// 本场已送转写的音频时长，单位分钟（向上取整），对照 `max_asr_minutes_per_session`。
    #[serde(default)]
    pub asr_minutes_used: u64,
    /// 产出的字幕分段总数。
    #[serde(default)]
    pub subtitles_produced: u64,
    /// 本场对话模型已用掉的 token，对照 `max_chat_tokens_per_session`。
    #[serde(default)]
    pub chat_tokens_used: u64,
    /// 产出的 AI 报告数。
    #[serde(default)]
    pub reports_produced: u64,
    #[serde(default)]
    pub last_chunk_at_ms: Option<i64>,
    #[serde(default)]
    pub last_analysis_at_ms: Option<i64>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// 当前计数所属场次的开播锚点（Unix 毫秒）。换场时据此清零计数。
    #[serde(default)]
    pub session_anchor_ms: Option<i64>,
}

impl RoomPipelineStatus {
    /// 全零起步的空闲状态。
    pub fn new(room_id: impl Into<String>) -> Self {
        Self {
            room_id: room_id.into(),
            audio_subtitle_active: false,
            ai_analysis_active: false,
            stage: PipelineStageState::Idle,
            chunks_processed: 0,
            chunks_skipped_silence: 0,
            asr_minutes_used: 0,
            subtitles_produced: 0,
            chat_tokens_used: 0,
            reports_produced: 0,
            last_chunk_at_ms: None,
            last_analysis_at_ms: None,
            last_error: None,
            session_anchor_ms: None,
        }
    }

    /// 若开播锚点变了（换了一场直播），清空本场累计计数。
    pub fn reset_for_session_if_needed(&mut self, live_start_ms: i64) {
        if self.session_anchor_ms == Some(live_start_ms) {
            return;
        }
        let room_id = self.room_id.clone();
        let audio_subtitle_active = self.audio_subtitle_active;
        let ai_analysis_active = self.ai_analysis_active;
        *self = Self::new(room_id);
        self.audio_subtitle_active = audio_subtitle_active;
        self.ai_analysis_active = ai_analysis_active;
        self.session_anchor_ms = Some(live_start_ms);
    }
}

// ---------------------------------------------------------------------------
// ffmpeg 探测
// ---------------------------------------------------------------------------

/// `ffmpeg -version` 最多等多久。正常情况下它瞬间就返回。
const FFMPEG_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// 探测 ffmpeg 是否可用：给了显式路径就看文件在不在，否则到 `PATH` 上找。
///
/// `ffmpeg_path` 为空时按 `ffmpeg` 处理。显式路径只认文件、不执行——那是
/// 设置页里填的字符串，在真正要用它之前不该被当成命令跑起来。
pub fn detect_ffmpeg(ffmpeg_path: &str) -> bool {
    let candidate = ffmpeg_path.trim();
    let candidate = if candidate.is_empty() {
        "ffmpeg"
    } else {
        candidate
    };
    let path = Path::new(candidate);
    if path.is_absolute() || path.components().count() > 1 {
        return locate_explicit(path).is_some();
    }
    match resolve_ffmpeg(candidate) {
        Some(executable) => run_version_probe(executable),
        None => false,
    }
}

/// 找出 ffmpeg 可执行文件在哪里，规则与 [`detect_ffmpeg`] 相同，但既不执行它、
/// 也不返回「可不可用」：真正要起进程时用这个，拿到的是可以直接交给
/// `Command::new` 的路径。
///
/// - 显式路径（绝对路径，或带目录的相对路径）：文件存在才算找到，Windows 上
///   允许省略 `.exe`；
/// - 单独一个程序名：只在 `PATH` 的各个目录里找，不交给操作系统解析
///   （见 [`resolve_on_path`]），所以不会被当前目录里的同名程序顶掉。
pub fn resolve_ffmpeg(ffmpeg_path: &str) -> Option<PathBuf> {
    let candidate = ffmpeg_path.trim();
    let candidate = if candidate.is_empty() {
        "ffmpeg"
    } else {
        candidate
    };
    let path = Path::new(candidate);
    if path.is_absolute() || path.components().count() > 1 {
        return locate_explicit(path);
    }
    if candidate == "ffmpeg" {
        if let Some(bundled) = std::env::current_exe().ok().and_then(|exe| {
            let dir = exe.parent()?.join("ffmpeg/bin");
            locate_explicit(&dir.join(format!("ffmpeg{}", std::env::consts::EXE_SUFFIX)))
        }) {
            return Some(bundled);
        }
    }
    resolve_on_path(candidate)
}

/// 显式路径：文件存在即可，Windows 上允许省略 `.exe`。
fn locate_explicit(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    #[cfg(windows)]
    if path.extension().is_none() {
        let with_exe = path.with_extension("exe");
        if with_exe.is_file() {
            return Some(with_exe);
        }
    }
    None
}

/// 只按 `PATH` 逐个目录找，不交给操作系统解析。
///
/// Windows 上 `CreateProcess` 会先搜程序所在目录和当前目录再搜 `PATH`，
/// 数据目录里随便一个同名 `ffmpeg.exe` 都可能被优先执行。自己扫 `PATH`
/// 就没有这个口子。
fn resolve_on_path(program: &str) -> Option<PathBuf> {
    let directories = std::env::var_os("PATH")?;
    let executable_names: Vec<String> = if cfg!(windows) {
        // `PATHEXT` 缺失时用系统默认值。
        let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut names = vec![program.to_string()];
        names.extend(
            extensions
                .split(';')
                .map(|extension| format!("{program}{}", extension.trim()))
                .filter(|name| name != program),
        );
        names
    } else {
        vec![program.to_string()]
    };
    std::env::split_paths(&directories)
        .filter(|directory| !directory.as_os_str().is_empty())
        .find_map(|directory| {
            executable_names.iter().find_map(|name| {
                let candidate = directory.join(name);
                candidate.is_file().then_some(candidate)
            })
        })
}

fn run_version_probe(executable: PathBuf) -> bool {
    let mut command = Command::new(&executable);
    command
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Windows：不要为一次探测闪出黑色控制台窗口。
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = Instant::now() + FFMPEG_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                // 卡死了：杀掉并视为不可用，探测不能拖住启动。
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_tokens_but_keeps_them_recognizable() {
        // 节点令牌：保留 `lln_` 前缀和末 4 位，能和中心站的签发列表对上号。
        assert_eq!(mask_secret("lln_2f8a1c9e7b3d4451"), "lln_****4451");
        // 没有 `_` 前缀的密钥（`sk-…`）：只留末 4 位。
        assert_eq!(mask_secret("sk-abcdef0123456789"), "****6789");
        // 太短的值连末 4 位都不留。
        assert_eq!(mask_secret("abc"), "****");
        assert_eq!(mask_secret(""), "****");
    }

    #[test]
    fn secret_never_leaks_through_debug() {
        let secret = Secret::from_raw("  lln_token_value_1234  ");
        assert!(secret.is_set());
        assert_eq!(secret.expose(), Some("lln_token_value_1234"));
        assert_eq!(secret.masked().as_deref(), Some("lln_****1234"));
        assert!(!format!("{secret:?}").contains("token_value"));
        // 空白串等价于未配置。
        assert!(!Secret::from_raw("   ").is_set());
        assert!(!Secret::default().is_set());
        assert_eq!(format!("{:?}", Secret::default()), "Secret(<unset>)");
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let pipeline = PipelineConfig::default();
        let audio = &pipeline.audio_subtitle;
        assert!(!audio.enabled);
        assert_eq!(audio.provider, "openai_compatible");
        assert_eq!(audio.model, "whisper-1");
        assert_eq!(audio.local_model_dir, "");
        assert_eq!(audio.language, "zh");
        assert_eq!(audio.chunk_secs, 60);
        assert!(audio.skip_silence);
        assert_eq!(audio.max_asr_minutes_per_session, 300);
        assert_eq!(audio.ffmpeg_path, "ffmpeg");
        let analysis = &pipeline.ai_analysis;
        assert!(!analysis.enabled);
        assert!(analysis.include_danmaku_context);
        assert_eq!(analysis.max_chat_tokens_per_session, 300_000);
        assert_eq!(analysis.analysis_interval_secs, 300);
        assert_eq!(analysis.analysis_min_danmaku, 100);
        assert!(pipeline.validate().is_ok());
    }

    #[test]
    fn stored_round_trip_preserves_every_field_including_secrets() {
        let pipeline = PipelineConfig {
            audio_subtitle: AudioSubtitleConfig {
                enabled: true,
                base_url: "http://127.0.0.1:9000/v1".into(),
                api_key: Secret::from_raw("sk-local"),
                local_model_dir: "D:/models/sherpa-onnx".into(),
                ..AudioSubtitleConfig::default()
            },
            ai_analysis: AiAnalysisConfig {
                model: "gpt-4o-mini".into(),
                api_key: Secret::from_raw("lln_analytics_key_0001"),
                include_danmaku_context: false,
                ..AiAnalysisConfig::default()
            },
        };
        let json = serde_json::to_string(&StoredPipeline::from(pipeline.clone())).unwrap();
        let restored: StoredPipeline = serde_json::from_str(&json).unwrap();
        assert_eq!(PipelineConfig::from(restored), pipeline);
    }

    #[test]
    fn reading_an_old_database_without_pipeline_section_yields_defaults() {
        // 老库的 settings.json 里没有 pipeline 字段：等于完整默认值。
        let restored: StoredPipeline = serde_json::from_str("{}").unwrap();
        assert_eq!(PipelineConfig::from(restored), PipelineConfig::default());
        // 只有部分字段：缺的回到默认值，而不是零值。
        let partial: StoredPipeline = serde_json::from_str(
            r#"{"audio_subtitle": {"enabled": true, "base_url": "https://x.example/v1"}}"#,
        )
        .unwrap();
        let pipeline = PipelineConfig::from(partial);
        assert!(pipeline.audio_subtitle.enabled);
        assert_eq!(pipeline.audio_subtitle.model, "whisper-1");
        assert_eq!(pipeline.audio_subtitle.chunk_secs, 60);
        assert!(pipeline.audio_subtitle.skip_silence);
        assert_eq!(pipeline.audio_subtitle.local_model_dir, "");
        assert_eq!(pipeline.ai_analysis.max_chat_tokens_per_session, 300_000);
        // 显式写下的 false 必须保留，不能被默认值顶掉。
        let explicit: StoredPipeline =
            serde_json::from_str(r#"{"audio_subtitle": {"skip_silence": false}}"#).unwrap();
        assert!(!PipelineConfig::from(explicit).audio_subtitle.skip_silence);
    }

    #[test]
    fn validation_rejects_out_of_range_values_with_readable_messages() {
        let mut pipeline = PipelineConfig::default();
        pipeline.audio_subtitle.provider = "carrier_pigeon".into();
        assert!(pipeline.validate().unwrap_err().contains("provider"));

        let mut pipeline = PipelineConfig::default();
        pipeline.audio_subtitle.chunk_secs = 0;
        assert!(pipeline.validate().unwrap_err().contains("chunk_secs"));

        let mut pipeline = PipelineConfig::default();
        pipeline.ai_analysis.max_chat_tokens_per_session = 1;
        assert!(pipeline
            .validate()
            .unwrap_err()
            .contains("max_chat_tokens_per_session"));

        let mut pipeline = PipelineConfig::default();
        pipeline.ai_analysis.analysis_interval_secs = 5;
        assert!(pipeline
            .validate()
            .unwrap_err()
            .contains("analysis_interval_secs"));
        pipeline.ai_analysis.analysis_interval_secs = 3_601;
        assert!(pipeline
            .validate()
            .unwrap_err()
            .contains("analysis_interval_secs"));

        let mut pipeline = PipelineConfig::default();
        pipeline.ai_analysis.analysis_min_danmaku = 1_001;
        assert!(pipeline
            .validate()
            .unwrap_err()
            .contains("analysis_min_danmaku"));
        // 0 表示关闭按弹幕条数触发，是合法值。
        pipeline.ai_analysis.analysis_min_danmaku = 0;
        assert!(pipeline.validate().is_ok());

        // 未启用时不强制要求基地址；启用后必须是 http(s)。
        let mut pipeline = PipelineConfig::default();
        pipeline.audio_subtitle.enabled = true;
        pipeline.audio_subtitle.base_url = "ftp://example.com".into();
        assert!(pipeline.validate().unwrap_err().contains("base_url"));
        pipeline.audio_subtitle.base_url = "http://127.0.0.1:9000/v1".into();
        assert!(pipeline.validate().is_ok());

        // 本地模型不要求 Base URL / model，但必须填写模型目录。
        let mut pipeline = PipelineConfig::default();
        pipeline.audio_subtitle.enabled = true;
        pipeline.audio_subtitle.provider = PROVIDER_LOCAL_SHERPA.into();
        assert!(pipeline.validate().unwrap_err().contains("local_model_dir"));
        pipeline.audio_subtitle.local_model_dir = "D:/models/stt/zh".into();
        pipeline.audio_subtitle.base_url.clear();
        pipeline.audio_subtitle.model.clear();
        assert!(pipeline.validate().is_ok());

        let mut pipeline = PipelineConfig::default();
        pipeline.ai_analysis.enabled = true;
        assert!(pipeline.validate().unwrap_err().contains("model"));
    }

    #[test]
    fn outbox_kind_wire_names_are_stable() {
        // outbox.kind 列里存的就是这些字符串，中心站与后续迁移都依赖它们。
        assert_eq!(
            serde_json::to_value(OutboxKind::Batch).unwrap(),
            json!("batch")
        );
        assert_eq!(
            serde_json::to_value(OutboxKind::SubtitleBatch).unwrap(),
            json!("subtitle_batch")
        );
        assert_eq!(
            serde_json::to_value(OutboxKind::AiAnalysis).unwrap(),
            json!("ai_analysis")
        );
        for kind in [
            OutboxKind::Batch,
            OutboxKind::SubtitleBatch,
            OutboxKind::AiAnalysis,
            OutboxKind::Song,
        ] {
            assert_eq!(OutboxKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(OutboxKind::parse("CarrierPigeon"), None);
    }

    #[test]
    fn subtitle_segments_validate_time_text_and_confidence() {
        let valid = SubtitleSegment::new(1_800_000_000_000, 1_800_000_003_000, "大家好");
        assert!(valid.validate().is_ok());
        assert_eq!(valid.source, "asr");

        let backwards = SubtitleSegment::new(1_800_000_003_000, 1_800_000_000_000, "大家好");
        assert!(backwards.validate().is_err());
        let empty = SubtitleSegment::new(1_800_000_000_000, 1_800_000_003_000, "  ");
        assert!(empty.validate().is_err());
        let too_confident = SubtitleSegment {
            confidence: Some(1.2),
            ..valid.clone()
        };
        assert!(too_confident.validate().is_err());
        let nonsense_time = SubtitleSegment::new(42, 99, "大家好");
        assert!(nonsense_time.validate().is_err());
    }

    fn report() -> AiAnalysisReport {
        AiAnalysisReport {
            room_id: "527206".into(),
            streamer_uid: "42".into(),
            live_start_ms: 1_800_000_000_000,
            window_start_ms: 1_800_000_000_000,
            window_end_ms: 1_800_000_500_000,
            provider: "openai_compatible".into(),
            model: "gpt-4o-mini".into(),
            generated_at_ms: 1_800_000_501_000,
            summary: "聊了今天的排位赛".into(),
            highlights: vec![AnalysisHighlight {
                at_ms: 1_800_000_100_000,
                title: "翻盘".into(),
                detail: "最后一波团战".into(),
            }],
            topics: vec!["游戏".into()],
            keywords: vec!["排位".into()],
            danmaku_context_included: true,
            chat_tokens_used: 12_000,
        }
    }

    #[test]
    fn analysis_report_round_trips_and_validates() {
        let original = report();
        let json = serde_json::to_string(&original).unwrap();
        let restored: AiAnalysisReport = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, original);
        assert!(original.validate().is_ok());

        let mut broken = report();
        broken.window_end_ms = broken.window_start_ms;
        assert!(broken.validate().is_err());
        let mut broken = report();
        broken.streamer_uid.clear();
        assert!(broken.validate().is_err());
        let mut broken = report();
        broken.generated_at_ms = 5;
        assert!(broken.validate().is_err());
    }

    #[test]
    fn artifacts_carrying_credentials_are_rejected_before_queuing() {
        let payload = json!({
            "room_id": "527206",
            "nested": { "fine": true, "meta": { "Authorization": "Bearer lln_x" } }
        });
        assert_eq!(
            find_credential_key(&payload).as_deref(),
            Some("Authorization")
        );
        let payload = json!({"events": [{"ok": 1}, {"Cookie": "SESSDATA=…"}]});
        assert_eq!(find_credential_key(&payload).as_deref(), Some("Cookie"));
        let leaky = json!({"summary": "ok", "api_key": "sk-leak"});
        let error = validate_artifact(&leaky).unwrap_err();
        assert!(error.contains("api_key"), "{error}");

        // `token` 是红包事件的合法字段，不能被误伤。
        let payload = json!({"token": "red-envelope", "text": "hello"});
        assert_eq!(find_credential_key(&payload), None);
        assert!(validate_artifact(&payload).is_ok());
    }

    #[test]
    fn ffmpeg_probe_handles_missing_and_explicit_paths() {
        // 不存在的显式路径：不可用，且不会去执行别的东西。
        assert!(!detect_ffmpeg("C:/definitely/not/here/ffmpeg.exe"));
        assert!(!detect_ffmpeg("/definitely/not/here/ffmpeg"));
        // 一个根本不存在的程序名：PATH 上找不到。结果不依赖机器上装没装 ffmpeg。
        assert!(!detect_ffmpeg("liveloom-no-such-ffmpeg-7f3a"));
        // 显式路径只看「文件在不在」：本文件存在，所以算找到（不执行它）。
        assert!(detect_ffmpeg("src/pipeline.rs"));
    }

    #[test]
    fn path_lookup_does_not_fall_back_to_the_working_directory() {
        // `cargo` 一定在 PATH 上（测试正在被它驱动）。
        assert!(resolve_on_path("cargo").is_some());
        assert_eq!(resolve_on_path("liveloom-no-such-program-7f3a"), None);
        // 带分隔符的名字不属于「PATH 上的程序名」。
        assert_eq!(resolve_on_path("src/cargo"), None);
    }

    fn subtitle_batch() -> SubtitleBatch {
        SubtitleBatch {
            protocol_version: liveloom_contract::PROTOCOL_VERSION,
            batch_id: uuid::Uuid::parse_str("0b6f9d3e-6d1e-4a9a-9c0f-2f4b5c6d7e8f").unwrap(),
            room_id: "527206".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "离线验收直播".into(),
            live_start_ms: 1_800_000_000_000,
            window_start_ms: 1_800_000_000_000,
            window_end_ms: 1_800_000_060_000,
            segments: vec![
                SubtitleSegment::new(1_800_000_000_500, 1_800_000_003_000, "大家好"),
                SubtitleSegment::new(1_800_000_020_000, 1_800_000_023_500, "今天聊聊排位"),
            ],
        }
    }

    #[test]
    fn subtitle_batches_round_trip_and_validate() {
        let original = subtitle_batch();
        assert!(original.validate().is_ok());
        let json = serde_json::to_string(&original).unwrap();
        let restored: SubtitleBatch = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, original);

        // 协议版本缺省为当前版本：旧节点不带这个字段。
        let mut value = serde_json::to_value(&original).unwrap();
        value.as_object_mut().unwrap().remove("protocol_version");
        let legacy: SubtitleBatch = serde_json::from_value(value).unwrap();
        assert_eq!(legacy.protocol_version, liveloom_contract::PROTOCOL_VERSION);

        // 比节点更新的协议版本不往中心站发：中心站只会拒掉。
        let mut newer = subtitle_batch();
        newer.protocol_version = liveloom_contract::PROTOCOL_VERSION + 1;
        assert!(newer.validate().unwrap_err().contains("protocol_version"));

        let mut broken = subtitle_batch();
        broken.streamer_uid.clear();
        assert!(broken.validate().unwrap_err().contains("streamer_uid"));
        let mut broken = subtitle_batch();
        broken.window_end_ms = broken.window_start_ms;
        assert!(broken.validate().unwrap_err().contains("window_end_ms"));
        let mut broken = subtitle_batch();
        broken.live_start_ms = 5;
        assert!(broken.validate().unwrap_err().contains("live_start_ms"));
        // 没有分段不算一批字幕。
        let mut broken = subtitle_batch();
        broken.segments.clear();
        assert!(broken.validate().is_err());
        // 坏分段的序号出现在错误里，排查时不用逐条猜。
        let mut broken = subtitle_batch();
        broken.segments[1].end_ms = broken.segments[1].start_ms;
        let error = broken.validate().unwrap_err();
        assert!(error.contains("segment 1"), "{error}");
    }

    /// 凭据自检只看键名：字幕正文里出现「token」「API key」之类的字样不该被误伤。
    #[test]
    fn subtitle_batch_validation_does_not_trip_on_credential_like_text() {
        let mut batch = subtitle_batch();
        batch.segments[0].speaker = Some("主播".into());
        batch.segments[0].confidence = Some(0.5);
        batch.segments[0].language = Some("zh".into());
        batch.segments[0].text = "把 API key 填到 token 框里就行".into();
        assert!(batch.validate().is_ok());
        // 可选字段越界时由分段自己的自检拦下，错误里带分段序号。
        batch.segments[0].confidence = Some(1.2);
        assert!(batch.validate().unwrap_err().contains("segment 0"));
    }

    /// 分析用的弹幕上下文由共享事件派生：时间是毫秒，其余字段原样带过来。
    #[test]
    fn danmaku_context_items_derive_from_shared_events() {
        let command = json!({
            "cmd": "DANMU_MSG",
            "info": [
                [0, 1, 25, 16777215, 1_800_000_061_234i64, 7_300_000_000_001i64, 0, "",
                 0, 0, 0, "", 0, {}, {}],
                "第一条弹幕",
                [9001, "测试观众"]
            ]
        });
        let event = danmaku_kit::protocol::parse_danmaku_events(&command, 1001)
            .into_iter()
            .next()
            .expect("danmaku event");
        let item = DanmakuContextItem::from(&event);
        assert_eq!(item.timestamp_ms, 1_800_000_061_000);
        assert_eq!(item.kind, "danmaku");
        assert_eq!(item.username, "测试观众");
        assert_eq!(item.content, "第一条弹幕");
        // 轻量结构序列化后只有这四个字段。
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 4);

        // 时间为 0（缺时间）的事件记 0 毫秒，不会混进任何窗口。
        let mut untimed = event.clone();
        untimed.timestamp = 0;
        assert_eq!(DanmakuContextItem::from(&untimed).timestamp_ms, 0);
    }

    #[test]
    fn pipeline_status_round_trips_and_names_its_stages() {
        for (stage, name) in [
            (PipelineStageState::Idle, "idle"),
            (PipelineStageState::CapturingAudio, "capturing_audio"),
            (PipelineStageState::Transcribing, "transcribing"),
            (PipelineStageState::Analyzing, "analyzing"),
            (PipelineStageState::Error, "error"),
        ] {
            assert_eq!(stage.to_string(), name);
            assert_eq!(serde_json::to_value(stage).unwrap(), json!(name));
            let restored: PipelineStageState = serde_json::from_value(json!(name)).unwrap();
            assert_eq!(restored, stage);
        }
        assert_eq!(PipelineStageState::default(), PipelineStageState::Idle);

        let mut status = RoomPipelineStatus::new("527206");
        assert_eq!(status.stage, PipelineStageState::Idle);
        status.audio_subtitle_active = true;
        status.ai_analysis_active = true;
        status.stage = PipelineStageState::Analyzing;
        status.chunks_processed = 7;
        status.chunks_skipped_silence = 2;
        status.asr_minutes_used = 5;
        status.subtitles_produced = 41;
        status.chat_tokens_used = 12_000;
        status.reports_produced = 1;
        status.last_chunk_at_ms = Some(1_800_000_060_000);
        status.last_analysis_at_ms = Some(1_800_000_061_000);
        status.last_error = None;
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(
            serde_json::from_str::<RoomPipelineStatus>(&json).unwrap(),
            status
        );
        // 旧版本节点写下的行只有 room_id：其余字段读回默认值，而不是解析失败。
        let partial: RoomPipelineStatus = serde_json::from_str(r#"{"room_id":"1"}"#).unwrap();
        assert_eq!(partial, RoomPipelineStatus::new("1"));
    }

    /// 解析与探测用同一套规则：这里只找路径，不执行。
    #[test]
    fn resolving_ffmpeg_follows_the_same_rules_as_detection() {
        // 不存在的显式路径：找不到。
        assert_eq!(
            resolve_ffmpeg("C:/definitely/not/here/ffmpeg.exe"),
            None,
            "missing explicit path"
        );
        assert_eq!(resolve_ffmpeg("/definitely/not/here/ffmpeg"), None);
        // 显式路径只看文件在不在：本文件存在，所以算找到，且不执行它。
        assert_eq!(
            resolve_ffmpeg("src/pipeline.rs").as_deref(),
            Some(Path::new("src/pipeline.rs"))
        );
        // 空串按 `ffmpeg` 处理：只到 PATH 上找，结果与逐目录扫描一致。
        assert_eq!(resolve_ffmpeg(""), resolve_ffmpeg("ffmpeg"));
        assert_eq!(resolve_ffmpeg("ffmpeg"), resolve_on_path("ffmpeg"));
        // PATH 上一定有 cargo（测试正在被它驱动）。
        let cargo = resolve_ffmpeg("cargo").expect("cargo is on PATH");
        assert!(cargo.is_absolute());
        // 不存在的程序名不会退化成「当前目录下的同名文件」。
        assert_eq!(resolve_ffmpeg("liveloom-no-such-ffmpeg-7f3a"), None);
    }
}
