//! 采集侧只投递双声道 PCM 和定稿字幕。模型在线程池中串行使用，队列满时按断流收尾。
use super::{
    apply_text, detect,
    model::{Analysis, LiveModel},
    Hint,
};
use crate::local_asr::LocalRecognizedSegment;
use anyhow::Result;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tracing::warn;

const SECOND: usize = 32_000; // 16 kHz, stereo
const STEP: usize = 20;
const CONTEXT: usize = 8;

struct Packet {
    offset: usize,
    samples: Vec<f32>,
    subtitles: Vec<(i64, i64, String)>,
}

pub(crate) struct Feed {
    tx: mpsc::Sender<Packet>,
    pending: Packet,
    stereo: Vec<f32>,
}

impl Feed {
    pub fn start(
        root: PathBuf,
        start_ms: i64,
        mut emit: impl FnMut(i64, i64, i64, bool, Option<String>) -> Result<()> + Send + 'static,
    ) -> Self {
        let (tx, mut rx) = mpsc::channel::<Packet>(60);
        tokio::task::spawn_blocking(move || {
            let mut run = || -> Result<()> {
                let mut model = LiveModel::load(&root)?;
                let mut track = Track::new(start_ms);
                let mut expected = 0;
                while let Some(packet) = rx.blocking_recv() {
                    if packet.offset != expected {
                        track.advance(&mut model, true, &mut emit)?;
                        track = Track::new(start_ms + (packet.offset / 32) as i64);
                    }
                    expected = packet.offset + packet.samples.len();
                    track.pcm.extend(packet.samples);
                    track.subtitles.extend(packet.subtitles);
                    track.advance(&mut model, false, &mut emit)?;
                }
                track.advance(&mut model, true, &mut emit)
            };
            if let Err(error) = run() {
                warn!("歌曲识别停止：{error:#}");
            }
        });
        Self {
            tx,
            stereo: Vec::new(),
            pending: Packet {
                offset: 0,
                samples: Vec::with_capacity(SECOND),
                subtitles: Vec::new(),
            },
        }
    }

    pub fn subtitle(&mut self, segment: &LocalRecognizedSegment) {
        self.pending
            .subtitles
            .push((segment.start_ms, segment.end_ms, segment.text.clone()));
    }

    /// 读管道可能停在左右声道中间。保留未配对的采样，两个消费者共用同一时钟。
    pub fn accept(&mut self, samples: &[f32]) -> Vec<f32> {
        let mut stereo = std::mem::take(&mut self.stereo);
        stereo.extend_from_slice(samples);
        let complete = stereo.len() / 2 * 2;
        self.audio(&stereo[..complete]);
        let mono = stereo
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| (pair[0] + pair[1]) * std::f32::consts::FRAC_1_SQRT_2)
            .collect();
        stereo.drain(..complete);
        self.stereo = stereo;
        mono
    }

    fn audio(&mut self, mut samples: &[f32]) {
        while !samples.is_empty() {
            let used = (SECOND - self.pending.samples.len()).min(samples.len());
            self.pending.samples.extend_from_slice(&samples[..used]);
            samples = &samples[used..];
            if self.pending.samples.len() == SECOND {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        let offset = self.pending.offset + self.pending.samples.len();
        let packet = std::mem::replace(
            &mut self.pending,
            Packet {
                offset,
                samples: Vec::with_capacity(SECOND),
                subtitles: Vec::new(),
            },
        );
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(packet) {
            warn!("歌曲识别队列已满，跳过当前音频并从下一个连续区间重新识别");
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.flush();
    }
}

struct Track {
    origin: i64,
    pcm: Vec<f32>,
    past: usize,
    scores: Analysis,
    subtitles: Vec<(i64, i64, String)>,
    published_until: u64,
}

impl Track {
    fn new(origin: i64) -> Self {
        Self {
            origin,
            pcm: Vec::new(),
            past: 0,
            scores: Analysis::default(),
            subtitles: Vec::new(),
            published_until: 0,
        }
    }

    fn advance(
        &mut self,
        model: &mut LiveModel,
        finalize: bool,
        emit: &mut impl FnMut(i64, i64, i64, bool, Option<String>) -> Result<()>,
    ) -> Result<()> {
        if !finalize && self.pcm.len() < (self.past + STEP + CONTEXT) * SECOND {
            return Ok(());
        }
        if self.pcm.len() >= self.past * SECOND + 32 {
            let window = model.analyze(&self.pcm)?;
            let end = if finalize {
                window.scores.len()
            } else {
                self.past + STEP
            };
            let middle = self.past..end;
            self.scores
                .scores
                .extend_from_slice(&window.scores[middle.clone()]);
            self.scores
                .speech
                .extend_from_slice(&window.speech[middle.clone()]);
            self.scores.music.extend_from_slice(&window.music[middle]);
            self.scores.duration_ms += if finalize {
                window.duration_ms - self.past as u64 * 1000
            } else {
                STEP as u64 * 1000
            };
            if !finalize {
                self.pcm.drain(..(end - CONTEXT) * SECOND);
                self.past = CONTEXT;
            }
        }
        let n = self.scores.scores.len();
        let mut hints = vec![Hint::default(); n];
        let index = |ms: i64| ((ms - self.origin + 499).max(0) as usize / 1000).min(n);
        for (a, b, text) in &self.subtitles {
            let (a, b) = (index(*a), index(*b));
            if a < b {
                apply_text(&mut hints, &self.scores.speech, a, b, text);
            }
        }
        // 留出 36 秒间奏和上下文。下播、断流或切场时立即结算尾段。
        let watermark = if finalize {
            self.scores.duration_ms
        } else {
            self.scores.duration_ms.saturating_sub(44_000)
        };
        for song in detect(&self.scores, &hints, 60) {
            if song.start_ms >= self.published_until && song.end_ms <= watermark {
                let start = self.origin + song.start_ms as i64;
                let title = self
                    .subtitles
                    .iter()
                    .rev()
                    .filter(|(a, b, _)| *b >= start - 45_000 && *a <= start + 5_000)
                    .find_map(|(_, _, text)| announced_title(text));
                emit(
                    start,
                    self.origin + song.end_ms as i64,
                    song.singing_ms as i64,
                    song.needs_review || title.is_some(),
                    title,
                )?;
                self.published_until = song.end_ms;
            }
        }
        Ok(())
    }
}

// 只接受明确报幕和有边界的歌名，歌词和泛泛的点歌请求不作为标题。
fn announced_title(text: &str) -> Option<String> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '♪');
    let (intro, rest) = text.split_once('《')?;
    let (name, _) = rest.split_once('》')?;
    let name = name.trim();
    (["接下来唱", "下一首", "给大家唱", "这首歌叫", "翻唱一首"]
        .iter()
        .any(|k| intro.contains(k))
        && !name.is_empty()
        && name.chars().count() <= 60)
        .then(|| name.to_string())
}
