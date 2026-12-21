//! Web 控制台的接口测试。
//!
//! 每个测试起一个真实监听（回环地址、随机端口）的控制台和一个假中心站，
//! 再用普通的 HTTP 客户端把前端会发的请求走一遍：不需要浏览器，也不碰外网。
//! 真正要联网的接口（扫码、校验 Cookie）只测它们联网之前的输入校验。

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use danmaku_kit::time::TimedEvent;
use liveloom_recorder::{
    capture::Room,
    runtime::{RecorderRuntime, RuntimeOptions},
    store::{Item, SharedStore},
    web::{router, AppState},
};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

/// 测试里用的节点令牌。打码结果是 `ltn_****7788`。
const TEST_TOKEN: &str = "ltn_test_token_7788";
/// 会话 Cookie 的名字。
const COOKIE_NAME: &str = "ll_console_session";

// ---------------------------------------------------------------------------
// 小工具：测试服务、假中心站、控制台、HTTP 客户端
// ---------------------------------------------------------------------------

/// 监听在回环地址随机端口上的服务；`Drop` 时停掉。
struct TestServer {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl TestServer {
    async fn start(service: Router) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, service).await {
                eprintln!("test server stopped: {error}");
            }
        });
        Self { address, task }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 假中心站 `/api/v1/node/rooms` 的几种表现。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RoomsMode {
    /// 正常下发三个默认房间。
    Rooms,
    /// 老版本中心站：没有这个接口。
    #[default]
    Missing,
    /// 节点令牌被拒。
    Rejected,
}

/// 假中心站记住的东西，供测试断言。
#[derive(Default)]
struct HubState {
    rooms_mode: Mutex<RoomsMode>,
    /// 每个受保护请求带来的 `Authorization` 头。
    tokens: Mutex<Vec<String>>,
    /// 收到的上传批次：`(Authorization, 正文)`。
    batches: Mutex<Vec<(String, String)>>,
}

fn hub_router(state: Arc<HubState>) -> Router {
    Router::new()
        .route("/health", get(hub_health))
        .route("/api/v1/recorder/me", get(hub_device))
        .route("/api/v1/node/rooms", get(hub_rooms))
        .route("/api/v1/batches", post(hub_batches))
        .with_state(state)
}

async fn hub_health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn hub_device(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    state.tokens.lock().unwrap().push(authorization(&headers));
    if matches!(*state.rooms_mode.lock().unwrap(), RoomsMode::Rejected) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({
        "id": "7e1409cc-bfa3-45d9-879a-830b15419aa1", "name": "台式机",
        "created_at_ms": 1800000000000_i64, "account": {"username": "helper", "role": "contributor"},
        "batches": 123, "subtitle_batches": 45, "analysis_reports": 6,
        "token": TEST_TOKEN
    })).into_response()
}

async fn hub_rooms(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    state.tokens.lock().unwrap().push(authorization(&headers));
    match *state.rooms_mode.lock().unwrap() {
        RoomsMode::Rooms => Json(json!({ "rooms": [
            { "room_id": 101, "remark": "默认一", "enabled": true },
            { "room_id": 102, "enabled": false },
            { "room_id": 103 }
        ] }))
        .into_response(),
        RoomsMode::Missing => {
            (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response()
        }
        RoomsMode::Rejected => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "bad token" })),
        )
            .into_response(),
    }
}

async fn hub_batches(
    State(state): State<Arc<HubState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    state
        .batches
        .lock()
        .unwrap()
        .push((authorization(&headers), body));
    Json(json!({ "accepted": true })).into_response()
}

fn authorization(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// 一个跑起来的控制台：真实运行时 + 真实 HTTP 服务。
struct Console {
    runtime: Arc<RecorderRuntime>,
    server: TestServer,
    http: reqwest::Client,
    password: Option<String>,
    /// 状态目录放最后释放：数据库连接都关了以后再删文件。
    dir: tempfile::TempDir,
}

impl Console {
    /// `password` 为 `None` 表示控制台不设密码；`hub` 给了就把运行时指向它。
    async fn start(password: Option<&str>, hub: Option<&TestServer>) -> Self {
        Self::start_with_update_api(password, hub, None).await
    }

    async fn start_with_update_api(
        password: Option<&str>,
        hub: Option<&TestServer>,
        update_api_base: Option<&str>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let options = RuntimeOptions {
            server_url: hub.map(TestServer::url),
            node_token: hub.map(|_| TEST_TOKEN.to_string()),
            update_api_base: update_api_base.map(str::to_string),
            ..RuntimeOptions::default()
        };
        let runtime = RecorderRuntime::start(dir.path(), options)
            .await
            .expect("runtime should start");
        let state = Arc::new(AppState::new(runtime.clone(), password.map(str::to_string)));
        let server = TestServer::start(router(state)).await;
        let http = reqwest::Client::builder()
            // 本机回环地址不走系统代理，断网环境下也能跑。
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap();
        Self {
            runtime,
            server,
            http,
            password: password.map(str::to_string),
            dir,
        }
    }

    /// 没带任何凭据的客户端。
    fn anonymous(&self) -> Client {
        Client {
            http: self.http.clone(),
            base: self.server.url(),
            cookie: None,
            bearer: None,
        }
    }

    /// 用密码登录成功后的客户端（带会话 Cookie）。
    async fn logged_in(&self) -> Client {
        let mut client = self.anonymous();
        let reply = client
            .post_json("/api/v1/auth/login", json!({ "password": self.password }))
            .await;
        assert_eq!(reply.status, StatusCode::OK, "body: {}", reply.text);
        client.cookie = session_cookie(&reply);
        assert!(client.cookie.is_some(), "login must set a session cookie");
        client
    }

    /// 停掉控制台并清理状态目录。
    async fn close(self) {
        let Self {
            runtime,
            server,
            http,
            password: _,
            dir,
        } = self;
        drop(server);
        runtime.shutdown();
        drop(runtime);
        // 被中止的后台任务要到下一轮调度才真正放下数据库连接。
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        drop(http);
        let _ = dir.close();
    }
}

/// 发请求的小工具：记住控制台地址，可选地带上会话 Cookie 或 Bearer。
struct Client {
    http: reqwest::Client,
    base: String,
    cookie: Option<String>,
    bearer: Option<String>,
}

impl Client {
    fn with_bearer(mut self, token: &str) -> Self {
        self.bearer = Some(token.to_string());
        self
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        if let Some(cookie) = &self.cookie {
            request = request.header(header::COOKIE, cookie);
        }
        if let Some(bearer) = &self.bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        request
    }

    async fn send(&self, method: reqwest::Method, path: &str) -> Reply {
        self.raw(method, path, None).await
    }

    async fn send_json(&self, method: reqwest::Method, path: &str, body: Value) -> Reply {
        self.raw(method, path, Some(body.to_string())).await
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(reqwest::Method::GET, path).await
    }

    async fn post(&self, path: &str) -> Reply {
        self.send(reqwest::Method::POST, path).await
    }

    async fn post_json(&self, path: &str, body: Value) -> Reply {
        self.send_json(reqwest::Method::POST, path, body).await
    }

    async fn put_json(&self, path: &str, body: Value) -> Reply {
        self.send_json(reqwest::Method::PUT, path, body).await
    }

    async fn patch_json(&self, path: &str, body: Value) -> Reply {
        self.send_json(reqwest::Method::PATCH, path, body).await
    }

    async fn delete(&self, path: &str) -> Reply {
        self.send(reqwest::Method::DELETE, path).await
    }

    async fn raw(&self, method: reqwest::Method, path: &str, body: Option<String>) -> Reply {
        let mut request = self.request(method, path);
        if let Some(body) = body {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        let response = request.send().await.expect("console answers");
        let status = response.status();
        let headers = response.headers().clone();
        let text = response.text().await.expect("response body");
        let body = serde_json::from_str(&text).ok();
        Reply {
            status,
            headers,
            text,
            body,
        }
    }
}

/// 一次响应。
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    body: Option<Value>,
}

impl Reply {
    /// 断言状态码，返回 JSON 正文。
    fn expect(self, status: StatusCode) -> Value {
        assert_eq!(self.status, status, "body: {}", self.text);
        self.body
            .unwrap_or_else(|| panic!("expected JSON, got {:?}", self.text))
    }

    fn ok(self) -> Value {
        self.expect(StatusCode::OK)
    }

    /// 断言是 `{"error": "…"}` 形式的错误响应，返回错误文案。
    fn error(self, status: StatusCode) -> String {
        let body = self.expect(status);
        body["error"]
            .as_str()
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| panic!("expected an error message, got {body}"))
            .to_string()
    }
}

/// 从登录响应里取出要回传的 `name=value`。
fn session_cookie(reply: &Reply) -> Option<String> {
    let set_cookie = reply.headers.get(header::SET_COOKIE)?.to_str().ok()?;
    let pair = set_cookie.split(';').next()?.trim();
    pair.starts_with(&format!("{COOKIE_NAME}="))
        .then(|| pair.to_string())
}

/// 房间号 → 房间 JSON。
fn rooms_by_id(listing: Value) -> BTreeMap<u64, Value> {
    listing["rooms"]
        .as_array()
        .expect("rooms array")
        .iter()
        .map(|room| (room["room_id"].as_u64().unwrap(), room.clone()))
        .collect()
}

/// 当前的房间号列表（升序）。
async fn room_ids(client: &Client) -> Vec<u64> {
    let mut ids: Vec<u64> = rooms_by_id(client.get("/api/v1/rooms").await.ok())
        .into_keys()
        .collect();
    ids.sort_unstable();
    ids
}

/// 等到条件成立；超过时限就带着说明失败。
async fn wait_for<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !condition().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn room() -> Room {
    Room {
        room_id: "1001".into(),
        streamer_uid: "42".into(),
        streamer_name: "主播".into(),
        title: "标题".into(),
        live_start_ms: Some(1_800_000_000_000),
        cover_url: None,
        avatar_url: None,
        guild: None,
    }
}

fn event(dmid: u64, text: &str) -> Item {
    let command = json!({
        "cmd": "DANMU_MSG",
        "info": [
            [0, 1, 25, 16777215, 1_800_000_000_123i64, dmid, 0, "", 0, 0, 0, "", 0, {}, {}],
            text,
            [42, "观众"]
        ]
    });
    let event = danmaku_kit::protocol::parse_danmaku_events(&command, 1001)
        .into_iter()
        .next()
        .expect("danmaku event");
    Item::Event(TimedEvent::server(event))
}

// ---------------------------------------------------------------------------
// 接口
// ---------------------------------------------------------------------------

/// 健康检查与静态页面不需要登录；不存在的接口返回 JSON 的 404。
#[tokio::test]
async fn health_and_static_pages_are_served() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let health = client.get("/api/v1/health").await.ok();
    assert_eq!(health["ok"], true);
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert!(health["ffmpeg_available"].is_boolean());

    // 前端是单页应用：入口页与前端路由都返回 HTML，不需要登录。
    let index = client.get("/").await;
    assert_eq!(index.status, StatusCode::OK);
    assert!(index
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/html")));
    let route = client.get("/settings").await;
    assert_eq!(route.status, StatusCode::OK);
    assert_eq!(route.text, index.text);

    // `/api/` 下没匹配上的路径是 JSON 404，不是 HTML。
    let error = client.get("/api/v1/does-not-exist").await;
    assert_eq!(error.status, StatusCode::NOT_FOUND);
    assert!(error.body.is_some(), "body: {}", error.text);
    console.close().await;
}

/// 没设密码：所有接口直接可用，登录接口只是走个形式。
#[tokio::test]
async fn without_a_password_nothing_requires_login() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let auth = client.get("/api/v1/auth/status").await.ok();
    assert_eq!(auth["auth_required"], false);
    assert_eq!(auth["authenticated"], true);
    assert_eq!(
        client.post_json("/api/v1/auth/login", json!({})).await.ok()["ok"],
        true
    );

    let status = client.get("/api/v1/status").await.ok();
    assert_eq!(status["running"], true);
    assert!(status["pid"].is_u64());
    assert!(status["uptime_secs"].is_u64());
    assert!(status["state_dir"]
        .as_str()
        .is_some_and(|dir| !dir.is_empty()));
    assert!(status["ffmpeg_available"].is_boolean());
    assert_eq!(status["hub"]["mode"], "none");
    assert_eq!(status["hub"]["token_configured"], false);
    assert_eq!(status["accounts_summary"]["total"], 0);
    assert_eq!(status["rooms_summary"]["total"], 0);

    let accounts = client.get("/api/v1/accounts").await.ok();
    assert!(accounts["capacity"].is_u64());
    assert_eq!(accounts["accounts"], json!([]));
    assert_eq!(client.get("/api/v1/rooms").await.ok()["rooms"], json!([]));
    console.close().await;
}

/// 设了密码：接口要带会话 Cookie 或 Bearer 密码，静态页面照常开放。
#[tokio::test]
async fn with_a_password_the_api_requires_login() {
    let console = Console::start(Some("s3cret"), None).await;
    let anonymous = console.anonymous();

    let auth = anonymous.get("/api/v1/auth/status").await.ok();
    assert_eq!(auth["auth_required"], true);
    assert_eq!(auth["authenticated"], false);
    // 健康检查与登录状态是公开的。
    assert_eq!(anonymous.get("/api/v1/health").await.status, StatusCode::OK);
    // 其它接口一律 401，并且是统一的错误格式。
    for (method, path) in [
        (reqwest::Method::GET, "/api/v1/status"),
        (reqwest::Method::GET, "/api/v1/settings"),
        (reqwest::Method::GET, "/api/v1/accounts"),
        (reqwest::Method::GET, "/api/v1/rooms"),
        (reqwest::Method::GET, "/api/v1/logs"),
        (reqwest::Method::GET, "/api/v1/update"),
        (reqwest::Method::POST, "/api/v1/update/check"),
        (reqwest::Method::POST, "/api/v1/update/apply"),
        (reqwest::Method::POST, "/api/v1/rooms"),
        (reqwest::Method::POST, "/api/v1/hub/test"),
        (reqwest::Method::POST, "/api/v1/upload/flush"),
        (reqwest::Method::DELETE, "/api/v1/accounts/1"),
        (reqwest::Method::GET, "/api/v1/does-not-exist"),
    ] {
        anonymous
            .send(method, path)
            .await
            .error(StatusCode::UNAUTHORIZED);
    }
    // 静态页面不需要登录。
    assert_eq!(anonymous.get("/").await.status, StatusCode::OK);

    // 密码错误、缺字段、不是 JSON 都进不来。
    let wrong = anonymous
        .post_json("/api/v1/auth/login", json!({ "password": "wrong" }))
        .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        anonymous
            .post_json("/api/v1/auth/login", json!({}))
            .await
            .error(StatusCode::BAD_REQUEST),
        "缺少 password 字段"
    );
    anonymous
        .raw(
            reqwest::Method::POST,
            "/api/v1/auth/login",
            Some("not json".into()),
        )
        .await
        .error(StatusCode::BAD_REQUEST);

    // 登录成功：拿到 HttpOnly + SameSite=Strict 的会话 Cookie。
    let first_login = console
        .anonymous()
        .post_json("/api/v1/auth/login", json!({ "password": "s3cret" }))
        .await;
    let set_cookie = first_login
        .headers
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .expect("login sets a session cookie")
        .to_string();
    assert_eq!(first_login.ok()["ok"], true);
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    assert!(
        !set_cookie.contains("s3cret"),
        "the cookie must not carry the password"
    );
    let client = console.logged_in().await;
    assert_eq!(
        client.get("/api/v1/auth/status").await.ok()["authenticated"],
        true
    );
    assert_eq!(client.get("/api/v1/status").await.ok()["running"], true);
    // 已经登录了再登录一次：直接成功，不换会话。
    assert_eq!(
        client
            .post_json("/api/v1/auth/login", json!({ "password": "wrong" }))
            .await
            .ok()["ok"],
        true
    );
    // 登录后，不存在的接口是 JSON 的 404。
    let missing = client.get("/api/v1/does-not-exist").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(missing.body.is_some(), "body: {}", missing.text);

    // 脚本可以直接带 Bearer 密码。
    assert_eq!(
        console
            .anonymous()
            .with_bearer("s3cret")
            .get("/api/v1/accounts")
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        console
            .anonymous()
            .with_bearer("hunter2")
            .get("/api/v1/accounts")
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // 伪造的会话 Cookie 没用。
    let mut forged = console.anonymous();
    forged.cookie = Some(format!("{COOKIE_NAME}=forged"));
    assert_eq!(
        forged.get("/api/v1/accounts").await.status,
        StatusCode::UNAUTHORIZED
    );

    // 退出登录后会话失效。
    assert_eq!(client.post("/api/v1/auth/logout").await.ok()["ok"], true);
    assert_eq!(
        client.get("/api/v1/status").await.status,
        StatusCode::UNAUTHORIZED
    );
    console.close().await;
}

/// 设置接口只吐打码后的密钥；空值表示「保留原值」，不合法的值被拒绝且不落盘。
#[tokio::test]
async fn settings_mask_secrets_and_keep_them_when_left_empty() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let settings = client.get("/api/v1/settings").await.ok();
    let default_capacity = settings["account_capacity"].as_u64().unwrap();
    assert_eq!(settings["token_configured"], false);
    assert_eq!(settings["token_masked"], Value::Null);
    assert!(settings.get("node_token").is_none());
    assert!(settings["pipeline"]["audio_subtitle"]
        .get("api_key")
        .is_none());
    assert!(settings["pipeline"]["ai_analysis"].get("api_key").is_none());
    assert_eq!(
        settings["pipeline"]["audio_subtitle"]["api_key_configured"],
        false
    );

    let saved = client
        .put_json(
            "/api/v1/settings",
            json!({
                "server_url": "http://127.0.0.1:9/",
                "node_token": "lln_2f8a1c9e7b3d4451",
                "account_capacity": default_capacity + 2,
                "pipeline": {
                    "audio_subtitle": {
                        "enabled": true,
                        "base_url": "https://api.example.com/v1",
                        "api_key": "sk-live-1234567890abcdef",
                        "model": "gpt-4o-mini"
                    }
                }
            }),
        )
        .await
        .ok();
    assert_eq!(saved["server_url"], "http://127.0.0.1:9");
    assert_eq!(saved["token_configured"], true);
    assert_eq!(saved["token_masked"], "lln_****4451");
    assert_eq!(saved["account_capacity"], default_capacity + 2);
    assert_eq!(
        saved["pipeline"]["audio_subtitle"]["api_key_configured"],
        true
    );
    assert_eq!(saved["pipeline"]["audio_subtitle"]["model"], "gpt-4o-mini");
    assert_eq!(saved["pipeline"]["audio_subtitle"]["enabled"], true);

    // 明文密钥只朝一个方向流动（浏览器 → 数据库）：任何响应里都找不到它。
    let mut responses = saved.to_string();
    let again = client.get("/api/v1/settings").await.ok();
    assert_eq!(again, saved);
    responses.push_str(&again.to_string());
    responses.push_str(&client.get("/api/v1/status").await.ok().to_string());
    assert!(!responses.contains("2f8a1c9e7b3d4451"), "{responses}");
    assert!(!responses.contains("sk-live"), "{responses}");

    // 前端把打码值或空框原样回传：密钥保持不变。
    let kept = client
        .put_json(
            "/api/v1/settings",
            json!({
                "node_token": "",
                "pipeline": { "audio_subtitle": { "api_key": "   " } }
            }),
        )
        .await
        .ok();
    assert_eq!(kept["token_configured"], true);
    assert_eq!(kept["token_masked"], "lln_****4451");
    assert_eq!(
        kept["pipeline"]["audio_subtitle"]["api_key_configured"],
        true
    );
    assert_eq!(kept["account_capacity"], default_capacity + 2);

    // 不合法的值被拒绝并说明原因；已保存的设置原样保留。
    let error = client
        .put_json(
            "/api/v1/settings",
            json!({ "server_url": "http://hub.example.com" }),
        )
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(error.contains("HTTPS"), "{error}");
    let error = client
        .put_json("/api/v1/settings", json!({ "account_capacity": 0 }))
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(error.contains("至少"), "{error}");
    let error = client
        .put_json(
            "/api/v1/settings",
            json!({ "pipeline": { "audio_subtitle": { "chunk_secs": 0 } } }),
        )
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(error.contains("chunk_secs"), "{error}");
    client
        .raw(
            reqwest::Method::PUT,
            "/api/v1/settings",
            Some("{not json".into()),
        )
        .await
        .error(StatusCode::BAD_REQUEST);
    let settings = client.get("/api/v1/settings").await.ok();
    assert_eq!(settings, kept);

    // 明确要清除才清除。
    let cleared = client
        .put_json(
            "/api/v1/settings",
            json!({
                "clear_node_token": true,
                "pipeline": { "audio_subtitle": { "clear_api_key": true } }
            }),
        )
        .await
        .ok();
    assert_eq!(cleared["token_configured"], false);
    assert_eq!(cleared["token_masked"], Value::Null);
    assert_eq!(
        cleared["pipeline"]["audio_subtitle"]["api_key_configured"],
        false
    );
    assert_eq!(cleared["server_url"], "http://127.0.0.1:9");
    console.close().await;
}

/// 房间的增删改查：链接与房间号都能加，能启停，能单独开关转写 / 分析。
#[tokio::test]
async fn rooms_can_be_added_toggled_and_removed() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let added = client
        .post_json(
            "/api/v1/rooms",
            json!({ "room": "https://live.bilibili.com/527206?share_source=copy", "remark": "测试" }),
        )
        .await
        .expect(StatusCode::CREATED);
    let added = added["room"].clone();
    assert_eq!(added["room_id"], 527206);
    assert_eq!(added["source"], "local");
    assert_eq!(added["enabled"], true);
    assert_eq!(added["remark"], "测试");
    // 没有账号可分配：先在等待队列里。
    assert_eq!(added["phase"], "waiting_slot");
    assert_eq!(added["assigned_uid"], Value::Null);
    assert_eq!(
        client
            .post_json("/api/v1/rooms", json!({ "room": "2233" }))
            .await
            .expect(StatusCode::CREATED)["room"]["room_id"],
        2233
    );

    // 缺字段、空值、乱填、重复都是明确的错误。
    assert_eq!(
        client
            .post_json("/api/v1/rooms", json!({}))
            .await
            .error(StatusCode::BAD_REQUEST),
        "缺少 room 字段"
    );
    assert_eq!(
        client
            .post_json("/api/v1/rooms", json!({ "room": "" }))
            .await
            .error(StatusCode::BAD_REQUEST),
        "房间不能为空"
    );
    let error = client
        .post_json("/api/v1/rooms", json!({ "room": "https://example.com/1" }))
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(error.contains("无法识别的房间链接"), "{error}");
    let error = client
        .post_json("/api/v1/rooms", json!({ "room": "527206" }))
        .await
        .error(StatusCode::CONFLICT);
    assert!(error.contains("已在列表中"), "{error}");

    let rooms = rooms_by_id(client.get("/api/v1/rooms").await.ok());
    assert_eq!(
        rooms.keys().copied().collect::<Vec<_>>(),
        vec![2233, 527206]
    );

    // 停用、改备注、单独打开转写。
    let updated = client
        .patch_json(
            "/api/v1/rooms/2233",
            json!({ "enabled": false, "remark": "夜班", "audio_subtitle_enabled": true }),
        )
        .await
        .ok();
    let updated = updated["room"].clone();
    assert_eq!(updated["room_id"], 2233);
    assert_eq!(updated["enabled"], false);
    assert_eq!(updated["phase"], "paused");
    assert_eq!(updated["remark"], "夜班");
    assert_eq!(updated["audio_subtitle_enabled"], true);
    assert_eq!(updated["ai_analysis_enabled"], Value::Null);
    // `null` 表示跟回全局开关；省略的字段不动。
    let updated = client
        .patch_json(
            "/api/v1/rooms/2233",
            json!({ "audio_subtitle_enabled": null }),
        )
        .await
        .ok();
    let updated = updated["room"].clone();
    assert_eq!(updated["audio_subtitle_enabled"], Value::Null);
    assert_eq!(updated["remark"], "夜班");
    assert!(client
        .patch_json("/api/v1/rooms/999999", json!({}))
        .await
        .error(StatusCode::NOT_FOUND)
        .contains("不存在"));

    let status = client.get("/api/v1/status").await.ok();
    assert_eq!(status["rooms_summary"]["total"], 2);
    assert_eq!(status["rooms_summary"]["enabled"], 1);
    assert_eq!(status["rooms_summary"]["paused"], 1);
    assert_eq!(status["rooms_summary"]["waiting_slot"], 1);

    // 启用回来，再删除。
    let updated = client
        .patch_json("/api/v1/rooms/2233", json!({ "enabled": true }))
        .await
        .ok();
    assert_eq!(updated["room"]["enabled"], true);
    assert_eq!(updated["room"]["phase"], "waiting_slot");
    assert_eq!(client.delete("/api/v1/rooms/2233").await.ok()["ok"], true);
    let rooms = rooms_by_id(client.get("/api/v1/rooms").await.ok());
    assert_eq!(rooms.keys().copied().collect::<Vec<_>>(), vec![527206]);
    assert!(client
        .delete("/api/v1/rooms/2233")
        .await
        .error(StatusCode::NOT_FOUND)
        .contains("不存在"));
    console.close().await;
}

/// 账号列表为空时如实返回；Cookie 在联网之前先做格式校验，不合格的直接 400。
#[tokio::test]
async fn accounts_list_empty_and_reject_bad_cookies_before_the_network() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let accounts = client.get("/api/v1/accounts").await.ok();
    assert!(accounts["capacity"].is_u64());
    assert_eq!(accounts["accounts"], json!([]));

    assert_eq!(
        client
            .post_json("/api/v1/accounts/cookie", json!({}))
            .await
            .error(StatusCode::BAD_REQUEST),
        "缺少 cookie 字段"
    );
    let error = client
        .post_json("/api/v1/accounts/cookie", json!({ "cookie": "   " }))
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(error.contains("不能为空"), "{error}");
    let error = client
        .post_json(
            "/api/v1/accounts/cookie",
            json!({ "cookie": "SESSDATA=abc" }),
        )
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(error.contains("bili_jct"), "{error}");

    // 校验没过的 Cookie 不会留下任何账号。
    let accounts = client.get("/api/v1/accounts").await.ok();
    assert_eq!(accounts["accounts"], json!([]));

    // 不存在的账号：404。
    assert_eq!(
        client.post("/api/v1/accounts/42/recheck").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client.delete("/api/v1/accounts/42").await.status,
        StatusCode::NOT_FOUND
    );
    // 不存在的扫码会话：404，提示重新获取。
    let error = client
        .get("/api/v1/accounts/qr/no-such-session")
        .await
        .error(StatusCode::NOT_FOUND);
    assert!(error.contains("重新获取"), "{error}");
    console.close().await;
}

/// 日志接口按页返回环形缓冲区里的内容，`after` 用来接着上一页。
#[tokio::test]
async fn logs_endpoint_pages_through_the_ring_buffer() {
    // 缓冲区靠全局日志订阅器填充；装一次就够（重复调用没有副作用）。
    liveloom_recorder::logs::init();
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    // 触发一条运行时日志：添加一个房间。
    client
        .post_json("/api/v1/rooms", json!({ "room": "315" }))
        .await
        .expect(StatusCode::CREATED);

    // 别的测试也在同一个进程里打日志，所以只断言「有这一条」。
    let mut seen = Vec::new();
    let mut after = 0;
    loop {
        let page = client
            .get(&format!("/api/v1/logs?after={after}&limit=200"))
            .await
            .ok();
        let entries = page["entries"].as_array().expect("entries array").clone();
        assert!(entries.len() <= 200);
        if entries.is_empty() {
            break;
        }
        for entry in &entries {
            let seq = entry["seq"].as_u64().expect("seq");
            assert!(seq > after, "entries must be strictly increasing");
            after = seq;
            assert!(entry["timestamp_ms"].is_i64());
            assert!(!entry["level"].as_str().unwrap().is_empty());
            assert!(!entry["target"].as_str().unwrap().is_empty());
            assert!(entry["message"].is_string());
        }
        seen.extend(entries);
    }
    assert!(
        seen.iter().any(|entry| entry["message"]
            .as_str()
            .is_some_and(|message| message.contains("315"))),
        "expected a log line about room 315, got {seen:?}"
    );

    // `limit=1` 最多一条，`after` 超过最新序号时返回空数组（并发用例可能仍在写入全局缓冲）。
    let one = client.get("/api/v1/logs?limit=1").await.ok();
    assert_eq!(one["entries"].as_array().unwrap().len(), 1);
    let far_future = after.saturating_add(100_000);
    let tail = client
        .get(&format!("/api/v1/logs?after={far_future}"))
        .await
        .ok();
    assert_eq!(tail["entries"], json!([]));
    console.close().await;
}

/// 「测试连接」：量延迟、验证令牌，中心站连不上时如实说。
#[tokio::test]
async fn hub_test_reports_reachability_and_the_room_count() {
    let hub_state = Arc::new(HubState::default());
    *hub_state.rooms_mode.lock().unwrap() = RoomsMode::Rooms;
    let hub = TestServer::start(hub_router(hub_state.clone())).await;
    let address = hub.address;
    let console = Console::start(None, Some(&hub)).await;
    let client = console.anonymous();

    let tested = client.post("/api/v1/hub/test").await.ok();
    assert_eq!(tested["ok"], true);
    let message = tested["message"].as_str().unwrap();
    assert!(message.contains("已连接中心站"), "{message}");
    assert!(message.contains("3 个默认房间"), "{message}");
    assert!(tested["latency_ms"].is_u64());

    // 状态里的中心站信息：连接正常，令牌只有打码值。
    let status = client.get("/api/v1/status").await.ok();
    assert_eq!(tested["device"]["account"]["username"], "helper");
    assert_eq!(tested["device"]["batches"], 123);
    assert_eq!(tested["device"]["subtitle_batches"], 45);
    assert_eq!(tested["device"]["analysis_reports"], 6);
    assert!(!tested.to_string().contains(TEST_TOKEN));
    assert_eq!(status["hub"]["device"], tested["device"]);
    assert_eq!(status["hub"]["mode"], "server");
    assert_eq!(status["hub"]["server_url"], format!("http://{address}"));
    assert_eq!(status["hub"]["connected"], true);
    assert_eq!(status["hub"]["token_configured"], true);
    assert_eq!(status["hub"]["token_masked"], "ltn_****7788");
    assert_eq!(status["hub"]["last_error"], Value::Null);
    assert!(!status.to_string().contains(TEST_TOKEN));
    // 中心站收到的都是带节点令牌的请求。
    let tokens = hub_state.tokens.lock().unwrap().clone();
    assert!(!tokens.is_empty());
    assert!(
        tokens
            .iter()
            .all(|token| token == &format!("Bearer {TEST_TOKEN}")),
        "{tokens:?}"
    );

    // 中心站停了：如实报告连不上。
    drop(hub);
    wait_for("the hub to close its socket", || async {
        tokio::net::TcpStream::connect(address).await.is_err()
    })
    .await;
    let tested = client.post("/api/v1/hub/test").await.ok();
    assert_eq!(tested["ok"], false);
    let message = tested["message"].as_str().unwrap();
    assert!(message.contains("无法连接中心站"), "{message}");
    assert_eq!(
        client.get("/api/v1/status").await.ok()["hub"]["connected"],
        false
    );
    console.close().await;
}

/// 同步默认房间：正常下发、老版本中心站没有这个接口（404）、令牌被拒，三种情况都讲得清。
#[tokio::test]
async fn hub_sync_merges_default_rooms_and_tolerates_an_older_hub() {
    let hub_state = Arc::new(HubState::default());
    *hub_state.rooms_mode.lock().unwrap() = RoomsMode::Rooms;
    let hub = TestServer::start(hub_router(hub_state.clone())).await;
    let console = Console::start(None, Some(&hub)).await;
    let client = console.anonymous();

    // 启动后的第一轮同步在后台跑：等它落地，免得和手动同步交错。
    wait_for("the background hub sync", || async {
        client.get("/api/v1/status").await.ok()["hub"]["default_rooms_sync_ms"].is_i64()
    })
    .await;

    let synced = client.post("/api/v1/hub/sync").await.ok();
    assert_eq!(synced["ok"], true);
    assert_eq!(synced["synced_count"], 3);
    assert!(synced["message"].as_str().unwrap().contains("3 个默认房间"));
    let rooms = rooms_by_id(client.get("/api/v1/rooms").await.ok());
    assert_eq!(rooms[&101]["source"], "hub");
    assert_eq!(rooms[&101]["remark"], "默认一");
    assert_eq!(rooms[&101]["enabled"], true);
    assert_eq!(rooms[&101]["phase"], "waiting_slot");
    assert_eq!(rooms[&102]["enabled"], false);
    assert_eq!(rooms[&102]["phase"], "paused");
    assert_eq!(rooms[&103]["remark"], Value::Null);

    // 用户删掉的默认房间，下次同步不会回来。
    assert_eq!(client.delete("/api/v1/rooms/101").await.ok()["ok"], true);

    // 老版本中心站没有这个接口：不是错误，已有的房间不动。
    *hub_state.rooms_mode.lock().unwrap() = RoomsMode::Missing;
    let synced = client.post("/api/v1/hub/sync").await.ok();
    assert_eq!(synced["ok"], true);
    assert_eq!(synced["synced_count"], 0);
    assert!(
        synced["message"]
            .as_str()
            .unwrap()
            .contains("暂未提供默认房间下发接口"),
        "{synced}"
    );
    assert_eq!(room_ids(&client).await, vec![102, 103]);

    // 恢复之后：剩下的照常同步，删掉的不回来。
    *hub_state.rooms_mode.lock().unwrap() = RoomsMode::Rooms;
    let synced = client.post("/api/v1/hub/sync").await.ok();
    assert_eq!(synced["synced_count"], 2);
    assert_eq!(room_ids(&client).await, vec![102, 103]);

    // 令牌被拒：如实报告，房间不动。
    *hub_state.rooms_mode.lock().unwrap() = RoomsMode::Rejected;
    let synced = client.post("/api/v1/hub/sync").await.ok();
    let rejected = client.get("/api/v1/status").await.ok();
    assert_eq!(rejected["hub"]["device"], Value::Null);
    assert!(rejected["hub"]["last_error"]
        .as_str()
        .unwrap()
        .contains("401"));
    assert_eq!(synced["ok"], false);
    assert!(synced["message"]
        .as_str()
        .unwrap()
        .contains("节点令牌被中心站拒绝"));
    let tested = client.post("/api/v1/hub/test").await.ok();
    assert_eq!(tested["ok"], false);
    assert!(
        tested["message"]
            .as_str()
            .unwrap()
            .contains("节点令牌被中心站拒绝"),
        "{tested}"
    );
    assert_eq!(
        client.get("/api/v1/status").await.ok()["hub"]["device"],
        Value::Null
    );
    assert_eq!(room_ids(&client).await, vec![102, 103]);
    console.close().await;
}

/// 没配中心站时，测试连接与同步都说清楚缺什么。
#[tokio::test]
async fn hub_endpoints_explain_when_nothing_is_configured() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();
    let tested = client.post("/api/v1/hub/test").await.ok();
    assert_eq!(tested["ok"], false);
    assert!(
        tested["message"]
            .as_str()
            .unwrap()
            .contains("尚未配置中心站地址"),
        "{tested}"
    );
    let synced = client.post("/api/v1/hub/sync").await.ok();
    assert_eq!(synced["ok"], false);
    assert!(
        synced["message"]
            .as_str()
            .unwrap()
            .contains("尚未配置中心站地址"),
        "{synced}"
    );
    console.close().await;
}

/// 手动补传：把本地队列里的批次连同节点令牌发给中心站。
#[tokio::test]
async fn upload_flush_sends_pending_batches_with_the_node_token() {
    let hub_state = Arc::new(HubState::default());
    let hub = TestServer::start(hub_router(hub_state.clone())).await;
    let console = Console::start(None, Some(&hub)).await;
    let client = console.anonymous();

    // 队列是空的也能调：什么都没发，但不是错误。
    let flushed = client.post("/api/v1/upload/flush").await.ok();
    assert_eq!(flushed["ok"], true);
    assert_eq!(flushed["uploaded_batches"], 0);

    // 从另一个连接落一批弹幕，相当于录制任务写进去的。
    let store = SharedStore::open(console.dir.path()).unwrap();
    store
        .with(|store| store.record(&room(), false, event(7_300_000_000_001, "弹幕")))
        .unwrap();
    drop(store);
    // 批次是上传时才从观察记录里打出来的，所以此刻待发批次还是 0。
    let before = client.get("/api/v1/status").await.ok();
    assert_eq!(before["queue"]["pending_batches"], 0);
    let sent_before = before["queue"]["sent_batches"].as_u64().unwrap();

    let flushed = client.post("/api/v1/upload/flush").await.ok();
    assert_eq!(flushed["ok"], true);
    let after = client.get("/api/v1/status").await.ok();
    assert_eq!(after["queue"]["pending_batches"], 0);
    assert_eq!(
        after["queue"]["sent_batches"].as_u64().unwrap(),
        sent_before + 1
    );
    // 后台上传循环恰好在同一刻跑过的话，批次就由它送出：总之只送一次。
    let batches = hub_state.batches.lock().unwrap().clone();
    assert_eq!(batches.len(), 1, "{batches:?}");
    assert_eq!(batches[0].0, format!("Bearer {TEST_TOKEN}"));
    let body: Value = serde_json::from_str(&batches[0].1).unwrap();
    assert_eq!(body["room_id"], "1001");
    if flushed["uploaded_batches"] == 1 {
        assert_eq!(flushed["message"], "已上传 1 批");
    }
    console.close().await;
}

#[tokio::test]
async fn upload_flush_explains_when_no_hub_is_configured() {
    let console = Console::start(None, None).await;
    let flushed = console.anonymous().post("/api/v1/upload/flush").await.ok();
    assert_eq!(flushed["ok"], false);
    assert_eq!(flushed["uploaded_batches"], 0);
    assert!(
        flushed["message"].as_str().unwrap().contains("尚未配置"),
        "{flushed}"
    );
    console.close().await;
}

/// 假的 OpenAI 兼容接口：`/v1/models` 与 `/v1/chat/completions`。
fn model_router() -> Router {
    Router::new()
        .route(
            "/v1/models",
            get(|| async { Json(json!({ "data": [{ "id": "whisper-1" }] })) }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(_): Json<Value>| async {
                Json(json!({
                    "choices": [{ "message": { "content": "{\"ok\": true}" } }],
                    "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 }
                }))
            }),
        )
}

/// 设置页的「测试 ASR / AI 连接」：表单里的非空字段覆盖已保存配置，
/// 空请求体沿用已保存配置；填错地址给出可读的失败原因。
#[tokio::test]
async fn pipeline_connection_tests_use_saved_and_form_settings() {
    let model = TestServer::start(model_router()).await;
    let base_url = format!("{}/v1", model.url());
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let empty = client.post("/api/v1/pipeline/test-ai").await.ok();
    assert_eq!(empty["ok"], false, "{empty}");
    assert!(
        empty["message"].as_str().unwrap().contains("Base URL"),
        "{empty}"
    );

    let asr = client
        .post_json(
            "/api/v1/pipeline/test-asr",
            json!({ "base_url": base_url, "model": "whisper-1", "api_key": "sk-test-123456" }),
        )
        .await
        .ok();
    let health = client.get("/api/v1/health").await.ok();
    if health["ffmpeg_available"] == true {
        assert_eq!(asr["ok"], true, "{asr}");
        assert!(
            asr["message"]
                .as_str()
                .unwrap()
                .contains("ASR 接口连接成功"),
            "{asr}"
        );
        assert!(asr["latency_ms"].is_u64(), "{asr}");
    } else {
        assert_eq!(asr["ok"], false, "{asr}");
        assert!(asr["message"].as_str().unwrap().contains("ffmpeg"), "{asr}");
    }

    let ai = client
        .post_json(
            "/api/v1/pipeline/test-ai",
            json!({ "base_url": base_url, "model": "gpt-4o-mini" }),
        )
        .await
        .ok();
    assert_eq!(ai["ok"], true, "{ai}");
    assert!(
        ai["message"]
            .as_str()
            .unwrap()
            .contains("AI 对话接口连接成功"),
        "{ai}"
    );

    // 保存配置后，空请求体也能测通。
    client
        .put_json(
            "/api/v1/settings",
            json!({
                "pipeline": {
                    "audio_subtitle": {
                        "enabled": false,
                        "base_url": base_url,
                        "model": "whisper-1",
                        "api_key": "sk-test-123456"
                    },
                    "ai_analysis": {
                        "enabled": false,
                        "base_url": base_url,
                        "model": "gpt-4o-mini"
                    }
                }
            }),
        )
        .await
        .ok();
    let ai_saved = client.post("/api/v1/pipeline/test-ai").await.ok();
    assert_eq!(ai_saved["ok"], true, "{ai_saved}");

    let bad = client
        .post_json(
            "/api/v1/pipeline/test-ai",
            json!({ "base_url": "not-a-url", "model": "m" }),
        )
        .await
        .ok();
    assert_eq!(bad["ok"], false, "{bad}");
    assert!(!bad["message"].as_str().unwrap().is_empty(), "{bad}");
    console.close().await;
}

/// 「立即解析」：房间不存在 404、未启用 / 缺锚点 / 没有内容时给出可读原因；
/// 房间列表与状态接口都带上 Stage 2 的流水线状态与队列计数。
#[tokio::test]
async fn analyze_now_explains_preconditions_and_status_exposes_pipeline() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let missing = client.post("/api/v1/rooms/999999/analyze-now").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);

    let added = client
        .post_json("/api/v1/rooms", json!({ "room": "2233" }))
        .await
        .expect(StatusCode::CREATED);
    assert!(added["room"]["pipeline"].is_null(), "{added}");

    let disabled = client.post("/api/v1/rooms/2233/analyze-now").await.ok();
    assert_eq!(disabled["ok"], false, "{disabled}");
    assert!(
        disabled["message"]
            .as_str()
            .unwrap()
            .contains("未启用 AI 解析"),
        "{disabled}"
    );

    // 房间单独开启覆盖后，状态里立刻能反映出来。
    let patched = client
        .patch_json("/api/v1/rooms/2233", json!({ "ai_analysis_enabled": true }))
        .await
        .ok();
    assert_eq!(patched["room"]["ai_analysis_enabled"], true);
    assert_eq!(patched["room"]["pipeline"]["ai_analysis_active"], true);

    let no_config = client.post("/api/v1/rooms/2233/analyze-now").await.ok();
    assert_eq!(no_config["ok"], false, "{no_config}");
    assert!(
        no_config["message"].as_str().unwrap().contains("尚未配置"),
        "{no_config}"
    );

    let status = client.get("/api/v1/status").await.ok();
    let pipeline_rooms = status["pipeline_rooms"].as_array().expect("pipeline_rooms");
    assert_eq!(pipeline_rooms.len(), 1, "{status}");
    assert_eq!(pipeline_rooms[0]["room_id"], "2233");
    assert_eq!(pipeline_rooms[0]["ai_analysis_active"], true);
    assert!(
        status["queue"]["pending_subtitle_batches"].is_u64(),
        "{status}"
    );
    assert!(status["queue"]["pending_ai_reports"].is_u64(), "{status}");

    // 关掉覆盖后，流水线状态回到未启用。
    let off = client
        .patch_json(
            "/api/v1/rooms/2233",
            json!({ "ai_analysis_enabled": false }),
        )
        .await
        .ok();
    assert_eq!(off["room"]["ai_analysis_enabled"], false);
    assert_eq!(off["room"]["pipeline"]["ai_analysis_active"], false);
    console.close().await;
}

/// 假中心站的录制端账号登录接口：按用户名模拟成功与各种错误。
fn recorder_login_router(captured: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new()
        .route("/api/v1/recorder/login", post(recorder_login))
        .with_state(captured)
}

async fn recorder_login(
    State(captured): State<Arc<Mutex<Vec<Value>>>>,
    Json(body): Json<Value>,
) -> Response {
    captured.lock().unwrap().push(body.clone());
    let username = body["username"].as_str().unwrap_or("");
    match username {
        "badpass" => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response(),
        "badinvite" => {
            (StatusCode::FORBIDDEN, Json(json!({ "error": "forbidden" }))).into_response()
        }
        "taken" => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "username taken" })),
        )
            .into_response(),
        "x" => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "invalid username" })),
        )
            .into_response(),
        "helper" => {
            let token = format!("lln_{}", "a1b2c3d4".repeat(8));
            Json(json!({
                "id": "0b3a1d5e-0000-4000-8000-000000000001",
                "name": body["device_name"],
                "created_at_ms": 1_800_000_000_000i64,
                "revoked_at_ms": null,
                "token": token
            }))
            .into_response()
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response(),
    }
}

#[tokio::test]
async fn hub_device_login_binds_account_and_clears_on_manual_credential_change() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let hub = TestServer::start(recorder_login_router(captured.clone())).await;
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    // 参数缺失时在后端先拦下（中文原因，不发起网络请求）。
    let missing = client
        .post_json(
            "/api/v1/hub/device-login",
            json!({"server_url": "", "username": "helper", "password": "test-device-password", "device_name": "家里的主机"}),
        )
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(missing.contains("中心站地址"), "{missing}");
    let missing_name = client
        .post_json(
            "/api/v1/hub/device-login",
            json!({"server_url": hub.url(), "username": "helper", "password": "test-device-password", "device_name": "  "}),
        )
        .await
        .error(StatusCode::BAD_REQUEST);
    assert!(missing_name.contains("设备名称"), "{missing_name}");
    assert!(
        captured.lock().unwrap().is_empty(),
        "invalid input must not reach the center"
    );

    // 成功绑定：自动保存中心站地址、设备凭据与绑定元信息。
    let bound = client
        .post_json(
            "/api/v1/hub/device-login",
            json!({
                "server_url": format!("{}/", hub.url()),
                "username": "helper",
                "password": "test-device-password",
                "device_name": "家里的主机",
                "invitation": "invite-code"
            }),
        )
        .await
        .ok();
    assert_eq!(bound["server_url"], hub.url());
    assert_eq!(bound["token_configured"], true);
    assert_eq!(bound["token_masked"], "lln_****c3d4");
    assert_eq!(
        bound["device"]["id"],
        "0b3a1d5e-0000-4000-8000-000000000001"
    );
    assert_eq!(bound["device"]["name"], "家里的主机");
    assert_eq!(bound["device"]["account_username"], "helper");
    assert!(bound["device"]["bound_at_ms"].is_i64());
    let raw = bound.to_string();
    assert!(
        !raw.contains(&"a1b2c3d4".repeat(8)),
        "device token leaked: {raw}"
    );
    assert!(
        !raw.contains("test-device-password"),
        "password leaked: {raw}"
    );
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["username"], "helper");
    assert_eq!(requests[0]["device_name"], "家里的主机");
    assert_eq!(requests[0]["invitation"], "invite-code");
    assert!(requests[0].get("password").is_some());

    // 已保存：GET /settings 也带上绑定信息。
    let saved = client.get("/api/v1/settings").await.ok();
    assert_eq!(saved["device"]["name"], "家里的主机");
    assert_eq!(saved["server_url"], hub.url());

    // 常见失败原因翻译成可读的中文（不暴露密码或令牌）。
    for (username, expected) in [
        ("badpass", "账号或密码错误"),
        ("badinvite", "邀请码"),
        ("taken", "已被注册"),
        ("x", "用户名不合法"),
    ] {
        let error = client
            .post_json(
                "/api/v1/hub/device-login",
                json!({"server_url": hub.url(), "username": username, "password": "test-device-password", "device_name": "测试机"}),
            )
            .await
            .error(StatusCode::BAD_REQUEST);
        assert!(error.contains(expected), "{username}: {error}");
        assert!(
            !error.contains("test-device-password"),
            "password leaked: {error}"
        );
    }

    // 手动清掉令牌后，之前的绑定元信息不再保留。
    let cleared = client
        .put_json("/api/v1/settings", json!({ "clear_node_token": true }))
        .await
        .ok();
    assert_eq!(cleared["token_configured"], false);
    assert!(cleared["device"].is_null(), "{cleared}");

    // 重新绑定后手动改中心站地址也会清掉旧的设备归属。
    let rebound = client
        .post_json(
            "/api/v1/hub/device-login",
            json!({
                "server_url": hub.url(),
                "username": "helper",
                "password": "test-device-password",
                "device_name": "家里的主机"
            }),
        )
        .await
        .ok();
    assert_eq!(rebound["device"]["name"], "家里的主机");
    let moved = client
        .put_json(
            "/api/v1/settings",
            json!({ "server_url": "http://127.0.0.1:9" }),
        )
        .await
        .ok();
    assert!(moved["device"].is_null(), "{moved}");

    console.close().await;
}

/// AI 自动分析间隔可配置、默认 300 秒，并在保存时校验范围。
#[tokio::test]
async fn ai_analysis_interval_is_configurable_and_validated() {
    let console = Console::start(None, None).await;
    let client = console.anonymous();

    let defaults = client.get("/api/v1/settings").await.ok();
    assert_eq!(
        defaults["pipeline"]["ai_analysis"]["analysis_interval_secs"],
        300
    );
    assert_eq!(
        defaults["pipeline"]["ai_analysis"]["analysis_min_danmaku"],
        100
    );

    let saved = client
        .put_json(
            "/api/v1/settings",
            json!({ "pipeline": { "ai_analysis": {
                "analysis_interval_secs": 600,
                "analysis_min_danmaku": 50
            } } }),
        )
        .await
        .ok();
    assert_eq!(
        saved["pipeline"]["ai_analysis"]["analysis_interval_secs"],
        600
    );
    assert_eq!(saved["pipeline"]["ai_analysis"]["analysis_min_danmaku"], 50);

    let bad = client
        .put_json(
            "/api/v1/settings",
            json!({ "pipeline": { "ai_analysis": { "analysis_interval_secs": 5 } } }),
        )
        .await;
    let message = bad.error(StatusCode::BAD_REQUEST);
    assert!(
        message.contains("analysis_interval_secs"),
        "invalid interval must explain the field: {message}"
    );
    let bad_count = client
        .put_json(
            "/api/v1/settings",
            json!({ "pipeline": { "ai_analysis": { "analysis_min_danmaku": 1_001 } } }),
        )
        .await;
    let message = bad_count.error(StatusCode::BAD_REQUEST);
    assert!(
        message.contains("analysis_min_danmaku"),
        "invalid danmaku threshold must explain the field: {message}"
    );
    // 失败后保持原值；0 是合法值（关闭条数触发，只按时间间隔）。
    let unchanged = client.get("/api/v1/settings").await.ok();
    assert_eq!(
        unchanged["pipeline"]["ai_analysis"]["analysis_interval_secs"],
        600
    );
    assert_eq!(
        unchanged["pipeline"]["ai_analysis"]["analysis_min_danmaku"],
        50
    );
    let disabled = client
        .put_json(
            "/api/v1/settings",
            json!({ "pipeline": { "ai_analysis": { "analysis_min_danmaku": 0 } } }),
        )
        .await
        .ok();
    assert_eq!(
        disabled["pipeline"]["ai_analysis"]["analysis_min_danmaku"],
        0
    );

    console.close().await;
}

/// 版本与自动更新：默认开启自动更新，可单独保存开关；检查更新读取 GitHub Release 并匹配平台包。
#[tokio::test]
async fn update_status_settings_toggle_and_check_against_mock_release() {
    let suffix =
        liveloom_recorder::update::platform_asset_suffix().expect("supported test platform");
    let asset_name = format!("LiveLoom-Recorder-9.9.9{suffix}");
    let payload = json!({
        "tag_name": "v9.9.9",
        "html_url": "https://github.com/sfqy211/LiveLoom-Recorder/releases/tag/v9.9.9",
        "body": "## 更新内容\n- 测试自动更新",
        "published_at": "2026-12-21T00:00:00Z",
        "assets": [{
            "name": asset_name,
            "browser_download_url": "http://127.0.0.1:9/liveloom-recorder-update",
            "size": 4096
        }]
    });
    let mock = TestServer::start(Router::new().route(
        "/repos/sfqy211/LiveLoom-Recorder/releases/latest",
        get(move || {
            let payload = payload.clone();
            async move { Json(payload) }
        }),
    ))
    .await;
    let console = Console::start_with_update_api(None, None, Some(&mock.url())).await;
    let client = console.anonymous();

    let initial = client.get("/api/v1/update").await.ok();
    assert_eq!(initial["phase"], "idle");
    assert_eq!(initial["current_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(initial["update_available"], false);
    assert!(initial["self_update_supported"].is_boolean());

    let settings = client.get("/api/v1/settings").await.ok();
    assert_eq!(settings["auto_update_enabled"], true);

    let disabled = client
        .put_json("/api/v1/settings", json!({ "auto_update_enabled": false }))
        .await
        .ok();
    assert_eq!(disabled["auto_update_enabled"], false);
    assert_eq!(
        client.get("/api/v1/settings").await.ok()["auto_update_enabled"],
        false
    );

    // 自动更新关闭时检查只报告可用版本，不会自动下载/重启。
    let checked = client.post("/api/v1/update/check").await.ok();
    assert_eq!(checked["phase"], "available", "{checked}");
    assert_eq!(checked["latest_version"], "9.9.9");
    assert_eq!(checked["update_available"], true);
    assert_eq!(checked["asset_name"], asset_name.as_str());
    assert_eq!(checked["total_bytes"], 4096);
    assert!(checked["release_notes"]
        .as_str()
        .unwrap_or_default()
        .contains("测试自动更新"));

    let status = client.get("/api/v1/update").await.ok();
    assert_eq!(status["phase"], "available");
    assert_eq!(status["latest_version"], "9.9.9");

    let enabled = client
        .put_json("/api/v1/settings", json!({ "auto_update_enabled": true }))
        .await
        .ok();
    assert_eq!(enabled["auto_update_enabled"], true);

    console.close().await;
}
