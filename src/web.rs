//! Web 控制台：Axum 路由、登录鉴权与前端静态资源。
//!
//! 接口全部挂在 `/api/v1` 下，返回 JSON；出错的响应一律是
//! `{"error": "给用户看的一句话"}`。前端是单页应用，构建产物由 `rust-embed`
//! 打进可执行文件，其它路径一律回退到 `index.html`，由前端路由接管。
//!
//! # 鉴权
//!
//! 设置了控制台密码（`--console-password` / `LIVELOOM_CONSOLE_PASSWORD`）之后，
//! 除健康检查与登录三个接口外的所有 `/api/v1/*` 都要带有效的会话 Cookie
//! （`ll_console_session`，`HttpOnly; SameSite=Strict`），或者直接带
//! `Authorization: Bearer <密码>`（给脚本用）。没设密码就不拦——控制台默认
//! 只监听回环地址。
//!
//! 静态资源不需要登录：页面本身不含任何数据，登录框也在前端里。

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    body::Body,
    extract::{rejection::JsonRejection, Path, Query, Request, State},
    http::{header, HeaderMap, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    net::TcpListener,
    sync::{oneshot, Notify},
};
use tracing::{info, warn};

use crate::{
    logs::{self, LogBuffer},
    pipeline::Secret,
    runtime::{
        AccountView, HubDeviceLoginRequest, RecorderRuntime, RoomPatch, RoomView, RuntimeError,
        SettingsPatch, StatusView,
    },
    tray,
    update::UpdateStatus,
};

/// 控制台默认监听地址。
pub const DEFAULT_HOST: &str = "127.0.0.1";
/// 控制台默认端口。
pub const DEFAULT_PORT: u16 = 19610;
/// 控制台所有接口的前缀。
const API_PREFIX: &str = "/api/v1";
/// 不需要登录就能访问的接口。
const PUBLIC_PATHS: [&str; 3] = [
    "/api/v1/health",
    "/api/v1/auth/status",
    "/api/v1/auth/login",
];
/// 会话 Cookie 的名字。
const COOKIE_NAME: &str = "ll_console_session";
/// 登录一次管多久。
const SESSION_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// 日志页单次最多返回多少条。
const MAX_LOG_PAGE: usize = 1_000;

/// 前端构建产物。发布构建时打进可执行文件；开发构建直接从磁盘读。
#[derive(rust_embed::RustEmbed)]
#[folder = "web/dist"]
struct WebAssets;

// ---------------------------------------------------------------------------
// 登录
// ---------------------------------------------------------------------------

/// 控制台登录：密码可选；设了之后 `/api/v1` 下的请求都要带有效的会话。
pub struct ConsoleAuth {
    password: Secret,
    sessions: Mutex<HashMap<String, i64>>,
}

impl ConsoleAuth {
    /// 空密码等同于没设。
    pub fn new(password: Option<String>) -> Self {
        Self {
            password: Secret::new(password),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// 是否设了密码（设了才需要登录）。
    pub fn is_required(&self) -> bool {
        self.password.is_set()
    }

    /// 校验密码；通过则签发一个会话令牌。
    pub fn login(&self, candidate: &str) -> Option<String> {
        if !self.password_matches(candidate) {
            return None;
        }
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        let now = crate::store::now_ms();
        // 顺手清掉过期的会话。
        sessions.retain(|_, expires_at| *expires_at > now);
        sessions.insert(token.clone(), now + (SESSION_TTL_SECS * 1000) as i64);
        Some(token)
    }

    pub fn logout(&self, token: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(token);
    }

    /// 请求有没有带着有效的登录凭据：会话 Cookie 或 `Bearer <密码>`。
    pub fn is_authenticated(&self, headers: &HeaderMap) -> bool {
        if !self.is_required() {
            return true;
        }
        if let Some(token) = cookie_value(headers, COOKIE_NAME) {
            if self.session_is_valid(&token) {
                return true;
            }
        }
        bearer_token(headers).is_some_and(|candidate| self.password_matches(&candidate))
    }

    fn session_is_valid(&self, token: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(token)
            .is_some_and(|expires_at| *expires_at > crate::store::now_ms())
    }

    /// 比较密码。两边先各自取摘要再逐字节比较，耗时与密码内容、长度都无关。
    fn password_matches(&self, candidate: &str) -> bool {
        use md5::Digest as _;
        let Some(password) = self.password.expose() else {
            return false;
        };
        let candidate_hash = md5::Md5::digest(candidate.as_bytes());
        let password_hash = md5::Md5::digest(password.as_bytes());
        candidate_hash == password_hash
    }
}

/// 从 `Cookie` 头里取一个字段的值。
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for header in headers.get_all(header::COOKIE) {
        let header = header.to_str().ok()?;
        for part in header.split(';') {
            let part = part.trim();
            if let Some(value) = part.strip_prefix(&format!("{name}=")) {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// 从 `Authorization: Bearer …` 里取出令牌。
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = header.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim().to_string())
}

fn session_cookie(token: &str, max_age_secs: u64) -> String {
    format!("{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_secs}")
}

// ---------------------------------------------------------------------------
// 状态与错误
// ---------------------------------------------------------------------------

/// 所有请求处理器共享的状态。
pub struct AppState {
    pub runtime: Arc<RecorderRuntime>,
    pub logs: Arc<LogBuffer>,
    pub console: ConsoleAuth,
}

impl AppState {
    pub fn new(runtime: Arc<RecorderRuntime>, console_password: Option<String>) -> Self {
        Self {
            runtime,
            logs: logs::global(),
            console: ConsoleAuth::new(console_password),
        }
    }
}

pub type SharedState = Arc<AppState>;

/// 统一的错误响应：`{"error": "…"}` 加一个合适的状态码。
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

impl From<RuntimeError> for ApiError {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::Invalid(message) => Self::bad_request(message),
            RuntimeError::NotFound(message) => Self::not_found(message),
            RuntimeError::Conflict(message) => Self::new(StatusCode::CONFLICT, message),
            RuntimeError::Internal(error) => Self::from(error),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        // 内部错误的细节只进日志：响应里给一句通用的话。
        warn!(target: "liveloom_recorder::web", "请求处理失败：{error:#}");
        Self::internal("内部错误，详情见控制台日志")
    }
}

/// 把请求体解析失败变成 400，而不是 axum 默认的纯文本 422。
fn parse_body<T: serde::de::DeserializeOwned>(
    body: Result<Json<T>, JsonRejection>,
) -> Result<T, ApiError> {
    body.map(|Json(value)| value)
        .map_err(|rejection| ApiError::bad_request(format!("请求体不是合法 JSON：{rejection}")))
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

/// 完整的路由：`/api/v1` 下的接口 + 前端静态资源。
pub fn router(state: SharedState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/auth/status", get(auth_status))
        .route("/auth/login", post(auth_login))
        .route("/auth/logout", post(auth_logout))
        .route("/status", get(status))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/update", get(get_update))
        .route("/update/check", post(check_update))
        .route("/update/apply", post(apply_update))
        .route("/hub/test", post(hub_test))
        .route("/hub/sync", post(hub_sync))
        .route("/hub/device-login", post(hub_device_login))
        .route("/accounts", get(list_accounts))
        // 静态路径 `/accounts/qr/…` 优先于 `/accounts/{uid}`，两者互不干扰。
        .route("/accounts/qr/start", post(qr_start))
        .route("/accounts/qr/{session_id}", get(qr_poll))
        .route("/accounts/cookie", post(add_cookie_account))
        .route("/accounts/{uid}/recheck", post(recheck_account))
        .route("/accounts/{uid}", delete(remove_account))
        .route("/rooms", get(list_rooms).post(add_room))
        .route("/rooms/{room_id}", patch(update_room).delete(remove_room))
        .route("/rooms/{room_id}/analyze-now", post(analyze_room_now))
        .route("/pipeline/test-asr", post(pipeline_test_asr))
        .route("/pipeline/test-ai", post(pipeline_test_ai))
        .route("/pipeline/ai-models", post(pipeline_ai_models))
        .route("/logs", get(logs_page))
        .route("/upload/flush", post(upload_flush));
    Router::new()
        .nest(API_PREFIX, api)
        .fallback(static_handler)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

/// 需要登录的接口：没带有效凭据就 401。
async fn auth_middleware(
    State(state): State<SharedState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let needs_auth = state.console.is_required()
        && path.starts_with(API_PREFIX)
        && !PUBLIC_PATHS.contains(&path);
    if !needs_auth || state.console.is_authenticated(request.headers()) {
        return next.run(request).await;
    }
    ApiError::new(StatusCode::UNAUTHORIZED, "未登录或登录已过期").into_response()
}

// ---------------------------------------------------------------------------
// 处理器
// ---------------------------------------------------------------------------

async fn health(State(state): State<SharedState>) -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "ffmpeg_available": state.runtime.ffmpeg_available(),
    }))
}

async fn auth_status(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    Json(json!({
        "auth_required": state.console.is_required(),
        "authenticated": state.console.is_authenticated(&headers),
    }))
}

#[derive(Deserialize)]
struct LoginRequest {
    #[serde(default)]
    password: Option<String>,
}

async fn auth_login(
    State(state): State<SharedState>,
    headers: HeaderMap,
    body: Result<Json<LoginRequest>, JsonRejection>,
) -> Response {
    // 没设密码时本来就什么都不拦：告诉前端已登录即可。
    if !state.console.is_required() {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    }
    if state.console.is_authenticated(&headers) {
        return (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    }
    let body = match parse_body(body) {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let Some(password) = body.password else {
        return ApiError::bad_request("缺少 password 字段").into_response();
    };
    match state.console.login(&password) {
        Some(token) => {
            info!(target: "liveloom_recorder::web", "控制台登录成功");
            (
                [(header::SET_COOKIE, session_cookie(&token, SESSION_TTL_SECS))],
                Json(json!({ "ok": true })),
            )
                .into_response()
        }
        None => {
            warn!(target: "liveloom_recorder::web", "控制台登录失败：密码错误");
            ApiError::new(StatusCode::UNAUTHORIZED, "密码错误").into_response()
        }
    }
}

async fn auth_logout(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    if let Some(token) = cookie_value(&headers, COOKIE_NAME) {
        state.console.logout(&token);
    }
    (
        [(header::SET_COOKIE, session_cookie("", 0))],
        Json(json!({ "ok": true })),
    )
        .into_response()
}

async fn status(State(state): State<SharedState>) -> Result<Json<StatusView>, ApiError> {
    let status = state.runtime.status_view()?;
    Ok(Json(status))
}

async fn get_settings(
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let view = state.runtime.settings_view();
    Ok(Json(
        serde_json::to_value(view).map_err(anyhow::Error::from)?,
    ))
}

async fn put_settings(
    State(state): State<SharedState>,
    body: Result<Json<SettingsPatch>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let patch = parse_body(body)?;
    let view = state.runtime.update_settings(patch).await?;
    Ok(Json(
        serde_json::to_value(view).map_err(anyhow::Error::from)?,
    ))
}

async fn get_update(State(state): State<SharedState>) -> Json<UpdateStatus> {
    Json(state.runtime.update_status())
}

async fn check_update(State(state): State<SharedState>) -> Json<UpdateStatus> {
    Json(state.runtime.check_update().await)
}

async fn apply_update(State(state): State<SharedState>) -> Json<UpdateStatus> {
    Json(state.runtime.apply_update().await)
}

async fn hub_test(State(state): State<SharedState>) -> Result<Json<serde_json::Value>, ApiError> {
    let outcome = state.runtime.test_hub().await?;
    Ok(Json(json!({
        "ok": outcome.ok,
        "message": outcome.message,
        "latency_ms": outcome.latency_ms,
        "device": outcome.device,
    })))
}

async fn hub_sync(State(state): State<SharedState>) -> Result<Json<serde_json::Value>, ApiError> {
    let outcome = state.runtime.sync_default_rooms().await?;
    Ok(Json(json!({
        "ok": outcome.ok,
        "message": outcome.message,
        "synced_count": outcome.synced_count,
    })))
}

async fn hub_device_login(
    State(state): State<SharedState>,
    body: Result<Json<HubDeviceLoginRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let request = parse_body(body)?;
    let view = state.runtime.bind_hub_device(request).await?;
    Ok(Json(
        serde_json::to_value(view).map_err(anyhow::Error::from)?,
    ))
}

async fn list_accounts(
    State(state): State<SharedState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let view = state.runtime.accounts_view()?;
    Ok(Json(
        serde_json::to_value(view).map_err(anyhow::Error::from)?,
    ))
}

async fn qr_start(
    State(state): State<SharedState>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let view = state.runtime.start_qr_login().await?;
    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(view).map_err(anyhow::Error::from)?),
    ))
}

async fn qr_poll(
    State(state): State<SharedState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    match state.runtime.poll_qr_login(&session_id) {
        Some(view) => Ok(Json(
            serde_json::to_value(view).map_err(anyhow::Error::from)?,
        )),
        None => Err(ApiError::not_found(
            "扫码会话不存在或已过期，请重新获取二维码",
        )),
    }
}

#[derive(Deserialize)]
struct CookieRequest {
    #[serde(default)]
    cookie: Option<String>,
}

async fn add_cookie_account(
    State(state): State<SharedState>,
    body: Result<Json<CookieRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let body = parse_body(body)?;
    let Some(cookie) = body.cookie else {
        return Err(ApiError::bad_request("缺少 cookie 字段"));
    };
    let account = state.runtime.add_cookie_account(&cookie).await?;
    Ok((StatusCode::CREATED, Json(account_json(&account)?)))
}

async fn recheck_account(
    State(state): State<SharedState>,
    Path(uid): Path<u64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let account = state.runtime.recheck_account(uid).await?;
    Ok(Json(account_json(&account)?))
}

async fn remove_account(
    State(state): State<SharedState>,
    Path(uid): Path<u64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.runtime.remove_account(uid)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct AddRoomRequest {
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    remark: Option<String>,
}

async fn list_rooms(State(state): State<SharedState>) -> Result<Json<RoomsView>, ApiError> {
    let rooms = state.runtime.rooms_view()?;
    Ok(Json(RoomsView { rooms }))
}

async fn add_room(
    State(state): State<SharedState>,
    body: Result<Json<AddRoomRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let body = parse_body(body)?;
    let Some(room) = body.room else {
        return Err(ApiError::bad_request("缺少 room 字段"));
    };
    let room = state.runtime.add_room(&room, body.remark).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "room": room_json(&room)? })),
    ))
}

async fn update_room(
    State(state): State<SharedState>,
    Path(room_id): Path<u64>,
    body: Result<Json<RoomPatch>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let patch = parse_body(body)?;
    let room = state.runtime.update_room(room_id, patch)?;
    Ok(Json(json!({ "room": room_json(&room)? })))
}

async fn remove_room(
    State(state): State<SharedState>,
    Path(room_id): Path<u64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.runtime.remove_room(room_id)?;
    Ok(Json(json!({ "ok": true })))
}

async fn analyze_room_now(
    State(state): State<SharedState>,
    Path(room_id): Path<u64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let outcome = state.runtime.analyze_room_now(room_id).await?;
    Ok(Json(json!({
        "ok": outcome.ok,
        "message": outcome.message,
        "report_summary": outcome.report_summary,
    })))
}

/// 测试连接请求体允许为空：空体等价于全部字段省略（用已保存配置）。
fn parse_optional_json<T>(body: &axum::body::Bytes) -> Result<T, ApiError>
where
    T: serde::de::DeserializeOwned + Default,
{
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(body)
        .map_err(|error| ApiError::bad_request(format!("请求体不是合法 JSON：{error}")))
}

async fn pipeline_test_asr(
    State(state): State<SharedState>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let request: crate::runtime::PipelineAsrTestRequest = parse_optional_json(&body)?;
    let outcome = state.runtime.test_asr_endpoint(request).await;
    Ok(Json(json!({
        "ok": outcome.ok,
        "message": outcome.message,
        "latency_ms": outcome.latency_ms,
    })))
}

async fn pipeline_test_ai(
    State(state): State<SharedState>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let request: crate::runtime::PipelineAiTestRequest = parse_optional_json(&body)?;
    let outcome = state.runtime.test_ai_endpoint(request).await;
    Ok(Json(json!({
        "ok": outcome.ok,
        "message": outcome.message,
        "latency_ms": outcome.latency_ms,
    })))
}

async fn pipeline_ai_models(
    State(state): State<SharedState>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let request: crate::runtime::PipelineAiModelsRequest = parse_optional_json(&body)?;
    let outcome = state.runtime.fetch_ai_models(request).await;
    Ok(Json(json!({
        "ok": outcome.ok,
        "models": outcome.models,
        "message": outcome.message,
        "latency_ms": outcome.latency_ms,
    })))
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn logs_page(
    State(state): State<SharedState>,
    query: Query<LogsQuery>,
) -> Json<serde_json::Value> {
    let limit = query.0.limit.unwrap_or(200).clamp(1, MAX_LOG_PAGE);
    let entries = state.logs.since(query.0.after.unwrap_or(0), limit);
    Json(json!({ "entries": entries }))
}

async fn upload_flush(State(state): State<SharedState>) -> Json<serde_json::Value> {
    match state.runtime.flush_now().await {
        Ok(uploaded) => Json(json!({
            "ok": true,
            "uploaded_batches": uploaded,
            "message": format!("已上传 {uploaded} 批"),
        })),
        Err(error) => Json(json!({
            "ok": false,
            "uploaded_batches": 0,
            "message": error.to_string(),
        })),
    }
}

fn account_json(account: &AccountView) -> Result<serde_json::Value, ApiError> {
    serde_json::to_value(account)
        .map_err(anyhow::Error::from)
        .map_err(ApiError::from)
}

fn room_json(room: &RoomView) -> Result<serde_json::Value, ApiError> {
    serde_json::to_value(room)
        .map_err(anyhow::Error::from)
        .map_err(ApiError::from)
}

/// 列表响应的外壳。
#[derive(Serialize)]
struct RoomsView {
    rooms: Vec<RoomView>,
}

// ---------------------------------------------------------------------------
// 静态资源
// ---------------------------------------------------------------------------

/// 前端单页应用：能对上文件就返回文件，否则回退到 `index.html`。
///
/// `/api/` 下没匹配上的路径返回 404 JSON，而不是把 HTML 当接口响应发出去；
/// 带扩展名却找不到的路径（例如拼错的 `/assets/app.js`）也返回 404，
/// 免得浏览器把 HTML 当脚本解析出一堆语法错误。
async fn static_handler(uri: Uri) -> Response {
    let path = uri.path();
    if path.starts_with("/api/") {
        return ApiError::not_found("接口不存在").into_response();
    }
    let requested = path.trim_start_matches('/');
    let requested = if requested.is_empty() {
        "index.html"
    } else {
        requested
    };
    if requested.split('/').any(|segment| segment == "..") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Some(file) = WebAssets::get(requested) {
        return asset_response(requested, &file.data);
    }
    if looks_like_asset(requested) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match WebAssets::get("index.html") {
        Some(file) => asset_response("index.html", &file.data),
        // 构建时前端产物还没生成：给一个能说明情况的页面，而不是一片空白。
        None => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            Body::from(PLACEHOLDER_PAGE),
        )
            .into_response(),
    }
}

/// 路径最后一段带一个短的字母数字扩展名，就当成静态资源。
fn looks_like_asset(path: &str) -> bool {
    let Some(file) = path.rsplit('/').next() else {
        return false;
    };
    let Some((_, extension)) = file.rsplit_once('.') else {
        return false;
    };
    !extension.is_empty()
        && extension.len() <= 8
        && extension
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
}

fn asset_response(name: &str, data: &[u8]) -> Response {
    let mime = mime_guess::from_path(name)
        .first_raw()
        .unwrap_or("application/octet-stream");
    // 文本类型统一声明 UTF-8：前端产物里的中文才不会乱码。
    let content_type = if mime.starts_with("text/") && !mime.contains("charset") {
        format!("{mime}; charset=utf-8")
    } else {
        mime.to_string()
    };
    // 入口页不缓存（发版后立刻生效）；带哈希文件名的资源可以放心缓存。
    let cache_control = if name == "index.html" || mime.starts_with("text/html") {
        "no-cache"
    } else {
        "public, max-age=3600"
    };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, cache_control.to_string()),
        ],
        Body::from(data.to_vec()),
    )
        .into_response()
}

/// 前端产物缺失时显示的页面。
const PLACEHOLDER_PAGE: &str = "<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\">\
<title>LiveLoom Recorder</title><body style=\"font-family:system-ui;margin:3em auto;max-width:36em\">\
<h1>LiveLoom Recorder 正在运行</h1><p>Web 控制台的前端资源没有打进这个可执行文件。\
构建时请先生成 <code>web/dist</code>，接口本身（<code>/api/v1/health</code>）不受影响。</p></body></html>";

// ---------------------------------------------------------------------------
// 启动
// ---------------------------------------------------------------------------

/// `serve` 的全部可调项。
#[derive(Clone, Debug)]
pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    pub open: bool,
    pub tray: bool,
    pub console_password: Option<String>,
}

/// 浏览器里能打开的控制台地址。
///
/// `0.0.0.0` / `::` 这类「所有网卡」的地址在浏览器里打不开，换成回环地址。
pub fn console_url(host: &str, port: u16) -> String {
    let host = match host.trim() {
        "" | "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
        other => other,
    };
    let bracketed = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    format!("http://{bracketed}:{port}")
}

/// 起控制台并一直运行到 Ctrl+C、SIGTERM 或托盘里的「退出」。
pub async fn serve(runtime: Arc<RecorderRuntime>, options: ServeOptions) -> Result<()> {
    let state = Arc::new(AppState::new(runtime.clone(), options.console_password));
    let listener = bind(&options.host, options.port).await?;
    let port = listener.local_addr()?.port();
    let url = console_url(&options.host, port);
    if !state.console.is_required() && !is_loopback(&options.host) {
        warn!(
            "控制台没有设置访问密码，并且监听在 {} 上：同一网络内的任何设备都能操作这个节点。\
             建议设置 LIVELOOM_CONSOLE_PASSWORD。",
            options.host
        );
    }
    info!(
        target: "liveloom_recorder::web",
        "Web 控制台已启动：{url}{}",
        if state.console.is_required() { "（需要登录）" } else { "" }
    );
    if options.open {
        tray::open_console(&url);
    }
    let shutdown = Arc::new(Notify::new());
    let tray = if options.tray {
        Some(tray::spawn_tray(port, shutdown.clone()))
    } else {
        info!(
            target: "liveloom_recorder::web",
            "未启用系统托盘；控制台地址：{url}"
        );
        None
    };
    let restart = runtime.updates().restart_notify();
    let (shutdown_seen_tx, shutdown_seen_rx) = oneshot::channel::<()>();
    let shutdown_signal = async move {
        wait_for_shutdown(shutdown, restart).await;
        let _ = shutdown_seen_tx.send(());
    };
    let server = async {
        axum::serve(listener, router(state))
            .with_graceful_shutdown(shutdown_signal)
            .await
    };
    tokio::pin!(server);
    // 收到停止/更新重启信号后才开始计 10 秒，等现有连接关闭超时就直接退出。
    let result = tokio::select! {
        result = &mut server => result,
        _ = async {
            let _ = shutdown_seen_rx.await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        } => {
            warn!(
                target: "liveloom_recorder::web",
                "等待控制台连接关闭超时，继续退出"
            );
            Ok(())
        }
    };
    // 先收掉托盘图标再退出，不然任务栏会留下一个点了没反应的「幽灵图标」。
    if let Some(tray) = tray {
        tray.quit();
    }
    runtime.shutdown();
    result.context("Web 控制台异常退出")
}

async fn bind(host: &str, port: u16) -> Result<TcpListener> {
    let address: SocketAddr = tokio::net::lookup_host((host, port))
        .await
        .ok()
        .and_then(|mut addresses| addresses.next())
        .with_context(|| format!("控制台监听地址不合法：{host}:{port}"))?;
    TcpListener::bind(address).await.with_context(|| {
        format!("控制台无法监听 {host}:{port}（端口已被占用？可用 --port 换一个）")
    })
}

async fn wait_for_shutdown(tray: Arc<Notify>, restart: Arc<Notify>) {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                warn!("无法监听 SIGTERM：{error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    let updated = async {
        restart.notified().await;
    };
    tokio::select! {
        result = ctrl_c => {
            if let Err(error) = result {
                warn!("无法监听 Ctrl+C：{error}");
                std::future::pending::<()>().await;
            }
            info!("收到停止信号，正在退出");
        }
        _ = terminate => {
            info!("收到停止信号，正在退出");
        }
        _ = tray.notified() => {
            info!("收到停止信号，正在退出");
        }
        _ = updated => {
            info!("收到更新重启信号，正在退出以应用新版本");
        }
    }
}

/// 监听地址是不是只对本机开放。
fn is_loopback(host: &str) -> bool {
    matches!(host.trim(), "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_url_uses_loopback_for_wildcard_hosts() {
        assert_eq!(console_url("127.0.0.1", 19610), "http://127.0.0.1:19610");
        // 「所有网卡」的地址在浏览器里打不开，换成回环地址。
        assert_eq!(console_url("0.0.0.0", 1), "http://127.0.0.1:1");
        assert_eq!(console_url("::", 1), "http://127.0.0.1:1");
        assert_eq!(console_url("[::]", 1), "http://127.0.0.1:1");
        // IPv6 字面量要加方括号。
        assert_eq!(console_url("::1", 19610), "http://[::1]:19610");
        assert_eq!(console_url("[::1]", 80), "http://[::1]:80");
        assert_eq!(console_url("192.168.1.5", 80), "http://192.168.1.5:80");
    }

    #[test]
    fn asset_paths_are_told_apart_from_routes() {
        assert!(looks_like_asset("assets/index-abc123.js"));
        assert!(looks_like_asset("favicon.ico"));
        assert!(looks_like_asset("v1.2/app.js"));
        // 「最后一段带扩展名」才算资源；路径里别处的点不算。
        assert!(!looks_like_asset("some.path/route"));
        assert!(!looks_like_asset("rooms/527206"));
        assert!(!looks_like_asset(""));
    }

    #[test]
    fn cookie_and_bearer_tokens_are_extracted() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "theme=dark; ll_console_session=abc123; other=1"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            cookie_value(&headers, COOKIE_NAME).as_deref(),
            Some("abc123")
        );
        assert_eq!(cookie_value(&headers, "missing"), None);
        // 名字只是前缀相同的不算。
        assert_eq!(cookie_value(&headers, "ll_console"), None);

        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer hunter2".parse().unwrap());
        assert_eq!(bearer_token(&headers).as_deref(), Some("hunter2"));
        headers.insert(header::AUTHORIZATION, "Basic dXNlcjpwYXNz".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
        assert_eq!(bearer_token(&HeaderMap::new()), None);
    }

    #[test]
    fn blank_passwords_mean_no_login_required() {
        let auth = ConsoleAuth::new(Some("   ".into()));
        assert!(!auth.is_required());
        let auth = ConsoleAuth::new(None);
        assert!(!auth.is_required());
        // 不需要登录时任何请求都算已认证。
        assert!(auth.is_authenticated(&HeaderMap::new()));
    }

    #[test]
    fn sessions_are_issued_verified_and_revoked() {
        let auth = ConsoleAuth::new(Some("s3cret".into()));
        assert!(auth.is_required());
        assert!(!auth.is_authenticated(&HeaderMap::new()));
        assert!(auth.login("wrong").is_none());
        assert!(auth.login("").is_none());

        let token = auth.login("s3cret").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("{COOKIE_NAME}={token}").parse().unwrap(),
        );
        assert!(auth.is_authenticated(&headers));
        // Bearer 带的是密码本身，给脚本用。
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer s3cret".parse().unwrap());
        assert!(auth.is_authenticated(&headers));

        // 退出登录后会话失效。
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("{COOKIE_NAME}={token}").parse().unwrap(),
        );
        auth.logout(&token);
        assert!(!auth.is_authenticated(&headers));
        // 会话令牌足够长且每次不同。
        assert_ne!(auth.login("s3cret").unwrap(), token);
    }

    #[test]
    fn loopback_hosts_are_recognized() {
        for host in ["127.0.0.1", "localhost", "::1", "[::1]", " 127.0.0.1 "] {
            assert!(is_loopback(host), "{host}");
        }
        for host in ["0.0.0.0", "::", "192.168.1.5", "example.com"] {
            assert!(!is_loopback(host), "{host}");
        }
    }

    #[test]
    fn assets_are_served_with_the_right_content_type() {
        let response = asset_response("index.html", b"<html></html>");
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        let response = asset_response("assets/app-9f2c.js", b"console.log(1)");
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=3600"
        );
    }
}
