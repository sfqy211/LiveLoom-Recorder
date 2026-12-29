//! 结合字幕与弹幕的 AI 自动解析：把一段直播窗口的字幕和弹幕交给对话模型，
//! 产出结构化摘要 [`AiAnalysisReport`]（总结、高光时刻、话题、关键词）。
//!
//! 设计取舍：
//!
//! - **预算护栏前置**：调用之前先按提示词粗估 token，连同预留的输出额度一起
//!   对照 `max_chat_tokens_per_session` 的剩余额度；超了直接返回
//!   [`AnalysisError::BudgetExceeded`]，绝不把额度烧穿再报错。
//! - **上下文裁剪**：字幕优先，弹幕只在 `include_danmaku_context` 开启时附加；
//!   超出预算时先保字幕、按时间均匀采样/保留高价值事件（SC、舰长、礼物），
//!   并在提示词里注明省略了多少条，避免模型误以为这就是全部。
//! - **模型输出容错**：有的服务不支持 `response_format=json_object`，或把 JSON
//!   包在 markdown 代码块 / 多余文字里；[`extract_json_object`] 从原始文本里
//!   抠出 JSON 对象，高光时间戳越界会被钳制到窗口内，秒/毫秒混用也会归一化。
//! - **产物自检**：[`AiAnalysisReport::validate`] 校验时间与必填字段，并确认
//!   载荷里没有夹带任何凭据键名。

use std::fmt;

use serde_json::Value;

use crate::asr::{estimate_tokens, ChatJsonReply, ModelError, OpenAiModelClient};
use crate::pipeline::{
    AiAnalysisConfig, AiAnalysisReport, AnalysisHighlight, DanmakuContextItem, SubtitleSegment,
};

/// 高光条数上限，避免模型列出一长串流水账。
pub const MAX_HIGHLIGHTS: usize = 15;
/// 话题条数上限。
pub const MAX_TOPICS: usize = 10;
/// 关键词条数上限。
pub const MAX_KEYWORDS: usize = 15;
/// 对话模型输出的 `max_tokens` 预留：够写一份 15 条高光的 JSON。
pub const MAX_ANALYSIS_TOKENS: u64 = 1500;
/// 送给模型前，单条弹幕/字幕正文最长截断字符数，防止单条超长弹幕吃掉整窗预算。
const MAX_LINE_CHARS: usize = 200;

/// 一次分析窗口的输入。
#[derive(Clone, Debug)]
pub struct AnalysisInput {
    pub room_id: String,
    pub streamer_uid: String,
    pub streamer_name: String,
    pub title: String,
    /// 场次锚点（B 站 `live_time`，Unix 毫秒）。
    pub live_start_ms: i64,
    /// 这份分析覆盖的窗口起点与终点（Unix 毫秒）。
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    pub subtitles: Vec<SubtitleSegment>,
    pub danmaku: Vec<DanmakuContextItem>,
}

/// 拼好、裁好预算的提示词。
#[derive(Clone, Debug)]
pub struct BuiltPrompts {
    pub system: String,
    pub user: String,
    /// 提示词（system + user）的 token 粗估。
    pub estimated_tokens: u64,
    /// 实际附进提示词的弹幕条数。
    pub danmaku_included_count: usize,
    /// 因为预算/截断被省略的弹幕条数。
    pub danmaku_omitted_count: usize,
    /// 因为预算被省略的字幕条数。
    pub subtitles_omitted_count: usize,
    pub danmaku_included: bool,
}

/// AI 分析失败的原因。
#[derive(Debug)]
pub enum AnalysisError {
    /// 调用对话模型失败（已带中文说明，key 已打码）。
    Model(ModelError),
    /// 预计会超出单场的 `max_chat_tokens_per_session`，没有发起请求。
    BudgetExceeded {
        estimated: u64,
        already_used: u64,
        limit: u64,
    },
    /// 模型回复里找不到合法的 JSON 对象。
    InvalidJson(String),
    /// 解析出来的 JSON 字段不符合报告契约。
    InvalidReport(String),
    /// 输入本身不合法（例如空窗口、时间倒挂）。
    InvalidInput(String),
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AnalysisError::Model(error) => write!(f, "调用对话模型失败：{error}"),
            AnalysisError::BudgetExceeded {
                estimated,
                already_used,
                limit,
            } => write!(
                f,
                "预计需要约 {estimated} token（本场已用 {already_used}，上限 {limit}），\
                 超过单场对话 token 上限，已跳过本次分析；可调高 max_chat_tokens_per_session 或关闭弹幕上下文后重试"
            ),
            AnalysisError::InvalidJson(detail) => {
                write!(f, "模型返回的内容里找不到合法 JSON：{detail}")
            }
            AnalysisError::InvalidReport(detail) => write!(f, "解析出的分析报告不合法：{detail}"),
            AnalysisError::InvalidInput(detail) => write!(f, "分析输入不合法：{detail}"),
        }
    }
}

impl std::error::Error for AnalysisError {}

impl From<ModelError> for AnalysisError {
    fn from(error: ModelError) -> Self {
        AnalysisError::Model(error)
    }
}

/// 一次成功分析的结果。
#[derive(Clone, Debug)]
pub struct AnalysisOutcome {
    pub report: AiAnalysisReport,
    /// 提示词 token 粗估（用于额度校验与状态展示）。
    pub estimated_prompt_tokens: u64,
    /// 实际计入单场用量的 token：优先用服务返回的 usage，未报时取估算+输出估算。
    pub tokens_used: u64,
}

/// 前缀：告诉模型它的角色与必须返回的 JSON 结构。
const SYSTEM_PROMPT: &str = "你是 B 站直播场的文字内容分析助手。你会收到一段直播的字幕（来自语音识别）和同时间段观众弹幕。\
请基于这些内容提炼这一时段发生了什么：写一段简洁客观的中文总结，挑出值得回看的瞬间作为高光，并给出话题标签与关键词。\n\
只输出一个 JSON 对象，不要输出 markdown 代码块或任何解释文字。JSON 结构必须严格如下：\n\
{\n\
  \"summary\": \"100 到 300 字的中文总结\",\n\
  \"highlights\": [\n\
    {\"at_ms\": 1760000123456, \"title\": \"不超过 24 字的高光标题\", \"detail\": \"1 到 2 句说明这个瞬间发生了什么\"}\n\
  ],\n\
  \"topics\": [\"话题，如 游戏 / 唱歌 / 杂谈\"],\n\
  \"keywords\": [\"关键词\"]\n\
}\n\
要求：\n\
1. highlights 的 at_ms 必须是 Unix 毫秒时间戳，落在给定的时间窗口内，优先取字幕开始时间；没有值得记的高光就返回空数组。\n\
2. topics 最多 10 个，keywords 最多 15 个。\n\
3. 只依据给定内容，不要编造未出现的信息；字幕或弹幕为空时只根据已有部分分析。\n\
4. summary 和 highlights.detail 必须使用纯文本，不要使用 Markdown 语法（如 **、#、代码块、列表符号）。\n\
5. 以 ♪ ... ♪ 包裹的字幕表示主播正在唱歌或歌词片段，请概括为演唱状态或歌曲主题（如有报幕可写明歌名），不要把歌词当作普通聊天对话，也不要大段照搬歌词原文。";

/// 在预算内拼出 system / user 提示词。
///
/// `available_tokens` 是「给请求提示词和输出一起剩下的额度」；这里会先预留
/// [`MAX_ANALYSIS_TOKENS`] 给模型输出，再把剩余部分分给字幕与弹幕。
pub fn build_prompts(input: &AnalysisInput, config: &AiAnalysisConfig) -> BuiltPrompts {
    let window_len_ms = (input.window_end_ms - input.window_start_ms).max(0);
    let mut subtitle_lines: Vec<String> = Vec::new();
    for segment in &input.subtitles {
        let offset_s = ((segment.start_ms - input.window_start_ms).max(0) as f64) / 1000.0;
        let text = truncate_chars(segment.text.trim(), MAX_LINE_CHARS);
        if text.is_empty() {
            continue;
        }
        subtitle_lines.push(format!("[+{offset_s:.1}s] {text}"));
    }

    let header = format!(
        "直播间：{}\n主播：{}\n直播标题：{}\n时间窗口：{} ~ {}（时长约 {:.1} 分钟，以下时间均为相对窗口起点的偏移）\n",
        input.room_id,
        if input.streamer_name.trim().is_empty() {
            input.streamer_uid.as_str()
        } else {
            input.streamer_name.as_str()
        },
        if input.title.trim().is_empty() {
            "（未知标题）"
        } else {
            input.title.as_str()
        },
        format_ts(input.window_start_ms),
        format_ts(input.window_end_ms),
        window_len_ms as f64 / 60_000.0,
    );

    // 预算分配：总预算 = max_chat_tokens_per_session - 输出预留。
    // 不启用弹幕上下文的场景，弹幕预算恒为 0。
    let total_prompt_budget = config
        .max_chat_tokens_per_session
        .saturating_sub(MAX_ANALYSIS_TOKENS);
    let base_tokens = estimate_tokens(SYSTEM_PROMPT) + estimate_tokens(&header) + 64;
    let mut remaining = total_prompt_budget.saturating_sub(base_tokens);

    // 1. 字幕优先：最多占剩余预算的 70%，剩下的留给弹幕（若启用）。
    let subtitle_budget = if config.include_danmaku_context && !input.danmaku.is_empty() {
        remaining.saturating_mul(7) / 10
    } else {
        remaining
    };
    let mut included_subtitles: Vec<&str> = Vec::new();
    let mut subtitle_tokens = 0u64;
    for line in &subtitle_lines {
        let cost = estimate_tokens(line) + 1;
        if subtitle_tokens + cost > subtitle_budget && !included_subtitles.is_empty() {
            break;
        }
        if subtitle_tokens + cost > subtitle_budget && included_subtitles.is_empty() {
            // 至少收第一条，但截断到预算内。
            included_subtitles.push(line.as_str());
            subtitle_tokens += cost;
            break;
        }
        included_subtitles.push(line.as_str());
        subtitle_tokens += cost;
    }
    let subtitles_omitted = subtitle_lines
        .len()
        .saturating_sub(included_subtitles.len());
    remaining = remaining.saturating_sub(subtitle_tokens);

    // 2. 弹幕：启用且有剩余预算时按时间顺序装入，优先保留高互动事件。
    let mut included_danmaku: Vec<String> = Vec::new();
    let mut danmaku_omitted = 0usize;
    if config.include_danmaku_context && !input.danmaku.is_empty() && remaining > 0 {
        let mut candidates: Vec<&DanmakuContextItem> = input
            .danmaku
            .iter()
            .filter(|item| {
                item.timestamp_ms >= input.window_start_ms
                    && item.timestamp_ms < input.window_end_ms
                    && !item.content.trim().is_empty()
            })
            .collect();
        candidates.sort_by_key(|item| item.timestamp_ms);

        let line_for = |item: &DanmakuContextItem| -> String {
            let offset_s = ((item.timestamp_ms - input.window_start_ms).max(0) as f64) / 1000.0;
            let content = truncate_chars(item.content.trim(), MAX_LINE_CHARS);
            let user = if item.username.trim().is_empty() {
                ""
            } else {
                item.username.trim()
            };
            let kind = if item.kind == "danmaku" || item.kind.is_empty() {
                String::new()
            } else {
                format!("[{}] ", item.kind)
            };
            if user.is_empty() {
                format!("[+{offset_s:.1}s] {kind}{content}")
            } else {
                format!("[+{offset_s:.1}s] {kind}{user}: {content}")
            }
        };

        // 先算全量是否能装下；装不下就按“高价值事件优先 + 时间均匀采样”裁剪。
        let full_lines: Vec<String> = candidates.iter().map(|item| line_for(item)).collect();
        let full_cost: u64 = full_lines.iter().map(|l| estimate_tokens(l) + 1).sum();
        if full_cost <= remaining {
            included_danmaku = full_lines;
        } else {
            // 两轮选取：先挑高价值事件（SC / guard / gift / redEnvelope），
            // 再按时间步长均匀补普通弹幕。
            let mut picked: Vec<(i64, usize, String)> = Vec::new();
            let mut used = 0u64;
            let take = |timestamp_ms: i64,
                        line: String,
                        used: &mut u64,
                        picked: &mut Vec<(i64, usize, String)>|
             -> bool {
                let cost = estimate_tokens(&line) + 1;
                if *used + cost > remaining {
                    return false;
                }
                *used += cost;
                picked.push((timestamp_ms, picked.len(), line));
                true
            };
            let is_high_value = |kind: &str| {
                matches!(
                    kind,
                    "superChat"
                        | "super_chat"
                        | "gift"
                        | "guard"
                        | "guard_buy"
                        | "redEnvelopeStart"
                )
            };
            let mut high_indices = Vec::new();
            let mut normal_indices = Vec::new();
            for (idx, item) in candidates.iter().enumerate() {
                if is_high_value(&item.kind) {
                    high_indices.push(idx);
                } else {
                    normal_indices.push(idx);
                }
            }
            for &idx in &high_indices {
                if !take(
                    candidates[idx].timestamp_ms,
                    full_lines[idx].clone(),
                    &mut used,
                    &mut picked,
                ) {
                    break;
                }
            }
            // 剩余预算按均匀时间采样普通弹幕。
            if !normal_indices.is_empty() && remaining > used {
                let max_take = ((remaining - used) / 24).max(1) as usize;
                let stride = (normal_indices.len() as f64 / max_take as f64).max(1.0);
                let mut pos = 0.0;
                let mut taken_normal = 0usize;
                while (pos as usize) < normal_indices.len() && taken_normal < max_take {
                    let idx = normal_indices[pos as usize];
                    if !take(
                        candidates[idx].timestamp_ms,
                        full_lines[idx].clone(),
                        &mut used,
                        &mut picked,
                    ) {
                        break;
                    }
                    taken_normal += 1;
                    pos += stride;
                }
            }
            picked.sort_by_key(|(timestamp_ms, order, _)| (*timestamp_ms, *order));
            danmaku_omitted = candidates.len().saturating_sub(picked.len());
            included_danmaku = picked.into_iter().map(|(_, _, line)| line).collect();
        }
    } else {
        danmaku_omitted = if config.include_danmaku_context {
            input.danmaku.len()
        } else {
            0
        };
    }

    let mut user = String::new();
    user.push_str(&header);
    user.push_str("\n【字幕】");
    if included_subtitles.is_empty() {
        user.push_str("\n（暂无字幕）\n");
    } else {
        user.push('\n');
        for line in &included_subtitles {
            user.push_str(line);
            user.push('\n');
        }
        if subtitles_omitted > 0 {
            user.push_str(&format!(
                "（其余 {subtitles_omitted} 条字幕因长度限制已省略）\n"
            ));
        }
    }

    if config.include_danmaku_context {
        user.push_str("\n【弹幕】");
        if included_danmaku.is_empty() {
            user.push_str("\n（暂无弹幕）\n");
        } else {
            user.push('\n');
            for line in &included_danmaku {
                user.push_str(line);
                user.push('\n');
            }
            if danmaku_omitted > 0 {
                user.push_str(&format!(
                    "（其余 {danmaku_omitted} 条弹幕因长度限制已省略）\n"
                ));
            }
        }
    }

    let estimated_tokens = estimate_tokens(SYSTEM_PROMPT) + estimate_tokens(&user) + 32;
    BuiltPrompts {
        system: SYSTEM_PROMPT.to_string(),
        user,
        estimated_tokens,
        danmaku_included_count: included_danmaku.len(),
        danmaku_omitted_count: danmaku_omitted,
        subtitles_omitted_count: subtitles_omitted,
        danmaku_included: !included_danmaku.is_empty(),
    }
}

/// 送模型前截断过长的单条文本。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn format_ts(ms: i64) -> String {
    use chrono::{TimeZone, Utc};
    let secs = ms.div_euclid(1000);
    let sub = ms.rem_euclid(1000);
    match Utc.timestamp_opt(secs, 0).single() {
        Some(dt) => format!("{}.{:03}Z", dt.format("%Y-%m-%dT%H:%M:%S"), sub),
        None => format!("{ms}ms"),
    }
}

/// 从模型回复里抠出一个 JSON 对象。
///
/// 兼容三种常见形态：纯 JSON、```json 代码块、前后带解释文字的 JSON。
pub fn extract_json_object(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("回复内容为空".to_string());
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if value.is_object() {
            return Ok(value);
        }
        return Err("回复的 JSON 不是对象".to_string());
    }
    // 去掉 markdown 代码块围栏（```json ... ``` / ``` ... ```）。
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body_start = after.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = &after[body_start..];
        let body = match body.find("```") {
            Some(end) => &body[..end],
            None => body,
        };
        let candidate = body.trim();
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            if value.is_object() {
                return Ok(value);
            }
        }
    }
    // 兜底：从第一个 `{` 到最后一个 `}` 截取。
    if let (Some(first), Some(last)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if last > first {
            let slice = &trimmed[first..=last];
            if let Ok(value) = serde_json::from_str::<Value>(slice) {
                if value.is_object() {
                    return Ok(value);
                }
            }
        }
    }
    Err("回复不是合法 JSON 对象".to_string())
}

/// 解析高光 `at_ms`：接受毫秒数字、数字字符串、秒级小数字，越界则钳到窗口内。
fn parse_highlight_at_ms(
    value: Option<&Value>,
    input: &AnalysisInput,
    subtitles: &[SubtitleSegment],
) -> Option<i64> {
    let raw = value?;
    let mut ms = match raw {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !ms.is_finite() {
        return None;
    }
    // 明显是「秒」而非毫秒：比窗口起点的 1/1000 还小或绝对值 < 10^11。
    if ms.abs() < 1e11 {
        // 可能是相对窗口起点的秒数，也可能是 Unix 秒。
        if ms >= 0.0 && ms < (input.window_end_ms - input.window_start_ms) as f64 / 1000.0 {
            ms = input.window_start_ms as f64 + ms * 1000.0;
        } else {
            ms *= 1000.0;
        }
    }
    let mut at = ms.round() as i64;
    if at < input.window_start_ms || at > input.window_end_ms {
        // 如果模型给了越界值但有字幕，吸附到最近的字幕起点；否则钳制到窗口边界。
        if let Some(seg) = nearest_subtitle(at, subtitles) {
            at = seg.start_ms;
        } else {
            at = at.clamp(input.window_start_ms, input.window_end_ms);
        }
    }
    Some(at)
}

fn nearest_subtitle(at_ms: i64, subtitles: &[SubtitleSegment]) -> Option<&SubtitleSegment> {
    subtitles
        .iter()
        .min_by_key(|seg| (seg.start_ms - at_ms).abs())
}

fn string_list(value: Option<&Value>, max_items: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let text = match item {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        if text.is_empty() || text.chars().count() > 64 {
            continue;
        }
        if seen.insert(text.clone()) {
            out.push(text);
            if out.len() >= max_items {
                break;
            }
        }
    }
    out
}

/// 把模型回复解析、清洗成一份可校验的报告。
pub fn parse_model_reply(
    raw_content: &str,
    input: &AnalysisInput,
    reply: &ChatJsonReply,
    model: &str,
    danmaku_included: bool,
) -> Result<AiAnalysisReport, AnalysisError> {
    let value = extract_json_object(raw_content).map_err(AnalysisError::InvalidJson)?;
    let summary = value
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AnalysisError::InvalidReport("缺少 summary 字段或为空".to_string()))?
        .chars()
        .take(1000)
        .collect::<String>();

    let mut highlights = Vec::new();
    if let Some(items) = value.get("highlights").and_then(Value::as_array) {
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let title = obj
                .get("title")
                .or_else(|| obj.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let detail = obj
                .get("detail")
                .or_else(|| obj.get("description"))
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if title.is_empty() && detail.is_empty() {
                continue;
            }
            let at_ms = parse_highlight_at_ms(
                obj.get("at_ms")
                    .or_else(|| obj.get("ts_ms"))
                    .or_else(|| obj.get("time_ms"))
                    .or_else(|| obj.get("t_ms"))
                    .or_else(|| obj.get("time"))
                    .or_else(|| obj.get("timestamp")),
                input,
                &input.subtitles,
            )
            .unwrap_or_else(|| nearest_subtitle_ms(input));
            highlights.push(AnalysisHighlight {
                at_ms,
                title: title.chars().take(48).collect(),
                detail: detail.chars().take(240).collect(),
            });
            if highlights.len() >= MAX_HIGHLIGHTS {
                break;
            }
        }
    }
    highlights.sort_by_key(|h| h.at_ms);
    highlights.dedup_by(|a, b| a.at_ms == b.at_ms && a.title == b.title);

    let topics = string_list(value.get("topics"), MAX_TOPICS);
    let keywords = string_list(value.get("keywords"), MAX_KEYWORDS);

    let report = AiAnalysisReport {
        room_id: input.room_id.clone(),
        streamer_uid: input.streamer_uid.clone(),
        live_start_ms: input.live_start_ms,
        window_start_ms: input.window_start_ms,
        window_end_ms: input.window_end_ms,
        provider: "openai_compatible".to_string(),
        model: model.trim().to_string(),
        generated_at_ms: chrono::Utc::now().timestamp_millis(),
        summary,
        highlights,
        topics,
        keywords,
        danmaku_context_included: danmaku_included,
        chat_tokens_used: reply.total_tokens,
    };
    report.validate().map_err(AnalysisError::InvalidReport)?;
    Ok(report)
}

fn nearest_subtitle_ms(input: &AnalysisInput) -> i64 {
    input
        .subtitles
        .first()
        .map(|seg| seg.start_ms)
        .unwrap_or(input.window_start_ms)
}

/// 校验输入的时间窗口，提前拦住明显不合理的调用。
fn validate_input(input: &AnalysisInput) -> Result<(), AnalysisError> {
    if input.room_id.trim().is_empty() || input.streamer_uid.trim().is_empty() {
        return Err(AnalysisError::InvalidInput(
            "分析输入缺少 room_id 或 streamer_uid".to_string(),
        ));
    }
    for (name, value) in [
        ("live_start_ms", input.live_start_ms),
        ("window_start_ms", input.window_start_ms),
        ("window_end_ms", input.window_end_ms),
    ] {
        if !danmaku_kit::timeline::is_valid_unix_millis(value) {
            return Err(AnalysisError::InvalidInput(format!(
                "{name} 不是合法的 Unix 毫秒时间戳：{value}"
            )));
        }
    }
    if input.window_end_ms <= input.window_start_ms {
        return Err(AnalysisError::InvalidInput(
            "window_end_ms 必须大于 window_start_ms".to_string(),
        ));
    }
    Ok(())
}

/// 对一段直播窗口执行字幕 + 弹幕联合 AI 分析。
///
/// `tokens_used_so_far` 是同一场此前已经花掉的对话 token 数；与本次预计消耗相加
/// 超过 `config.max_chat_tokens_per_session` 时直接返回
/// [`AnalysisError::BudgetExceeded`]，不发起网络请求。
pub async fn analyze(
    input: &AnalysisInput,
    client: &OpenAiModelClient,
    config: &AiAnalysisConfig,
    tokens_used_so_far: u64,
) -> Result<AnalysisOutcome, AnalysisError> {
    validate_input(input)?;
    let prompts = build_prompts(input, config);
    let projected = prompts.estimated_tokens.saturating_add(MAX_ANALYSIS_TOKENS);
    if tokens_used_so_far.saturating_add(projected) > config.max_chat_tokens_per_session {
        return Err(AnalysisError::BudgetExceeded {
            estimated: projected,
            already_used: tokens_used_so_far,
            limit: config.max_chat_tokens_per_session,
        });
    }

    let reply = client
        .chat_json(&prompts.system, &prompts.user, Some(MAX_ANALYSIS_TOKENS))
        .await?;
    let report = parse_model_reply(
        &reply.content,
        input,
        &reply,
        client.endpoint().model.as_str(),
        prompts.danmaku_included,
    )?;
    let tokens_used = if reply.usage_reported {
        reply.total_tokens
    } else {
        // 服务未报 usage：用提示词估算 + 回复按字符估算，偏保守。
        prompts
            .estimated_tokens
            .saturating_add(estimate_tokens(&reply.content))
    };
    Ok(AnalysisOutcome {
        report,
        estimated_prompt_tokens: prompts.estimated_tokens,
        tokens_used,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::{ClientOptions, Endpoint};
    use crate::pipeline::Secret;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn sample_input(with_danmaku: bool) -> AnalysisInput {
        let start = 1_767_225_600_000;
        let mut input = AnalysisInput {
            room_id: "527206".into(),
            streamer_uid: "42".into(),
            streamer_name: "测试主播".into(),
            title: "周五杂谈".into(),
            live_start_ms: start,
            window_start_ms: start,
            window_end_ms: start + 300_000,
            subtitles: vec![
                SubtitleSegment::new(
                    start + 5_000,
                    start + 9_000,
                    "大家好，今天我们来聊聊新版本。",
                ),
                SubtitleSegment::new(start + 65_000, start + 70_000, "这个关卡的设计真的很棒。"),
            ],
            danmaku: Vec::new(),
        };
        if with_danmaku {
            input.danmaku = vec![
                DanmakuContextItem {
                    timestamp_ms: start + 6_000,
                    kind: "danmaku".into(),
                    username: "观众A".into(),
                    content: "来了来了".into(),
                },
                DanmakuContextItem {
                    timestamp_ms: start + 66_000,
                    kind: "superChat".into(),
                    username: "大佬".into(),
                    content: "这个设计确实好".into(),
                },
            ];
        }
        input
    }

    fn config(include_danmaku_context: bool) -> AiAnalysisConfig {
        AiAnalysisConfig {
            enabled: true,
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: Secret::default(),
            model: "gpt-4o-mini".into(),
            include_danmaku_context,
            max_chat_tokens_per_session: 300_000,
            analysis_interval_secs: 300,
            analysis_min_danmaku: 100,
        }
    }

    #[test]
    fn prompt_includes_subtitles_and_danmaku_only_when_enabled() {
        let input = sample_input(true);
        let with = build_prompts(&input, &config(true));
        assert!(with.user.contains("大家好，今天我们来聊聊新版本。"));
        assert!(with.user.contains("来了来了"));
        assert!(with.user.contains("[superChat] 大佬: 这个设计确实好"));
        assert!(with.danmaku_included);
        assert_eq!(with.danmaku_included_count, 2);
        assert_eq!(with.danmaku_omitted_count, 0);

        let without = build_prompts(&input, &config(false));
        assert!(without.user.contains("大家好，今天我们来聊聊新版本。"));
        assert!(!without.user.contains("来了来了"));
        assert!(!without.user.contains("【弹幕】"));
        assert!(!without.danmaku_included);
    }

    #[test]
    fn prompt_budget_trims_long_content_but_keeps_subtitles() {
        let mut input = sample_input(true);
        input.subtitles = (0..100)
            .map(|index| {
                SubtitleSegment::new(
                    input.window_start_ms + index * 1000,
                    input.window_start_ms + index * 1000 + 900,
                    "这是一条比较长的字幕内容，用来把预算撑满",
                )
            })
            .collect();
        let mut cfg = config(true);
        cfg.max_chat_tokens_per_session = 1_800;
        let built = build_prompts(&input, &cfg);
        assert!(built.estimated_tokens <= 1_800);
        assert!(!built.user.contains("其余 0 条"));
        // 至少保留了一部分字幕。
        assert!(built.user.contains("这是一条比较长的字幕内容"));
    }

    #[test]
    fn extracts_json_from_plain_markdown_and_prose() {
        let raw = r#"{"summary":"ok","highlights":[],"topics":[],"keywords":[]}"#;
        assert!(extract_json_object(raw).is_ok());

        let fenced = "```json\n{\"summary\":\"ok\"}\n```";
        assert_eq!(extract_json_object(fenced).unwrap()["summary"], "ok");

        let prose = "分析结果如下：\n{\"summary\":\"ok\"}\n希望有帮助";
        assert_eq!(extract_json_object(prose).unwrap()["summary"], "ok");

        assert!(extract_json_object("完全不是 JSON").is_err());
        assert!(extract_json_object("[1,2,3]").is_err());
    }

    #[test]
    fn parses_and_clamps_highlights_and_lists() {
        let input = sample_input(true);
        let raw = r#"{
            "summary": "主播介绍了新版本的两个亮点。",
            "highlights": [
                {"at_ms": 5000, "title": "开场打招呼", "detail": "主播和观众问好"},
                {"at_ms": 1767225660000, "title": "聊到关卡设计", "detail": "评价关卡做得好"},
                {"at_ms": 9999999999999, "title": "越界时刻", "detail": "应被钳制到窗口内"}
            ],
            "topics": ["杂谈", "杂谈", "游戏"],
            "keywords": ["新版本", "关卡"]
        }"#;
        let reply = ChatJsonReply {
            content: raw.to_string(),
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            usage_reported: true,
            json_mode: true,
        };
        let report =
            parse_model_reply(raw, &input, &reply, "gpt-4o-mini", true).expect("valid report");
        assert_eq!(report.summary, "主播介绍了新版本的两个亮点。");
        assert_eq!(report.highlights.len(), 3);
        assert!(report
            .highlights
            .iter()
            .all(|h| { h.at_ms >= input.window_start_ms && h.at_ms <= input.window_end_ms }));
        assert_eq!(report.topics, vec!["杂谈", "游戏"]);
        assert_eq!(report.keywords, vec!["新版本", "关卡"]);
        assert!(report.danmaku_context_included);
        assert_eq!(report.chat_tokens_used, 150);
        assert_eq!(report.model, "gpt-4o-mini");
    }

    #[tokio::test]
    async fn analyze_respects_budget_before_calling_the_model() {
        let input = sample_input(true);
        let client = OpenAiModelClient::new(
            Endpoint::new("http://127.0.0.1:1/v1", "gpt-4o-mini"),
            ClientOptions::default(),
        )
        .unwrap();
        let cfg = AiAnalysisConfig {
            max_chat_tokens_per_session: 500,
            ..config(true)
        };
        let error = analyze(&input, &client, &cfg, 0).await.unwrap_err();
        match error {
            AnalysisError::BudgetExceeded { limit, .. } => assert_eq!(limit, 500),
            other => panic!("expected BudgetExceeded, got {other}"),
        }
    }

    #[tokio::test]
    async fn analyze_end_to_end_against_mock_chat_server() {
        let start = 1_767_225_600_000;
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": "```json\n{\"summary\":\"主播聊了新版本关卡设计。\",\"highlights\":[{\"at_ms\": 1767225605000, \"title\": \"开场\", \"detail\": \"主播问好\"}],\"topics\":[\"游戏\"],\"keywords\":[\"新版本\"]}\n```"
                }
            }],
            "usage": {"prompt_tokens": 120, "completion_tokens": 40, "total_tokens": 160}
        })
        .to_string();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(String::new()));
        let cap_clone = Arc::clone(&captured);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if header_end.is_none() {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    header_end = Some(pos + 4);
                                    let head = String::from_utf8_lossy(&buf[..pos]);
                                    for line in head.lines() {
                                        if let Some(v) = line
                                            .to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                        {
                                            content_length = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                            if let Some(end) = header_end {
                                if buf.len() >= end + content_length {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                *cap_clone.lock().unwrap() = String::from_utf8_lossy(&buf).into_owned();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
        });

        let client = OpenAiModelClient::new(
            Endpoint::new(format!("http://127.0.0.1:{port}/v1"), "gpt-4o-mini")
                .with_key(Secret::from_raw("sk-test")),
            ClientOptions {
                backoff: vec![Duration::from_millis(5)],
                ..ClientOptions::default()
            },
        )
        .unwrap();
        let mut input = sample_input(true);
        input.window_start_ms = start;
        input.window_end_ms = start + 300_000;
        input.subtitles[0].start_ms = start + 5_000;
        let outcome = analyze(&input, &client, &config(true), 0)
            .await
            .expect("analysis succeeds");
        assert_eq!(outcome.report.summary, "主播聊了新版本关卡设计。");
        assert_eq!(outcome.report.highlights.len(), 1);
        assert_eq!(outcome.tokens_used, 160);
        let req = captured.lock().unwrap().clone();
        let lower = req.to_ascii_lowercase();
        assert!(lower.contains("post /v1/chat/completions"));
        assert!(req.contains("周五杂谈"));
        assert!(req.contains("大家好，今天我们来聊聊新版本。"));
        assert!(lower.contains("authorization: bearer sk-test"));
    }
}
