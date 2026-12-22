//! 两秒一窗的本地 AudioSet 标签，加逐秒频谱和校准后的决策树。
use super::spectrum::{Extractor, Spectrum};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use sherpa_onnx::{AudioTagging, AudioTaggingConfig};
use std::{
    fs,
    io::Read,
    path::Path,
    process::{Command, Stdio},
};

const RATE: usize = 16000;
const TAGS: [&str; 6] = [
    "Singing",
    "Speech",
    "Music",
    "Female singing",
    "Song",
    "Humming",
];
type Tags = [f32; 6];

#[derive(Clone, Copy, Default, Deserialize)]
pub(super) struct Prediction {
    pub singing: f32,
    pub speech: f32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Node {
    Split {
        feature: usize,
        threshold: f64,
        left: usize,
        right: usize,
    },
    Leaf(Prediction),
}

#[derive(Deserialize)]
struct Forest {
    features: usize,
    trees: Vec<Vec<Node>>,
}

impl Forest {
    fn load(dir: &Path, width: usize) -> Result<Self> {
        let path = dir.join("forest.json");
        let model: Self =
            serde_json::from_slice(&fs::read(&path).with_context(|| path.display().to_string())?)?;
        ensure!(
            model.features == width && !model.trees.is_empty(),
            "分类器维度不匹配"
        );
        for tree in &model.trees {
            ensure!(!tree.is_empty(), "空决策树");
            for (i, node) in tree.iter().enumerate() {
                match node {
                    Node::Split {
                        feature,
                        left,
                        right,
                        ..
                    } => {
                        ensure!(
                            *feature < width
                                && (i + 1..tree.len()).contains(left)
                                && (i + 1..tree.len()).contains(right),
                            "无效的决策树节点"
                        );
                    }
                    Node::Leaf(p) => ensure!(
                        (0.0..=1.0).contains(&p.singing) && (0.0..=1.0).contains(&p.speech),
                        "无效的分类概率"
                    ),
                }
            }
        }
        Ok(model)
    }

    fn predict(&self, features: &[f32]) -> Prediction {
        let mut result = Prediction::default();
        for tree in &self.trees {
            let mut index = 0;
            loop {
                match tree[index] {
                    Node::Split {
                        feature,
                        threshold,
                        left,
                        right,
                    } => {
                        index = if features[feature] as f64 <= threshold {
                            left
                        } else {
                            right
                        };
                    }
                    Node::Leaf(p) => {
                        result.singing += p.singing;
                        result.speech += p.speech;
                        break;
                    }
                }
            }
        }
        result.singing /= self.trees.len() as f32;
        result.speech /= self.trees.len() as f32;
        result
    }
}

fn load_tagger(dir: &Path, ced: bool) -> Result<AudioTagging> {
    let model = dir.join("model.int8.onnx");
    let labels = dir.join("class_labels_indices.csv");
    ensure!(
        model.is_file() && labels.is_file(),
        "模型目录不完整 {}",
        dir.display()
    );
    let mut cfg = AudioTaggingConfig::default();
    cfg.model.num_threads = 3;
    let path = Some(crate::local_asr::clean_path(&model));
    if ced {
        cfg.model.ced = path;
    } else {
        cfg.model.zipformer.model = path;
    }
    cfg.labels = Some(crate::local_asr::clean_path(&labels));
    cfg.top_k = 527;
    AudioTagging::create(&cfg).with_context(|| format!("无法加载 {}", model.display()))
}

fn classify(tagger: &AudioTagging, stereo: &[f32]) -> Result<Tags> {
    // 与校准音频的 FFmpeg 浮点双声道转单声道矩阵一致，每路约 -3 dB。
    let mono: Vec<_> = stereo
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| (p[0] + p[1]) * std::f32::consts::FRAC_1_SQRT_2)
        .collect();
    let stream = tagger.create_stream();
    stream.accept_waveform(RATE as i32, &mono);
    let events = tagger.compute(&stream, 527);
    let mut scores = [0.0; 6];
    for (score, name) in scores.iter_mut().zip(TAGS) {
        *score = events
            .iter()
            .find(|e| e.name.trim_matches('"') == name)
            .with_context(|| format!("缺少音频标签 {name}"))?
            .prob;
        ensure!((0.0..=1.0).contains(score), "音频标签分数异常");
    }
    Ok(scores)
}

// 逐窗读取，保留原始时长。第二遍只在需要复判的窗上调用 Zipformer。
fn decode(
    ffmpeg: &Path,
    input: &Path,
    mut consume: impl FnMut(&[f32]) -> Result<()>,
) -> Result<u64> {
    let mut child = Command::new(ffmpeg)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(input)
        .args([
            "-map",
            "0:a:0",
            "-ac",
            "2",
            "-ar",
            "16000",
            "-af",
            "aresample=async=1:first_pts=0",
            "-f",
            "f32le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("启动音频解码失败")?;
    let mut stdout = child.stdout.take().context("读取解码输出失败")?;
    let result = (|| -> Result<u64> {
        let mut bytes = vec![0u8; RATE * 2 * 2 * 4];
        let mut samples = vec![0f32; RATE * 2 * 2];
        let mut frames = 0u64;
        loop {
            let mut used = 0;
            while used < bytes.len() {
                let read = stdout.read(&mut bytes[used..])?;
                if read == 0 {
                    break;
                }
                used += read;
            }
            if used == 0 {
                break;
            }
            ensure!(used % 8 == 0, "解码音频损坏");
            frames += (used / 8) as u64;
            bytes[used..].fill(0);
            for (sample, raw) in samples.iter_mut().zip(bytes.as_chunks::<4>().0) {
                *sample = f32::from_le_bytes(*raw);
            }
            consume(&samples)?;
        }
        ensure!(frames > 0, "录播没有音频数据");
        Ok(frames * 1000 / RATE as u64)
    })();
    drop(stdout);
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let duration = result?;
    ensure!(status.success(), "音频解码失败 {status}");
    Ok(duration)
}

fn interpolate(tags: &[Tags], second: usize) -> Tags {
    let i = second / 2;
    let neighbor = if second.is_multiple_of(2) {
        i.saturating_sub(1)
    } else {
        (i + 1).min(tags.len() - 1)
    };
    std::array::from_fn(|j| tags[i][j] * 0.75 + tags[neighbor][j] * 0.25)
}

fn near(i: usize, offset: isize, len: usize) -> usize {
    i.saturating_add_signed(offset).min(len - 1)
}

fn predict(
    forest: &Forest,
    spectrum: &[Spectrum],
    ced: &[Tags],
    zip: Option<&[Tags]>,
) -> Vec<Prediction> {
    let n = spectrum.len();
    let mut rows = Vec::with_capacity(n);
    for (i, frame) in spectrum.iter().enumerate() {
        let mut row = Vec::with_capacity(forest.features);
        row.extend_from_slice(frame);
        let prev = &spectrum[i.saturating_sub(1)];
        let next = &spectrum[(i + 1).min(n - 1)];
        row.extend((0..frame.len()).map(|j| (prev[j] + frame[j] + next[j]) / 3.0));
        for tags in [Some(ced), zip].into_iter().flatten() {
            row.extend(interpolate(tags, i).map(|p| (p + 0.001).ln()));
        }
        rows.push(row);
    }
    let width = forest.features / 2;
    let mut input = vec![0.0; forest.features];
    (0..n)
        .map(|i| {
            input[..width].copy_from_slice(&rows[i]);
            input[width..].fill(0.0);
            for offset in -4..=4 {
                let row = &rows[near(i, offset, n)];
                for (avg, value) in input[width..].iter_mut().zip(row) {
                    *avg += value / 9.0;
                }
            }
            forest.predict(&input)
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Analysis {
    pub duration_ms: u64,
    pub scores: Vec<Prediction>,
    pub music: Vec<f32>,
    pub speech: Vec<f32>,
    pub zip_windows: usize,
}

pub(super) fn analyze(ffmpeg: &Path, input: &Path, models: &Path) -> Result<Analysis> {
    let ced_dir = models.join("ced");
    let zip_dir = models.join("zip");
    let primary = Forest::load(&ced_dir, 324)?;
    let secondary = Forest::load(&zip_dir, 336)?;
    let ced = load_tagger(&ced_dir, true)?;
    let mut extractor = Extractor::new();
    let mut spectrum = Vec::new();
    let mut tags = Vec::new();
    let duration_ms = decode(ffmpeg, input, |samples| {
        tags.push(classify(&ced, samples)?);
        for second in samples.as_chunks::<{ RATE * 2 }>().0 {
            spectrum.push(extractor.second(second));
        }
        Ok(())
    })?;
    drop(ced);
    let n = duration_ms.div_ceil(1000) as usize;
    spectrum.truncate(n);
    score(
        &primary,
        &secondary,
        &spectrum,
        &tags,
        duration_ms,
        |selected| {
            let zip = load_tagger(&zip_dir, false)?;
            let mut extra = Vec::with_capacity(tags.len());
            let duration = decode(ffmpeg, input, |samples| {
                let needed = selected
                    .get(extra.len())
                    .context("两次解码之间录播长度变化")?;
                extra.push(if *needed {
                    classify(&zip, samples)?
                } else {
                    Tags::default()
                });
                Ok(())
            })?;
            ensure!(
                duration == duration_ms && extra.len() == tags.len(),
                "录播长度变化"
            );
            Ok(extra)
        },
    )
}

fn score(
    primary: &Forest,
    secondary: &Forest,
    spectrum: &[Spectrum],
    tags: &[Tags],
    duration_ms: u64,
    run_zip: impl FnOnce(&[bool]) -> Result<Vec<Tags>>,
) -> Result<Analysis> {
    let n = spectrum.len();
    let mut scores = predict(primary, spectrum, tags, None);
    let mut selected = vec![false; tags.len()];
    let mut uncertain = Vec::new();
    for (i, p) in scores.iter().enumerate() {
        if p.singing > 0.30 && p.singing < 0.70 {
            uncertain.push(i);
            // 九秒上下文和三秒平滑共需左右各五秒，再各取一个插值邻窗。
            let start = (i / 2).saturating_sub(3);
            let end = (i / 2 + 3).min(tags.len() - 1);
            selected[start..=end].fill(true);
        }
    }
    if !uncertain.is_empty() {
        let extra = run_zip(&selected)?;
        let refined = predict(secondary, spectrum, tags, Some(&extra));
        for i in uncertain {
            scores[i].speech = refined[i].speech;
            scores[i].singing = (-1..=1)
                .map(|d| refined[near(i, d, n)].singing)
                .sum::<f32>()
                / 3.0;
        }
    }
    let mut music = Vec::with_capacity(n);
    let mut speech = Vec::with_capacity(n);
    for i in 0..n {
        let t = interpolate(tags, i);
        speech.push(t[1]);
        music.push(t[2]);
    }
    Ok(Analysis {
        duration_ms,
        scores,
        music,
        speech,
        zip_windows: selected.iter().filter(|&&v| v).count(),
    })
}

/// 一条连续音轨只初始化一次。在线窗口在内存中复判，避免再次拉流。
pub(super) struct LiveModel {
    primary: Forest,
    secondary: Forest,
    ced: AudioTagging,
    zip: AudioTagging,
    extractor: Extractor,
}

impl LiveModel {
    pub fn load(root: &Path) -> Result<Self> {
        let ced = root.join("ced");
        let zip = root.join("zip");
        Ok(Self {
            primary: Forest::load(&ced, 324)?,
            secondary: Forest::load(&zip, 336)?,
            ced: load_tagger(&ced, true)?,
            zip: load_tagger(&zip, false)?,
            extractor: Extractor::new(),
        })
    }

    pub fn analyze(&mut self, pcm: &[f32]) -> Result<Analysis> {
        let duration = pcm.len() as u64 / 32;
        let mut pcm = pcm.to_vec();
        pcm.resize(pcm.len().next_multiple_of(RATE * 4), 0.);
        let windows = pcm.as_chunks::<{ RATE * 4 }>().0;
        let tags = windows
            .iter()
            .map(|frame| classify(&self.ced, frame))
            .collect::<Result<Vec<_>>>()?;
        let spectrum = pcm
            .as_chunks::<{ RATE * 2 }>()
            .0
            .iter()
            .take(duration.div_ceil(1000) as usize)
            .map(|frame| self.extractor.second(frame))
            .collect::<Vec<_>>();
        score(
            &self.primary,
            &self.secondary,
            &spectrum,
            &tags,
            duration,
            |selected| {
                windows
                    .iter()
                    .zip(selected)
                    .map(|(frame, &needed)| {
                        if needed {
                            classify(&self.zip, frame)
                        } else {
                            Ok(Tags::default())
                        }
                    })
                    .collect()
            },
        )
    }
}
