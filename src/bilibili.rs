use crate::capture::{number, Capture, Phase, Room};
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use danmaku_kit::bili::api::BiliApiClient;
use danmaku_kit::bili::credential::BiliCredential;
use danmaku_kit::protocol::{auth_packet, heartbeat_packet};
use danmaku_kit::timeline::to_unix_millis;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::time::{timeout, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// 录制用的登录态。
///
/// Recorder 必须带 B 站账号：匿名连接会被降级（不推 uid、昵称打码、部分事件
/// 缺时间字段），跨节点去重的 id 就不可靠了。
#[derive(Clone)]
pub struct Session {
    /// 共享内核的 B 站客户端：请求签名、Cookie、WBI 缓存都由它负责。
    pub api: BiliApiClient,
    pub credential: BiliCredential,
    /// 登录账号的 uid，作为 WebSocket 鉴权参数
    pub uid: u64,
}

impl Session {
    /// 用 Cookie 建会话，并确认登录态有效。
    ///
    /// HTTP 客户端由内核自己创建，Repeater 不再自带一份 `reqwest::Client`——
    /// 两边 reqwest 版本不同会直接编译失败。
    pub async fn connect(credential: BiliCredential) -> Result<Self> {
        credential
            .validate_for_send()
            .map_err(|reason| anyhow!("B 站 Cookie 不完整：{reason}"))?;
        // 客户端由内核创建：Recorder 用 reqwest 0.12、内核用 0.13，
        // 自己造 Client 会因类型不同直接编译失败。
        let api = BiliApiClient::with_defaults(
            Some(credential.clone()),
            "Mozilla/5.0 LiveLoom-Recorder/0.1",
        )
        .map_err(|error| anyhow!("{error}"))?;
        let status = api
            .verify_login_status()
            .await
            .map_err(|error| anyhow!("校验 B 站登录态失败：{error}"))?;
        let account = status
            .account
            .filter(|_| status.is_logged_in)
            .context("B 站登录态无效：Cookie 已过期或被注销，请重新登录")?;
        Ok(Self {
            api,
            credential,
            uid: account.uid,
        })
    }
}

/// 取房间元信息。开播锚点来自 B 站 `live_time`，场次 ID 由它决定。
async fn room(api: &BiliApiClient, requested: u64) -> Result<(Room, bool)> {
    let info = api
        .get_room_info(requested)
        .await
        .map_err(|error| anyhow!("获取房间信息失败：{error}"))?;
    let uid = info
        .room
        .uid
        .filter(|uid| *uid > 0)
        .context("missing streamer UID")?
        .to_string();
    let name = if info.room.uname.is_empty() {
        format!("UID {uid}")
    } else {
        info.room.uname.clone()
    };
    // `get_room_info` 不返回 live_time，需要额外查一次；未开播时为空。
    //
    // 开播锚点是场次身份的一部分：没有它就拼不出 session_id，收到的所有事件
    // 都无法归属。所以这里不能静默降级——拿不到就当作暂时不可录，让上层退避
    // 重试，而不是连上 WS 录一堆注定要丢弃的数据。
    let anchor = if info.is_live {
        Some(
            api.get_live_time(requested)
                .await
                .map_err(|error| anyhow!("获取开播时间失败：{error}"))?
                .and_then(|secs| to_unix_millis(secs as i64))
                .context("房间在直播中，但接口没有返回开播时间")?,
        )
    } else {
        None
    };
    // 主播所属公会（LAPLACE 的 guildInfo）。查询失败不影响录制，只是不带这个字段。
    let guild = crate::guild::lookup(&api.client, &uid).await;
    Ok((
        Room {
            streamer_uid: uid,
            room_id: info.room.room_id.to_string(),
            streamer_name: name,
            title: if info.room.title.is_empty() {
                "直播间".to_string()
            } else {
                info.room.title.clone()
            },
            live_start_ms: anchor,
            cover_url: info.room.cover,
            avatar_url: info.room.avatar,
            guild,
        },
        !info.is_live,
    ))
}

/// 取弹幕 WebSocket 的接入信息。
///
/// WBI 签名与 Cookie 都由共享内核的 `get_danmu_info` 处理，Recorder 不再手写。
/// ticket 只留在内存，不进入上传载荷。
async fn tickets(api: &BiliApiClient, id: u64) -> Result<(Vec<String>, String)> {
    // `get_danmu_info` 返回的是完整响应（含 code/data 包装），不是解包后的 data。
    let response = api
        .get_danmu_info(id)
        .await
        .map_err(|error| anyhow!("获取弹幕服务器信息失败：{error}"))?;
    let data = response.get("data").context("弹幕信息缺少 data 字段")?;
    let token = data["token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("room WebSocket ticket unavailable")?
        .to_owned();
    let hosts = data["host_list"]
        .as_array()
        .context("room socket hosts unavailable")?
        .iter()
        .filter_map(|host| {
            Some(format!(
                "wss://{}:{}/sub",
                host["host"].as_str()?,
                number(&host["wss_port"])?
            ))
        })
        .collect();
    Ok((hosts, token))
}

/// 账号层面的失败原因。
///
/// 区分「网络抖动」与「账号问题」很关键：前者退避重连即可；后者必须把该账号
/// 负责的所有房间迁走。两者处理方式还不同：
///
/// - `-101`（未登录）：Cookie 真失效，只能人工重新扫码，永久判死。
/// - `-352`（风控）：往往只是临时限制，冷却一段时间后自动恢复；
///   参考 danmu_vue 的做法取 10 分钟。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountFailure {
    /// Cookie 失效，需要重新登录。
    Expired,
    /// 风控临时限制，冷却后可能恢复。
    Throttled,
}

impl AccountFailure {
    /// 冷却时长。`Expired` 不适用（永久）。
    pub fn cooldown(self) -> Option<Duration> {
        match self {
            AccountFailure::Expired => None,
            AccountFailure::Throttled => Some(Duration::from_secs(600)),
        }
    }
}

/// 判定一条错误是否属于账号层面的失败。
///
/// B 站 WS 鉴权回包在 `code != 0` 时给出原因，常见值：
/// - `-101` 账号未登录（Cookie 过期）
/// - `-352` 风控校验失败（buvid/token 不合法，通常是被临时限制）
pub fn account_failure(error: &anyhow::Error) -> Option<AccountFailure> {
    let text = format!("{error:#}");
    if text.contains("-101") || text.contains("账号未登录") {
        return Some(AccountFailure::Expired);
    }
    if text.contains("-352") || text.contains("登录态无效") {
        return Some(AccountFailure::Throttled);
    }
    None
}

pub async fn session(login: &Session, capture: &mut Capture, requested: u64) -> Result<()> {
    let (metadata, offline) = room(&login.api, requested).await?;
    let id: u64 = metadata.room_id.parse()?;
    capture.room(metadata, offline)?;
    if offline {
        capture.phase(Phase::WaitingForLive)?;
        tokio::time::sleep(Duration::from_secs(15)).await;
        return Ok(());
    }
    let (hosts, token) = tickets(&login.api, id).await?;
    let mut connection = None;
    for host in hosts {
        if let Ok(Ok((stream, _))) = timeout(Duration::from_secs(8), connect_async(host)).await {
            connection = Some(stream);
            break;
        }
    }
    let mut ws = connection.context("no Bilibili WebSocket host reachable")?;
    // 鉴权带登录账号的 uid 与 cookie 里的 buvid：匿名连接会被 B 站降级，
    // 不推真实 uid、昵称打码，跨节点去重就失效了。
    let buvid = login.credential.buvid3.clone().unwrap_or_default();
    let auth = auth_packet(id, login.uid, &buvid, &token).map_err(|s| anyhow!(s))?;
    ws.send(Message::Binary(auth)).await?;
    let mut pulse = tokio::time::interval(Duration::from_secs(30));
    let mut deadline = Instant::now() + Duration::from_secs(10);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => bail!("WebSocket authentication or heartbeat timeout"),
            _ = pulse.tick(), if capture.authenticated() => {
                ws.send(Message::Binary(heartbeat_packet().map_err(|s| anyhow!(s))?)).await?;
            }
            next = ws.next() => match next.transpose()? {
                Some(Message::Binary(bytes)) => {
                    let before = capture.heartbeat_count;
                    let was_authenticated = capture.authenticated();
                    capture.frame(&bytes, Utc::now().timestamp_millis())?;
                    if capture.refresh_metadata { return Ok(()); }
                    if (!was_authenticated && capture.authenticated()) || capture.heartbeat_count != before {
                        deadline = Instant::now() + Duration::from_secs(65);
                    }
                }                Some(Message::Close(_)) | None => bail!("Bilibili WebSocket closed"),
                Some(Message::Ping(data)) => ws.send(Message::Pong(data)).await?,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 鉴权失败必须能被识别成账号问题，否则 Cookie 过期时会一直重试，
    /// 调度器永远收不到迁移信号。
    #[test]
    fn detects_expired_account_from_auth_code() {
        let error = anyhow!("Bilibili WebSocket 鉴权被拒 code=-101 msg=账号未登录");
        assert_eq!(account_failure(&error), Some(AccountFailure::Expired));
        assert_eq!(AccountFailure::Expired.cooldown(), None);
    }

    /// -352 是临时风控，应该给冷却期而不是永久判死。
    #[test]
    fn detects_throttled_account_with_cooldown() {
        let error = anyhow!("Bilibili WebSocket 鉴权被拒 code=-352 msg=");
        assert_eq!(account_failure(&error), Some(AccountFailure::Throttled));
        assert!(AccountFailure::Throttled.cooldown().is_some());
    }

    /// 网络错误不能被误判成账号问题，否则会白白迁走房间。
    #[test]
    fn network_errors_are_not_account_failures() {
        let error = anyhow!("WebSocket authentication or heartbeat timeout");
        assert_eq!(account_failure(&error), None);
    }
}
