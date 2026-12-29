//! FunASR Nano 直播切句。说话模式由 Silero VAD 找停顿，唱歌模式切换到节奏相对停顿与能量谷底切句。
//! 与 DeskRadio `src-tauri/src/stt/pipeline/nano.rs` 保持一致。

use super::{decode_offline, samples_to_ms, sanitize_asr_text, LOCAL_SAMPLE_RATE};
use crate::singing::tracker::{caption, SingingDetector};
use jieba_rs::Jieba;
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerResult, VoiceActivityDetector};
use std::cell::OnceCell;

const MS: usize = LOCAL_SAMPLE_RATE as usize / 1000;
const PREROLL: usize = 640 * MS;
const CHUNK: usize = 2500 * MS;
const LOOKAHEAD: usize = 400 * MS;
const HISTORY: usize = 2000 * MS;

// 唱歌模式参数：经 8 首歌曲（含 4 首简体中文 XRC 逐字歌词）基准验证。
const SING_PREROLL: usize = 400 * MS;
const SING_HISTORY: usize = 1200 * MS;
const SING_LOOKAHEAD: usize = 400 * MS;
const SING_MAX_PENDING: usize = 5200 * MS;
const SING_EARLY_CHECK: usize = 1600 * MS;
const SING_PROBE_INTERVAL: usize = 800 * MS;
const SING_MIN_NATURAL: usize = 1100 * MS;
const SING_MIN_FORCED: usize = 1400 * MS;
const SING_TAIL_GAP: usize = 750 * MS;
const SING_TAIL_SHORT_GAP: usize = 1200 * MS;
const SING_TAIL_ANTI_STRAND_GAP: usize = 350 * MS;
const SING_EMPTY_DISCARD: usize = 2500 * MS;
const SING_END_MARGIN_MS: i64 = 380;

pub(super) struct NanoLine {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Default)]
pub(super) struct NanoSpeech {
    words: OnceCell<Jieba>,
    samples: Vec<f32>,
    active: bool,
    voiced: bool,
    // [0, committed) 已经展示，只给下一次识别提供上下文。
    committed: usize,
    previous: Option<(String, i64)>,
    amplified: Vec<f32>,
    singing_mode: bool,
    next_sing_probe: usize,
}

impl NanoSpeech {
    /// 说话模式沿用 Silero VAD 找停顿；唱歌模式切换为节奏相对停顿与能量谷底切句。
    pub fn ingest(
        &mut self,
        recognizer: &OfflineRecognizer,
        vad: &VoiceActivityDetector,
        detector: Option<&mut SingingDetector>,
        pcm: &[f32],
        end_ms: i64,
        singing_mode: bool,
    ) -> Vec<NanoLine> {
        self.accept(vad, pcm);
        if singing_mode && !self.singing_mode {
            self.singing_mode = true;
            self.next_sing_probe = SING_EARLY_CHECK + SING_LOOKAHEAD;
            self.voiced = false;
        } else if !singing_mode && self.singing_mode {
            self.singing_mode = false;
            self.next_sing_probe = 0;
        }

        if singing_mode {
            while !vad.is_empty() {
                vad.pop();
            }
            if !self.active && !audible(&self.samples) {
                return Vec::new();
            }
            return self.decode_singing(recognizer, detector, end_ms);
        }

        let done = !vad.is_empty();
        if !self.voiced && vad.detected() {
            self.begin_speech();
        }
        while !vad.is_empty() {
            vad.pop();
        }
        if !done && !vad.detected() && !self.active && !audible(&self.samples) {
            return Vec::new();
        }

        let quiet = self.samples.len() >= 450 * MS
            && self
                .samples
                .iter()
                .rev()
                .take(450 * MS)
                .all(|sample| sample.abs() < 0.001);
        let endpoint = done || (quiet && !vad.detected());
        self.decode(recognizer, detector, end_ms, endpoint)
    }

    // 主播在背景音乐中开口时，缩短已识别的伴奏历史。
    // 保留起音前的预滚和全部待识别音频，连续说话期间沿用较长上下文。
    fn begin_speech(&mut self) {
        self.voiced = true;
        let discard = self
            .committed
            .min(self.samples.len().saturating_sub(PREROLL));
        self.samples.drain(..discard);
        self.committed -= discard;
    }

    /// 只增强人声检测器的输入，播放、歌声分类和转写都使用原音量。
    fn accept(&mut self, vad: &VoiceActivityDetector, pcm: &[f32]) {
        self.samples.extend_from_slice(pcm);
        if !self.active && self.samples.len() > PREROLL {
            self.samples.drain(..self.samples.len() - PREROLL);
        }
        let peak = self
            .samples
            .iter()
            .rev()
            .take(240 * MS)
            .map(|x| x.abs())
            .fold(0.0_f32, f32::max);
        let gain = (0.08 / peak.max(0.0025)).clamp(1.0, 32.0);
        if gain > 1.0 {
            self.amplified.clear();
            self.amplified.extend(pcm.iter().map(|s| s * gain));
            vad.accept_waveform(&self.amplified);
        } else {
            vad.accept_waveform(pcm);
        }
    }

    pub fn flush(
        &mut self,
        recognizer: &OfflineRecognizer,
        vad: &VoiceActivityDetector,
        detector: Option<&mut SingingDetector>,
        end_ms: i64,
    ) -> Vec<NanoLine> {
        if self.active || !vad.is_empty() || audible(&self.samples) {
            self.decode(recognizer, detector, end_ms, true)
        } else {
            Vec::new()
        }
    }

    fn decode(
        &mut self,
        recognizer: &OfflineRecognizer,
        detector: Option<&mut SingingDetector>,
        end_ms: i64,
        done: bool,
    ) -> Vec<NanoLine> {
        self.active = true;
        if !done && self.samples.len() < self.committed + CHUNK + LOOKAHEAD {
            return Vec::new();
        }
        let base = (end_ms - samples_to_ms(self.samples.len() as u64)).max(0);
        let mut right = if done {
            self.samples.len()
        } else {
            self.samples.len() - LOOKAHEAD
        };
        let mut start_ms = base + samples_to_ms(self.committed as u64);
        let mut text = String::new();
        if self.samples.len() >= 100 * MS {
            let stream = recognizer.create_stream();
            stream.accept_waveform(LOCAL_SAMPLE_RATE, &self.samples);
            recognizer.decode(&stream);
            if let Some(result) = stream.get_result() {
                if let Some(times) = token_times(&result, self.samples.len()) {
                    if !done {
                        right = split_point(
                            self.words.get_or_init(Jieba::new),
                            &result.tokens,
                            times,
                            self.committed,
                            right,
                        );
                    }
                    let (words, first) = self.take_tokens(&result.tokens, times, base, right, done);
                    text = words;
                    if let Some(stamp) = first {
                        start_ms = start_ms.max(stamp - 100);
                    }
                } else {
                    let sanitized = sanitize_asr_text(&result.text);
                    if !sanitized.is_empty() {
                        text = if done && self.committed == 0 {
                            sanitized
                        } else {
                            decode_offline(recognizer, &self.samples[self.committed..right])
                                .unwrap_or_default()
                        };
                    }
                }
            }
        }
        let until_ms = base + samples_to_ms(right as u64);
        let mut lines = Vec::new();
        let text = sanitize_asr_text(&text);
        if !text.is_empty() {
            let singing =
                detector.is_some_and(|d| d.detect(&self.samples[self.committed..right], until_ms));
            let text = caption(&text, singing);
            if !text.is_empty() {
                lines.push(NanoLine {
                    text,
                    start_ms: start_ms.min(until_ms - 1).max(0),
                    end_ms: until_ms,
                });
            }
        }
        if done {
            self.samples.clear();
            self.active = false;
            self.voiced = false;
            self.committed = 0;
            self.previous = None;
            self.next_sing_probe = 0;
        } else {
            self.committed = right.min(if self.voiced { HISTORY } else { PREROLL });
            self.samples.drain(..right - self.committed);
        }
        lines
    }

    fn decode_singing(
        &mut self,
        recognizer: &OfflineRecognizer,
        detector: Option<&mut SingingDetector>,
        end_ms: i64,
    ) -> Vec<NanoLine> {
        self.active = true;
        if self.next_sing_probe < SING_EARLY_CHECK + SING_LOOKAHEAD {
            self.next_sing_probe = SING_EARLY_CHECK + SING_LOOKAHEAD;
        }
        let pending = self.samples.len().saturating_sub(self.committed);
        let forced = pending >= SING_MAX_PENDING + SING_LOOKAHEAD;
        if !forced && pending < self.next_sing_probe {
            return Vec::new();
        }
        let base = (end_ms - samples_to_ms(self.samples.len() as u64)).max(0);
        let limit = self.samples.len().saturating_sub(SING_LOOKAHEAD);
        if limit <= self.committed || self.samples.len() < 100 * MS {
            self.next_sing_probe = pending + SING_PROBE_INTERVAL;
            return Vec::new();
        }

        let stream = recognizer.create_stream();
        stream.accept_waveform(LOCAL_SAMPLE_RATE, &self.samples);
        recognizer.decode(&stream);

        let mut lines = Vec::new();
        let mut handled = false;
        if let Some(result) = stream.get_result() {
            if let Some(times) = token_times(&result, self.samples.len()) {
                let has_valid = result.tokens.iter().zip(times).any(|(tok, &t)| {
                    !sanitize_asr_text(tok).is_empty() && {
                        let off = sample_index(t);
                        off >= self.committed && off < limit
                    }
                });
                if !has_valid {
                    if pending >= SING_EMPTY_DISCARD {
                        let keep = limit.min(SING_PREROLL);
                        self.samples.drain(..limit - keep);
                        self.committed = keep;
                        self.previous = None;
                        self.next_sing_probe = SING_EARLY_CHECK + SING_LOOKAHEAD;
                        handled = true;
                    }
                } else if let Some((cut, is_tail)) = sing_split_point(
                    self.words.get_or_init(Jieba::new),
                    &self.samples,
                    &result.tokens,
                    times,
                    self.committed,
                    limit,
                    forced,
                ) {
                    let (words, first, last) =
                        self.take_tokens_with_end(&result.tokens, times, base, cut, false);
                    let split_ms = base + samples_to_ms(cut as u64);
                    let text = sanitize_asr_text(&words);
                    if !text.is_empty() {
                        let singing = detector
                            .is_some_and(|d| d.detect(&self.samples[self.committed..cut], split_ms));
                        let text = caption(&text, singing);
                        if !text.is_empty() {
                            let start_ms = first
                                .map(|s| (s - 100).max(base + samples_to_ms(self.committed as u64)))
                                .unwrap_or(base + samples_to_ms(self.committed as u64));
                            let emitted_end_ms = last
                                .map(|s| (s + SING_END_MARGIN_MS).min(split_ms))
                                .unwrap_or(split_ms);
                            lines.push(NanoLine {
                                text,
                                start_ms: start_ms.min(emitted_end_ms - 1).max(0),
                                end_ms: emitted_end_ms.max(start_ms + 1),
                            });
                        }
                    }
                    let keep = if is_tail {
                        cut.min(SING_PREROLL)
                    } else {
                        cut.min(SING_HISTORY)
                    };
                    self.committed = keep;
                    self.samples.drain(..cut - keep);
                    self.next_sing_probe = SING_EARLY_CHECK + SING_LOOKAHEAD;
                    handled = true;
                }
            }
        }

        if !handled {
            if forced {
                let keep = limit.min(SING_PREROLL);
                self.samples.drain(..limit - keep);
                self.committed = keep;
                self.previous = None;
                self.next_sing_probe = SING_EARLY_CHECK + SING_LOOKAHEAD;
            } else {
                self.next_sing_probe = pending + SING_PROBE_INTERVAL;
            }
        }
        lines
    }

    fn take_tokens(
        &mut self,
        tokens: &[String],
        times: &[f32],
        base: i64,
        right: usize,
        done: bool,
    ) -> (String, Option<i64>) {
        let (text, first, _) = self.take_tokens_with_end(tokens, times, base, right, done);
        (text, first)
    }

    fn take_tokens_with_end(
        &mut self,
        tokens: &[String],
        times: &[f32],
        base: i64,
        right: usize,
        done: bool,
    ) -> (String, Option<i64>, Option<i64>) {
        let mut text = String::new();
        let mut first = None;
        let mut last_stamp = None;
        let mut last = None;
        for (token, &time) in tokens.iter().zip(times) {
            if sanitize_asr_text(token).is_empty() {
                continue;
            }
            let offset = sample_index(time);
            if offset < self.committed || (!done && offset >= right) {
                continue;
            }
            let stamp = base + samples_to_ms(offset as u64);
            // 两次解码的同一个字可能偏移一帧。仅在交界处核对时间和文字，保留真实叠词。
            if text.is_empty()
                && self
                    .previous
                    .as_ref()
                    .is_some_and(|(word, prev)| word == token && (stamp - prev).abs() < 120)
            {
                continue;
            }
            first.get_or_insert(stamp);
            last_stamp = Some(stamp);
            text.push_str(token);
            last = Some((token.clone(), stamp));
        }
        self.previous = last;
        (text, first, last_stamp)
    }
}

// 最近 640ms 中至少有 200ms 持续高于约 -46 dBFS，避免纯静音和单次点击触发。
fn audible(samples: &[f32]) -> bool {
    const FRAME: usize = 40 * MS;
    samples.len() >= PREROLL
        && samples
            .chunks_exact(FRAME)
            .filter(|frame| frame.iter().map(|s| s * s).sum::<f32>() > FRAME as f32 * 0.000025)
            .take(5)
            .count()
            == 5
}

fn token_times(result: &OfflineRecognizerResult, num_samples: usize) -> Option<&[f32]> {
    let times = result.timestamps.as_deref()?;
    let cap = (num_samples as f32 / LOCAL_SAMPLE_RATE as f32) + 1.0;
    (!times.is_empty()
        && times.len() == result.tokens.len()
        && times
            .iter()
            .all(|t| t.is_finite() && (0.0..=cap).contains(t))
        && times.windows(2).all(|pair| pair[0] <= pair[1]))
    .then_some(times)
}

fn sample_index(seconds: f32) -> usize {
    (seconds * LOCAL_SAMPLE_RATE as f32).round() as usize
}

fn is_cjk(ch: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&ch)
        || ('\u{3400}'..='\u{4DBF}').contains(&ch)
        || ('\u{F900}'..='\u{FAFF}').contains(&ch)
}

fn rms_slice(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    (sum / samples.len() as f32).sqrt()
}

fn is_energy_valley(samples: &[f32], left: usize, right: usize) -> bool {
    if right <= left || left >= samples.len() {
        return false;
    }
    let r = right.min(samples.len());
    let span = &samples[left..r];
    let frame = 40 * MS;
    let min_rms = if span.len() >= frame {
        span.chunks(frame)
            .filter(|c| c.len() >= frame / 2)
            .map(rms_slice)
            .fold(f32::INFINITY, f32::min)
    } else {
        rms_slice(span)
    };
    let ctx = 160 * MS;
    let pre_start = left.saturating_sub(ctx);
    let post_end = (r + ctx).min(samples.len());
    let pre_rms = rms_slice(&samples[pre_start..left]);
    let post_rms = rms_slice(&samples[r..post_end]);
    let neighbor = ((pre_rms + post_rms) * 0.5).max(pre_rms.max(post_rms) * 0.7);
    neighbor > 1e-4 && min_rms < neighbor * 0.62
}

fn sing_local_med_gap(
    tokens: &[String],
    times: &[f32],
    first_tok_off: usize,
    limit: usize,
) -> usize {
    let mut gaps = Vec::new();
    let mut prev_off: Option<usize> = None;
    for (tok, &t) in tokens.iter().zip(times) {
        if sanitize_asr_text(tok).is_empty() {
            continue;
        }
        let off = sample_index(t);
        if off < first_tok_off || off > limit {
            continue;
        }
        if let Some(p) = prev_off {
            let g = off.saturating_sub(p);
            if g > 0 && g < 600 * MS {
                gaps.push(g);
            }
        }
        prev_off = Some(off);
    }
    if gaps.len() < 2 {
        return 220 * MS;
    }
    gaps.sort_unstable();
    gaps[gaps.len() / 2].clamp(140 * MS, 420 * MS)
}

fn is_cjk_only_short(text: &str) -> bool {
    let chars: Vec<char> = text
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation())
        .collect();
    !chars.is_empty() && chars.iter().all(|&c| is_cjk(c)) && chars.len() < 3
}

fn is_too_short_fragment(tokens: &[String], valid_indices: &[usize]) -> bool {
    if valid_indices.len() < 2 {
        return true;
    }
    let mut raw = String::new();
    for &vi in valid_indices {
        raw.push_str(&tokens[vi]);
    }
    let clean = sanitize_asr_text(&raw);
    is_cjk_only_short(&clean)
}

/// 唱歌模式自适应切句，返回 `(cut_sample, is_tail_commit)`。
fn sing_split_point(
    segmenter: &Jieba,
    samples: &[f32],
    tokens: &[String],
    times: &[f32],
    committed: usize,
    limit: usize,
    forced: bool,
) -> Option<(usize, bool)> {
    let mut valid_indices: Vec<usize> = Vec::new();
    let mut first_tok_off: Option<usize> = None;
    let mut last_tok_off: Option<usize> = None;
    for (i, (tok, &t)) in tokens.iter().zip(times).enumerate() {
        if sanitize_asr_text(tok).is_empty() {
            continue;
        }
        let off = sample_index(t);
        if off < committed || off >= limit {
            continue;
        }
        first_tok_off.get_or_insert(off);
        last_tok_off = Some(off);
        valid_indices.push(i);
    }

    let (Some(first_off), Some(last_off)) = (first_tok_off, last_tok_off) else {
        return None;
    };

    let local_med_gap = sing_local_med_gap(tokens, times, first_off, limit);
    let strong_pause_thr = (local_med_gap * 24 / 10).max(680 * MS);
    let valley_pause_thr = (local_med_gap * 20 / 10).max(520 * MS);

    let full_text = tokens.concat();
    let words = segmenter.cut(&full_text, false);
    let mut byte_ends = Vec::with_capacity(tokens.len());
    let mut acc = 0usize;
    for tok in tokens {
        acc += tok.len();
        byte_ends.push(acc);
    }

    let mut best_natural: Option<(usize, usize)> = None;
    let mut best_forced: Option<(usize, usize, usize)> = None;
    let mut best_forced_relaxed: Option<(usize, usize, usize)> = None;

    for pos in 0..valid_indices.len().saturating_sub(1) {
        let idx_l = valid_indices[pos];
        let idx_r = valid_indices[pos + 1];
        let left = sample_index(times[idx_l]);
        let right = sample_index(times[idx_r]);
        if right <= left {
            continue;
        }
        let gap = right - left;
        let cut = left + (gap * 2) / 5;
        if cut > limit {
            continue;
        }

        let end_byte = byte_ends[idx_l];
        let too_short_tokens = is_too_short_fragment(tokens, &valid_indices[..=pos]);
        let before = full_text[..end_byte].trim_end();
        let after_raw = &full_text[end_byte..];
        let after = after_raw.trim_start();
        let next_tok = &tokens[idx_r];
        let eng_word_end = after_raw.starts_with(' ')
            || next_tok.starts_with(' ')
            || next_tok.starts_with('▁')
            || tokens[idx_l].ends_with(' ');
        let jieba_word_end = words.iter().any(|w| w.byte_end == end_byte);
        let word_end = jieba_word_end || eng_word_end;
        let clause = before.ends_with([
            '。', '，', '？', '！', '、', '.', ',', '?', '!', '啊', '吧', '呢', '吗', '呀', '啦',
            '了', '喔', '哦', '噢',
        ]) || ["然后", "但是", "因为", "所以", "不过", "如果", "其实"]
            .iter()
            .any(|w| after.starts_with(w));
        let valley = is_energy_valley(samples, left, right);

        if !forced {
            if left < first_off + SING_MIN_NATURAL || too_short_tokens {
                continue;
            }
            let hit_strong = gap >= strong_pause_thr;
            let hit_valley = gap >= valley_pause_thr
                && valley
                && (word_end || clause)
                && left >= first_off + SING_MIN_FORCED;
            if hit_strong || hit_valley {
                let score = gap
                    + if valley { 160 * MS } else { 0 }
                    + if word_end { 120 * MS } else { 0 }
                    + if clause { 140 * MS } else { 0 };
                if best_natural.is_none_or(|(s, _)| score > s) {
                    best_natural = Some((score, cut));
                }
            }
        } else {
            let score = gap.min(1800 * MS) * 3
                + cut.saturating_sub(committed) / 25
                + if word_end { 220 * MS } else { 0 }
                + if clause { 250 * MS } else { 0 }
                + if valley { 200 * MS } else { 0 };
            if left >= first_off + SING_MIN_FORCED && !too_short_tokens {
                if best_forced.is_none_or(|(s, _, _)| score >= s) {
                    best_forced = Some((score, cut, pos));
                }
            }
            if left >= first_off + SING_MIN_NATURAL {
                if best_forced_relaxed.is_none_or(|(s, _, _)| score >= s) {
                    best_forced_relaxed = Some((score, cut, pos));
                }
            }
        }
    }

    let tail_gap = limit.saturating_sub(last_off);
    let short_tail = is_too_short_fragment(tokens, &valid_indices);
    let tail_ok = if short_tail {
        tail_gap >= SING_TAIL_SHORT_GAP
    } else {
        tail_gap >= SING_TAIL_GAP
    };

    if !forced {
        if let Some((_, cut)) = best_natural {
            return Some((cut, false));
        }
        if tail_ok {
            let cut = (last_off + 380 * MS).min(limit);
            return Some((cut, true));
        }
        None
    } else {
        if tail_ok && best_forced.is_none() {
            let cut = (last_off + 380 * MS).min(limit);
            return Some((cut, true));
        }
        if let Some((_, cut, pos)) = best_forced.or(best_forced_relaxed) {
            let remaining = &valid_indices[pos + 1..];
            let mut rem_raw = String::new();
            for &vi in remaining {
                rem_raw.push_str(&tokens[vi]);
            }
            let rem_clean = sanitize_asr_text(&rem_raw);
            let rem_cjk = rem_clean.chars().filter(|&c| is_cjk(c)).count();
            let rem_tiny = remaining.len() <= 1 || (rem_cjk > 0 && rem_cjk <= 2);
            if rem_tiny && tail_gap >= SING_TAIL_ANTI_STRAND_GAP {
                let tail_cut = (last_off + 380 * MS).min(limit);
                return Some((tail_cut, true));
            }
            return Some((cut, false));
        }
        Some((limit, false))
    }
}

/// 取实际词边界，优先在停顿或语气词后断开。识别窗口大小只限定最长等待。
fn split_point(
    segmenter: &Jieba,
    tokens: &[String],
    times: &[f32],
    committed: usize,
    limit: usize,
) -> usize {
    let text = tokens.concat();
    let words = segmenter.cut(&text, false);
    let mut end = 0;
    let mut best = None;
    for (index, pair) in times.windows(2).enumerate() {
        end += tokens[index].len();
        let left = sample_index(pair[0]);
        let right = sample_index(pair[1]);
        let mid = (left + right) / 2;
        if mid < committed + 1450 * MS || mid > limit {
            continue;
        }
        if !words.iter().any(|word| word.byte_end == end) {
            continue;
        }
        let before = text[..end].trim_end();
        let after = text[end..].trim_start();
        let clause = before.ends_with([
            '。', '，', '？', '！', '啊', '吧', '呢', '吗', '呀', '啦', '了',
        ]) || ["然后", "但是", "因为", "所以", "不过", "如果", "其实"]
            .iter()
            .any(|w| after.starts_with(w));
        let pause = (right - left).min(500 * MS);
        let score = (mid - committed) / 3 + pause + if clause { 200 * MS } else { 0 };
        if best.is_none_or(|(value, _)| score >= value) {
            best = Some((score, mid));
        }
    }
    best.map(|(_, point)| point).unwrap_or_else(|| {
        times
            .windows(2)
            .rev()
            .map(|pair| (sample_index(pair[0]) + sample_index(pair[1])) / 2)
            .find(|&mid| mid >= committed + 1450 * MS && mid <= limit)
            .unwrap_or(limit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_decode_preserves_final_word_and_real_repetition() {
        let mut speech = NanoSpeech::default();
        let tokens = ["一", "万", "平", "方", "米"].map(String::from);
        let times = [1.80, 2.04, 2.28, 2.46, 2.70];
        let split = 2370 * MS;
        let (first, _) = speech.take_tokens(&tokens, &times, 0, split, false);
        assert_eq!(first, "一万平");
        speech.committed = 720 * MS;
        let (tail, _) = speech.take_tokens(
            &tokens,
            &[0.15, 0.39, 0.63, 0.81, 1.05],
            1650,
            1800 * MS,
            true,
        );
        assert_eq!(tail, "方米");
        let repeated = ["米", "米"].map(String::from);
        let (next, _) = speech.take_tokens(&repeated, &[0.73, 0.91], 2000, 1400 * MS, true);
        assert_eq!(next, "米");
    }

    #[test]
    fn split_keeps_words_intact_and_prefers_a_pause() {
        let segmenter = Jieba::new();
        let tokens = ["请", "打", "开", "数", "据", "库", "查", "询"].map(String::from);
        let times = [0.9, 1.1, 1.4, 1.84, 2.1, 2.4, 2.62, 2.88];
        assert_eq!(
            split_point(&segmenter, &tokens, &times, 0, CHUNK),
            1620 * MS
        );
        let tokens = ["我", "们", "出", "发", "吧", "然", "后", "回", "家"].map(String::from);
        let times = [0.4, 0.75, 1.2, 1.45, 1.6, 2.06, 2.18, 2.36, 2.58];
        assert_eq!(
            split_point(&segmenter, &tokens, &times, 0, CHUNK),
            1830 * MS
        );
    }

    #[test]
    fn background_audio_can_reach_asr_without_a_speech_event() {
        let mut pcm = vec![0.0; PREROLL];
        assert!(!audible(&pcm));
        pcm[0] = 0.7;
        assert!(!audible(&pcm));
        pcm[200 * MS..440 * MS].fill(0.02);
        assert!(audible(&pcm));
    }

    #[test]
    fn voice_onset_keeps_preroll_and_all_uncommitted_audio() {
        let mut speech = NanoSpeech {
            samples: vec![0.0; PREROLL + 200 * MS],
            committed: PREROLL,
            ..Default::default()
        };
        speech.begin_speech();
        assert_eq!(speech.samples.len(), PREROLL);
        assert_eq!(speech.committed, PREROLL - 200 * MS);

        speech.samples = vec![0.0; PREROLL + 1200 * MS];
        speech.committed = PREROLL;
        speech.begin_speech();
        assert_eq!(speech.samples.len(), 1200 * MS);
        assert_eq!(speech.committed, 0);
    }

    #[test]
    fn short_sentence_commits_every_token_at_the_endpoint() {
        let mut speech = NanoSpeech::default();
        let tokens = ["不", "换", "人"].map(String::from);
        let (text, first) = speech.take_tokens(&tokens, &[0.0, 0.12, 0.24], 800, 320 * MS, true);
        assert_eq!(text, "不换人");
        assert_eq!(first, Some(800));
    }

    #[test]
    fn token_times_allows_windows_longer_than_six_seconds() {
        let result = OfflineRecognizerResult {
            text: "测试".to_string(),
            timestamps: Some(vec![0.5, 6.4]),
            durations: None,
            tokens: vec!["测".to_string(), "试".to_string()],
        };
        assert!(token_times(&result, 7000 * MS).is_some());
        assert!(token_times(&result, 5000 * MS).is_none());
    }

    #[test]
    fn singing_split_anchors_min_length_to_first_token_onset() {
        let segmenter = Jieba::new();
        let samples = vec![0.05_f32; 4500 * MS];
        let tokens = ["我", "好", "想", "你", "啊"].map(String::from);
        let times = [1.20, 1.95, 2.20, 2.45, 2.70];
        let cut = sing_split_point(&segmenter, &samples, &tokens, &times, 0, 3000 * MS, false);
        assert_eq!(cut, None);
    }

    #[test]
    fn singing_split_tail_respects_short_fragment_guard() {
        let segmenter = Jieba::new();
        let samples = vec![0.05_f32; 4000 * MS];
        let short_toks = ["云", "霞"].map(String::from);
        let short_times = [0.50, 0.75];
        assert_eq!(
            sing_split_point(&segmenter, &samples, &short_toks, &short_times, 0, 1650 * MS, false),
            None
        );
        let emitted =
            sing_split_point(&segmenter, &samples, &short_toks, &short_times, 0, 2000 * MS, false);
        assert_eq!(emitted, Some((1130 * MS, true)));
    }

    #[test]
    fn singing_forced_cut_absorbs_trailing_single_cjk_char() {
        let segmenter = Jieba::new();
        let samples = vec![0.05_f32; 4500 * MS];
        let tokens = ["背", "着", "妈", "妈", "说", "的", "那", "句", "话"].map(String::from);
        let times = [0.40, 0.60, 0.80, 1.00, 1.30, 1.50, 1.75, 2.00, 2.65];
        let limit = 3100 * MS;
        let res = sing_split_point(&segmenter, &samples, &tokens, &times, 0, limit, true);
        assert_eq!(res, Some(((2650 + 380) * MS, true)));
    }
}
