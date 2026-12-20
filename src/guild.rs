//! 主播所属公会查询（LAPLACE `bilibili-user`）。
//!
//! 数据来源是 LAPLACE 的公开接口 `workers.vrp.moe/laplace/bilibili-user/:uid`：
//! `guildInfo.history` 按时间记录每次公会变更，`updatedAt` 最新的一条就是当前公会。
//! 返回值是三态，和上传契约的 `guild` 一致：
//!
//! - `None`：查询失败 / 超时 / 限流，不知道当前公会，批次不带 `guild`，归档保留现有社团；
//! - `Some(None)`：查询成功但主播没有公会（个人势/其他社团）；
//! - `Some(Some(name))`：当前所属公会名。
//!
//! 查询失败不应影响录制：房间元信息在离线等待（每 15 秒）和重连退避时都会重新获取，
//! 社团变更很少，所以结果按 uid 缓存：成功值（含「无公会」）缓存 6 小时，
//! 失败只缓存 10 分钟。首次查询只等很短一段预算——超时就先不带公会开录，
//! 后台任务继续把结果放进缓存，下一次刷新房间元信息就能用上。

use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const ENDPOINT: &str = "https://workers.vrp.moe/laplace/bilibili-user/";
/// 单次查询的超时。查不到就跳过，不能拖慢房间元信息与开播判断。
const TIMEOUT: Duration = Duration::from_secs(8);
/// 请求路径上最多等多久。通常 LAPLACE 几百毫秒内返回；超过就先开录。
const WAIT_BUDGET: Duration = Duration::from_millis(1_200);
const SUCCESS_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const FAILURE_TTL: Duration = Duration::from_secs(10 * 60);
/// 与 Web 端主播档案的标签上限 `MAX_LABEL_CHARS` 一致。超长值不写进归档。
const MAX_GUILD_CHARS: usize = 60;

struct Cached {
    /// 三态结果；`None` 表示查询失败。
    guild: Option<Option<String>>,
    expires_at: Instant,
}

static CACHE: OnceLock<Mutex<HashMap<String, Cached>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, Cached>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 从 LAPLACE 响应里取当前公会。
///
/// - `guildInfo` 为 null 或没有历史记录 → `Some(None)`（个人势/其他社团）；
/// - `history` 可能乱序，按 `updatedAt` 取最大的一条，不依赖数组顺序；
/// - 空白、控制字符或超长值按「查到的值不可用」处理，和没公会一样返回 `Some(None)`。
pub fn parse_guild(body: &Value) -> Option<Option<String>> {
    let info = body.get("guildInfo")?;
    if info.is_null() {
        return Some(None);
    }
    let Some(history) = info.get("history").and_then(Value::as_array) else {
        return Some(None);
    };
    let Some(latest) = history.iter().max_by_key(|item| {
        item.get("updatedAt")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MIN)
    }) else {
        return Some(None);
    };
    let Some(name) = latest.get("name").and_then(Value::as_str).map(str::trim) else {
        return Some(None);
    };
    if name.is_empty()
        || name.chars().count() > MAX_GUILD_CHARS
        || name.chars().any(char::is_control)
    {
        return Some(None);
    }
    Some(Some(name.to_string()))
}

async fn fetch(client: &reqwest::Client, uid: &str) -> Option<Option<String>> {
    let url = format!("{ENDPOINT}{uid}");
    match tokio::time::timeout(
        TIMEOUT,
        client.get(&url).header("Accept", "application/json").send(),
    )
    .await
    {
        Ok(Ok(response)) if response.status().is_success() => {
            match response.json::<Value>().await {
                Ok(body) => parse_guild(&body),
                Err(_) => None,
            }
        }
        _ => None,
    }
}

/// 查询主播当前所属公会。网络失败、限流、无此用户都返回 `None`，不报错。
pub async fn lookup(client: &reqwest::Client, uid: &str) -> Option<Option<String>> {
    if let Some(entry) = cache().lock().unwrap().get(uid) {
        if Instant::now() < entry.expires_at {
            return entry.guild.clone();
        }
    }

    let client = client.clone();
    let owned_uid = uid.to_string();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let fetched = fetch(&client, &owned_uid).await;
        let ttl = if fetched.is_some() {
            SUCCESS_TTL
        } else {
            FAILURE_TTL
        };
        cache().lock().unwrap().insert(
            owned_uid,
            Cached {
                guild: fetched.clone(),
                expires_at: Instant::now() + ttl,
            },
        );
        let _ = tx.send(fetched);
    });

    // 只等一小会儿：查不到就先带空公会开录，后台任务照常把结果写进缓存。
    tokio::time::timeout(WAIT_BUDGET, rx)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn takes_latest_guild_by_updated_at() {
        let body = json!({
            "id": 1104048496,
            "guildInfo": {
                "history": [
                    {"name": "八木百货", "updatedAt": 1779101793021i64},
                    {"name": "九天星光", "updatedAt": 1687064809839i64},
                ]
            }
        });
        assert_eq!(parse_guild(&body), Some(Some("八木百货".to_string())));
    }

    #[test]
    fn resolved_without_guild_is_some_none() {
        assert_eq!(parse_guild(&json!({"guildInfo": null})), Some(None));
        assert_eq!(parse_guild(&json!({"guildInfo": {}})), Some(None));
        assert_eq!(
            parse_guild(&json!({"guildInfo": {"history": []}})),
            Some(None)
        );
        // 响应里根本没有 guildInfo 字段说明接口结构变了，按「不知道」处理而不是「无公会」。
        assert_eq!(parse_guild(&json!({})), None);
    }

    #[test]
    fn rejects_blank_control_and_overlong_names_as_no_guild() {
        let with_name =
            |name: &str| json!({"guildInfo": {"history": [{"name": name, "updatedAt": 1}]}});
        assert_eq!(parse_guild(&with_name("   ")), Some(None));
        assert_eq!(
            parse_guild(&with_name(" 八木百货 ")),
            Some(Some("八木百货".to_string()))
        );
        assert_eq!(parse_guild(&with_name("坏\n名字")), Some(None));
        assert_eq!(parse_guild(&with_name(&"x".repeat(61))), Some(None));
    }
}
