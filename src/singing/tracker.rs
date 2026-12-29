//! 直播音频歌声检测与防抖状态机（CED Tiny AudioSet 分类器 + 迟滞状态机）。
//! 与 DeskRadio `src-tauri/src/stt/singing.rs` 保持一致。

use sherpa_onnx::{AudioTagging, AudioTaggingConfig};
use std::path::Path;

const RATE: usize = 16_000;
const WINDOW_SECS: u64 = 2;
const STALE_AFTER_SECS: i64 = 12;
const SPEECH_BASELINE_MIN_SAMPLES: u32 = 3;
const INTERLUDE_MUSIC_WINDOWS: u32 = 8;
const INTERLUDE_SILENT_WINDOWS: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioActivityState {
    Idle,
    Silent,
    Speaking,
    Music,
    Singing,
    Interlude,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SingingScores {
    pub vocal: f32,
    pub speech: f32,
    pub music: f32,
    pub song: f32,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SingingSnapshot {
    pub available: bool,
    pub active: bool,
    pub stale: bool,
    pub state: AudioActivityState,
    pub is_singing: bool,
    pub likely_bgm: bool,
    pub confidence: f32,
    pub state_duration_secs: u64,
    pub singing_duration_secs: u64,
    pub music_continuous_secs: u64,
    pub last_singing_at_secs: Option<i64>,
    pub updated_at_secs: Option<i64>,
    pub relative_db: Option<f32>,
    pub speech_baseline_ready: bool,
    pub scores: SingingScores,
}

pub(crate) struct FrameAnalysis {
    pub scores: SingingScores,
    pub logit: f32,
    pub power: f32,
    #[allow(dead_code)]
    pub rms_db: f32,
    pub is_silent: bool,
    pub raw_singing: bool,
}

fn round3(v: f32) -> f32 {
    (v * 1000.0).round() / 1000.0
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

impl SingingScores {
    fn logit(&self) -> f32 {
        // 两场录播的前一小时，按 2 秒窗与自动字幕音符对齐后拟合的逻辑回归。
        // 使用对数分数避免把很高的 Music 分数直接当成 Singing。
        let log = |p: f32| (p + 0.001).ln();
        9.559 + 0.943 * log(self.vocal) - 0.535 * log(self.speech)
            + 1.040 * log(self.music)
            + 1.209 * log(self.song)
    }

    #[cfg(test)]
    fn singing(&self) -> bool {
        // AudioSet 是多标签分类。只有伴奏、说话占主导时都不标注。
        self.speech < 0.12 && self.vocal >= 0.006 && self.logit() >= 0.62
    }

    fn rounded(self) -> Self {
        Self {
            vocal: round3(self.vocal),
            speech: round3(self.speech),
            music: round3(self.music),
            song: round3(self.song),
        }
    }
}

pub(crate) struct SingingDetector {
    tagger: AudioTagging,
    last_speech: Option<(i64, f32)>,
}

impl SingingDetector {
    pub fn load(dir: &Path) -> Option<Self> {
        let model = dir.join("model.int8.onnx");
        let labels = dir.join("class_labels_indices.csv");
        if !model.is_file() || !labels.is_file() {
            return None;
        }
        let mut config = AudioTaggingConfig::default();
        config.model.ced = Some(crate::local_asr::clean_path(&model));
        config.model.num_threads = 1;
        config.labels = Some(crate::local_asr::clean_path(&labels));
        config.top_k = 527;
        AudioTagging::create(&config).map(|tagger| Self {
            tagger,
            last_speech: None,
        })
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.last_speech = None;
    }

    pub(crate) fn analyze(&mut self, samples: &[f32]) -> FrameAnalysis {
        // 短音效和静音直接跳过，避免无意义的推理。
        if samples.len() < RATE / 2 || !samples.iter().any(|v| v.abs() > 0.01) {
            return FrameAnalysis {
                scores: SingingScores::default(),
                logit: -10.0,
                power: 0.0,
                rms_db: -120.0,
                is_silent: true,
                raw_singing: false,
            };
        }
        let stream = self.tagger.create_stream();
        stream.accept_waveform(RATE as i32, samples);
        let mut scores = SingingScores::default();
        for event in self.tagger.compute(&stream, 527) {
            match event.name.trim_matches('"') {
                "Singing" | "Male singing" | "Female singing" | "Child singing" | "Choir" => {
                    scores.vocal = scores.vocal.max(event.prob);
                }
                "Music" => scores.music = event.prob,
                "Speech" => scores.speech = event.prob,
                "Song" => scores.song = event.prob,
                _ => {}
            }
        }
        let power = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
        let rms_db = 10.0 * power.max(1e-12).log10();
        let logit = scores.logit();
        let raw_singing = scores.speech < 0.12 && scores.vocal >= 0.006 && logit >= 0.62;
        FrameAnalysis {
            scores,
            logit,
            power,
            rms_db,
            is_silent: false,
            raw_singing,
        }
    }

    pub fn detect(&mut self, samples: &[f32], end_ms: i64) -> bool {
        let analysis = self.analyze(samples);
        if analysis.is_silent {
            return false;
        }
        if analysis.scores.speech >= 0.3 {
            self.last_speech = Some((end_ms, analysis.power));
        }
        // 聊天间隙常露出背景原唱。相比刚才的说话声低约 6 dB 时保守处理。
        let background = self.last_speech.is_some_and(|(time, level)| {
            (0..=6000).contains(&(end_ms - time)) && analysis.power * 4.0 < level
        });
        !background && analysis.raw_singing
    }
}

pub(crate) struct SingingTracker {
    available: bool,
    room_id: Option<u64>,
    state: AudioActivityState,
    state_since_secs: Option<i64>,
    singing_started_secs: Option<i64>,
    last_singing_at_secs: Option<i64>,
    updated_at_secs: Option<i64>,
    #[allow(dead_code)]
    last_audio_ts_ms: Option<i64>,
    speech_baseline_power: Option<f32>,
    speech_baseline_samples: u32,
    music_continuous_windows: u32,
    music_under_speech_windows: u32,
    consecutive_singing: u32,
    speaking_windows: u32,
    non_singing_windows: u32,
    last_scores: SingingScores,
    last_logit: f32,
    last_relative_db: Option<f32>,
    last_likely_bgm: bool,
}

impl Default for SingingTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SingingTracker {
    pub fn new() -> Self {
        Self {
            available: false,
            room_id: None,
            state: AudioActivityState::Idle,
            state_since_secs: None,
            singing_started_secs: None,
            last_singing_at_secs: None,
            updated_at_secs: None,
            last_audio_ts_ms: None,
            speech_baseline_power: None,
            speech_baseline_samples: 0,
            music_continuous_windows: 0,
            music_under_speech_windows: 0,
            consecutive_singing: 0,
            speaking_windows: 0,
            non_singing_windows: 0,
            last_scores: SingingScores::default(),
            last_logit: -10.0,
            last_relative_db: None,
            last_likely_bgm: false,
        }
    }

    pub fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    pub fn reset_for_room(&mut self, room_id: Option<u64>) {
        let available = self.available;
        *self = Self::new();
        self.available = available;
        self.room_id = room_id;
    }

    #[allow(dead_code)]
    pub fn reset_stream(&mut self) {
        let available = self.available;
        let room_id = self.room_id;
        let speech_baseline_power = self.speech_baseline_power;
        let speech_baseline_samples = self.speech_baseline_samples;
        *self = Self::new();
        self.available = available;
        self.room_id = room_id;
        self.speech_baseline_power = speech_baseline_power;
        self.speech_baseline_samples = speech_baseline_samples;
    }

    pub(crate) fn ingest_window(
        &mut self,
        room_id: Option<u64>,
        analysis: FrameAnalysis,
        audio_ts_ms: i64,
        now_secs: i64,
    ) {
        if room_id.is_some() && self.room_id != room_id {
            self.reset_for_room(room_id);
        }

        // 会话级说话响度基线（EMA）。
        if !analysis.is_silent
            && !analysis.raw_singing
            && analysis.scores.speech >= 0.30
            && analysis.power > 0.0
        {
            self.speech_baseline_power = Some(match self.speech_baseline_power {
                Some(prev) => 0.85 * prev + 0.15 * analysis.power,
                None => analysis.power,
            });
            self.speech_baseline_samples = self.speech_baseline_samples.saturating_add(1);
        }

        let relative_db = self
            .speech_baseline_power
            .filter(|&base| base > 0.0 && analysis.power > 0.0)
            .map(|base| 10.0 * (analysis.power / base).log10());
        let speech_baseline_ready = self.speech_baseline_samples >= SPEECH_BASELINE_MIN_SAMPLES;

        // 音乐连续性统计。
        let has_music_bg = analysis.scores.music >= 0.35 || analysis.scores.song >= 0.15;
        if has_music_bg {
            self.music_continuous_windows = self.music_continuous_windows.saturating_add(1);
        } else {
            self.music_continuous_windows = 0;
        }
        if has_music_bg && analysis.scores.speech >= 0.25 && !analysis.raw_singing {
            self.music_under_speech_windows = (self.music_under_speech_windows + 1).min(30);
        } else if analysis.is_silent && !has_music_bg {
            self.music_under_speech_windows = self.music_under_speech_windows.saturating_sub(1);
        }

        // BGM 与前台演唱区分。
        let likely_bgm = if analysis.raw_singing
            || (has_music_bg && analysis.scores.vocal >= 0.006)
        {
            (speech_baseline_ready && relative_db.is_some_and(|db| db <= -6.0))
                || (speech_baseline_ready
                    && relative_db.is_some_and(|db| db <= -4.0)
                    && self.music_under_speech_windows >= 3)
        } else {
            false
        };
        let foreground_singing = analysis.raw_singing && !likely_bgm;
        let strong_foreground =
            foreground_singing && analysis.logit >= 1.8 && relative_db.is_none_or(|db| db > -4.5);
        let clear_speaking = !foreground_singing && analysis.scores.speech >= 0.25;
        let has_music =
            analysis.scores.music >= 0.30 || analysis.scores.song >= 0.15 || analysis.raw_singing;

        // 迟滞状态机。
        let prev_state = self.state;
        let next_state = match prev_state {
            AudioActivityState::Singing | AudioActivityState::Interlude => {
                if foreground_singing {
                    self.non_singing_windows = 0;
                    self.speaking_windows = 0;
                    self.last_singing_at_secs = Some(now_secs);
                    if self.singing_started_secs.is_none() {
                        self.singing_started_secs = Some(now_secs);
                    }
                    AudioActivityState::Singing
                } else if clear_speaking {
                    self.speaking_windows = self.speaking_windows.saturating_add(1);
                    if self.speaking_windows >= 2 {
                        self.singing_started_secs = None;
                        self.consecutive_singing = 0;
                        AudioActivityState::Speaking
                    } else {
                        AudioActivityState::Interlude
                    }
                } else if has_music {
                    self.non_singing_windows = self.non_singing_windows.saturating_add(1);
                    if self.non_singing_windows <= INTERLUDE_MUSIC_WINDOWS {
                        AudioActivityState::Interlude
                    } else {
                        self.singing_started_secs = None;
                        self.consecutive_singing = 0;
                        AudioActivityState::Music
                    }
                } else {
                    self.non_singing_windows = self.non_singing_windows.saturating_add(1);
                    if self.non_singing_windows <= INTERLUDE_SILENT_WINDOWS {
                        AudioActivityState::Interlude
                    } else {
                        self.singing_started_secs = None;
                        self.consecutive_singing = 0;
                        AudioActivityState::Silent
                    }
                }
            }
            _ => {
                if foreground_singing {
                    self.consecutive_singing = self.consecutive_singing.saturating_add(1);
                    if self.consecutive_singing >= 2 || strong_foreground {
                        self.singing_started_secs = Some(now_secs);
                        self.last_singing_at_secs = Some(now_secs);
                        self.non_singing_windows = 0;
                        self.speaking_windows = 0;
                        AudioActivityState::Singing
                    } else {
                        prev_state
                    }
                } else {
                    self.consecutive_singing = 0;
                    if analysis.is_silent {
                        AudioActivityState::Silent
                    } else if clear_speaking {
                        AudioActivityState::Speaking
                    } else if has_music {
                        AudioActivityState::Music
                    } else {
                        AudioActivityState::Silent
                    }
                }
            }
        };

        self.state = next_state;
        if next_state != prev_state || self.state_since_secs.is_none() {
            self.state_since_secs = Some(now_secs);
        }

        self.last_scores = analysis.scores;
        self.last_logit = analysis.logit;
        self.last_relative_db = relative_db;
        self.last_likely_bgm = likely_bgm;
        self.last_audio_ts_ms = Some(audio_ts_ms);
        self.updated_at_secs = Some(now_secs);
    }

    pub(crate) fn is_singing_for(&self, expected_room_id: Option<u64>, now_secs: i64) -> bool {
        expected_room_id == self.room_id
            && self
                .updated_at_secs
                .is_some_and(|t| now_secs.saturating_sub(t) <= STALE_AFTER_SECS)
            && matches!(
                self.state,
                AudioActivityState::Singing | AudioActivityState::Interlude
            )
    }

    #[allow(dead_code)]
    pub fn snapshot(
        &self,
        expected_room_id: Option<u64>,
        audio_playing: bool,
        now_secs: i64,
    ) -> SingingSnapshot {
        let same_room = expected_room_id == self.room_id;
        let is_stale = !same_room
            || !audio_playing
            || self
                .updated_at_secs
                .is_none_or(|t| now_secs.saturating_sub(t) > STALE_AFTER_SECS);
        let speech_baseline_ready = self.speech_baseline_samples >= SPEECH_BASELINE_MIN_SAMPLES;
        if is_stale {
            return SingingSnapshot {
                available: self.available,
                active: false,
                stale: true,
                state: AudioActivityState::Idle,
                is_singing: false,
                likely_bgm: false,
                confidence: 0.0,
                state_duration_secs: 0,
                singing_duration_secs: 0,
                music_continuous_secs: 0,
                last_singing_at_secs: if same_room {
                    self.last_singing_at_secs
                } else {
                    None
                },
                updated_at_secs: if same_room {
                    self.updated_at_secs
                } else {
                    None
                },
                relative_db: None,
                speech_baseline_ready,
                scores: SingingScores::default(),
            };
        }

        let is_singing = matches!(
            self.state,
            AudioActivityState::Singing | AudioActivityState::Interlude
        );
        let confidence = round3(1.0 / (1.0 + (-self.last_logit).exp()));
        let state_duration_secs = self
            .state_since_secs
            .map_or(0, |t| now_secs.saturating_sub(t).max(0) as u64);
        let singing_duration_secs = if is_singing {
            self.singing_started_secs
                .map_or(0, |t| now_secs.saturating_sub(t).max(0) as u64)
        } else {
            0
        };

        SingingSnapshot {
            available: self.available,
            active: true,
            stale: false,
            state: self.state,
            is_singing,
            likely_bgm: self.last_likely_bgm,
            confidence,
            state_duration_secs,
            singing_duration_secs,
            music_continuous_secs: (self.music_continuous_windows as u64) * WINDOW_SECS,
            last_singing_at_secs: self.last_singing_at_secs,
            updated_at_secs: self.updated_at_secs,
            relative_db: self.last_relative_db.map(round1),
            speech_baseline_ready,
            scores: self.last_scores.rounded(),
        }
    }
}

/// 只在识别出口加一次音符，保证下游消费同一份格式化的字幕文本。
pub fn caption(text: &str, singing: bool) -> String {
    let text = crate::local_asr::sanitize_asr_text(text);
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '♪');
    if singing && !text.is_empty() {
        format!("♪ {text} ♪")
    } else {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(
        vocal: f32,
        speech: f32,
        music: f32,
        song: f32,
        power: f32,
        is_silent: bool,
    ) -> FrameAnalysis {
        let scores = SingingScores {
            vocal,
            speech,
            music,
            song,
        };
        let logit = if is_silent { -10.0 } else { scores.logit() };
        let raw_singing = !is_silent && scores.speech < 0.12 && scores.vocal >= 0.006 && logit >= 0.62;
        FrameAnalysis {
            scores,
            logit,
            power,
            rms_db: if is_silent {
                -120.0
            } else {
                10.0 * power.max(1e-12).log10()
            },
            is_silent,
            raw_singing,
        }
    }

    fn weak_singing_frame(power: f32) -> FrameAnalysis {
        let mut f = frame(0.08, 0.02, 0.4, 0.01, power, false);
        f.logit = 1.0;
        f.raw_singing = true;
        f
    }

    fn strong_singing_frame(power: f32) -> FrameAnalysis {
        let mut f = frame(0.5, 0.005, 0.8, 0.5, power, false);
        f.logit = 2.5;
        f.raw_singing = true;
        f
    }

    fn speech_frame(power: f32) -> FrameAnalysis {
        frame(0.0, 0.8, 0.05, 0.0, power, false)
    }

    fn music_frame(power: f32) -> FrameAnalysis {
        frame(0.0, 0.02, 0.85, 0.25, power, false)
    }

    #[test]
    fn music_alone_and_foreground_speech_are_not_singing() {
        let mut scores = SingingScores {
            music: 0.9,
            ..SingingScores::default()
        };
        assert!(!scores.singing());
        scores.vocal = 0.08;
        scores.song = 0.01;
        scores.speech = 0.006;
        assert!(scores.singing());
        scores.speech = 0.6;
        assert!(!scores.singing());
    }

    #[test]
    fn notes_are_paired_and_do_not_depend_on_language() {
        assert_eq!(caption(" ♪ 测试 ♪ ", true), "♪ 测试 ♪");
        assert_eq!(caption("hello everyone", false), "hello everyone");
        assert_eq!(caption("♪ 明天见", false), "明天见");
        assert_eq!(caption("♪", true), "");
        assert_eq!(caption("<|nospeech|>", true), "");
        assert_eq!(caption("♪ <|nospeech|> ♪", true), "");
    }

    #[test]
    fn missing_detector_dir_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(SingingDetector::load(dir.path()).is_none());
    }

    #[test]
    fn entry_debounce_requires_two_weak_or_one_strong_window() {
        let room = Some(42);
        let mut tracker = SingingTracker::new();
        tracker.set_available(true);

        tracker.ingest_window(room, music_frame(0.04), 0, 100);
        assert_eq!(
            tracker.snapshot(room, true, 100).state,
            AudioActivityState::Music
        );

        tracker.ingest_window(room, weak_singing_frame(0.04), 2000, 102);
        let snap = tracker.snapshot(room, true, 102);
        assert_eq!(snap.state, AudioActivityState::Music);
        assert!(!snap.is_singing);

        tracker.ingest_window(room, weak_singing_frame(0.04), 4000, 104);
        let snap = tracker.snapshot(room, true, 104);
        assert_eq!(snap.state, AudioActivityState::Singing);
        assert!(snap.is_singing);

        let mut strong_tracker = SingingTracker::new();
        strong_tracker.set_available(true);
        strong_tracker.ingest_window(room, strong_singing_frame(0.04), 0, 200);
        let snap = strong_tracker.snapshot(room, true, 200);
        assert_eq!(snap.state, AudioActivityState::Singing);
        assert!(snap.is_singing);
    }

    #[test]
    fn interlude_holds_for_eight_music_windows_then_exits_to_music() {
        let room = Some(7);
        let mut tracker = SingingTracker::new();
        tracker.set_available(true);

        tracker.ingest_window(room, strong_singing_frame(0.04), 0, 100);
        assert_eq!(
            tracker.snapshot(room, true, 100).state,
            AudioActivityState::Singing
        );

        for i in 1..=8 {
            let t = 100 + (i as i64) * 2;
            tracker.ingest_window(room, music_frame(0.04), (i as i64) * 2000, t);
            let snap = tracker.snapshot(room, true, t);
            assert_eq!(snap.state, AudioActivityState::Interlude, "window {i}");
            assert!(snap.is_singing, "window {i}");
        }

        tracker.ingest_window(room, music_frame(0.04), 18_000, 118);
        let snap = tracker.snapshot(room, true, 118);
        assert_eq!(snap.state, AudioActivityState::Music);
        assert!(!snap.is_singing);
        assert_eq!(snap.singing_duration_secs, 0);
        assert_eq!(snap.last_singing_at_secs, Some(100));
    }

    #[test]
    fn conversational_speech_exits_singing_after_two_windows() {
        let room = Some(9);
        let mut tracker = SingingTracker::new();
        tracker.set_available(true);

        tracker.ingest_window(room, strong_singing_frame(0.04), 0, 100);
        assert_eq!(
            tracker.snapshot(room, true, 100).state,
            AudioActivityState::Singing
        );

        tracker.ingest_window(room, speech_frame(0.04), 2000, 102);
        let snap = tracker.snapshot(room, true, 102);
        assert_eq!(snap.state, AudioActivityState::Interlude);
        assert!(snap.is_singing);

        tracker.ingest_window(room, speech_frame(0.04), 4000, 104);
        let snap = tracker.snapshot(room, true, 104);
        assert_eq!(snap.state, AudioActivityState::Speaking);
        assert!(!snap.is_singing);
    }

    #[test]
    fn quiet_bgm_with_vocals_suppressed_long_after_last_speech() {
        let room = Some(11);
        let mut tracker = SingingTracker::new();
        tracker.set_available(true);

        for i in 0..3 {
            let t = 100 + i * 2;
            tracker.ingest_window(room, speech_frame(0.04), i * 2000, t);
        }
        assert!(tracker.snapshot(room, true, 104).speech_baseline_ready);

        let bgm = strong_singing_frame(0.01);
        tracker.ingest_window(room, bgm, 70_000, 174);
        let snap = tracker.snapshot(room, true, 174);
        assert!(snap.likely_bgm);
        assert_eq!(snap.state, AudioActivityState::Music);
        assert!(!snap.is_singing);
        assert!(snap.relative_db.is_some_and(|db| db <= -6.0));
    }

    #[test]
    fn snapshot_reports_stale_when_paused_expired_or_wrong_room() {
        let room = Some(100);
        let mut tracker = SingingTracker::new();
        tracker.set_available(true);
        tracker.ingest_window(room, strong_singing_frame(0.04), 0, 500);

        let fresh = tracker.snapshot(room, true, 512);
        assert!(fresh.active);
        assert!(!fresh.stale);
        assert_eq!(fresh.state, AudioActivityState::Singing);

        let paused = tracker.snapshot(room, false, 502);
        assert!(!paused.active);
        assert!(paused.stale);
        assert_eq!(paused.state, AudioActivityState::Idle);
        assert!(!paused.is_singing);
        assert_eq!(paused.updated_at_secs, Some(500));
        assert_eq!(paused.last_singing_at_secs, Some(500));

        let expired = tracker.snapshot(room, true, 513);
        assert!(!expired.active);
        assert!(expired.stale);
        assert_eq!(expired.state, AudioActivityState::Idle);
        assert!(!expired.is_singing);
        assert_eq!(expired.updated_at_secs, Some(500));
        assert_eq!(expired.last_singing_at_secs, Some(500));

        let other = tracker.snapshot(Some(999), true, 502);
        assert!(!other.active);
        assert!(other.stale);
        assert_eq!(other.state, AudioActivityState::Idle);
        assert!(!other.is_singing);
        assert_eq!(other.updated_at_secs, None);
        assert_eq!(other.last_singing_at_secs, None);
    }

    #[test]
    fn is_singing_for_checks_room_freshness_and_activity_state() {
        let room = Some(42);
        let mut tracker = SingingTracker::new();
        tracker.set_available(true);

        tracker.ingest_window(room, strong_singing_frame(0.04), 0, 100);
        assert!(tracker.is_singing_for(room, 100));
        assert!(tracker.is_singing_for(room, 112));
        assert!(!tracker.is_singing_for(room, 113));
        assert!(!tracker.is_singing_for(Some(99), 100));

        tracker.ingest_window(room, music_frame(0.04), 0, 102);
        assert_eq!(tracker.state, AudioActivityState::Interlude);
        assert!(tracker.is_singing_for(room, 102));

        let mut bgm = SingingTracker::new();
        bgm.set_available(true);
        bgm.ingest_window(room, music_frame(0.04), 0, 200);
        assert!(!bgm.is_singing_for(room, 200));

        let mut spk = SingingTracker::new();
        spk.set_available(true);
        spk.ingest_window(room, speech_frame(0.05), 0, 300);
        assert!(!spk.is_singing_for(room, 300));
    }
}
