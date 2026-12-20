//! 中心站连接：上传目标、连通性测试与默认房间同步。
//!
//! 中心站（LiveLoom Web）有两种接入方式，由 [`HubEndpoint`] 表示：
//!
//! - **服务地址**：HTTPS；回环地址允许 HTTP，方便本机联调。跨机器部署用这个。
//! - **Unix socket**：与本机 API 容器共享卷，容器部署推荐。
//!
//! 节点令牌（`LIVELOOM_NODE_TOKEN`）由中心站管理员签发，所有受保护接口都带
//! `Authorization: Bearer`。令牌在内存里用 [`Secret`] 保存，绝不进日志。
//!
//! 默认房间接口 `GET /api/v1/node/rooms` 是可选能力：老版本中心站没有它，
//! 返回 404。这里把 404 当成「没有默认房间」而不是错误——节点不该因为中心站
//! 没上线一个新接口就报连不上。

#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pipeline::Secret;
use crate::store::RuntimeSettings;

/// 健康检查路径。
const HEALTH_PATH: &str = "health";
/// 默认房间下发路径。
const ROOMS_PATH: &str = "api/v1/node/rooms";
/// 弹幕批次上传路径。
const BATCHES_PATH: &str = "api/v1/batches";
/// 字幕批次上传路径（Stage 2）。
const SUBTITLES_PATH: &str = "api/v1/subtitles";
/// AI 分析报告上传路径（Stage 2）。
const ANALYSES_PATH: &str = "api/v1/analyses";

/// 所有对中心站请求共用的客户端基础配置。
///
/// 不跟随重定向：中心站地址是用户显式配置的，跳转只会把节点令牌发往别处。
pub fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(crate::bilibili::USER_AGENT)
}

/// 中心站接入方式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubEndpoint {
    /// HTTPS 服务地址（回环地址允许 HTTP）。
    Server(Url),
    /// LiveLoom API 在共享 Docker 卷里暴露的 Unix socket。
    #[cfg(unix)]
    UnixSocket(PathBuf),
}

impl HubEndpoint {
    /// 校验并构造服务地址端点。
    ///
    /// 规则与 `capture --server` 一致，见 [`parse_server_url`]。
    pub fn server(base: &str) -> Result<Self> {
        Ok(Self::Server(parse_server_url(base)?))
    }

    /// Unix socket 端点。路径必须是绝对路径：socket 的位置由部署决定，
    /// 相对路径会随工作目录漂移。
    #[cfg(unix)]
    pub fn unix_socket(path: impl Into<PathBuf>) -> Result<Self> {
        let path: PathBuf = path.into();
        ensure!(
            path.is_absolute(),
            "socket 路径必须是绝对路径：{}",
            path.display()
        );
        Ok(Self::UnixSocket(path))
    }

    /// 从运行时设置里取端点。两样都配了时以 `server_url` 为准。
    ///
    /// 没有配置返回 `Ok(None)`；配置了但不合法返回 `Err`。
    pub fn from_settings(settings: &RuntimeSettings) -> Result<Option<Self>> {
        let server = settings
            .server_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let socket = settings
            .socket_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        match (server, socket) {
            (Some(server), _) => Ok(Some(Self::server(server)?)),
            (None, Some(socket)) => Self::socket(socket).map(Some),
            (None, None) => Ok(None),
        }
    }

    #[cfg(unix)]
    fn socket(socket: &str) -> Result<Self> {
        Self::unix_socket(PathBuf::from(socket))
    }

    #[cfg(not(unix))]
    fn socket(_socket: &str) -> Result<Self> {
        bail!("当前平台不支持 Unix socket，请改用 server_url")
    }

    /// 拼出 `{基地址}/{path}`。
    ///
    /// 服务地址保留基路径（中心站可能挂在反向代理的子路径下）。
    pub fn url(&self, path: &str) -> Url {
        match self {
            Self::Server(base) => {
                let mut url = base.clone();
                url.set_path(&format!(
                    "{}/{}",
                    url.path().trim_end_matches('/'),
                    path.trim_start_matches('/')
                ));
                url
            }
            // 请求不走 TCP，只是 reqwest 需要一个 URL。
            #[cfg(unix)]
            Self::UnixSocket(_) => {
                Url::parse(&format!("http://localhost/{path}")).expect("static URL is valid")
            }
        }
    }

    /// 健康检查地址。
    pub fn health_url(&self) -> Url {
        self.url(HEALTH_PATH)
    }

    /// 默认房间下发地址。
    pub fn rooms_url(&self) -> Url {
        self.url(ROOMS_PATH)
    }

    /// 弹幕批次上传地址。
    pub fn batches_url(&self) -> Url {
        self.url(BATCHES_PATH)
    }

    /// 字幕批次上传地址（Stage 2）。
    pub fn subtitles_url(&self) -> Url {
        self.url(SUBTITLES_PATH)
    }

    /// AI 分析报告上传地址（Stage 2）。
    pub fn analyses_url(&self) -> Url {
        self.url(ANALYSES_PATH)
    }

    /// 用于展示的端点描述。
    pub fn describe(&self) -> String {
        match self {
            Self::Server(base) => base.to_string().trim_end_matches('/').to_string(),
            #[cfg(unix)]
            Self::UnixSocket(path) => format!("unix:{}", path.display()),
        }
    }

    /// 接入方式名：`server` / `socket`。
    pub fn mode(&self) -> &'static str {
        match self {
            Self::Server(_) => "server",
            #[cfg(unix)]
            Self::UnixSocket(_) => "socket",
        }
    }

    /// 建一个指向该端点的 HTTP 客户端。
    pub fn client(&self) -> Result<Client> {
        match self {
            Self::Server(_) => Ok(client_builder().build()?),
            #[cfg(unix)]
            Self::UnixSocket(path) => Ok(client_builder()
                .unix_socket(path.clone())
                .no_proxy()
                .build()?),
        }
    }
}

/// 校验中心站基地址，返回规范化后的 URL（基路径末尾不带斜杠）。
///
/// 只接受 HTTPS；回环地址的 `http://` 也行，供本机联调。用户名、密码、
/// 查询串、片段一律拒绝——它们出现在「基地址」里几乎总是粘贴错了，
/// 比如把一个带令牌的完整链接填了进来。
pub fn parse_server_url(server: &str) -> Result<Url> {
    let server = server.trim();
    let mut url = Url::parse(server).map_err(|_| anyhow!("中心站地址不是合法的 URL：{server}"))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "中心站地址只能是基地址，不能带用户名、密码、查询串或片段"
    );
    ensure!(
        url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))),
        "中心站地址必须是 HTTPS（或回环地址的 HTTP），否则节点令牌会明文过网"
    );
    // 末尾的斜杠去掉：`https://x.example/` 与 `https://x.example` 是同一个地方，
    // 不规范化的话「设置有没有变」会比较出假差异。
    let base_path = url.path().trim_end_matches('/').to_string();
    url.set_path(&base_path);
    Ok(url)
}

/// 中心站下发的默认房间。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubDefaultRoom {
    pub room_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remark: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// 默认房间接口的应答。
#[derive(Debug, PartialEq, Eq)]
pub enum RoomsResponse {
    /// 拿到了房间清单（可能为空）。
    Rooms(Vec<HubDefaultRoom>),
    /// 接口不存在：这版中心站还没有默认房间下发功能。
    NotFound,
}

/// 默认房间接口的失败原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomsError {
    /// 给用户看的一句话。
    pub message: String,
    /// 节点令牌被拒绝（401 / 403）。这与「接口暂时出错」不同：用户必须动手处理。
    pub rejected: bool,
}

impl RoomsError {
    fn new(message: impl Into<String>, rejected: bool) -> Self {
        Self {
            message: message.into(),
            rejected,
        }
    }

    fn transport(error: reqwest::Error) -> Self {
        Self::new(describe_error(error), false)
    }
}

impl std::fmt::Display for RoomsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RoomsError {}

/// 连通性测试结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubTestResult {
    /// 连接是否可用：中心站可达，且节点令牌（如果配了）没有被拒绝。
    pub ok: bool,
    pub message: String,
    /// `/health` 的往返耗时。连不上时是等到失败为止的时间。
    pub latency_ms: u64,
    /// `/health` 是否有响应。
    pub reachable: bool,
    /// 中心站下发的默认房间数；没有探测或接口不可用时为 `None`。
    pub default_rooms: Option<usize>,
}

/// 请求中心站受保护接口的客户端。
#[derive(Clone)]
pub struct HubClient {
    endpoint: HubEndpoint,
    token: Option<Secret>,
    client: Client,
}

impl HubClient {
    pub fn new(endpoint: HubEndpoint, token: Option<Secret>) -> Result<Self> {
        Ok(Self {
            client: endpoint.client()?,
            endpoint,
            token: token.filter(Secret::is_set),
        })
    }

    /// 按运行时设置建客户端。没配端点返回 `Ok(None)`。
    pub fn from_settings(settings: &RuntimeSettings) -> Result<Option<Self>> {
        match HubEndpoint::from_settings(settings)? {
            Some(endpoint) => Ok(Some(Self::new(
                endpoint,
                Some(settings.node_token.clone()),
            )?)),
            None => Ok(None),
        }
    }

    pub fn endpoint(&self) -> &HubEndpoint {
        &self.endpoint
    }

    pub fn token_configured(&self) -> bool {
        self.token.is_some()
    }

    fn bearer(&self) -> &str {
        self.token.as_ref().and_then(Secret::expose).unwrap_or("")
    }

    /// 请求默认房间接口，区分「拿到了清单」与「接口不存在」。
    ///
    /// 调用方需要向用户解释同步结果时用它：404 是「中心站还没有这个功能」，
    /// 和「中心站下发了 0 个房间」不是一回事。
    async fn request_default_rooms(&self) -> std::result::Result<RoomsResponse, RoomsError> {
        let response = self
            .client
            .get(self.endpoint.rooms_url())
            .bearer_auth(self.bearer())
            .send()
            .await
            .map_err(RoomsError::transport)?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(RoomsResponse::NotFound),
            status if status.is_success() => {}
            status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
                return Err(RoomsError::new(
                    format!("节点令牌被中心站拒绝（HTTP {status}），请检查或重新签发 node_token"),
                    true,
                ));
            }
            status => {
                return Err(RoomsError::new(
                    format!("中心站默认房间接口返回 HTTP {status}"),
                    false,
                ));
            }
        }
        let body = response.bytes().await.map_err(RoomsError::transport)?;
        parse_default_rooms(&body)
            .map(RoomsResponse::Rooms)
            .map_err(|error| RoomsError::new(format!("{error:#}"), false))
    }

    /// 拉取中心站下发的默认房间。
    ///
    /// 接口不存在（404）时返回空表而不是报错：老版本中心站没有这个接口，
    /// 节点照常上传，只是没有默认房间可用。
    pub async fn fetch_default_rooms(&self) -> Result<Vec<HubDefaultRoom>> {
        match self.fetch_default_rooms_response().await {
            Ok(RoomsResponse::Rooms(rooms)) => Ok(rooms),
            Ok(RoomsResponse::NotFound) => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    /// 请求默认房间接口，并保留「接口不存在」这一结果。
    ///
    /// [`Self::fetch_default_rooms`] 把 404 折叠成空表；需要向用户解释同步结果时
    /// 用这个版本：404 是「中心站还没有这个功能」，和「下发了 0 个房间」不是一回事。
    pub async fn fetch_default_rooms_response(
        &self,
    ) -> std::result::Result<RoomsResponse, RoomsError> {
        self.request_default_rooms().await
    }

    /// 测试与中心站的连接。
    ///
    /// 先打 `GET /health` 量延迟、确认可达；可达且配了令牌时再探一下默认房间
    /// 接口，顺便验证令牌是否被接受。404 视为健康——那只是中心站还没上线
    /// 这个接口。
    pub async fn test_connection(&self) -> HubTestResult {
        let started = Instant::now();
        let health = self.client.get(self.endpoint.health_url()).send().await;
        let latency_ms = elapsed_ms(started);
        let health = match health {
            Ok(response) => response,
            Err(error) => {
                return HubTestResult::failure(
                    format!("无法连接中心站：{}", describe_error(error)),
                    latency_ms,
                );
            }
        };
        let status = health.status();
        if !status.is_success() {
            return HubTestResult::reachable_failure(
                format!("中心站 /health 返回 HTTP {status}"),
                latency_ms,
            );
        }
        if !self.token_configured() {
            return HubTestResult::success(
                "已连接中心站；尚未配置节点令牌，上传与默认房间同步不可用".to_string(),
                latency_ms,
                None,
            );
        }
        match self.request_default_rooms().await {
            Ok(RoomsResponse::Rooms(rooms)) => HubTestResult::success(
                format!("已连接中心站，中心站下发 {} 个默认房间", rooms.len()),
                latency_ms,
                Some(rooms.len()),
            ),
            Ok(RoomsResponse::NotFound) => HubTestResult::success(
                "已连接中心站（服务端暂未提供默认房间下发接口）".to_string(),
                latency_ms,
                Some(0),
            ),
            Err(error) if error.rejected => HubTestResult::reachable_failure(
                format!("已连接中心站，但{}", error.message),
                latency_ms,
            ),
            Err(error) => HubTestResult::success(
                format!("已连接中心站，但默认房间接口不可用：{}", error.message),
                latency_ms,
                None,
            ),
        }
    }
}

impl HubTestResult {
    fn success(message: String, latency_ms: u64, default_rooms: Option<usize>) -> Self {
        Self {
            ok: true,
            message,
            latency_ms,
            reachable: true,
            default_rooms,
        }
    }

    /// 中心站有响应，但不能正常使用（健康检查失败、令牌被拒）。
    fn reachable_failure(message: String, latency_ms: u64) -> Self {
        Self {
            ok: false,
            message,
            latency_ms,
            reachable: true,
            default_rooms: None,
        }
    }

    /// 根本连不上。
    fn failure(message: String, latency_ms: u64) -> Self {
        Self {
            ok: false,
            message,
            latency_ms,
            reachable: false,
            default_rooms: None,
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// 把 reqwest 的错误变成一句人话，并且不带 URL。
///
/// reqwest 的 `Display` 只给最外层一句 `error sending request`，真正的原因
/// （DNS 解析失败、连接被拒……）在 source 链上，这里把它拼出来。
fn describe_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        return "连接超时".to_string();
    }
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    // 链不会很长；设个上限只是防御。
    for _ in 0..4 {
        let Some(cause) = source else { break };
        let text = cause.to_string();
        if !text.is_empty() && !message.contains(&text) {
            message = format!("{message}：{text}");
        }
        source = cause.source();
    }
    message
}

/// 解析默认房间接口的应答。
///
/// 接受几种常见写法，避免中心站与节点因为字段细节对不上而同步失败：
///
/// - `{"rooms": [{"room_id": 527206, "remark": "…", "enabled": true}]}`
/// - `{"rooms": [527206, "123"]}`
/// - 直接一个数组 `[{…}]`
///
/// 房间号为 0、缺房间号或格式不对的条目直接跳过：一条坏数据不该让整批
/// 默认房间同步失败。
pub fn parse_default_rooms(body: &[u8]) -> Result<Vec<HubDefaultRoom>> {
    let value: Value = serde_json::from_slice(body).context("默认房间接口返回的不是合法 JSON")?;
    let items: &[Value] = match &value {
        Value::Array(items) => items,
        Value::Object(fields) => match fields.get("rooms") {
            Some(Value::Array(items)) => items,
            _ => bail!("默认房间接口应答缺少 rooms 数组"),
        },
        _ => bail!("默认房间接口应答格式不正确"),
    };
    Ok(items.iter().filter_map(parse_default_room).collect())
}

fn parse_default_room(item: &Value) -> Option<HubDefaultRoom> {
    const REMARK_KEYS: [&str; 3] = ["remark", "note", "title"];
    let (room_id, remark, enabled) = match item {
        Value::Number(number) => (number.as_u64().and_then(room_number)?, None, true),
        Value::String(text) => (text.trim().parse().ok().and_then(room_number)?, None, true),
        Value::Object(fields) => {
            let id = fields.get("room_id").or_else(|| fields.get("roomId"));
            let room_id = match id {
                Some(Value::Number(number)) => room_number(number.as_u64()?)?,
                Some(Value::String(text)) => room_number(text.trim().parse().ok()?)?,
                _ => return None,
            };
            let remark = REMARK_KEYS.iter().find_map(|key| {
                fields
                    .get(*key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|remark| !remark.is_empty())
                    .map(str::to_string)
            });
            let enabled = match fields.get("enabled") {
                Some(Value::Bool(value)) => *value,
                Some(Value::Number(number)) => number.as_i64() != Some(0),
                _ => true,
            };
            (room_id, remark, enabled)
        }
        _ => return None,
    };
    Some(HubDefaultRoom {
        room_id,
        remark,
        enabled,
    })
}

fn room_number(value: u64) -> Option<u64> {
    (value > 0).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::{IntoResponse, Response};

    fn room(id: u64) -> HubDefaultRoom {
        HubDefaultRoom {
            room_id: id,
            remark: None,
            enabled: true,
        }
    }

    #[test]
    fn server_urls_follow_the_same_rules_as_capture() {
        let https = parse_server_url("https://liveloom.example.com").unwrap();
        assert_eq!(https.as_str(), "https://liveloom.example.com/");
        // 回环地址允许 HTTP。
        assert_eq!(
            parse_server_url("http://127.0.0.1:8080").unwrap().as_str(),
            "http://127.0.0.1:8080/"
        );
        assert!(parse_server_url("http://localhost:8080").is_ok());
        assert!(parse_server_url("http://[::1]:8080").is_ok());
        // 明文 HTTP 只许回环：节点令牌不能明文过网。
        assert!(parse_server_url("http://liveloom.example.com").is_err());
        // 基地址里不该出现的东西。
        assert!(parse_server_url("https://user:pass@liveloom.example.com").is_err());
        assert!(parse_server_url("https://liveloom.example.com?token=lln_x").is_err());
        assert!(parse_server_url("https://liveloom.example.com#x").is_err());
        assert!(parse_server_url("not a url").is_err());
    }

    #[test]
    fn urls_keep_the_base_path_of_reverse_proxies() {
        let endpoint = HubEndpoint::server("https://example.com/liveloom/").unwrap();
        assert_eq!(
            endpoint.batches_url().as_str(),
            "https://example.com/liveloom/api/v1/batches"
        );
        assert_eq!(
            endpoint.rooms_url().as_str(),
            "https://example.com/liveloom/api/v1/node/rooms"
        );
        assert_eq!(
            endpoint.health_url().as_str(),
            "https://example.com/liveloom/health"
        );
        assert_eq!(endpoint.mode(), "server");
        assert_eq!(endpoint.describe(), "https://example.com/liveloom");
        // 末尾有没有斜杠是同一个地址。
        let bare = HubEndpoint::server("https://example.com/liveloom").unwrap();
        assert_eq!(bare, endpoint);
    }

    /// Stage 2 的两类产物各有各的接口，和弹幕批次一样挂在基地址下。
    #[test]
    fn stage2_upload_urls_keep_the_base_path_of_reverse_proxies() {
        let endpoint = HubEndpoint::server("https://example.com/liveloom/").unwrap();
        assert_eq!(
            endpoint.subtitles_url().as_str(),
            "https://example.com/liveloom/api/v1/subtitles"
        );
        assert_eq!(
            endpoint.analyses_url().as_str(),
            "https://example.com/liveloom/api/v1/analyses"
        );
        // 根地址下部署：路径同样带前导斜杠。
        let root = HubEndpoint::server("http://127.0.0.1:9000").unwrap();
        assert_eq!(
            root.subtitles_url().as_str(),
            "http://127.0.0.1:9000/api/v1/subtitles"
        );
        assert_eq!(
            root.analyses_url().as_str(),
            "http://127.0.0.1:9000/api/v1/analyses"
        );
    }

    #[test]
    fn endpoint_comes_from_settings_with_server_taking_precedence() {
        let mut settings = RuntimeSettings::default();
        assert_eq!(HubEndpoint::from_settings(&settings).unwrap(), None);
        // 空白串等于没填。
        settings.server_url = Some("  ".into());
        assert_eq!(HubEndpoint::from_settings(&settings).unwrap(), None);

        settings.server_url = Some("http://127.0.0.1:9000".into());
        settings.socket_path = Some("/run/liveloom/ingest.sock".into());
        let endpoint = HubEndpoint::from_settings(&settings).unwrap().unwrap();
        assert_eq!(endpoint.mode(), "server");
        // 只有 socket：Unix 上得到 socket 端点；其它平台不支持。
        settings.server_url = None;
        let socket = HubEndpoint::from_settings(&settings);
        if cfg!(unix) {
            assert_eq!(socket.unwrap().unwrap().mode(), "socket");
        } else {
            assert!(socket.is_err());
        }
        // 不合法的地址不会被静默忽略。
        settings.server_url = Some("http://example.com".into());
        assert!(HubEndpoint::from_settings(&settings).is_err());
    }

    #[test]
    fn default_rooms_are_parsed_from_objects_numbers_and_strings() {
        let rooms = parse_default_rooms(
            r#"{"rooms": [{"room_id": 527206, "remark": "七塔", "enabled": true},
                           {"roomId": "123", "title": "标题", "enabled": false}]}"#
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            rooms,
            vec![
                HubDefaultRoom {
                    room_id: 527206,
                    remark: Some("七塔".to_string()),
                    enabled: true
                },
                HubDefaultRoom {
                    room_id: 123,
                    remark: Some("标题".to_string()),
                    enabled: false
                },
            ]
        );

        // 纯数字数组，数字或字符串都行。
        assert_eq!(
            parse_default_rooms(br#"{"rooms": [527206, "123"]}"#).unwrap(),
            vec![room(527206), room(123)]
        );
        // 直接一个数组。
        assert_eq!(
            parse_default_rooms(b"[1, 2]").unwrap(),
            vec![room(1), room(2)]
        );
        // 空表。
        assert!(parse_default_rooms(br#"{"rooms": []}"#).unwrap().is_empty());
    }

    #[test]
    fn bad_default_room_entries_are_skipped() {
        let rooms = parse_default_rooms(
            br#"{"rooms": [0, "abc", 7, null, {"enabled": true}, {"room_id": 0}, {"room_id": 9}]}"#,
        )
        .unwrap();
        assert_eq!(rooms, vec![room(7), room(9)]);
        assert!(parse_default_rooms(b"not json").is_err());
        assert!(parse_default_rooms(br#"{"nope": []}"#).is_err());
        assert!(parse_default_rooms(br#"{"rooms": 5}"#).is_err());
        assert!(parse_default_rooms(b"7").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_endpoints_require_absolute_paths() {
        assert!(HubEndpoint::unix_socket("/run/liveloom/ingest.sock").is_ok());
        assert!(HubEndpoint::unix_socket("relative.sock").is_err());
        let endpoint = HubEndpoint::unix_socket("/run/liveloom/ingest.sock").unwrap();
        assert_eq!(endpoint.mode(), "socket");
        assert_eq!(endpoint.describe(), "unix:/run/liveloom/ingest.sock");
        assert_eq!(
            endpoint.batches_url().as_str(),
            "http://localhost/api/v1/batches"
        );
        assert_eq!(endpoint.health_url().as_str(), "http://localhost/health");
    }

    /// 本机回环地址上起一个假的中心站，把整条请求链路走一遍。
    ///
    /// 响应类型由闭包给出，方便逐个覆盖 200 / 404 / 401。
    async fn with_hub<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(axum::http::Uri) -> Response + Send + Sync + 'static,
    {
        // axum 的 handler 必须可克隆：把闭包放进 Arc。
        let handler = std::sync::Arc::new(handler);
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let response = handler(uri);
            async move { response }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                panic!("mock hub failed: {error}");
            }
        });
        (base, server)
    }

    fn settings(base: &str, token: Option<&str>) -> RuntimeSettings {
        RuntimeSettings {
            server_url: Some(base.to_string()),
            node_token: Secret::new(token.map(str::to_string)),
            ..RuntimeSettings::default()
        }
    }

    fn ok_json(value: Value) -> Response {
        axum::Json(value).into_response()
    }

    #[tokio::test]
    async fn hub_client_talks_to_a_local_hub() {
        let (base, server) = with_hub(|uri: axum::http::Uri| match uri.path() {
            "/health" => StatusCode::OK.into_response(),
            "/api/v1/node/rooms" => ok_json(serde_json::json!({
                "rooms": [{"room_id": 527206, "remark": "七塔"}, {"room_id": 1, "enabled": false}]
            })),
            _ => StatusCode::NOT_FOUND.into_response(),
        })
        .await;

        let client = HubClient::from_settings(&settings(&base, Some("lln_token_for_test")))
            .unwrap()
            .unwrap();
        assert!(client.token_configured());
        let result = client.test_connection().await;
        assert!(result.ok, "{}", result.message);
        assert!(result.reachable);
        assert!(
            result.message.contains("2 个默认房间"),
            "{}",
            result.message
        );
        assert_eq!(result.default_rooms, Some(2));
        let rooms = client.fetch_default_rooms().await.unwrap();
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].room_id, 527206);
        assert!(!rooms[1].enabled);
        server.abort();
    }

    /// 老版本中心站没有默认房间接口：404 是健康的，房间表为空。
    #[tokio::test]
    async fn missing_rooms_endpoint_is_reported_as_healthy() {
        let (base, server) = with_hub(|uri: axum::http::Uri| match uri.path() {
            "/health" => StatusCode::OK.into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        })
        .await;
        let client = HubClient::from_settings(&settings(&base, Some("lln_token_for_test")))
            .unwrap()
            .unwrap();
        let result = client.test_connection().await;
        assert!(result.ok, "{}", result.message);
        assert_eq!(
            result.message,
            "已连接中心站（服务端暂未提供默认房间下发接口）"
        );
        assert!(client.fetch_default_rooms().await.unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn rejected_tokens_are_surfaced_as_a_failure() {
        let (base, server) = with_hub(|uri: axum::http::Uri| match uri.path() {
            "/health" => StatusCode::OK.into_response(),
            _ => StatusCode::UNAUTHORIZED.into_response(),
        })
        .await;
        let client = HubClient::from_settings(&settings(&base, Some("lln_wrong")))
            .unwrap()
            .unwrap();
        let result = client.test_connection().await;
        assert!(!result.ok);
        assert!(result.reachable);
        assert!(
            result.message.contains("节点令牌被中心站拒绝"),
            "{}",
            result.message
        );
        assert!(client.fetch_default_rooms().await.is_err());
        server.abort();
    }

    /// 没配令牌：连得上就算通过，但要在提示里说明令牌没配。
    #[tokio::test]
    async fn missing_token_is_reported_without_probing_protected_routes() {
        let (base, server) = with_hub(|uri: axum::http::Uri| {
            match uri.path() {
                "/health" => StatusCode::OK.into_response(),
                // 没有令牌时不应去碰受保护接口；碰了就让它失败。
                _ => StatusCode::UNAUTHORIZED.into_response(),
            }
        })
        .await;
        let client = HubClient::from_settings(&settings(&base, None))
            .unwrap()
            .unwrap();
        assert!(!client.token_configured());
        let result = client.test_connection().await;
        assert!(result.ok, "{}", result.message);
        assert!(
            result.message.contains("尚未配置节点令牌"),
            "{}",
            result.message
        );
        assert_eq!(result.default_rooms, None);
        server.abort();
    }

    /// 连不上时给出明确原因，而不是一句 `error sending request`。
    #[tokio::test]
    async fn unreachable_hubs_are_reported_clearly() {
        // 先占一个端口再放开，拿到一个确定没有服务在听的回环地址。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let client = HubClient::from_settings(&settings(&base, Some("lln_x")))
            .unwrap()
            .unwrap();
        let result = client.test_connection().await;
        assert!(!result.ok);
        assert!(!result.reachable);
        assert!(
            result.message.starts_with("无法连接中心站"),
            "{}",
            result.message
        );
        // 错误里不能出现完整 URL 之外的内部细节，也不该只有一句笼统的话。
        assert!(result.latency_ms < 5_000, "{:?}", result);
    }
}
