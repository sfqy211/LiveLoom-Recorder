//! 本地语音识别：直接内嵌 sherpa-onnx，支持 DeskRadio 同款模型目录。
//!
//! 模型目录的识别规则与 DeskRadio 保持一致：
//! - 优先读取 `model.meta.json`（`{"kind": "..."}`）；
//! - 其次按已知模型目录名识别（如 [`STT_LITE_ID`] 超轻量 CTC）；
//! - 没有 meta 时按目录里的文件特征判断模型类型；
//! - `.int8.onnx` 变体优先；
//! - 流式模型（transducer / paraformer / ctc）与 [`FUNASR_NANO_ID`]（搭配 `_vad`）走
//!   [`LocalStreamSession`] 连续识别；X-ASR 自动加载中文热词，Nano 在歌声状态下
//!   切换为自适应切句；
//! - 其余离线模型（sensevoice / firered / qwen3）按分片整段识别。

mod nano;
pub mod x_asr;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, OnlineRecognizer, OnlineRecognizerConfig,
    OnlineStream, SileroVadModelConfig, VadModelConfig, VoiceActivityDetector,
};

use self::nano::NanoSpeech;
use crate::asr::TranscriptionResult;
use crate::pipeline::SubtitleSegment;
use crate::singing::tracker::{caption, SingingDetector, SingingTracker};

/// 本地模型喂给识别器时的采样率。
pub const LOCAL_SAMPLE_RATE: i32 = 16_000;
/// 超轻量流式 CTC 中文模型 ID（与 DeskRadio 一致）。
pub const STT_LITE_ID: &str = "sherpa-onnx-streaming-zipformer-small-ctc-zh-int8-2025-04-01";
/// FunASR-Nano 离线模型 ID（与 DeskRadio 一致；具备 VAD 时走连续滑窗 + 唱歌切句）。
pub const FUNASR_NANO_ID: &str = "sherpa-onnx-sense-voice-funasr-nano-int8-2025-12-17";
/// 歌声状态检测的窗口长度（2 秒，16 kHz 单声道）。
const SINGING_WINDOW_SAMPLES: usize = LOCAL_SAMPLE_RATE as usize * 2;
/// 流式模型回看音频缓冲上限（3 秒，16 kHz 单声道）。
const SONG_WINDOW_SAMPLES: usize = LOCAL_SAMPLE_RATE as usize * 3;
/// 模型目录上级（或自身）VAD 的相对位置。
const VAD_RELATIVE_DIR: &str = "_vad";
const VAD_FILENAME: &str = "silero_vad_v5.onnx";

/// 剥离成对的 ASR 控制标签（如 `<|nospeech|>`、`<|zh|>`、`<|BGM|>`），
/// 折叠连续 ASCII 空白为单个空格并 trim。
pub fn sanitize_asr_text(raw: &str) -> String {
    let mut stripped = String::with_capacity(raw.len());
    let mut rest = raw;
    while !rest.is_empty() {
        if let Some(after_open) = rest.strip_prefix("<|") {
            if let Some(close_idx) = after_open.find("|>") {
                let inner = &after_open[..close_idx];
                if !inner.contains("<|") && !inner.chars().any(char::is_whitespace) {
                    rest = &after_open[close_idx + 2..];
                    continue;
                }
            }
            stripped.push('<');
            rest = &rest[1..];
        } else {
            let mut chars = rest.chars();
            if let Some(ch) = chars.next() {
                stripped.push(ch);
                rest = chars.as_str();
            } else {
                break;
            }
        }
    }

    let mut out = String::with_capacity(stripped.len());
    let mut pending_space = false;
    for ch in stripped.chars() {
        if matches!(ch, ' ' | '\t' | '\r' | '\n') {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }

    let trimmed = out.trim();
    if trimmed.len() == out.len() {
        out
    } else {
        trimmed.to_owned()
    }
}

/// 模型家族。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalModelKind {
    /// 流式 transducer（encoder/decoder/joiner）
    Transducer,
    /// 流式 paraformer（encoder/decoder）
    Paraformer,
    /// 流式 CTC（encoder 或 model）
    Ctc,
    /// 离线 SenseVoice（含同架构的 FunASR-Nano）
    SenseVoice,
    /// 离线 FireRedASR/2
    FireRed,
    /// 离线 Qwen3-ASR
    Qwen3,
}

impl LocalModelKind {
    /// 落盘/接口展示用的名字。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transducer => "transducer",
            Self::Paraformer => "paraformer",
            Self::Ctc => "ctc",
            Self::SenseVoice => "sensevoice",
            Self::FireRed => "firered",
            Self::Qwen3 => "qwen3",
        }
    }

    pub fn is_offline(self) -> bool {
        matches!(self, Self::SenseVoice | Self::FireRed | Self::Qwen3)
    }

    pub fn is_streaming(self) -> bool {
        !self.is_offline()
    }

    fn from_meta(model_dir: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(model_dir.join("model.meta.json")).ok()?;
        let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let kind = json.get("kind")?.as_str()?;
        Some(match kind {
            "transducer" => Self::Transducer,
            "paraformer" => Self::Paraformer,
            "ctc" => Self::Ctc,
            "sensevoice" => Self::SenseVoice,
            "firered" => Self::FireRed,
            "qwen3" => Self::Qwen3,
            _ => return None,
        })
    }

    fn from_files(files: &ModelFiles) -> Option<Self> {
        if files.joiner.is_some() {
            Some(Self::Transducer)
        } else if files.conv_frontend.is_some() || files.tokenizer.is_some() {
            Some(Self::Qwen3)
        } else if files.model_onnx.is_some() {
            Some(Self::SenseVoice)
        } else if files.decoder.is_some() {
            Some(Self::Paraformer)
        } else if files.encoder.is_some() {
            Some(Self::Ctc)
        } else {
            None
        }
    }
}

/// 识别一个模型目录得到的布局信息（不加载 ONNX 权重）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModelLayout {
    pub kind: LocalModelKind,
    pub model_dir: PathBuf,
    /// 离线模型可选的 Silero VAD 模型路径。
    pub vad_path: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct ModelFiles {
    encoder: Option<String>,
    decoder: Option<String>,
    joiner: Option<String>,
    model_onnx: Option<String>,
    conv_frontend: Option<String>,
    tokenizer: Option<String>,
    tokens: Option<String>,
}

/// Windows 的 canonicalize 会带 `\\?\` 前缀，sherpa-onnx 的 C 接口不认。
pub(crate) fn clean_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

fn pick_variant(paths: &mut Vec<String>) -> Option<String> {
    if paths.len() <= 1 {
        return paths.pop();
    }
    let int8 = paths.iter().position(|path| path.ends_with(".int8.onnx"));
    let chosen = int8.unwrap_or(paths.len() - 1);
    Some(paths.swap_remove(chosen))
}

fn find_model_files(model_dir: &Path) -> Result<ModelFiles, String> {
    let dir = std::fs::read_dir(model_dir)
        .map_err(|error| format!("无法读取模型目录 {}：{error}", model_dir.display()))?;
    let mut encoders = Vec::new();
    let mut decoders = Vec::new();
    let mut joiners = Vec::new();
    let mut models = Vec::new();
    let mut convs = Vec::new();
    let mut files = ModelFiles::default();

    for entry in dir {
        let entry = entry.map_err(|error| format!("目录条目错误：{error}"))?;
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = clean_path(&entry.path());
        if name == "tokens.txt" {
            files.tokens = Some(path);
        } else if !name.ends_with(".onnx") {
            if name.starts_with("tokenizer") {
                files.tokenizer = Some(path);
            }
        } else if name.starts_with("encoder") {
            encoders.push(path);
        } else if name.starts_with("decoder") {
            decoders.push(path);
        } else if name.starts_with("joiner") {
            joiners.push(path);
        } else if name.starts_with("conv_frontend") {
            convs.push(path);
        } else if name.starts_with("model") {
            models.push(path);
        }
    }

    files.encoder = pick_variant(&mut encoders);
    files.decoder = pick_variant(&mut decoders);
    files.joiner = pick_variant(&mut joiners);
    files.model_onnx = pick_variant(&mut models);
    files.conv_frontend = pick_variant(&mut convs);
    Ok(files)
}

fn resolve_model(model_dir: &Path) -> Result<(LocalModelKind, ModelFiles), String> {
    if !model_dir.is_dir() {
        return Err(format!("模型目录不存在：{}", model_dir.display()));
    }
    let mut files = find_model_files(model_dir)?;
    // 手动安装的超轻量包也使用 model.int8.onnx，按目录名区分 SenseVoice。
    let kind = LocalModelKind::from_meta(model_dir)
        .or_else(|| {
            (model_dir.file_name()?.to_str()? == STT_LITE_ID).then_some(LocalModelKind::Ctc)
        })
        .or_else(|| LocalModelKind::from_files(&files))
        .ok_or_else(|| {
            "无法识别模型类型（缺少 joiner/encoder/model.onnx 等特征文件）".to_string()
        })?;

    if kind != LocalModelKind::Qwen3 && files.tokens.is_none() {
        return Err("找不到 tokens.txt 文件".to_string());
    }

    let complete = match kind {
        LocalModelKind::Transducer => {
            files.encoder.is_some() && files.decoder.is_some() && files.joiner.is_some()
        }
        LocalModelKind::Paraformer | LocalModelKind::FireRed => {
            files.encoder.is_some() && files.decoder.is_some()
        }
        LocalModelKind::Ctc => files.encoder.is_some() || files.model_onnx.is_some(),
        LocalModelKind::SenseVoice => files.model_onnx.is_some(),
        LocalModelKind::Qwen3 => {
            files.conv_frontend.is_some()
                && files.encoder.is_some()
                && files.decoder.is_some()
                && (files.tokenizer.is_some() || files.tokens.is_some())
        }
    };
    if !complete {
        return Err(format!("模型文件不完整（类型 {}）", kind.as_str()));
    }
    if kind == LocalModelKind::Qwen3 && files.tokens.is_none() {
        files.tokens = files.tokenizer.clone();
    }
    Ok((kind, files))
}

fn find_vad(model_dir: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(parent) = model_dir.parent() {
        candidates.push(parent.join(VAD_RELATIVE_DIR).join(VAD_FILENAME));
    }
    candidates.push(model_dir.join(VAD_RELATIVE_DIR).join(VAD_FILENAME));
    candidates.into_iter().find(|path| path.is_file())
}

/// 只检查目录结构，不加载模型权重；用于设置校验与「测试连接」的前置检查。
pub fn inspect_model_dir(model_dir: &Path) -> Result<LocalModelLayout, String> {
    let (kind, _) = resolve_model(model_dir)?;
    Ok(LocalModelLayout {
        kind,
        model_dir: model_dir.to_path_buf(),
        vad_path: find_vad(model_dir),
    })
}

enum LocalEngine {
    Streaming(OnlineRecognizer),
    Offline(OfflineRecognizer),
}

/// 已加载的本地识别模型。内部识别器线程安全，由运行时按模型目录（X-ASR 含热词）缓存复用。
pub struct LocalAsrModel {
    pub kind: LocalModelKind,
    pub model_dir: PathBuf,
    pub configured_dir: String,
    pub is_nano: bool,
    vad_path: Option<PathBuf>,
    engine: LocalEngine,
}

impl std::fmt::Debug for LocalAsrModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalAsrModel")
            .field("kind", &self.kind)
            .field("model_dir", &self.model_dir)
            .field("is_nano", &self.is_nano)
            .field("vad_path", &self.vad_path)
            .finish_non_exhaustive()
    }
}

impl LocalAsrModel {
    /// 从模型目录加载识别器。加载会读取 ONNX 权重，属于阻塞操作。
    pub fn load(
        model_dir: &Path,
        configured_dir: &str,
        hotwords: &x_asr::LiveHotwords,
    ) -> Result<Self, String> {
        let (kind, files) = resolve_model(model_dir)?;
        let vad_path = find_vad(model_dir);
        let is_nano = kind == LocalModelKind::SenseVoice
            && model_dir.file_name().and_then(|name| name.to_str()) == Some(FUNASR_NANO_ID)
            && vad_path.is_some();
        let engine = if kind.is_offline() {
            LocalEngine::Offline(create_offline(kind, &files)?)
        } else {
            LocalEngine::Streaming(create_online(kind, &files, model_dir, hotwords)?)
        };
        Ok(Self {
            kind,
            model_dir: model_dir.to_path_buf(),
            configured_dir: configured_dir.to_string(),
            is_nano,
            vad_path,
            engine,
        })
    }

    pub fn is_streaming(&self) -> bool {
        self.kind.is_streaming()
    }

    /// 是否支持连续 PCM 实时识别（所有流式模型 + 具备 Silero VAD 的 FunASR-Nano）。
    pub fn is_continuous(&self) -> bool {
        self.kind.is_streaming() || self.is_nano
    }

    /// 流式模型或 FunASR-Nano 开启一条持续的识别会话。
    pub fn start_stream(
        self: &Arc<Self>,
        start_ms: i64,
        room_id: Option<u64>,
        language: &str,
        ced_dir: Option<&Path>,
    ) -> Result<LocalStreamSession, String> {
        let backend = match &self.engine {
            LocalEngine::Streaming(recognizer) => StreamBackend::Online {
                stream: recognizer.create_stream(),
                audio: Vec::new(),
                last_final_sample: 0,
            },
            LocalEngine::Offline(_) if self.is_nano => {
                let vad_path = self
                    .vad_path
                    .as_deref()
                    .ok_or_else(|| "FunASR-Nano 连续模式缺少 Silero VAD 模型".to_string())?;
                // Nano 用滑动窗口处理长句，VAD 只负责检测讲话起止，保留轻声和短促发言。
                let vad = create_vad_with(vad_path, 15.0, 0.35, 0.35, 0.12)?;
                StreamBackend::Nano {
                    vad,
                    speech: NanoSpeech::default(),
                }
            }
            LocalEngine::Offline(_) => {
                return Err(format!(
                    "模型类型 {} 不是流式模型，不能开启连续识别",
                    self.kind.as_str()
                ));
            }
        };
        let detector = ced_dir.and_then(SingingDetector::load);
        let mut tracker = SingingTracker::new();
        tracker.set_available(detector.is_some());
        tracker.reset_for_room(room_id);
        Ok(LocalStreamSession {
            model: Arc::clone(self),
            backend,
            start_ms,
            room_id,
            audio_samples: 0,
            language: (!language.trim().is_empty()).then(|| language.trim().to_string()),
            detector,
            tracker,
            singing_buf: Vec::new(),
        })
    }

    /// 把一段已解码成 16 kHz 单声道 f32 的分片整段识别。
    pub fn transcribe_chunk(
        &self,
        samples: &[f32],
        start_ms: i64,
        end_ms: i64,
        language: &str,
    ) -> Result<TranscriptionResult, String> {
        if end_ms <= start_ms {
            return Err("转写的时间窗口不合法：end_ms 必须大于 start_ms".to_string());
        }
        let language = (!language.trim().is_empty()).then(|| language.trim().to_string());
        let mut detector =
            crate::singing::bundled_ced_dir(Some(&self.model_dir)).and_then(|d| SingingDetector::load(&d));
        let mut segments = Vec::new();
        if !samples.is_empty() {
            match &self.engine {
                LocalEngine::Streaming(recognizer) => {
                    if let Some(text) = recognize_online_chunk(recognizer, samples) {
                        let singing = detector
                            .as_mut()
                            .is_some_and(|d| d.detect(samples, end_ms));
                        let formatted = caption(&text, singing);
                        if !formatted.is_empty() {
                            segments.push(build_segment(
                                start_ms,
                                end_ms,
                                formatted,
                                language.clone(),
                            ));
                        }
                    }
                }
                LocalEngine::Offline(recognizer) => {
                    let mut vad_segments: Vec<(i64, i64, String)> = Vec::new();
                    let mut vad_samples = 0_i64;
                    if let Some(vad_path) = &self.vad_path {
                        let vad = create_vad(vad_path, 15.0, 0.4)?;
                        vad.accept_waveform(samples);
                        vad.flush();
                        while let Some(segment) = vad.front() {
                            let segment_samples = segment.samples();
                            let from_samples = segment.start().max(0);
                            let to_samples =
                                from_samples.saturating_add(segment_samples.len() as i64);
                            vad_samples = vad_samples.saturating_add(segment_samples.len() as i64);
                            if let Some(text) = decode_offline(recognizer, segment_samples) {
                                let singing = detector.as_mut().is_some_and(|d| {
                                    let seg_end = start_ms
                                        .saturating_add(to_samples * 1_000 / LOCAL_SAMPLE_RATE as i64);
                                    d.detect(segment_samples, seg_end)
                                });
                                let formatted = caption(&text, singing);
                                if !formatted.is_empty() {
                                    vad_segments.push((from_samples, to_samples, formatted));
                                }
                            }
                            vad.pop();
                        }
                    }
                    if vad_samples * 2 >= samples.len() as i64 && !vad_segments.is_empty() {
                        let duration_ms = (end_ms - start_ms).max(1);
                        for (from_samples, to_samples, text) in vad_segments {
                            let rel_start = (from_samples * 1_000 / LOCAL_SAMPLE_RATE as i64)
                                .clamp(0, duration_ms - 1);
                            let rel_end = (to_samples * 1_000 / LOCAL_SAMPLE_RATE as i64)
                                .clamp(rel_start + 1, duration_ms);
                            let seg_start = start_ms.saturating_add(rel_start).min(end_ms - 1);
                            let seg_end = start_ms
                                .saturating_add(rel_end)
                                .clamp(seg_start.saturating_add(1), end_ms);
                            segments.push(build_segment(
                                seg_start,
                                seg_end,
                                text,
                                language.clone(),
                            ));
                        }
                    } else if let Some(text) = decode_offline(recognizer, samples) {
                        let singing = detector
                            .as_mut()
                            .is_some_and(|d| d.detect(samples, end_ms));
                        let formatted = caption(&text, singing);
                        if !formatted.is_empty() {
                            segments.push(build_segment(
                                start_ms,
                                end_ms,
                                formatted,
                                language.clone(),
                            ));
                        }
                    }
                }
            }
        }
        let text = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join("");
        Ok(TranscriptionResult {
            segments,
            text,
            segmented: true,
            language,
        })
    }
}

fn build_segment(
    start_ms: i64,
    end_ms: i64,
    text: String,
    language: Option<String>,
) -> SubtitleSegment {
    let mut segment = SubtitleSegment::new(start_ms, end_ms, text);
    segment.language = language;
    segment
}

pub(super) fn decode_offline(recognizer: &OfflineRecognizer, samples: &[f32]) -> Option<String> {
    let stream = recognizer.create_stream();
    stream.accept_waveform(LOCAL_SAMPLE_RATE, samples);
    recognizer.decode(&stream);
    stream
        .get_result()
        .map(|result| sanitize_asr_text(&result.text))
        .filter(|text| !text.is_empty())
}

fn recognize_online_chunk(recognizer: &OnlineRecognizer, samples: &[f32]) -> Option<String> {
    let stream = recognizer.create_stream();
    stream.accept_waveform(LOCAL_SAMPLE_RATE, samples);
    stream.input_finished();
    while recognizer.is_ready(&stream) {
        recognizer.decode(&stream);
    }
    recognizer
        .get_result(&stream)
        .map(|result| sanitize_asr_text(&result.text))
        .filter(|text| !text.is_empty())
}

fn create_online(
    kind: LocalModelKind,
    files: &ModelFiles,
    model_dir: &Path,
    hotwords: &x_asr::LiveHotwords,
) -> Result<OnlineRecognizer, String> {
    let mut config = OnlineRecognizerConfig::default();
    match kind {
        LocalModelKind::Transducer => {
            config.model_config.transducer.encoder = files.encoder.clone();
            config.model_config.transducer.decoder = files.decoder.clone();
            config.model_config.transducer.joiner = files.joiner.clone();
        }
        LocalModelKind::Paraformer => {
            config.model_config.paraformer.encoder = files.encoder.clone();
            config.model_config.paraformer.decoder = files.decoder.clone();
        }
        LocalModelKind::Ctc => {
            config.model_config.num_threads = 1;
            config.model_config.zipformer2_ctc.model =
                files.encoder.clone().or(files.model_onnx.clone());
        }
        _ => return Err(format!("{} 不是流式模型", kind.as_str())),
    }
    config.model_config.tokens = files.tokens.clone();
    config.enable_endpoint = true;
    config.decoding_method = Some("greedy_search".to_string());
    // 与 DeskRadio 相同的端点检测参数：短停顿 1.2s、长停顿 2.4s、最长 20s。
    config.rule1_min_trailing_silence = 2.4;
    config.rule2_min_trailing_silence = 1.2;
    config.rule3_min_utterance_length = 20.0;
    if kind == LocalModelKind::Transducer && x_asr::is_model_dir(model_dir) {
        x_asr::configure_live(&mut config, model_dir, hotwords);
    }
    OnlineRecognizer::create(&config)
        .ok_or_else(|| format!("创建 OnlineRecognizer 失败（模型 {}）", kind.as_str()))
}

fn create_offline(kind: LocalModelKind, files: &ModelFiles) -> Result<OfflineRecognizer, String> {
    let mut config = OfflineRecognizerConfig::default();
    match kind {
        LocalModelKind::SenseVoice => {
            config.model_config.sense_voice.model = files.model_onnx.clone();
            config.model_config.sense_voice.use_itn = true;
        }
        LocalModelKind::FireRed => {
            config.model_config.fire_red_asr.encoder = files.encoder.clone();
            config.model_config.fire_red_asr.decoder = files.decoder.clone();
        }
        LocalModelKind::Qwen3 => {
            config.model_config.qwen3_asr.conv_frontend = files.conv_frontend.clone();
            config.model_config.qwen3_asr.encoder = files.encoder.clone();
            config.model_config.qwen3_asr.decoder = files.decoder.clone();
            config.model_config.qwen3_asr.tokenizer = files.tokenizer.clone();
        }
        _ => return Err(format!("{} 不是离线模型", kind.as_str())),
    }
    config.model_config.tokens = files.tokens.clone();
    OfflineRecognizer::create(&config)
        .ok_or_else(|| format!("创建 OfflineRecognizer 失败（模型 {}）", kind.as_str()))
}

fn create_vad(
    model_path: &Path,
    max_speech_duration: f32,
    min_silence_duration: f32,
) -> Result<VoiceActivityDetector, String> {
    create_vad_with(model_path, max_speech_duration, min_silence_duration, 0.5, 0.25)
}

fn create_vad_with(
    model_path: &Path,
    max_speech_duration: f32,
    min_silence_duration: f32,
    threshold: f32,
    min_speech_duration: f32,
) -> Result<VoiceActivityDetector, String> {
    if !model_path.is_file() {
        return Err(format!("缺少 VAD 模型：{}", model_path.display()));
    }
    let config = VadModelConfig {
        silero_vad: SileroVadModelConfig {
            model: Some(clean_path(model_path)),
            threshold,
            min_silence_duration,
            min_speech_duration,
            window_size: 512,
            max_speech_duration,
        },
        ..Default::default()
    };
    VoiceActivityDetector::create(&config, 30.0)
        .ok_or_else(|| format!("创建 Silero VAD 失败：{}", model_path.display()))
}

/// 连续识别产生的一个定稿片段（绝对 Unix 毫秒时间轴）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRecognizedSegment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub language: Option<String>,
}

enum StreamBackend {
    Online {
        stream: OnlineStream,
        audio: Vec<f32>,
        last_final_sample: u64,
    },
    Nano {
        vad: VoiceActivityDetector,
        speech: NanoSpeech,
    },
}

/// 连续识别会话：持续喂入 16 kHz 单声道采样，命中端点或切句点时产出定稿片段。
pub struct LocalStreamSession {
    model: Arc<LocalAsrModel>,
    backend: StreamBackend,
    start_ms: i64,
    room_id: Option<u64>,
    audio_samples: u64,
    language: Option<String>,
    detector: Option<SingingDetector>,
    tracker: SingingTracker,
    singing_buf: Vec<f32>,
}

impl LocalStreamSession {
    /// 已喂入的音频时长（毫秒，按 16 kHz 采样数换算）。
    pub fn audio_ms(&self) -> i64 {
        samples_to_ms(self.audio_samples)
    }

    #[allow(dead_code)]
    pub fn audio_samples(&self) -> u64 {
        self.audio_samples
    }

    fn update_singing_tracker(&mut self, samples: &[f32], audio_ms: i64) {
        let Some(detector) = self.detector.as_mut() else {
            return;
        };
        self.singing_buf.extend_from_slice(samples);
        while self.singing_buf.len() >= SINGING_WINDOW_SAMPLES {
            let window: Vec<f32> = self.singing_buf.drain(..SINGING_WINDOW_SAMPLES).collect();
            let analysis = detector.analyze(&window);
            let now_secs = self.start_ms.saturating_add(audio_ms) / 1_000;
            self.tracker
                .ingest_window(self.room_id, analysis, audio_ms, now_secs);
        }
    }

    /// 喂入一段 16 kHz 单声道采样，返回刚刚定稿的片段。
    pub fn accept(&mut self, samples: &[f32]) -> Vec<LocalRecognizedSegment> {
        self.audio_samples = self.audio_samples.saturating_add(samples.len() as u64);
        let audio_ms = samples_to_ms(self.audio_samples);
        self.update_singing_tracker(samples, audio_ms);
        let now_secs = self.start_ms.saturating_add(audio_ms) / 1_000;
        let singing_mode = self.tracker.is_singing_for(self.room_id, now_secs);

        match (&self.model.engine, &mut self.backend) {
            (
                LocalEngine::Streaming(recognizer),
                StreamBackend::Online {
                    stream,
                    audio,
                    last_final_sample,
                },
            ) => {
                if self.detector.is_some() {
                    audio.extend_from_slice(samples);
                    if audio.len() > SONG_WINDOW_SAMPLES {
                        audio.drain(..audio.len() - SONG_WINDOW_SAMPLES);
                    }
                }
                stream.accept_waveform(LOCAL_SAMPLE_RATE, samples);
                while recognizer.is_ready(stream) {
                    recognizer.decode(stream);
                }
                if !recognizer.is_endpoint(stream) {
                    return Vec::new();
                }
                let raw_text = recognizer
                    .get_result(stream)
                    .map(|result| sanitize_asr_text(&result.text))
                    .filter(|text| !text.is_empty());
                recognizer.reset(stream);
                let from_sample = *last_final_sample;
                *last_final_sample = self.audio_samples;
                let end_ms = self
                    .start_ms
                    .saturating_add(audio_ms)
                    .max(self.start_ms.saturating_add(samples_to_ms(from_sample)).saturating_add(1));
                let formatted = raw_text.and_then(|text| {
                    let singing = singing_mode
                        || self
                            .detector
                            .as_mut()
                            .is_some_and(|d| d.detect(audio, end_ms));
                    let out = caption(&text, singing);
                    (!out.is_empty()).then_some(out)
                });
                audio.clear();
                match formatted {
                    Some(text) => {
                        let start_ms = self.start_ms.saturating_add(samples_to_ms(from_sample));
                        vec![LocalRecognizedSegment {
                            start_ms,
                            end_ms,
                            text,
                            language: self.language.clone(),
                        }]
                    }
                    None => Vec::new(),
                }
            }
            (LocalEngine::Offline(recognizer), StreamBackend::Nano { vad, speech }) => {
                let lines = speech.ingest(
                    recognizer,
                    vad,
                    self.detector.as_mut(),
                    samples,
                    audio_ms,
                    singing_mode,
                );
                lines
                    .into_iter()
                    .filter_map(|line| {
                        let text = sanitize_asr_text(&line.text);
                        (!text.is_empty()).then(|| {
                            let start_ms = self.start_ms.saturating_add(line.start_ms);
                            let end_ms = self
                                .start_ms
                                .saturating_add(line.end_ms)
                                .max(start_ms.saturating_add(1));
                            LocalRecognizedSegment {
                                start_ms,
                                end_ms,
                                text,
                                language: self.language.clone(),
                            }
                        })
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// 音频流结束：把识别器里剩余的文本收尾成定稿片段。
    pub fn finish(&mut self) -> Vec<LocalRecognizedSegment> {
        let audio_ms = samples_to_ms(self.audio_samples);
        let now_secs = self.start_ms.saturating_add(audio_ms) / 1_000;
        let singing_mode = self.tracker.is_singing_for(self.room_id, now_secs);
        match (&self.model.engine, &mut self.backend) {
            (
                LocalEngine::Streaming(recognizer),
                StreamBackend::Online {
                    stream,
                    audio,
                    last_final_sample,
                },
            ) => {
                stream.input_finished();
                while recognizer.is_ready(stream) {
                    recognizer.decode(stream);
                }
                let raw_text = recognizer
                    .get_result(stream)
                    .map(|result| sanitize_asr_text(&result.text))
                    .filter(|text| !text.is_empty());
                let from_sample = *last_final_sample;
                *last_final_sample = self.audio_samples;
                let end_ms = self
                    .start_ms
                    .saturating_add(audio_ms)
                    .max(self.start_ms.saturating_add(samples_to_ms(from_sample)).saturating_add(1));
                let formatted = raw_text.and_then(|text| {
                    let singing = singing_mode
                        || self
                            .detector
                            .as_mut()
                            .is_some_and(|d| d.detect(audio, end_ms));
                    let out = caption(&text, singing);
                    (!out.is_empty()).then_some(out)
                });
                audio.clear();
                match formatted {
                    Some(text) => {
                        let start_ms = self.start_ms.saturating_add(samples_to_ms(from_sample));
                        vec![LocalRecognizedSegment {
                            start_ms,
                            end_ms,
                            text,
                            language: self.language.clone(),
                        }]
                    }
                    None => Vec::new(),
                }
            }
            (LocalEngine::Offline(recognizer), StreamBackend::Nano { vad, speech }) => {
                vad.flush();
                speech
                    .flush(recognizer, vad, self.detector.as_mut(), audio_ms)
                    .into_iter()
                    .filter_map(|line| {
                        let text = sanitize_asr_text(&line.text);
                        (!text.is_empty()).then(|| {
                            let start_ms = self.start_ms.saturating_add(line.start_ms);
                            let end_ms = self
                                .start_ms
                                .saturating_add(line.end_ms)
                                .max(start_ms.saturating_add(1));
                            LocalRecognizedSegment {
                                start_ms,
                                end_ms,
                                text,
                                language: self.language.clone(),
                            }
                        })
                    })
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

pub(super) fn samples_to_ms(samples: u64) -> i64 {
    let millis = samples.saturating_mul(1_000) / LOCAL_SAMPLE_RATE as u64;
    i64::try_from(millis).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn sanitize_asr_text_strips_control_tags_and_collapses_whitespace() {
        assert_eq!(sanitize_asr_text("<|nospeech|>"), "");
        assert_eq!(sanitize_asr_text("  <|nospeech|>  "), "");
        assert_eq!(
            sanitize_asr_text("<|zh|><|NEUTRAL|><|Speech|>你好世界"),
            "你好世界"
        );
        assert_eq!(sanitize_asr_text("hello <|BGM|> world"), "hello world");
        assert_eq!(sanitize_asr_text("a < b"), "a < b");
        assert_eq!(
            sanitize_asr_text("foo\t\r\n<|Event_UNK|>\n  bar"),
            "foo bar"
        );
        assert_eq!(sanitize_asr_text("<| a b |>"), "<| a b |>");
        assert_eq!(sanitize_asr_text("<|outer <|inner|>"), "<|outer");
        assert_eq!(sanitize_asr_text("你好<|nospeech|>世界"), "你好世界");
    }

    #[test]
    fn resolves_streaming_transducer_and_prefers_int8() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "encoder.onnx", "x");
        write(dir.path(), "encoder.int8.onnx", "x");
        write(dir.path(), "decoder.onnx", "x");
        write(dir.path(), "joiner.onnx", "x");
        write(dir.path(), "tokens.txt", "0 <blank>\n");
        let layout = inspect_model_dir(dir.path()).unwrap();
        assert_eq!(layout.kind, LocalModelKind::Transducer);
        assert!(layout.kind.is_streaming());
        assert_eq!(layout.vad_path, None);
    }

    #[test]
    fn resolves_lite_ctc_by_directory_name_without_meta() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join(STT_LITE_ID);
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "model.int8.onnx", "x");
        write(&dir, "tokens.txt", "0 <blank>\n");
        let layout = inspect_model_dir(&dir).unwrap();
        assert_eq!(layout.kind, LocalModelKind::Ctc);
        assert!(layout.kind.is_streaming());
    }

    #[test]
    fn meta_marker_overrides_file_heuristics() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "model.onnx", "x");
        write(dir.path(), "tokens.txt", "0 <blank>\n");
        write(dir.path(), "model.meta.json", r#"{"kind":"sensevoice"}"#);
        let layout = inspect_model_dir(dir.path()).unwrap();
        assert_eq!(layout.kind, LocalModelKind::SenseVoice);
        assert!(layout.kind.is_offline());
    }

    #[test]
    fn resolves_offline_model_and_finds_sibling_vad() {
        let base = tempfile::tempdir().unwrap();
        let model_dir = base.path().join("sensevoice");
        std::fs::create_dir_all(&model_dir).unwrap();
        write(&model_dir, "model.int8.onnx", "x");
        write(&model_dir, "tokens.txt", "0 <blank>\n");
        let vad_dir = base.path().join("_vad");
        std::fs::create_dir_all(&vad_dir).unwrap();
        write(&vad_dir, VAD_FILENAME, "vad");
        let layout = inspect_model_dir(&model_dir).unwrap();
        assert_eq!(layout.kind, LocalModelKind::SenseVoice);
        assert_eq!(layout.vad_path, Some(vad_dir.join(VAD_FILENAME)));
    }

    #[test]
    fn rejects_incomplete_or_missing_models() {
        let dir = tempfile::tempdir().unwrap();
        assert!(inspect_model_dir(dir.path()).is_err());
        write(dir.path(), "encoder.onnx", "x");
        write(dir.path(), "decoder.onnx", "x");
        assert!(inspect_model_dir(dir.path()).is_err());
        assert!(inspect_model_dir(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn converts_sample_counts_to_milliseconds() {
        assert_eq!(samples_to_ms(0), 0);
        assert_eq!(samples_to_ms(16_000), 1_000);
        assert_eq!(samples_to_ms(8_000), 500);
        assert_eq!(samples_to_ms(159), 9);
    }
}
