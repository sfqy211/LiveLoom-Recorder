use crate::capture::{number, Capture, Phase, Room};
use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::Utc;
use danmaku_kit::bili::api::BiliApiClient;
use danmaku_kit::bili::credential::BiliCredential;
use danmaku_kit::protocol::{auth_packet, heartbeat_packet};
use danmaku_kit::timeline::to_unix_millis;
use futures_util::{SinkExt, StreamExt};
use std::path::Path;
use std::time::Duration;
use tokio::time::{timeout, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// 请求 B 站接口与建立连接时使用的 User-Agent。
pub const USER_AGENT: &str = "Mozilla/5.0 LiveLoom-Recorder/0.1";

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
    /// 登录账号的昵称，只用于控制台展示。
    pub username: String,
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
        let api = BiliApiClient::with_defaults(Some(credential.clone()), USER_AGENT)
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
            username: account.username,
        })
    }
}

/// 从文件读出 Cookie 并整理成可直接建会话的凭据。
///
/// 校验与 `capture` 启动时一致：字段必须齐全；缺 buvid 时补一个。
pub fn credential_from_file(path: &Path) -> Result<BiliCredential> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("读取 Cookie 文件失败：{}", path.display()))?;
    let raw = raw.trim();
    ensure!(!raw.is_empty(), "Cookie 文件为空：{}", path.display());
    let mut credential = BiliCredential::from_cookie_str(raw);
    credential
        .validate_for_send()
        .map_err(|reason| anyhow!("Cookie 不完整：{reason}"))?;
    danmaku_kit::bili::buvid::ensure_buvid(&mut credential);
    Ok(credential)
}

/// 从一段 Cookie 原文里读出它自称的账号 uid（`DedeUserID`）。
///
/// 只是「自称」：真正的 uid 以登录态校验（nav 接口）为准。这里的值用来给
/// 还没校验的账号先占一个位置。
pub fn claimed_uid(raw: &str) -> Option<u64> {
    BiliCredential::from_cookie_str(raw)
        .dede_user_id
        .as_deref()
        .and_then(|value| value.trim().parse().ok())
        .filter(|uid| *uid > 0)
}

/// 取房间元信息。开播锚点来自 B 站 `live_time`，场次 ID 由它决定。
///
/// 返回 `(房间信息, 是否未开播)`。常驻运行时在用户添加房间时也用它来补全
/// 主播昵称、标题、封面等展示信息。
pub async fn probe_room(api: &BiliApiClient, requested: u64) -> Result<(Room, bool)> {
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

// ---------------------------------------------------------------------------
// 登录二维码
// ---------------------------------------------------------------------------

/// 把登录二维码渲染成 PNG；`module_px` 是每个方块边长（像素）。
///
/// 终端里的二维码不方便用手机扫，所以 `login` 命令会把它存成图片，
/// Web 控制台则把它编码成 data URL 直接显示。
pub fn qr_png(content: &str, module_px: u32) -> Result<Vec<u8>> {
    let code = qrcode::QrCode::new(content.as_bytes())
        .map_err(|error| anyhow!("生成二维码失败：{error}"))?;
    let image = code
        .render::<image::Luma<u8>>()
        .quiet_zone(true)
        .module_dimensions(module_px, module_px)
        .build();
    let (width, height) = (image.width(), image.height());
    let mut png = std::io::Cursor::new(Vec::new());
    image::write_buffer_with_format(
        &mut png,
        &image.into_raw(),
        width,
        height,
        image::ExtendedColorType::L8,
        image::ImageFormat::Png,
    )
    .map_err(|error| anyhow!("编码二维码图片失败：{error}"))?;
    Ok(png.into_inner())
}

// ---------------------------------------------------------------------------
// 房间输入解析
// ---------------------------------------------------------------------------

/// 用户在控制台里输入的「房间」：可能只是一个房间号，也可能是分享链接。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomInput {
    /// 已经能确定房间号：纯数字，或路径里带房间号的 B 站直播间链接。
    Id(u64),
    /// `b23.tv` 短链接：房间号藏在跳转目标里，要联网才能解析。
    ShortLink(reqwest::Url),
}

/// 不联网地解析房间输入。
///
/// 支持 `527206`、`https://live.bilibili.com/527206`、
/// `https://live.bilibili.com/h5/527206?share_source=…` 与 `https://b23.tv/xxxx`。
pub fn classify_room_input(input: &str) -> Result<RoomInput> {
    let text = input.trim();
    ensure!(!text.is_empty(), "房间不能为空");
    if text.chars().all(|character| character.is_ascii_digit()) {
        return parse_room_id(text).map(RoomInput::Id);
    }
    let candidate = if text.contains("://") {
        text.to_string()
    } else {
        // 少写了协议的 `live.bilibili.com/527206` 也接受。
        format!("https://{text}")
    };
    let url = reqwest::Url::parse(&candidate).map_err(|_| anyhow!("无法识别的房间：{text}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("无法识别的房间链接：{text}（链接必须以 http:// 或 https:// 开头）");
    }
    match url.host_str() {
        Some("b23.tv") => Ok(RoomInput::ShortLink(url)),
        Some("live.bilibili.com" | "m.bilibili.com") => {
            let id =
                extract_room_id(url.path()).with_context(|| format!("链接里没有房间号：{text}"))?;
            Ok(RoomInput::Id(id))
        }
        _ => bail!(
            "无法识别的房间链接：{text}（支持房间号、live.bilibili.com 链接与 b23.tv 短链接）"
        ),
    }
}

/// 解析房间输入；遇到 `b23.tv` 短链接时联网跟随跳转。
pub async fn resolve_room_input(input: &str) -> Result<u64> {
    match classify_room_input(input)? {
        RoomInput::Id(id) => Ok(id),
        RoomInput::ShortLink(url) => resolve_short_link(url).await,
    }
}

/// 短链接最多跟几跳、最多等多久。
const SHORT_LINK_HOPS: usize = 5;
const SHORT_LINK_TIMEOUT: Duration = Duration::from_secs(10);

async fn resolve_short_link(url: reqwest::Url) -> Result<u64> {
    // 短链接靠 302 指向真正的直播间，所以这里必须跟随跳转（平时的客户端
    // 一律不跟随，免得把 Cookie 带到别的域名去；这个请求不带任何凭据）。
    let client = reqwest::Client::builder()
        .timeout(SHORT_LINK_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(SHORT_LINK_HOPS))
        .user_agent(USER_AGENT)
        .build()?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| anyhow!("解析短链接失败：{}", error.without_url()))?;
    let final_url = response.url().clone();
    if let Some(id) = extract_room_id(final_url.path()) {
        return Ok(id);
    }
    // 没跳转到直播间：有的短链接直接返回一个网页，房间号写在正文里。
    let body = response.text().await.unwrap_or_default();
    extract_room_id(&body).with_context(|| format!("短链接不是直播间：{final_url}"))
}

fn parse_room_id(text: &str) -> Result<u64> {
    let id: u64 = text
        .parse()
        .map_err(|_| anyhow!("房间号超出范围：{text}"))?;
    ensure!(id > 0, "房间号必须是正整数");
    Ok(id)
}

/// 从一段路径或网页正文里找出房间号：第一个出现在 `bilibili.com/` 之后的数字串，
/// 没有域名前缀时就是路径里第一段纯数字（跳过移动端的 `h5` 前缀）。
fn extract_room_id(text: &str) -> Option<u64> {
    const HOST: &str = "bilibili.com/";
    let digits = |rest: &str| -> Option<u64> {
        let end = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse().ok().filter(|id| *id > 0)
    };
    if let Some(position) = text.find(HOST) {
        let rest = &text[position + HOST.len()..];
        let rest = rest.strip_prefix("h5/").unwrap_or(rest);
        return digits(rest);
    }
    text.split('/')
        .filter(|segment| !segment.is_empty() && *segment != "h5")
        .find_map(digits)
}

pub async fn session(login: &Session, capture: &mut Capture, requested: u64) -> Result<()> {
    let (metadata, offline) = probe_room(&login.api, requested).await?;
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

    /// 控制台里既可以直接填房间号，也可以粘贴分享链接。
    #[test]
    fn room_inputs_accept_ids_and_links_without_the_network() {
        use RoomInput::{Id, ShortLink};
        assert_eq!(classify_room_input("527206").unwrap(), Id(527206));
        assert_eq!(classify_room_input("  527206 \n").unwrap(), Id(527206));
        assert_eq!(
            classify_room_input("https://live.bilibili.com/527206").unwrap(),
            Id(527206)
        );
        assert_eq!(
            classify_room_input("live.bilibili.com/527206").unwrap(),
            Id(527206)
        );
        // 带路径前缀与查询串的分享链接。
        assert_eq!(
            classify_room_input("https://live.bilibili.com/h5/527206?share_source=copy_link")
                .unwrap(),
            Id(527206)
        );
        // 短链接需要联网，这里只做分类。
        let short = classify_room_input("https://b23.tv/AbCd123").unwrap();
        assert!(matches!(&short, ShortLink(url) if url.host_str() == Some("b23.tv")));
    }

    #[test]
    fn room_inputs_reject_unusable_values() {
        for input in ["", "   ", "abc", "0", "12a", "-5"] {
            assert!(classify_room_input(input).is_err(), "{input:?} 应被拒绝");
        }
        // 与直播间无关的链接。
        for input in [
            "https://example.com/527206",
            "https://www.bilibili.com/video/BV1xx",
        ] {
            assert!(classify_room_input(input).is_err(), "{input} 应被拒绝");
        }
        // 直播间链接但路径里没有房间号。
        assert!(classify_room_input("https://live.bilibili.com/p/eden/area-tags").is_err());
    }

    #[test]
    fn room_ids_are_extracted_from_paths_and_pages() {
        assert_eq!(extract_room_id("/527206"), Some(527206));
        assert_eq!(extract_room_id("/h5/527206"), Some(527206));
        // 网页正文：域名后紧跟的第一段数字。
        assert_eq!(
            extract_room_id("location.href = \"https://live.bilibili.com/1010?live_from=81001\";"),
            Some(1010)
        );
        assert_eq!(
            extract_room_id("<a href=\"//live.bilibili.com/h5/7777\">"),
            Some(7777)
        );
        // 0 不是合法房间号。
        assert_eq!(extract_room_id("/0"), None);
        assert_eq!(extract_room_id("/p/eden/area-tags"), None);
        assert_eq!(extract_room_id(""), None);
    }

    /// 登录二维码渲染出来必须是一张能被浏览器直接显示的 PNG。
    #[test]
    fn qr_codes_render_as_png_images() {
        let url =
            "https://passport.bilibili.com/h5-app/passport/login/scan?navhide=1&qrcode_key=abcdef";
        let png = qr_png(url, 4).unwrap();
        // PNG 魔数。
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        // 能被 image 解码回来，尺寸与模块数对得上（二维码 + 四周静区）。
        let decoded = image::load_from_memory(&png).unwrap();
        let modules = qrcode::QrCode::new(url.as_bytes()).unwrap().width();
        let expected = (modules + 8) as u32 * 4;
        assert_eq!(decoded.width(), expected);
        assert_eq!(decoded.height(), expected);
        // 图片里既有黑模块也有白底。
        let luminances: std::collections::HashSet<u8> =
            decoded.to_luma8().pixels().map(|p| p.0[0]).collect();
        assert!(luminances.contains(&0) && luminances.contains(&255));
    }
}
