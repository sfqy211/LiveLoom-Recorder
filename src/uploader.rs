//! 上传：把本地 outbox 里的数据补传给中心站。
//!
//! 先落盘再上传：网络中断时数据留在本地，恢复后自动补传。上传器只做
//! 「取一批、发一批、记结果」三件事，每一件都只在一瞬间持有数据库锁——
//! 等中心站响应的时候锁是放开的，中心站再慢也不会卡住房间的录制。
//!
//! outbox 里有四类数据，各有各的接口，永远不混着发：
//!
//! - 弹幕批次（Stage 1）→ `POST /api/v1/batches`
//! - 字幕批次（Stage 2）→ `POST /api/v1/subtitles`
//! - AI 分析报告（Stage 2）→ `POST /api/v1/analyses`
//!
//! - 演唱区间 → POST /api/v1/songs
//!
//! 每一轮按上面的顺序把各类都过一遍。某一类出问题（接口 5xx、老版本中心站
//! 没有这个接口）只影响它自己：其余类型照常上传，否则一个还没上线的接口
//! 就能把弹幕批次一起堵在本地。
//!
//! 中心站怎么拒绝，这里就怎么记：
//!
//! - 2xx：已送达，从待发队列移走（本地归档保留）；
//! - 401：节点令牌被拒。数据留在队列里，停下等人处理令牌；
//! - 400 / 409 / 410 / 413 / 422：载荷有问题，重发多少次都一样。标记为「已拒绝」
//!   留在本地归档，不再重试；
//! - 其它状态码与网络错误：数据留在队列里，下一轮重发。

use anyhow::{bail, ensure, Context, Result};
use reqwest::{Client, StatusCode, Url};
use tracing::warn;

use crate::hub::HubEndpoint;
use crate::pipeline::{OutboxKind, Secret};
use crate::store::{RuntimeSettings, SharedStore};

const MISSING_TOKEN: &str = "set LIVELOOM_NODE_TOKEN to the credential issued for this node";

/// 中心站明确表示「这批数据不收」的状态码。
const REJECTED_STATUSES: [u16; 5] = [400, 409, 410, 413, 422];

/// 每一轮补传检查的顺序：先发 Stage 1 的弹幕批次，再发 各类识别产物。
const OUTBOX_KINDS: [OutboxKind; 4] = [
    OutboxKind::Batch,
    OutboxKind::SubtitleBatch,
    OutboxKind::AiAnalysis,
    OutboxKind::Song,
];

/// 上传 outbox 里全部数据的客户端。
#[derive(Clone)]
pub struct Uploader {
    client: Client,
    batches: Url,
    subtitles: Url,
    analyses: Url,
    songs: Url,
    token: Secret,
}

impl std::fmt::Debug for Uploader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 手写 Debug：令牌只以打码形式出现。
        f.debug_struct("Uploader")
            .field("batches", &self.batches)
            .field("subtitles", &self.subtitles)
            .field("analyses", &self.analyses)
            .field("token", &self.token)
            .finish()
    }
}

impl Uploader {
    /// 按运行时设置建上传器。
    ///
    /// 没配上传目标返回 `Ok(None)`（不上传，只本地落盘）；
    /// 配了目标但令牌缺失或不合法返回 `Err`。
    pub fn from_settings(settings: &RuntimeSettings) -> Result<Option<Self>> {
        let Some(endpoint) = HubEndpoint::from_settings(settings)? else {
            return Ok(None);
        };
        Ok(Some(Self::for_endpoint(
            endpoint,
            settings.node_token.clone(),
        )?))
    }

    /// 针对某个中心站端点建上传器。令牌必须已配置。
    pub fn for_endpoint(endpoint: HubEndpoint, token: Secret) -> Result<Self> {
        let token = token.expose().context(MISSING_TOKEN)?;
        ensure!(!token.trim().is_empty(), "{}", MISSING_TOKEN);
        ensure!(
            !token.chars().any(char::is_control),
            "节点令牌不能包含换行、制表符等控制字符"
        );
        Ok(Self {
            client: endpoint.client()?,
            batches: endpoint.batches_url(),
            subtitles: endpoint.subtitles_url(),
            analyses: endpoint.analyses_url(),
            songs: endpoint.songs_url(),
            token: Secret::from_raw(token),
        })
    }

    /// 弹幕批次上传地址。
    pub fn batches_url(&self) -> &Url {
        &self.batches
    }

    /// 字幕批次上传地址（Stage 2）。
    pub fn subtitles_url(&self) -> Url {
        self.subtitles.clone()
    }

    /// AI 分析报告上传地址（Stage 2）。
    pub fn analyses_url(&self) -> Url {
        self.analyses.clone()
    }

    fn url_for(&self, kind: OutboxKind) -> &Url {
        match kind {
            OutboxKind::Batch => &self.batches,
            OutboxKind::SubtitleBatch => &self.subtitles,
            OutboxKind::AiAnalysis => &self.analyses,
            OutboxKind::Song => &self.songs,
        }
    }

    fn bearer(&self) -> &str {
        self.token.expose().unwrap_or("")
    }

    /// 把 outbox 里能发的数据都发一遍，返回送达的条数。
    ///
    /// 各类数据都会过一遍。失败时在途标记会被清掉、错误写进
    /// `recorder_status.upload_error`：数据留在队列里等下一轮，不会因为一次失败
    /// 就永远取不走。
    pub async fn flush(&self, store: &SharedStore) -> Result<usize> {
        let result = self.send_batches(store).await;
        if let Err(error) = &result {
            // 收尾失败不能盖掉原始错误：原始错误才是用户需要看到的。
            let _ = store.with(|store| store.release_inflight());
            let _ = store.with(|store| store.upload_failed(&format!("{error:#}")));
        }
        result
    }

    /// 依次过完各类数据。
    ///
    /// 某一类中途失败不打断其余两类；全部过完后，先报连接/鉴权类的失败，
    /// 再报「有载荷被拒」。两条都不成立才算成功。
    async fn send_batches(&self, store: &SharedStore) -> Result<usize> {
        let mut sent = 0;
        let mut rejected = 0;
        let mut failure = None;
        for kind in OUTBOX_KINDS {
            if let Err(error) = self.send_kind(store, kind, &mut sent, &mut rejected).await {
                // 只记第一个：它最接近用户需要处理的那个原因。
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        ensure!(
            rejected == 0,
            "{rejected} rejected batches retained locally"
        );
        Ok(sent)
    }

    /// 把某一类数据取空。
    ///
    /// 取数据只在 [`crate::store::Store::next_batch_of_kind`] 这一刻持锁；
    /// 发送时不持锁，inflight 标记保证同一条不会被并发的上传器重复取走。
    async fn send_kind(
        &self,
        store: &SharedStore,
        kind: OutboxKind,
        sent: &mut usize,
        rejected: &mut usize,
    ) -> Result<()> {
        let url = self.url_for(kind);
        let noun = noun_for(kind);
        loop {
            let Some((id, body)) = store.with(|store| store.next_batch_of_kind(kind))? else {
                break;
            };
            let status = self
                .client
                .post(url.clone())
                .bearer_auth(self.bearer())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?
                .status();
            // 记结果：再持一次锁。
            if status.is_success() {
                store.with(|store| store.acknowledged_of_kind(&id, kind))?;
                *sent += 1;
            } else if status == StatusCode::UNAUTHORIZED {
                bail!("Node credential rejected (401). {noun} {id} retained for retry");
            } else if REJECTED_STATUSES.contains(&status.as_u16()) {
                store.with(|store| store.rejected(&id, status.as_u16()))?;
                warn!("{noun} {id} rejected ({status}); retained in local archive");
                *rejected += 1;
            } else {
                bail!("{noun} {id} upload returned {status}; retained for retry");
            }
        }
        Ok(())
    }
}

/// 错误信息里对一条 outbox 数据的叫法。
fn noun_for(kind: OutboxKind) -> &'static str {
    match kind {
        OutboxKind::Batch => "Batch",
        OutboxKind::SubtitleBatch => "Subtitle batch",
        OutboxKind::AiAnalysis => "AI report",
        OutboxKind::Song => "Song",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Room;
    use crate::store::Item;
    use axum::response::IntoResponse;
    use std::sync::{Arc, Mutex};
    use tokio::task::JoinHandle;

    fn settings(base: &str, token: &str) -> RuntimeSettings {
        RuntimeSettings {
            server_url: Some(base.to_string()),
            node_token: Secret::from_raw(token),
            ..RuntimeSettings::default()
        }
    }

    #[test]
    fn uploader_needs_a_target_and_a_token() {
        // 没配目标：不上传，但不是错误。
        assert!(Uploader::from_settings(&RuntimeSettings::default())
            .unwrap()
            .is_none());

        // 配了目标但没令牌：报错，提示去设置 LIVELOOM_NODE_TOKEN。
        let error = Uploader::from_settings(&settings("http://127.0.0.1:8080", "  "))
            .unwrap_err()
            .to_string();
        assert!(error.contains("LIVELOOM_NODE_TOKEN"), "{error}");

        // 令牌齐全：得到一个指向 /api/v1/batches 的上传器。
        let uploader = Uploader::from_settings(&settings("http://127.0.0.1:8080", "lln_token"))
            .unwrap()
            .unwrap();
        assert_eq!(
            uploader.batches_url().as_str(),
            "http://127.0.0.1:8080/api/v1/batches"
        );
        // 令牌不会出现在调试输出里。
        assert!(!format!("{:?}", uploader.token).contains("lln_token"));

        // 含控制字符的令牌在构造时就被拒绝，不会等到发请求才失败。
        let endpoint = HubEndpoint::server("http://127.0.0.1:8080").unwrap();
        assert!(
            Uploader::for_endpoint(endpoint, Secret::from_raw("lln_bad\r\nX-Injected: 1")).is_err()
        );
    }

    /// 假的中心站：所有请求都回 `status`，并记下 (路径, Authorization, 正文)。
    async fn mock_hub(
        status: StatusCode,
    ) -> (
        String,
        Arc<Mutex<Vec<(String, String, String)>>>,
        JoinHandle<()>,
    ) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| async move {
                let authorization = headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                recorder
                    .lock()
                    .unwrap()
                    .push((uri.path().to_string(), authorization, body));
                status.into_response()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                panic!("mock hub failed: {error}");
            }
        });
        (base, seen, server)
    }

    fn event(dmid: u64, text: &str) -> crate::store::Item {
        let command = serde_json::json!({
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
        Item::Event(danmaku_kit::time::TimedEvent::server(event))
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

    /// 一个落了 `count` 条弹幕的本地队列。返回的 tempdir 要活过整个测试。
    fn store_with_events(count: usize) -> (tempfile::TempDir, SharedStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SharedStore::open(dir.path()).unwrap();
        store
            .with(|store| {
                for i in 0..count {
                    store.record(&room(), false, event(7_300_000_000_000 + i as u64, "弹幕"))?;
                }
                Ok(())
            })
            .unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn batches_are_posted_with_the_node_token_and_marked_sent() {
        let (base, seen, server) = mock_hub(StatusCode::OK).await;
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_events(3);

        assert_eq!(uploader.flush(&store).await.unwrap(), 1);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "/api/v1/batches");
        assert_eq!(seen[0].1, "Bearer lln_token");
        let body: serde_json::Value = serde_json::from_str(&seen[0].2).unwrap();
        assert_eq!(body["room_id"], "1001");
        assert_eq!(body["events"].as_array().unwrap().len(), 3);

        let status = store.with(|store| store.status()).unwrap();
        assert_eq!(status["sent_batches"], 1);
        assert_eq!(status["pending_batches"], 0);
        assert!(status["upload_error"].is_null());
        assert!(status["last_upload_ms"].is_i64());
        server.abort();
    }

    /// 令牌被拒：批次原样留在队列里，错误原因可见，在途标记已清掉。
    #[tokio::test]
    async fn rejected_credentials_keep_the_batch_for_retry() {
        let (base, seen, server) = mock_hub(StatusCode::UNAUTHORIZED).await;
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_events(1);

        let error = uploader.flush(&store).await.unwrap_err().to_string();
        assert!(error.contains("401"), "{error}");
        assert_eq!(seen.lock().unwrap().len(), 1);

        let status = store.with(|store| store.status()).unwrap();
        assert_eq!(status["pending_batches"], 1);
        assert_eq!(status["sent_batches"], 0);
        assert!(status["upload_error"]
            .as_str()
            .is_some_and(|reason| reason.contains("401")));
        // 在途标记已清：下一轮还能取到同一批重发。
        assert!(store.with(|store| store.next_batch()).unwrap().is_some());
        server.abort();
    }

    /// 载荷被中心站判定为不可收：标记为已拒绝，留在本地归档，不再重试。
    #[tokio::test]
    async fn invalid_payloads_are_rejected_and_not_retried() {
        let (base, _, server) = mock_hub(StatusCode::CONFLICT).await;
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_events(1);

        let error = uploader.flush(&store).await.unwrap_err().to_string();
        assert!(
            error.contains("rejected batches retained locally"),
            "{error}"
        );
        let status = store.with(|store| store.status()).unwrap();
        assert_eq!(status["rejected_batches"], 1);
        assert_eq!(status["pending_batches"], 0);
        assert_eq!(store.with(|store| store.next_batch()).unwrap(), None);
        server.abort();
    }

    /// 其它状态码与服务端错误：批次留在队列里，下一轮重发。
    #[tokio::test]
    async fn server_errors_keep_the_batch_for_retry() {
        let (base, _, server) = mock_hub(StatusCode::INTERNAL_SERVER_ERROR).await;
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_events(1);

        let error = uploader.flush(&store).await.unwrap_err().to_string();
        assert!(error.contains("500"), "{error}");
        assert_eq!(
            store.with(|store| store.status()).unwrap()["pending_batches"],
            1
        );
        server.abort();
    }

    /// 连不上中心站：返回的是传输层错误，运行时据此把连接状态标成「未连接」。
    #[tokio::test]
    async fn unreachable_hubs_surface_transport_errors() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_events(1);

        let error = uploader.flush(&store).await.unwrap_err();
        assert!(error.downcast_ref::<reqwest::Error>().is_some());
        // 在途标记已清掉，批次等下一轮。
        assert!(store.with(|store| store.next_batch()).unwrap().is_some());
    }

    /// 三类数据各有各的接口，都挂在同一个基地址下。
    #[test]
    fn stage2_upload_urls_derive_from_the_endpoint() {
        let uploader = Uploader::from_settings(&settings("http://127.0.0.1:8080", "lln_token"))
            .unwrap()
            .unwrap();
        assert_eq!(
            uploader.subtitles_url().as_str(),
            "http://127.0.0.1:8080/api/v1/subtitles"
        );
        assert_eq!(
            uploader.analyses_url().as_str(),
            "http://127.0.0.1:8080/api/v1/analyses"
        );
        // 中心站挂在反向代理子路径下时，三个接口都带上基路径。
        let proxied = Uploader::from_settings(&settings("http://127.0.0.1:8080/liveloom", "lln"))
            .unwrap()
            .unwrap();
        assert_eq!(
            proxied.batches_url().as_str(),
            "http://127.0.0.1:8080/liveloom/api/v1/batches"
        );
        assert_eq!(
            proxied.subtitles_url().as_str(),
            "http://127.0.0.1:8080/liveloom/api/v1/subtitles"
        );
        assert_eq!(
            proxied.analyses_url().as_str(),
            "http://127.0.0.1:8080/liveloom/api/v1/analyses"
        );
    }

    fn subtitle_batch() -> crate::pipeline::SubtitleBatch {
        crate::pipeline::SubtitleBatch {
            protocol_version: liveloom_contract::PROTOCOL_VERSION,
            batch_id: uuid::Uuid::parse_str("9a1c0e7b-2d4f-4a8e-9b6c-3f5e7d9a1b2c").unwrap(),
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            streamer_name: "主播".into(),
            title: "标题".into(),
            live_start_ms: 1_800_000_000_000,
            window_start_ms: 1_800_000_000_000,
            window_end_ms: 1_800_000_060_000,
            segments: vec![crate::pipeline::SubtitleSegment::new(
                1_800_000_000_500,
                1_800_000_003_000,
                "大家好",
            )],
        }
    }

    fn analysis_report() -> crate::pipeline::AiAnalysisReport {
        crate::pipeline::AiAnalysisReport {
            room_id: "1001".into(),
            streamer_uid: "42".into(),
            live_start_ms: 1_800_000_000_000,
            window_start_ms: 1_800_000_000_000,
            window_end_ms: 1_800_000_600_000,
            provider: "openai_compatible".into(),
            model: "gpt-4o-mini".into(),
            generated_at_ms: 1_800_000_601_000,
            summary: "聊了今天的排位赛".into(),
            highlights: vec![],
            topics: vec!["游戏".into()],
            keywords: vec!["排位".into()],
            danmaku_context_included: true,
            chat_tokens_used: 12_000,
        }
    }

    /// 三类数据都在队列里的本地库：一条弹幕、一批字幕、一份 AI 报告。
    /// 返回的 tempdir 要活过整个测试。
    fn store_with_all_kinds() -> (tempfile::TempDir, SharedStore) {
        let (dir, store) = store_with_events(1);
        store
            .with(|store| {
                store.enqueue_subtitle_batch(&subtitle_batch())?;
                store.enqueue_ai_analysis(&analysis_report())?;
                Ok(())
            })
            .unwrap();
        (dir, store)
    }

    fn paths(seen: &[(String, String, String)]) -> Vec<&str> {
        seen.iter().map(|(path, _, _)| path.as_str()).collect()
    }

    /// 三类数据各发各的接口，都带节点令牌，送达后各自标记为已发送。
    #[tokio::test]
    async fn each_kind_is_posted_to_its_own_endpoint_and_marked_sent() {
        let (base, seen, server) = mock_hub(StatusCode::OK).await;
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_all_kinds();

        assert_eq!(uploader.flush(&store).await.unwrap(), 3);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(
                paths(&seen),
                ["/api/v1/batches", "/api/v1/subtitles", "/api/v1/analyses"]
            );
            // 三次请求带的都是节点令牌。
            assert!(seen
                .iter()
                .all(|(_, authorization, _)| authorization == "Bearer lln_token"));
            // 正文原样送达：能按各自的类型解析回同一个载荷。
            let batch: liveloom_contract::Batch = serde_json::from_str(&seen[0].2).unwrap();
            assert_eq!(batch.events.len(), 1);
            let subtitles: crate::pipeline::SubtitleBatch =
                serde_json::from_str(&seen[1].2).unwrap();
            assert_eq!(subtitles, subtitle_batch());
            let report: crate::pipeline::AiAnalysisReport =
                serde_json::from_str(&seen[2].2).unwrap();
            assert_eq!(report, analysis_report());
        }

        let status = store.with(|store| store.status()).unwrap();
        assert_eq!(status["sent_batches"], 3);
        assert_eq!(status["pending_batches"], 0);
        assert_eq!(status["sent_subtitle_batches"], 1);
        assert_eq!(status["sent_ai_reports"], 1);
        assert!(status["upload_error"].is_null());

        // 都发完了：下一轮无事可做，也不会再发请求。
        assert_eq!(uploader.flush(&store).await.unwrap(), 0);
        assert_eq!(seen.lock().unwrap().len(), 3);
        server.abort();
    }

    /// 假的中心站：状态码由请求路径决定，并记下 (路径, Authorization, 正文)。
    async fn mock_hub_by_path<F>(
        status_for: F,
    ) -> (
        String,
        Arc<Mutex<Vec<(String, String, String)>>>,
        JoinHandle<()>,
    )
    where
        F: Fn(&str) -> StatusCode + Send + Sync + 'static,
    {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        // axum 的 handler 必须可克隆：把按路径分发的闭包放进 Arc。
        let status_for = Arc::new(status_for);
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| async move {
                let authorization = headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let path = uri.path().to_string();
                recorder
                    .lock()
                    .unwrap()
                    .push((path.clone(), authorization, body));
                status_for(&path).into_response()
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                panic!("mock hub failed: {error}");
            }
        });
        (base, seen, server)
    }

    /// 某个接口出问题只影响它自己那一类数据：其余两类照常上传。
    #[tokio::test]
    async fn a_failing_stage2_endpoint_does_not_block_the_other_kinds() {
        // 老版本中心站没有字幕接口：/api/v1/subtitles 回 404，其它接口正常。
        let (base, seen, server) = mock_hub_by_path(|path| {
            if path == "/api/v1/subtitles" {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            }
        })
        .await;
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_all_kinds();

        let error = uploader.flush(&store).await.unwrap_err().to_string();
        assert!(error.contains("404"), "{error}");
        assert!(error.contains("Subtitle batch"), "{error}");
        // 三类都试过了；弹幕批次和 AI 报告已送达。
        assert_eq!(
            paths(&seen.lock().unwrap()),
            ["/api/v1/batches", "/api/v1/subtitles", "/api/v1/analyses"]
        );
        let status = store.with(|store| store.status()).unwrap();
        assert_eq!(status["sent_batches"], 2);
        assert_eq!(status["sent_subtitle_batches"], 0);
        assert_eq!(status["sent_ai_reports"], 1);
        // 字幕批次留在队列里等下一轮，在途标记已放开，能重新取走。
        assert_eq!(status["pending_subtitle_batches"], 1);
        assert!(status["upload_error"]
            .as_str()
            .is_some_and(|reason| reason.contains("404")));
        assert!(store
            .with(|store| store.next_batch_of_kind(OutboxKind::SubtitleBatch))
            .unwrap()
            .is_some());
        server.abort();
    }

    /// Stage 2 的载荷被中心站判定为不可收：标记为已拒绝、留在本地归档，不再重试。
    #[tokio::test]
    async fn rejected_stage2_payloads_are_kept_locally_and_not_retried() {
        let (base, _, server) = mock_hub_by_path(|path| {
            if path == "/api/v1/analyses" {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::OK
            }
        })
        .await;
        let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
            .unwrap()
            .unwrap();
        let (_dir, store) = store_with_all_kinds();

        let error = uploader.flush(&store).await.unwrap_err().to_string();
        assert!(
            error.contains("rejected batches retained locally"),
            "{error}"
        );
        let status = store.with(|store| store.status()).unwrap();
        assert_eq!(status["rejected_ai_reports"], 1);
        assert_eq!(status["pending_ai_reports"], 0);
        assert_eq!(status["sent_batches"], 2);
        assert_eq!(status["rejected_batches"], 1);
        assert_eq!(
            store
                .with(|store| store.next_batch_of_kind(OutboxKind::AiAnalysis))
                .unwrap(),
            None
        );
        server.abort();
    }

    /// 字幕接口上的令牌被拒或服务端出错：字幕批次原样留在队列里等重发。
    #[tokio::test]
    async fn stage2_kinds_survive_rejected_tokens_and_server_errors() {
        for status_code in [StatusCode::UNAUTHORIZED, StatusCode::BAD_GATEWAY] {
            let (base, _, server) = mock_hub_by_path(move |path| {
                if path.starts_with("/api/v1/subtitles") || path.starts_with("/api/v1/analyses") {
                    status_code
                } else {
                    StatusCode::OK
                }
            })
            .await;
            let uploader = Uploader::from_settings(&settings(&base, "lln_token"))
                .unwrap()
                .unwrap();
            let (_dir, store) = store_with_all_kinds();

            let error = uploader.flush(&store).await.unwrap_err().to_string();
            // 错误里带着状态码（401 是专门的令牌被拒文案，其余是原始状态行）。
            let code = status_code.as_u16().to_string();
            assert!(error.contains(&code), "{error}");
            let status = store.with(|store| store.status()).unwrap();
            // 弹幕批次不受影响；两类 Stage 2 数据都还在队列里。
            assert_eq!(status["sent_batches"], 1);
            assert_eq!(status["pending_subtitle_batches"], 1);
            assert_eq!(status["pending_ai_reports"], 1);
            // 在途标记已清：下一轮两类都能重新取走重发。
            assert!(store
                .with(|store| store.next_batch_of_kind(OutboxKind::SubtitleBatch))
                .unwrap()
                .is_some());
            assert!(store
                .with(|store| store.next_batch_of_kind(OutboxKind::AiAnalysis))
                .unwrap()
                .is_some());
            server.abort();
        }
    }
}
