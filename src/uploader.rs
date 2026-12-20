//! 上传：把本地 outbox 里的弹幕批次补传给中心站。
//!
//! 先落盘再上传：网络中断时数据留在本地，恢复后自动补传。上传器只做
//! 「取一批、发一批、记结果」三件事，每一件都只在一瞬间持有数据库锁——
//! 等中心站响应的时候锁是放开的，中心站再慢也不会卡住房间的录制。
//!
//! 中心站怎么拒绝，这里就怎么记：
//!
//! - 2xx：已送达，从待发队列移走（本地归档保留）；
//! - 401：节点令牌被拒。批次留在队列里，停下等人处理令牌；
//! - 400 / 409 / 410 / 413 / 422：载荷有问题，重发多少次都一样。标记为「已拒绝」
//!   留在本地归档，不再重试；
//! - 其它状态码与网络错误：批次留在队列里，下一轮重发。

use anyhow::{bail, ensure, Context, Result};
use reqwest::{Client, StatusCode, Url};
use tracing::warn;

use crate::hub::HubEndpoint;
use crate::pipeline::Secret;
use crate::store::{RuntimeSettings, SharedStore};

const MISSING_TOKEN: &str = "set LIVELOOM_NODE_TOKEN to the credential issued for this node";

/// 中心站明确表示「这批数据不收」的状态码。
const REJECTED_STATUSES: [u16; 5] = [400, 409, 410, 413, 422];

/// 只上传弹幕批次（[`crate::pipeline::OutboxKind::Batch`]）的客户端。
///
/// 字幕批次与 AI 报告在 Stage 2 会有各自的上传路径。
#[derive(Clone)]
pub struct Uploader {
    client: Client,
    url: Url,
    token: Secret,
}

impl std::fmt::Debug for Uploader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 手写 Debug：令牌只以打码形式出现。
        f.debug_struct("Uploader")
            .field("url", &self.url)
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
            url: endpoint.batches_url(),
            token: Secret::from_raw(token),
        })
    }

    /// 批次上传地址。
    pub fn batches_url(&self) -> &Url {
        &self.url
    }

    fn bearer(&self) -> &str {
        self.token.expose().unwrap_or("")
    }

    /// 把 outbox 里能发的批次都发一遍，返回送达的批数。
    ///
    /// 失败时在途标记会被清掉、错误写进 `recorder_status.upload_error`：
    /// 批次留在队列里等下一轮，不会因为一次失败就永远取不走。
    pub async fn flush(&self, store: &SharedStore) -> Result<usize> {
        let result = self.send_batches(store).await;
        if let Err(error) = &result {
            // 收尾失败不能盖掉原始错误：原始错误才是用户需要看到的。
            let _ = store.with(|store| store.release_inflight());
            let _ = store.with(|store| store.upload_failed(&format!("{error:#}")));
        }
        result
    }

    async fn send_batches(&self, store: &SharedStore) -> Result<usize> {
        let mut sent = 0;
        let mut rejected = 0;
        loop {
            // 取批次：只在 next_batch 这一刻持锁。
            let Some((id, body)) = store.with(|store| store.next_batch())? else {
                break;
            };
            // 发送：不持锁。inflight 标记保证这一批不会被并发的上传器重复取走。
            let status = self
                .client
                .post(self.url.clone())
                .bearer_auth(self.bearer())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
                .send()
                .await
                .map_err(reqwest::Error::without_url)?
                .status();
            // 记结果：再持一次锁。
            if status.is_success() {
                store.with(|store| store.acknowledged(&id))?;
                sent += 1;
            } else if status == StatusCode::UNAUTHORIZED {
                bail!("Node credential rejected (401). Batch {id} retained for retry");
            } else if REJECTED_STATUSES.contains(&status.as_u16()) {
                store.with(|store| store.rejected(&id, status.as_u16()))?;
                warn!("batch {id} rejected ({status}); retained in local archive");
                rejected += 1;
            } else {
                bail!("batch {id} upload returned {status}; retained for retry");
            }
        }
        ensure!(
            rejected == 0,
            "{rejected} rejected batches retained locally"
        );
        Ok(sent)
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
}
