//! 本地录播的歌曲候选。先连接同一段演唱，再按实际时间和歌声占比筛选。
pub(crate) mod live;
mod model;
pub(crate) mod tracker;

pub(crate) fn bundled_models() -> Option<std::path::PathBuf> {
    let root = match std::env::var_os("LIVELOOM_MODELS_DIR") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe().ok()?.parent()?.join("models"),
    };
    root.join("zh/model.int8.onnx").is_file().then_some(root)
}

/// 定位 CED Tiny 歌声检测模型目录（供直播字幕 `♪` 标注与唱歌切句状态机共用）。
pub(crate) fn bundled_ced_dir(asr_model_dir: Option<&std::path::Path>) -> Option<PathBuf> {
    let is_valid = |dir: &std::path::Path| {
        dir.join("model.int8.onnx").is_file() && dir.join("class_labels_indices.csv").is_file()
    };
    let root = match std::env::var_os("LIVELOOM_MODELS_DIR") {
        Some(path) => Some(PathBuf::from(path)),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.join("models"))),
    };
    if let Some(ced) = root.map(|r| r.join("ced")).filter(|d| is_valid(d)) {
        return Some(ced);
    }
    asr_model_dir
        .and_then(|dir| dir.parent())
        .map(|parent| parent.join("ced"))
        .filter(|d| is_valid(d))
}
mod spectrum;
#[cfg(test)]
mod tests;

use anyhow::{ensure, Context, Result};
use clap::Args;
use model::Analysis;
use serde::Serialize;
use std::{fs, ops::Range, path::PathBuf};

#[derive(Debug, Args)]
pub struct Options {
    /// 本地音频或视频文件。
    #[arg(long)]
    input: PathBuf,
    /// 本地模型根目录，包含 ced 和 zip 两个子目录。
    #[arg(long)]
    models: PathBuf,
    /// 可选的 UTF-8 SRT，用于识别插话和换歌提示。
    #[arg(long)]
    subtitles: Option<PathBuf>,
    /// 合并间奏之后的最短歌曲时长，单位秒。
    #[arg(long, default_value_t=60, value_parser=clap::value_parser!(u32).range(1..))]
    min_song_secs: u32,
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct Song {
    start_ms: u64,
    end_ms: u64,
    singing_ms: u64,
    needs_review: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Label {
    Other,
    Singing,
    Speech,
}

#[derive(Default, Clone, Copy)]
struct Hint {
    chat: bool,
    switch: bool,
}

pub fn run(options: Options) -> Result<()> {
    ensure!(options.input.is_file(), "请选择本地录播文件");
    let ffmpeg = crate::pipeline::resolve_ffmpeg(&options.ffmpeg).context("找不到 ffmpeg")?;
    let subtitles = options
        .subtitles
        .as_ref()
        .map(fs::read_to_string)
        .transpose()
        .context("读取 SRT 失败")?;
    let analysis = model::analyze(&ffmpeg, &options.input, &options.models)?;
    let hints = subtitle_hints(subtitles.as_deref().unwrap_or_default(), &analysis.speech)?;
    let songs = detect(&analysis, &hints, options.min_song_secs);
    let report = serde_json::json!({
        "duration_ms":analysis.duration_ms,
        "min_song_secs":options.min_song_secs,
        "ced_windows":analysis.scores.len().div_ceil(2),
        "zipformer_windows":analysis.zip_windows,
        "songs":songs,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn timestamp(text: &str) -> Option<usize> {
    let mut parts = text.trim().split([':', ',', '.']);
    let h = parts.next()?.parse::<u32>().ok()?;
    let m = parts.next()?.parse::<u32>().ok()?;
    let s = parts.next()?.parse::<u32>().ok()?;
    let ms = parts.next()?.parse::<u32>().ok()?;
    if m >= 60 || s >= 60 || ms >= 1000 || parts.next().is_some() {
        return None;
    }
    let seconds = h.checked_mul(3600)?.checked_add(m * 60 + s)?;
    // 每个秒点按中心时刻归属字幕。
    seconds.checked_add(u32::from(ms > 500)).map(|t| t as usize)
}

fn mean(values: &[f32]) -> f32 {
    values.iter().sum::<f32>() / values.len() as f32
}

fn apply_text(hints: &mut [Hint], speech: &[f32], a: usize, b: usize, text: &str) {
    let n = speech.len();
    const CHANGE: &[&str] = &["下一首", "下首歌", "换一首", "换歌", "切歌", "再来一首"];
    const CHAT: &[&str] = &[
        "直播",
        "主播",
        "粉丝",
        "灯牌",
        "投喂",
        "舰长",
        "提督",
        "弹幕",
        "水友",
        "截图",
        "发群",
        "谢谢",
        "好听",
        "晚上好",
        "下午好",
        "拜拜",
        "哈哈",
        "是不是",
        "怎么样",
        "怎么回事",
        "有没有",
        "能不能",
        "看得见",
        "听得见",
        "哪个",
        "在哪里弄",
        "这个",
        "那个",
        "然后",
        "你们",
        "这首",
        "那首",
        "刚刚",
        "刚才",
        "对对",
        "好呀",
        "是吧",
        "什么呀",
        "什么啊",
        "什么嘛",
    ];
    let switch = CHANGE.iter().any(|word| text.contains(word));
    let chat = text.chars().count() >= 3
        && CHAT.iter().any(|word| text.contains(word))
        && (mean(&speech[a..b]) >= 0.20
            || mean(&speech[a.saturating_sub(7)..(b + 7).min(n)]) >= 0.20);
    for hint in &mut hints[a..b] {
        hint.chat |= chat;
        hint.switch |= switch;
    }
}

fn subtitle_hints(srt: &str, speech: &[f32]) -> Result<Vec<Hint>> {
    let n = speech.len();
    let mut hints = vec![Hint::default(); n];
    let mut lines = srt.lines();
    let mut has_time = false;
    while let Some(line) = lines.next() {
        let Some((start, end)) = line.split_once("-->") else {
            continue;
        };
        let a = timestamp(start).context("SRT 起点格式错误")?.min(n);
        let b = timestamp(end.split_whitespace().next().unwrap_or(""))
            .context("SRT 终点格式错误")?
            .min(n);
        has_time = true;
        let text: String = lines
            .by_ref()
            .take_while(|s| !s.trim().is_empty())
            .flat_map(str::chars)
            .filter(|c| c.is_alphanumeric())
            .collect();
        if a >= b {
            continue;
        }
        apply_text(&mut hints, speech, a, b, &text);
    }
    ensure!(srt.trim().is_empty() || has_time, "未找到有效的 SRT 时间轴");
    Ok(hints)
}

fn labels(data: &Analysis) -> Vec<Label> {
    use Label::*;
    let mut result: Vec<_> = data
        .scores
        .iter()
        .zip(&data.speech)
        .map(|(p, &talk)| {
            if p.singing >= 0.50 {
                Singing
            } else if p.speech > 0.45 || talk >= 0.32 || (p.speech >= 0.20 && talk >= 0.14) {
                Speech
            } else {
                Other
            }
        })
        .collect();
    let mut i = 0;
    while i < result.len() {
        let start = i;
        while i < result.len() && result[i] == Other {
            i += 1;
        }
        if start > 0 && i < result.len() && i - start <= 2 && result[start - 1] == result[i] {
            let kind = result[i];
            result[start..i].fill(kind);
        }
        i += 1;
    }
    result
}

fn connect(data: &Analysis, labels: &[Label], hints: &[Hint], gap: Range<usize>) -> bool {
    if gap.len() > 36 || hints[gap.clone()].iter().any(|h| h.switch) {
        return false;
    }
    if gap.len() <= 7 {
        return labels[gap].iter().filter(|&&v| v == Label::Speech).count() <= 4;
    }
    mean(&data.music[gap.clone()]) >= 0.45 && mean(&data.speech[gap]) <= 0.12
}

fn detect(data: &Analysis, hints: &[Hint], min_secs: u32) -> Vec<Song> {
    let mut labels = labels(data);
    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut i = 0;
    while i < labels.len() {
        if labels[i] != Label::Singing {
            i += 1;
            continue;
        }
        let start = i;
        while i < labels.len() && labels[i] == Label::Singing {
            i += 1;
        }
        if i - start < 3 {
            labels[start..i].fill(Label::Other);
            continue;
        }
        if let Some(previous) = spans.last_mut() {
            if connect(data, &labels, hints, previous.end..start) {
                previous.end = i;
                continue;
            }
        }
        spans.push(start..i);
    }
    // 两个各自已有充分歌声的片段允许中间短暂插话。先拼接，最后统一检查时长。
    let mut groups: Vec<(Range<usize>, usize)> = Vec::new();
    for span in spans {
        let active = labels[span.clone()]
            .iter()
            .filter(|&&v| v == Label::Singing)
            .count();
        if active * 2 < span.len() {
            continue;
        }
        if let Some((last, last_active)) = groups.last_mut() {
            if span.start - last.end <= 8
                && active >= 30
                && *last_active >= 30
                && !hints[last.end..span.start].iter().any(|h| h.switch)
            {
                last.end = span.end;
                *last_active += active;
                continue;
            }
        }
        groups.push((span, active));
    }
    let mut songs = Vec::new();
    for (span, _) in groups {
        let start_ms = span.start as u64 * 1000;
        let end_ms = (span.end as u64 * 1000).min(data.duration_ms);
        let length = end_ms - start_ms;
        if length < u64::from(min_secs) * 1000 {
            continue;
        }
        let mut singing_ms = 0;
        let mut uncertain = 0;
        for i in span {
            if labels[i] != Label::Singing {
                continue;
            }
            let score = data.scores[i].singing;
            let millis = (end_ms - i as u64 * 1000).min(1000);
            if hints[i].chat && score < 0.90 {
                continue;
            }
            singing_ms += millis;
            if score < 0.62 {
                uncertain += millis;
            }
        }
        if singing_ms * 2 >= length {
            songs.push(Song {
                start_ms,
                end_ms,
                singing_ms,
                // 弱歌声占主体，或去掉弱歌声后连一半占比都达不到，才复核整段。
                needs_review: uncertain * 2 >= singing_ms || (singing_ms - uncertain) * 2 < length,
            });
        }
    }
    songs
}
