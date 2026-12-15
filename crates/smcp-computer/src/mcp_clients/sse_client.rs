/**
* 文件名: sse_client
* 作者: JQQ
* 创建日期: 2025/12/15
* 最后修改日期: 2025/12/15
* 版权: 2023 JQQ. All rights reserved.
* 依赖: tokio, reqwest, eventsource-client, serde_json
* 描述: SSE类型的MCP客户端实现
*/
use super::base_client::BaseMCPClient;
use super::model::*;
use super::{ResourceCache, SubscriptionManager};
use async_trait::async_trait;
use es::Client as EsClient;
use eventsource_client as es;
use futures::stream::{Stream, StreamExt};
use serde_json;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// SSE 常驻流任务的关闭等待上限（超时后 abort 兜底，仍会 await 到任务真正结束）。
/// Bounded join for the SSE stream task; on timeout it is aborted and awaited to completion.
const SSE_STREAM_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// 单条 SSE lifecycle POST（shutdown/exit）的上限（#267 S4）。投递在后台任务中进行，
/// 不阻塞 disconnect；失败只 warn。
const SSE_LIFECYCLE_POST_TIMEOUT: Duration = Duration::from_secs(1);

/// disconnect 在关闭 SSE 流之前等待 lifecycle 消息「下发完成」的有界窗口（#267 S4 审查 🟡1）。
///
/// 服务端可能在 GET 流关闭后失效 POST endpoint（→ shutdown/exit 404）；健康服务器毫秒级完成
/// 下发，慢服务器最多等此窗口，其后仍由后台任务继续投递（best-effort）。
const SSE_LIFECYCLE_DISPATCH_WINDOW: Duration = Duration::from_millis(500);

/// 单次 SSE 连接的任务所有权 / Ownership of one SSE stream-task generation.
struct SseStreamOwner {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    /// 该任务所属的流代际（#322）：与 `stream_generation` 比对区分「自然结束」与「主动 teardown」。
    generation: u64,
}

/// SSE MCP客户端 / SSE MCP client
pub struct SseMCPClient {
    /// 基础客户端 / Base client
    base: BaseMCPClient<SseServerParameters>,
    /// HTTP客户端 / HTTP client
    http_client: reqwest::Client,
    /// 请求发送器 / Request sender
    request_tx: Arc<Mutex<Option<mpsc::UnboundedSender<serde_json::Value>>>>,
    /// 响应接收器 / Response receiver
    response_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<serde_json::Value>>>>,
    /// 会话ID / Session ID
    session_id: Arc<Mutex<Option<String>>>,
    /// initialize 时缓存的 server `resources` 能力声明（INT-04 #78）。`None` = 未初始化/未知；
    /// 供 `list_resources_page` 的 4015 预检，使 sse 的能力语义与 stdio 一致。
    /// Cached `resources` capability from initialize; drives the 4015 pre-check in `list_resources_page`.
    capabilities_resources: Arc<Mutex<Option<bool>>>,
    /// SSE 服务器告知的 POST 端点 URL
    endpoint_url: Arc<Mutex<Option<String>>>,
    /// 订阅管理器 / Subscription manager
    subscription_manager: SubscriptionManager,
    /// 资源缓存 / Resource cache
    resource_cache: ResourceCache,
    /// 资源更新通知发送器 / Resource update notification sender
    update_tx: Arc<Mutex<Option<mpsc::UnboundedSender<ResourceUpdate>>>>,
    /// 运行期变化通知上报接缝（#106，None=不转发）/ runtime change-notification seam。
    notify: Option<ClientNotifyCtx>,
    /// SSE 常驻流任务所有权（std Mutex：`Drop` 需同步 take；take 后立即释放，不跨 await）/
    /// ownership of the SSE stream task（std Mutex so Drop can take it synchronously）.
    stream_owner: StdMutex<Option<SseStreamOwner>>,
    /// lifecycle 投递 supervisor（#267 S4）：单任务、去重——新的 supervisor 在同一临界区内
    /// take/abort 旧的，避免并发 disconnect 无界累积后台任务。
    ///
    /// **`Drop` 刻意不 abort 本任务**：manager 的 stop 路径在 `disconnect` 返回后立即释放最后一个
    /// Arc，abort 会把 fire-and-forget 的 shutdown/exit 投递静默掐断（exit 通常尚未发出）。
    /// 任务自持有界（≤2×1s）且只持克隆，允许短暂超出 client 生命周期。
    lifecycle_task: StdMutex<Option<JoinHandle<()>>>,
    /// 每连接代际：shutdown 递增使旧任务的写入失效 / per-connection generation for stale-write fencing.
    stream_generation: Arc<AtomicU64>,
    /// 连接代际（#267 S4 审查 🟡2）：**仅新连接**递增；lifecycle supervisor 捕获它并在每条
    /// POST 前校验。作用域限定：只覆盖**同一 client 实例**的 disconnect→connect；已发出的
    /// in-flight POST 不可收回，manager stop→start 新建 client 的跨实例迟到 POST 是既有已声明
    /// 边界（见 `spawn_lifecycle_notifications`），不构成普遍保证。
    connection_epoch: Arc<AtomicU64>,
    /// lifecycle POST 单条上限（生产 `SSE_LIFECYCLE_POST_TIMEOUT`；单测可注入长值以消除时序假设）。
    lifecycle_post_timeout: Duration,
    /// start 与 shutdown 互斥（防 shutdown 落在 spawn 与 store 之间）/ serializes start vs shutdown.
    stream_lifecycle: Mutex<()>,
    /// endpoint 就绪等待上限（生产 10s；单测可缩短）/ endpoint readiness timeout (tests may shorten).
    endpoint_ready_timeout: Duration,
}

/// 资源更新通知
#[derive(Debug, Clone)]
pub struct ResourceUpdate {
    /// 资源 URI
    pub uri: String,
    /// 新数据
    pub data: serde_json::Value,
    /// 版本号
    pub version: u64,
}

/// 把一条 SSE 事件 JSON 分类为可转发的 MCP 变化通知（#106）。纯函数，供 SSE 流任务调用 + 单测覆盖。
///
/// - `Some(kind)`：三类标准 MCP 通知（`notifications/tools/list_changed` /
///   `notifications/resources/list_changed` / `notifications/resources/updated`）及本仓历史非标准命名
///   `resources/update` —— 应转发给 Computer 消费者任务；
/// - `None`：非通知（JSON-RPC 响应 / 带 id 的服务器请求）或未识别的通知 method —— 不转发到 A2C channel。
///
/// 修复要点：取代历史 `method.contains("update")` 松散匹配 + 把带 method 的消息误投进 response 通道
/// （破坏请求/响应关联）的做法——仅精确识别的通知才转发，且不再污染 response 通道。
pub(crate) fn classify_sse_notification(value: &serde_json::Value) -> Option<McpChangeKind> {
    let method = value.get("method")?.as_str()?;
    match method {
        "notifications/tools/list_changed" => Some(McpChangeKind::ToolListChanged),
        "notifications/resources/list_changed" => Some(McpChangeKind::ResourceListChanged),
        "notifications/resources/updated" | "resources/update" => {
            let uri = value
                .get("params")
                .and_then(|p| p.get("uri"))
                .and_then(|u| u.as_str())
                .unwrap_or_default()
                .to_string();
            Some(McpChangeKind::ResourceUpdated { uri })
        }
        _ => None,
    }
}

impl std::fmt::Debug for SseMCPClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseMCPClient")
            .field("url", &self.base.params.url)
            .field("headers", &self.base.params.headers)
            .field("state", &self.base.state())
            .finish()
    }
}

impl SseMCPClient {
    /// 创建新的SSE客户端 / Create new SSE client
    pub fn new(params: SseServerParameters) -> Self {
        let http_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("Failed to create HTTP client");

        Self {
            base: BaseMCPClient::new(params),
            http_client,
            request_tx: Arc::new(Mutex::new(None)),
            response_rx: Arc::new(Mutex::new(None)),
            session_id: Arc::new(Mutex::new(None)),
            capabilities_resources: Arc::new(Mutex::new(None)),
            endpoint_url: Arc::new(Mutex::new(None)),
            subscription_manager: SubscriptionManager::new(),
            resource_cache: ResourceCache::new(Duration::from_secs(60)), // 默认 60 秒 TTL
            update_tx: Arc::new(Mutex::new(None)),
            notify: None,
            stream_owner: StdMutex::new(None),
            lifecycle_task: StdMutex::new(None),
            stream_generation: Arc::new(AtomicU64::new(0)),
            connection_epoch: Arc::new(AtomicU64::new(0)),
            lifecycle_post_timeout: SSE_LIFECYCLE_POST_TIMEOUT,
            stream_lifecycle: Mutex::new(()),
            endpoint_ready_timeout: Duration::from_secs(10),
        }
    }

    /// 注入运行期变化通知上报接缝（#106）/ attach the runtime change-notification seam。
    ///
    /// 由 [`client_factory`](super::utils::client_factory) 在 manager 启动客户端时调用；须在 `connect` 前设置
    /// （SSE 常驻流任务据此把服务器主动通知转成 [`McpServerNotification`] 上报）。
    pub fn with_notify(mut self, notify: Option<ClientNotifyCtx>) -> Self {
        self.notify = notify;
        self
    }

    /// 发送JSON-RPC请求 / Send JSON-RPC request
    async fn send_request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, MCPClientError> {
        // #322 S5：入口先做一次惰性自然死亡检测（不持任何通道锁）。
        self.note_stream_end_if_natural().await;

        let mut request_body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
        });

        if let Some(p) = params {
            request_body["params"] = p;
        }

        // 通知类消息不需要等待响应 / Notifications don't need a response
        let is_notification = method.starts_with("notifications/");

        // 仅非 notification 时添加请求ID / Only add request ID for non-notifications
        if !is_notification {
            let request_id = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            request_body["id"] = serde_json::Value::Number(serde_json::Number::from(request_id));
        }

        debug!("Sending SSE request: {}", request_body);

        // 通过SSE发送请求 / Send request via SSE
        let send_error = {
            let tx = self.request_tx.lock().await;
            match tx.as_ref() {
                Some(tx) => tx.send(request_body.clone()).err(),
                None => {
                    return Err(MCPClientError::ConnectionError(
                        "SSE connection not established".to_string(),
                    ))
                }
            }
        };
        if let Some(error) = send_error {
            // 释放 request_tx guard 后再检查 stream_owner（锁序：channel 先于 owner）。
            self.note_stream_end_if_natural().await;
            return Err(MCPClientError::ConnectionError(format!(
                "Failed to send request: {}",
                error
            )));
        }

        if is_notification {
            return Ok(serde_json::json!({}));
        }

        // 等待响应（带超时）/ Wait for response (with timeout)
        let recv_result = {
            let mut rx = self.response_rx.lock().await;
            match rx.as_mut() {
                Some(receiver) => {
                    tokio::time::timeout(Duration::from_secs(30), receiver.recv()).await
                }
                None => {
                    return Err(MCPClientError::ConnectionError(
                        "Response channel not established".to_string(),
                    ))
                }
            }
        };
        match recv_result {
            Ok(Some(response)) => {
                debug!("Received SSE response: {}", response);
                Ok(response)
            }
            Ok(None) => {
                // 释放 response_rx guard 后再检查 stream_owner（避免与 shutdown_stream 的
                // owner → channels 锁序构成 ABBA）。
                self.note_stream_end_if_natural().await;
                Err(MCPClientError::ConnectionError(
                    "Response channel closed".to_string(),
                ))
            }
            Err(_) => Err(MCPClientError::TimeoutError(
                "SSE response timed out after 30s".to_string(),
            )),
        }
    }

    /// 后台投递 shutdown→exit（#267 S4，fire-and-forget）。
    ///
    /// - 顺序固定 shutdown→exit，每条 `SSE_LIFECYCLE_POST_TIMEOUT` 上限，失败只 warn。
    /// - 单 supervisor 去重：take/abort/spawn/store 在**同一 std Mutex 临界区**内完成（无 await），
    ///   并发 disconnect 不会各自 spawn。
    /// - 连接代际闸门：捕获 `connection_epoch`，每条 POST 前校验——重连后旧 supervisor 不再投递，
    ///   迟到的 exit 不会打到新会话。
    /// - 返回「两条消息下发尝试结束」信号，供 disconnect 的有界下发窗口使用；任务被顶替/中止时
    ///   信号以 Err 结束（窗口立即放行）。
    ///
    /// 边界（best-effort）：进程在 disconnect 后立即退出可能丢消息；对端极慢时超窗的 POST 由后台
    /// 任务继续尝试。
    async fn spawn_lifecycle_notifications(&self) -> tokio::sync::oneshot::Receiver<()> {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let Some(endpoint) = self.endpoint_url.lock().await.clone() else {
            debug!("Skip SSE lifecycle messages: endpoint not established");
            return done_rx;
        };
        let http_client = self.http_client.clone();
        let headers = self.base.params.headers.clone();
        let post_timeout = self.lifecycle_post_timeout;
        let epoch = self.connection_epoch.load(Ordering::SeqCst);
        let connection_epoch = Arc::clone(&self.connection_epoch);
        let mut guard = self
            .lifecycle_task
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = guard.take() {
            previous.abort();
        }
        let task = tokio::spawn(async move {
            for method in ["shutdown", "exit"] {
                if connection_epoch.load(Ordering::SeqCst) != epoch {
                    debug!(
                        "Skip SSE {method}: a new connection superseded this lifecycle delivery"
                    );
                    break;
                }
                post_lifecycle_message(&http_client, &endpoint, &headers, method, post_timeout)
                    .await;
            }
            let _ = done_tx.send(());
        });
        *guard = Some(task);
        done_rx
    }

    /// 当前 SSE 流任务是否「自然结束」（#322 S5）。
    ///
    /// 需同时满足：仍是当前代际、未被主动取消（`cancel` 未置位，teardown 会先递增代际并取消）、
    /// join handle 已结束。三者缺一都可能把主动 teardown 误判为自然死亡。
    fn stream_task_ended_naturally(&self) -> bool {
        let current = self.stream_generation.load(Ordering::SeqCst);
        let owner = self.stream_owner.lock().unwrap_or_else(|e| e.into_inner());
        owner.as_ref().is_some_and(|owner| {
            owner.generation == current && !owner.cancel.is_cancelled() && owner.task.is_finished()
        })
    }

    /// 惰性自然死亡检测（#322 S5）：仅当 live 为 Connected 且流任务自然结束时置 Error。
    ///
    /// 调用方不得持有 `request_tx` / `response_rx` 锁（`shutdown_stream_locked` 的锁序是
    /// `stream_owner → channels`，反向持锁会构成 ABBA）。
    async fn note_stream_end_if_natural(&self) {
        if self.base.get_state().await != ClientState::Connected {
            return;
        }
        // 与 start_sse_connection / shutdown_stream 串行：持 stream_lifecycle 后复查代际再 CAS，
        // 避免旧流任务的自然结束误把重连后的新代 stream 标为 Error。
        let _lifecycle = self.stream_lifecycle.lock().await;
        if self.stream_task_ended_naturally() {
            self.base.mark_error_if_connected().await;
        }
    }

    /// 结束当前 SSE 流任务并清空全部连接态（#254 S2）。
    ///
    /// 前置条件：调用方持有 `stream_lifecycle`。先递增代际使旧任务写入失效，再取消并有界等待；
    /// 超时 abort 后**仍 await 到任务真正结束**，最后才清共享字段——`abort()` 非同步，若提前清，
    /// 正在 poll 的旧任务可能在 clear 之后把陈旧 `endpoint_url` 写回来。
    async fn shutdown_stream_locked(&self) {
        self.stream_generation.fetch_add(1, Ordering::SeqCst);
        let owner = self
            .stream_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(owner) = owner {
            owner.cancel.cancel();
            let mut task = owner.task;
            if tokio::time::timeout(SSE_STREAM_SHUTDOWN_TIMEOUT, &mut task)
                .await
                .is_err()
            {
                task.abort();
                // 确认任务真正结束（abort 只是取消 future 的下一次 poll）。
                let _ = task.await;
            }
        }

        *self.request_tx.lock().await = None;
        *self.response_rx.lock().await = None;
        *self.endpoint_url.lock().await = None;
        *self.session_id.lock().await = None;
        *self.capabilities_resources.lock().await = None;
        // teardown 清资源缓存：断连后旧 server 的 resources 不得继续被当作可用数据（#254 复审）。
        self.resource_cache.clear().await;
    }

    /// 取 `stream_lifecycle` 后执行 [`Self::shutdown_stream_locked`]。
    async fn shutdown_stream(&self) {
        let _lifecycle = self.stream_lifecycle.lock().await;
        self.shutdown_stream_locked().await;
    }

    /// 启动SSE连接 / Start SSE connection
    async fn start_sse_connection(&self) -> Result<(), MCPClientError> {
        // #254 S2：同一 client 重连只保留一条流——先清退上一代（幂等），再开新代。
        let _lifecycle = self.stream_lifecycle.lock().await;
        // #267 S4 审查 🟡2：新连接代际使旧的 lifecycle 投递失效（迟到 exit 不得打到新会话）。
        self.connection_epoch.fetch_add(1, Ordering::SeqCst);
        self.shutdown_stream_locked().await;
        let generation = self.stream_generation.load(Ordering::SeqCst);

        let url = &self.base.params.url;

        // 直接使用原始 URL，不拼接 ?events=true
        let mut builder = es::ClientBuilder::for_url(url)
            .map_err(|e| MCPClientError::ConnectionError(format!("Invalid SSE URL: {:?}", e)))?;

        // 添加headers / Add headers
        for (key, value) in &self.base.params.headers {
            builder = builder.header(key, value).map_err(|e| {
                MCPClientError::ConnectionError(format!("Failed to add header {}: {:?}", key, e))
            })?;
        }

        // 创建通信通道 / Create communication channels
        let (request_tx, request_rx) = mpsc::unbounded_channel::<serde_json::Value>();
        let (response_tx, response_rx) = mpsc::unbounded_channel::<serde_json::Value>();

        *self.request_tx.lock().await = Some(request_tx);
        *self.response_rx.lock().await = Some(response_rx);

        // 克隆资源缓存和更新通知发送器，用于 SSE 事件处理
        let resource_cache = self.resource_cache.clone();
        let update_tx = self.update_tx.clone();
        let endpoint_url = self.endpoint_url.clone();
        let base_url = url.clone();
        let http_client = self.http_client.clone();
        let headers = self.base.params.headers.clone();
        // #106：把服务器主动通知上报给 Computer 消费者任务（None=不转发）。
        let notify = self.notify.clone();

        // 启动SSE事件处理任务 / Start SSE event handling task
        // Plain HTTP must not initialize a TLS connector. On macOS, doing so loads the platform
        // certificate store and concurrent local clients can block or fail with errSecIO (-36).
        // This also keeps non-success POST handling on the prompt-error path covered by the
        // integration suite instead of waiting for the SSE connection timeout.
        let stream: Pin<Box<dyn Stream<Item = Result<es::SSE, es::Error>> + Send + Sync>> =
            if url::Url::parse(url).is_ok_and(|parsed| parsed.scheme() == "http") {
                builder.build_http().stream()
            } else {
                builder.build().stream()
            };

        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let stream_generation = Arc::clone(&self.stream_generation);
        let task = tokio::spawn(async move {
            let mut stream = Box::pin(stream);
            let mut request_rx = Box::pin(request_rx);

            loop {
                // 取消检查放在 loop 顶部：teardown 命中后即使 select 先被高频流事件唤醒，也会在
                // 下一轮立即退出。**不要**用 `biased` 固定 cancel→stream→request 顺序——流持续就绪时
                // request_rx 永不轮询，call_tool/list_tools 会全部饿死到 30s 超时（#254 复审 🔴）。
                // 公平轮询 + 顶部复查同时消除「所有分支 disabled」panic。
                if task_cancel.is_cancelled() {
                    break;
                }
                tokio::select! {
                    _ = task_cancel.cancelled() => break,
                    // 处理SSE事件 / Handle SSE events
                    event_result = stream.next() => {
                        if stream_generation.load(Ordering::SeqCst) != generation {
                            break;
                        }
                        // #322：服务端正常关闭 GET 流时 `next()` 返回 None；旧写法
                        // `Some(event_result) = ...` 会让分支被禁用、任务永久挂起，自然死亡无法被检测。
                        let Some(event_result) = event_result else {
                            debug!("SSE stream ended (server closed GET stream)");
                            break;
                        };
                        match event_result {
                            Ok(event) => {
                                debug!("Received SSE event: {:?}", event);

                                match event {
                                    es::SSE::Event(event_data) => {
                                        // 处理 endpoint 事件 / Handle endpoint event
                                        if event_data.event_type == "endpoint" {
                                            let endpoint = event_data.data.trim();
                                            // 支持相对路径 / Support relative paths
                                            let resolved = resolve_endpoint_url(&base_url, endpoint);
                                            // 代际校验必须在持锁后、写入前（锁外检查仍可与 shutdown 竞争）。
                                            let mut guard = endpoint_url.lock().await;
                                            if stream_generation.load(Ordering::SeqCst) != generation {
                                                break;
                                            }
                                            info!("SSE endpoint resolved: {}", resolved);
                                            *guard = Some(resolved);
                                            drop(guard);
                                            continue;
                                        }

                                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&event_data.data) {
                                            // 分类 MCP 服务器→客户端消息（#106）：已识别的变化通知转发 A2C channel、
                                            // 绝不投 response_tx（修历史误投通知进响应通道 → 请求/响应关联错乱）；
                                            // 未识别的 notifications/* 忽略；其余（响应 / 带 id 的服务器请求）维持路由。
                                            match classify_sse_notification(&value) {
                                                Some(kind) => {
                                                    // resources/updated：保留既有内部缓存刷新（历史 resources/update 携带 data 时）。
                                                    if let McpChangeKind::ResourceUpdated { uri } = &kind {
                                                        if !uri.is_empty() {
                                                            if let Some(data) = value.get("params").and_then(|p| p.get("data")) {
                                                                // 前置代际校验：陈旧代不得再写资源缓存（#254 复审）。
                                                                if stream_generation.load(Ordering::SeqCst) != generation {
                                                                    break;
                                                                }
                                                                let _ = resource_cache.refresh(uri, data.clone()).await;
                                                                // 代际复查：refresh 期间可能已 teardown / 换代。
                                                                if stream_generation.load(Ordering::SeqCst) != generation {
                                                                    break;
                                                                }
                                                                if let Some(tx) = update_tx.lock().await.as_ref() {
                                                                    let _ = tx.send(ResourceUpdate {
                                                                        uri: uri.clone(),
                                                                        data: data.clone(),
                                                                        version: 1,
                                                                    });
                                                                }
                                                            }
                                                        }
                                                    }
                                                    // 代际复查：上面的 await（update_tx 锁）期间可能已被新一代接管。
                                                    if stream_generation.load(Ordering::SeqCst) != generation {
                                                        break;
                                                    }
                                                    debug!("SSE MCP notification forwarded: {:?}", kind);
                                                    if let Some(n) = &notify {
                                                        n.notify(kind);
                                                    }
                                                }
                                                None => {
                                                    let is_unhandled_notification = value
                                                        .get("method")
                                                        .and_then(|m| m.as_str())
                                                        .map(|m| m.starts_with("notifications/"))
                                                        .unwrap_or(false);
                                                    if is_unhandled_notification {
                                                        debug!("SSE: ignoring unhandled MCP notification");
                                                    } else {
                                                        // JSON-RPC 响应 或 带 id 的服务器请求 → response channel（维持历史）。
                                                        let _ = response_tx.send(value);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    es::SSE::Comment(_) => {
                                        debug!("Received SSE comment");
                                    }
                                    es::SSE::Connected(_) => {
                                        debug!("SSE connection established");
                                    }
                                }
                            }
                            Err(e) => {
                                error!("SSE event error: {:?}", e);
                                break;
                            }
                        }
                    }

                    // 处理请求发送 / Handle request sending via HTTP POST
                    Some(request) = request_rx.recv() => {
                        if stream_generation.load(Ordering::SeqCst) != generation {
                            break;
                        }
                        debug!("Sending request via HTTP POST: {}", request);

                        let post_url = match endpoint_url.lock().await.clone() {
                            Some(url) => url,
                            None => {
                                error!("No endpoint URL available for POST request");
                                continue;
                            }
                        };

                        let mut req = http_client.post(&post_url)
                            .header("Content-Type", "application/json");

                        // 添加用户配置的 headers
                        for (key, value) in &headers {
                            req = req.header(key, value);
                        }

                        match req.json(&request).send().await {
                            Ok(resp) => {
                                if resp.status().is_success() {
                                    // 检查 Content-Type，如果是 JSON 直接解析为响应
                                    let ct = resp.headers()
                                        .get("content-type")
                                        .and_then(|v| v.to_str().ok())
                                        .unwrap_or("")
                                        .to_string();

                                    if ct.contains("application/json") {
                                        match resp.json::<serde_json::Value>().await {
                                            Ok(json_resp) => {
                                                let _ = response_tx.send(json_resp);
                                            }
                                            Err(e) => {
                                                error!("Failed to parse POST JSON response: {}", e);
                                                let error_json = serde_json::json!({
                                                    "jsonrpc": "2.0",
                                                    "error": {
                                                        "code": -32603,
                                                        "message": format!("Failed to parse POST JSON response: {}", e)
                                                    }
                                                });
                                                let _ = response_tx.send(error_json);
                                            }
                                        }
                                    }
                                    // 如果是 SSE 响应，数据会通过 SSE stream 返回，无需在此处理
                                } else {
                                    let status = resp.status();
                                    error!("POST request failed with status: {}", status);
                                    let error_json = serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "error": {
                                            "code": -32603,
                                            "message": format!("POST request failed with status: {}", status)
                                        }
                                    });
                                    let _ = response_tx.send(error_json);
                                }
                            }
                            Err(e) => {
                                // Log full error chain
                                let mut error_msg = format!("Failed to send POST request: {}", e);
                                {
                                    use std::error::Error as StdError;
                                    let mut source = e.source();
                                    while let Some(cause) = source {
                                        error_msg.push_str(&format!("\n  Caused by: {}", cause));
                                        source = cause.source();
                                    }
                                }
                                error!("{}", error_msg);
                                let error_json = serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "error": {
                                        "code": -32603,
                                        "message": error_msg
                                    }
                                });
                                let _ = response_tx.send(error_json);
                            }
                        }
                    }
                }
            }
        });

        *self.stream_owner.lock().unwrap_or_else(|e| e.into_inner()) = Some(SseStreamOwner {
            cancel,
            task,
            generation,
        });

        Ok(())
    }

    /// 初始化会话 / Initialize session
    async fn initialize_session(&self) -> Result<(), MCPClientError> {
        let params = serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": {},
                "resources": {}
            },
            "clientInfo": {
                "name": "a2c-smcp-rust",
                "version": "0.1.0"
            }
        });

        let response = self.send_request("initialize", Some(params)).await?;

        // 检查响应 / Check response
        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "Initialize error: {}",
                error
            )));
        }

        // 无 `result` 即无合法 InitializeResult → 视为初始化失败（与 stdio rmcp 握手"无 InitializeResult
        // 即连接失败"对齐），消除"已连接但能力未捕获 → 误判 4015"的窄路径（#78 fix-review）。
        let Some(result) = response.get("result") else {
            return Err(MCPClientError::ProtocolError(
                "Initialize response missing 'result' (no valid InitializeResult)".to_string(),
            ));
        };
        if let Some(session_id) = result.get("sessionId").and_then(|v| v.as_str()) {
            *self.session_id.lock().await = Some(session_id.to_string());
        }
        // 缓存 server 的 `resources` 能力声明，供 list_resources_page 的 4015 预检（INT-04 #78）。
        *self.capabilities_resources.lock().await =
            Some(super::utils::server_declares_resources(result));

        // 发送initialized通知 / Send initialized notification
        self.send_request("notifications/initialized", Some(serde_json::json!({})))
            .await?;

        info!("SSE session initialized successfully");
        Ok(())
    }

    /// server 是否声明 `resources` 能力（initialize 时缓存）。未知/未初始化 → `false`（默认拒绝，对齐
    /// stdio `peer_info` 预检）。Whether the server declared `resources`; unknown → false (default-deny).
    async fn supports_resources(&self) -> bool {
        self.capabilities_resources.lock().await.unwrap_or(false)
    }

    // ========== 订阅管理 API / Subscription Management API ==========

    /// 检查是否已订阅指定资源
    pub async fn is_subscribed(&self, uri: &str) -> bool {
        self.subscription_manager.is_subscribed(uri).await
    }

    /// 获取所有订阅的 URI 列表
    pub async fn get_subscriptions(&self) -> Vec<String> {
        self.subscription_manager.get_subscriptions().await
    }

    /// 获取订阅数量
    pub async fn subscription_count(&self) -> usize {
        self.subscription_manager.subscription_count().await
    }

    // ========== 资源缓存 API / Resource Cache API ==========

    /// 获取缓存的资源数据
    pub async fn get_cached_resource(&self, uri: &str) -> Option<serde_json::Value> {
        self.resource_cache.get(uri).await
    }

    /// 检查资源是否已缓存
    pub async fn has_cache(&self, uri: &str) -> bool {
        self.resource_cache.contains(uri).await
    }

    /// 获取缓存大小
    pub async fn cache_size(&self) -> usize {
        self.resource_cache.size().await
    }

    /// 清理过期的缓存
    pub async fn cleanup_cache(&self) -> usize {
        self.resource_cache.cleanup_expired().await
    }

    /// 获取所有缓存的 URI 列表
    pub async fn cache_keys(&self) -> Vec<String> {
        self.resource_cache.keys().await
    }

    // ========== 资源更新订阅 API / Resource Update Subscription API ==========

    /// 订阅资源更新通知
    ///
    /// 返回一个 receiver，可以用于接收资源更新通知
    pub async fn subscribe_to_updates(&self) -> mpsc::UnboundedReceiver<ResourceUpdate> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.update_tx.lock().await = Some(tx);
        rx
    }
}

/// 尽力投递一条 SSE lifecycle 消息（shutdown/exit）——直接 POST，不经流任务队列。
///
/// 由 [`SseMCPClient::spawn_lifecycle_notifications`] 的后台任务调用（#267 S4）：每条带调用方
/// 传入的下发上限（生产 `SSE_LIFECYCLE_POST_TIMEOUT`），失败只 warn 不向上传播；返回是否投递成功。
async fn post_lifecycle_message(
    http_client: &reqwest::Client,
    endpoint: &str,
    headers: &std::collections::HashMap<String, String>,
    method: &str,
    timeout: Duration,
) -> bool {
    let request_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "id": request_id,
    });
    let mut request = http_client
        .post(endpoint)
        .header("Content-Type", "application/json");
    for (key, value) in headers {
        request = request.header(key, value);
    }
    match tokio::time::timeout(timeout, request.json(&body).send()).await {
        Ok(Ok(response)) if response.status().is_success() => {
            debug!("SSE {method} posted");
            true
        }
        Ok(Ok(response)) => {
            warn!("SSE {method} rejected with status {}", response.status());
            false
        }
        Ok(Err(error)) => {
            warn!("Failed to send {method} request: {}", error);
            false
        }
        Err(_) => {
            warn!("Timed out posting {method} request");
            false
        }
    }
}

/// 解析 endpoint URL，支持相对路径
fn resolve_endpoint_url(base_url: &str, endpoint: &str) -> String {
    // 如果是绝对 URL 直接返回
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return endpoint.to_string();
    }
    // 用 url crate 解析相对路径
    if let Ok(base) = url::Url::parse(base_url) {
        if let Ok(resolved) = base.join(endpoint) {
            return resolved.to_string();
        }
    }
    // fallback: 简单拼接
    format!("{}{}", base_url.trim_end_matches('/'), endpoint)
}

impl Drop for SseMCPClient {
    fn drop(&mut self) {
        // #254 S2：Drop 不能 await——同步取消并 abort，避免 client 被直接 drop（clear_all / stale
        // retire）时流任务与 SSE 连接泄漏。正常 teardown 走 `shutdown_stream` 的有界等待。
        let owner = self
            .stream_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(owner) = owner {
            owner.cancel.cancel();
            owner.task.abort();
        }
        // #267 S4（审查 🔴）：**不要** abort `lifecycle_task`。manager 的 stop 路径在调用
        // `disconnect` 前已把 client 从 `active_clients` 移除、disconnect 返回后立即 drop 最后一个
        // Arc——若在此 abort，fire-and-forget 的 shutdown/exit 投递会在几十 ms 内被静默掐断
        //（exit 通常尚未发出）。该任务自持有界（≤2×1s）且只持 http_client/endpoint/headers 克隆，
        // 允许短暂超过 client 生命周期；放弃投递必须走 disconnect 内的显式 abort-previous 语义。
    }
}

#[async_trait]
impl MCPClientProtocol for SseMCPClient {
    fn state(&self) -> ClientState {
        self.base.state()
    }

    fn set_state_change_callback(
        &self,
        callback: Box<dyn Fn(ClientState, ClientState) + Send + Sync>,
    ) {
        self.base.set_state_change_callback(callback);
    }

    async fn connect(&self) -> Result<(), MCPClientError> {
        // 检查是否可以连接 / Check if can connect
        if !self.base.can_connect().await {
            return Err(MCPClientError::ConnectionError(format!(
                "Cannot connect in state: {}",
                self.base.get_state().await
            )));
        }

        // 启动SSE连接 / Start SSE connection
        // #254 S2：connect 的每条失败路径都必须回收已 spawn 的流任务与连接态。
        if let Err(error) = self.start_sse_connection().await {
            self.shutdown_stream().await;
            return Err(error);
        }

        // 等待 endpoint URL 就绪 / Wait for endpoint URL to be ready
        let deadline = tokio::time::Instant::now() + self.endpoint_ready_timeout;
        loop {
            if self.endpoint_url.lock().await.is_some() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                self.shutdown_stream().await;
                return Err(MCPClientError::TimeoutError(
                    "Timed out waiting for SSE endpoint event".to_string(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // 初始化会话 / Initialize session
        if let Err(error) = self.initialize_session().await {
            self.shutdown_stream().await;
            return Err(error);
        }

        // 更新状态 / Update state
        self.base.update_state(ClientState::Connected).await;
        info!("SSE client connected successfully");

        Ok(())
    }

    async fn disconnect(&self) -> Result<(), MCPClientError> {
        // 检查是否可以断开 / Check if can disconnect
        if !self.base.can_disconnect().await {
            return Err(MCPClientError::ConnectionError(format!(
                "Cannot disconnect in state: {}",
                self.base.get_state().await
            )));
        }

        // 尽力通知 server 侧关闭 / Best-effort lifecycle messages.
        // #267 S4：后台投递（shutdown→exit 顺序、每条 1s 上限）。SSE disconnect 的硬上界
        // ≈1.5s = ≤500ms 下发窗口 + ≤1s 流关闭；慢服务器超窗后由后台继续投递（best-effort），
        // 不再等待响应。投递失败只 warn。详见 `spawn_lifecycle_notifications` 的边界说明。
        let dispatch_done = self.spawn_lifecycle_notifications().await;
        // #267 S4 审查 🟡1：关闭 GET 流前给 lifecycle 一个**有界下发窗口**——服务端可能在流关闭后
        // 失效 POST endpoint（→ shutdown/exit 404）。健康服务器毫秒级完成；慢服务器超窗后仍由后台
        // 任务继续投递（best-effort，不再等待，也不取消在途请求）。
        let _ = tokio::time::timeout(SSE_LIFECYCLE_DISPATCH_WINDOW, dispatch_done).await;

        // 关闭SSE连接：取消并等待流任务、清 response_rx / 连接态（#254 S2）。
        self.shutdown_stream().await;

        // 更新状态 / Update state
        self.base.update_state(ClientState::Disconnected).await;
        info!("SSE client disconnected successfully");

        Ok(())
    }

    async fn list_tools(&self) -> Result<Vec<Tool>, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        let response = self
            .send_request("tools/list", Some(serde_json::json!({})))
            .await?;

        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "List tools error: {}",
                error
            )));
        }

        if let Some(result) = response.get("result") {
            if let Some(tools) = result.get("tools").and_then(|v| v.as_array()) {
                let mut tool_list = Vec::new();
                for tool in tools {
                    if let Ok(parsed_tool) = serde_json::from_value::<Tool>(tool.clone()) {
                        tool_list.push(parsed_tool);
                    }
                }
                return Ok(tool_list);
            }
        }

        Ok(vec![])
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<CallToolResult, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        let call_params = serde_json::json!({
            "name": tool_name,
            "arguments": params
        });

        let response = self.send_request("tools/call", Some(call_params)).await?;

        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "Call tool error: {}",
                error
            )));
        }

        if let Some(result) = response.get("result") {
            let call_result: CallToolResult = serde_json::from_value(result.clone())?;
            return Ok(call_result);
        }

        Err(MCPClientError::ProtocolError(
            "Invalid response".to_string(),
        ))
    }

    async fn list_windows(&self) -> Result<Vec<Resource>, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        // 4015 能力预检：server 未声明 `resources` → CapabilityNotSupported（上层映射 4015），
        // 与下方 `list_resources_page` 共用同一能力门（INT-04 #78 三传输统一）。
        // #161：窗口枚举聚合层（manager `list_windows_with_diagnostics`）依赖此信号区分
        // 「capability 缺失」与「成功空集」。
        // Capability gate mirroring list_resources_page: undeclared `resources` ⇒ 4015.
        if !self.supports_resources().await {
            return Err(MCPClientError::CapabilityNotSupported(
                "resources".to_string(),
            ));
        }

        // SSE 客户端目前不支持分页，直接获取所有资源
        let response = self
            .send_request("resources/list", Some(serde_json::json!({})))
            .await?;

        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "List resources error: {}",
                error
            )));
        }

        let mut all_resources = Vec::new();
        if let Some(result) = response.get("result") {
            if let Some(resources) = result.get("resources").and_then(|v| v.as_array()) {
                for resource in resources {
                    if let Ok(parsed_resource) =
                        serde_json::from_value::<Resource>(resource.clone())
                    {
                        all_resources.push(parsed_resource);
                    }
                }
            }
        }

        // 过滤 window:// 资源并按 priority 降序排序（v0.2 元数据下沉，逻辑共享）
        // Filter window:// resources and sort by priority desc (shared v0.2 metadata sink).
        Ok(crate::desktop::metadata::filter_and_sort_window_resources(
            all_resources,
        ))
    }

    async fn list_resources_page(
        &self,
        cursor: Option<String>,
    ) -> Result<(Vec<Resource>, Option<String>), MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        // 4015 能力预检：server 未声明 `resources` → CapabilityNotSupported（上层映射 4015），与 stdio 一致。
        // INT-04 #78：initialize 时缓存 `capabilities.resources`，三传输统一 4015 语义，不再随传输退化为
        // ProtocolError。Capability gate mirroring stdio: undeclared `resources` ⇒ 4015 (not ProtocolError).
        if !self.supports_resources().await {
            return Err(MCPClientError::CapabilityNotSupported(
                "resources".to_string(),
            ));
        }

        // 单页透传：cursor 进/出，不聚合、不过滤、不返回 resourceTemplates。
        // Single-page passthrough (cursor in/out, no aggregation/filter/resourceTemplates).
        let params = Some(match cursor.as_ref() {
            Some(c) => serde_json::json!({ "cursor": c }),
            None => serde_json::json!({}),
        });
        let response = self.send_request("resources/list", params).await?;
        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "List resources error: {}",
                error
            )));
        }

        let mut resources = Vec::new();
        let mut next_cursor = None;
        if let Some(result) = response.get("result") {
            if let Some(arr) = result.get("resources").and_then(|v| v.as_array()) {
                for resource in arr {
                    if let Ok(parsed) = serde_json::from_value::<Resource>(resource.clone()) {
                        resources.push(parsed);
                    }
                }
            }
            next_cursor = result
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
        Ok((resources, next_cursor))
    }

    async fn get_window_detail(
        &self,
        resource: Resource,
    ) -> Result<ReadResourceResult, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        let params = serde_json::json!({
            "uri": resource.uri
        });

        let response = self.send_request("resources/read", Some(params)).await?;

        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "Read resource error: {}",
                error
            )));
        }

        if let Some(result) = response.get("result") {
            let read_result: ReadResourceResult = serde_json::from_value(result.clone())?;
            return Ok(read_result);
        }

        Err(MCPClientError::ProtocolError(
            "Invalid response".to_string(),
        ))
    }

    async fn subscribe_window(&self, resource: Resource) -> Result<(), MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        let params = serde_json::json!({
            "uri": resource.uri
        });

        let response = self
            .send_request("resources/subscribe", Some(params))
            .await?;

        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "Subscribe resource error: {}",
                error
            )));
        }

        let _ = self
            .subscription_manager
            .add_subscription(resource.uri.clone())
            .await;

        match self.get_window_detail(resource.clone()).await {
            Ok(result) => {
                if !result.contents.is_empty() {
                    if let Ok(json_value) = serde_json::to_value(&result.contents[0]) {
                        self.resource_cache
                            .set(resource.uri.clone(), json_value, None)
                            .await;
                        info!("Subscribed and cached: {}", resource.uri);
                    }
                }
            }
            Err(e) => {
                warn!("Failed to fetch resource data after subscription: {:?}", e);
            }
        }

        Ok(())
    }

    async fn unsubscribe_window(&self, resource: Resource) -> Result<(), MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        let params = serde_json::json!({
            "uri": resource.uri
        });

        let response = self
            .send_request("resources/unsubscribe", Some(params))
            .await?;

        if let Some(error) = response.get("error") {
            return Err(MCPClientError::ProtocolError(format!(
                "Unsubscribe resource error: {}",
                error
            )));
        }

        let _ = self
            .subscription_manager
            .remove_subscription(&resource.uri)
            .await;

        self.resource_cache.remove(&resource.uri).await;
        info!("Unsubscribed and removed cache: {}", resource.uri);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── #106：SSE 通知分类器单测（先红后绿：修复前 method.contains("update") 松散匹配 + 误投 response）──

    #[test]
    fn classify_tools_list_changed() {
        let v = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
        assert_eq!(
            classify_sse_notification(&v),
            Some(McpChangeKind::ToolListChanged)
        );
    }

    #[test]
    fn classify_resources_list_changed() {
        let v = json!({ "jsonrpc": "2.0", "method": "notifications/resources/list_changed" });
        assert_eq!(
            classify_sse_notification(&v),
            Some(McpChangeKind::ResourceListChanged)
        );
    }

    #[test]
    fn classify_resources_updated_carries_uri() {
        let v = json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/updated",
            "params": { "uri": "window://desk/1" }
        });
        assert_eq!(
            classify_sse_notification(&v),
            Some(McpChangeKind::ResourceUpdated {
                uri: "window://desk/1".to_string()
            })
        );
    }

    #[test]
    fn classify_legacy_resources_update_still_supported() {
        // 历史非标准命名 `resources/update` 保留兼容（映射为 ResourceUpdated）。
        let v = json!({ "method": "resources/update", "params": { "uri": "skill://s/1" } });
        assert_eq!(
            classify_sse_notification(&v),
            Some(McpChangeKind::ResourceUpdated {
                uri: "skill://s/1".to_string()
            })
        );
    }

    #[test]
    fn classify_response_and_server_request_are_none() {
        // JSON-RPC 响应（无 method）→ None（走 response 通道，不转发）。
        assert_eq!(
            classify_sse_notification(&json!({ "jsonrpc": "2.0", "id": 1, "result": {} })),
            None
        );
        // 带 id 的服务器请求（如 sampling）→ None（不误判为变化通知）。
        assert_eq!(
            classify_sse_notification(
                &json!({ "jsonrpc": "2.0", "id": 2, "method": "sampling/createMessage" })
            ),
            None
        );
        // 未识别的 notifications/*（如 progress）→ None（不转发、由调用方忽略）。
        assert_eq!(
            classify_sse_notification(&json!({ "method": "notifications/progress" })),
            None
        );
        // 历史松散匹配的陷阱：含 "update" 但非标准的其它 method 不再被误判为资源更新。
        assert_eq!(
            classify_sse_notification(&json!({ "method": "some/other_update_thing" })),
            None
        );
    }
    use std::collections::HashMap;

    #[test]
    fn test_resolve_endpoint_url_absolute() {
        let result = resolve_endpoint_url(
            "http://localhost:8081/sse",
            "https://other.example.com/messages",
        );
        assert_eq!(result, "https://other.example.com/messages");
    }

    #[test]
    fn test_resolve_endpoint_url_relative() {
        let result = resolve_endpoint_url("http://localhost:8081/sse", "/messages");
        assert_eq!(result, "http://localhost:8081/messages");
    }

    #[test]
    fn test_resolve_endpoint_url_relative_path() {
        let result = resolve_endpoint_url("http://localhost:8081/api/sse", "messages");
        assert_eq!(result, "http://localhost:8081/api/messages");
    }

    #[tokio::test]
    async fn test_sse_client_creation() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);
        assert_eq!(client.state(), ClientState::Initialized);
        assert_eq!(client.base.params.url, "http://localhost:8081");
    }

    #[tokio::test]
    async fn test_sse_client_with_headers() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_string(), "Bearer token123".to_string());
        headers.insert("Accept".to_string(), "text/event-stream".to_string());

        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers,
        };

        let client = SseMCPClient::new(params);
        assert_eq!(
            client.base.params.headers.get("Authorization"),
            Some(&"Bearer token123".to_string())
        );
    }

    #[tokio::test]
    async fn test_session_id_management() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        // 初始会话ID应该为空
        let session_id = client.session_id.lock().await;
        assert!(session_id.is_none());
        drop(session_id);

        // 设置会话ID
        *client.session_id.lock().await = Some("session123".to_string());
        let session_id = client.session_id.lock().await;
        assert_eq!(session_id.as_ref().unwrap(), "session123");
    }

    #[tokio::test]
    async fn test_endpoint_url_management() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        // 初始 endpoint URL 应该为空
        assert!(client.endpoint_url.lock().await.is_none());

        // 设置 endpoint URL
        *client.endpoint_url.lock().await = Some("http://localhost:8081/messages".to_string());
        assert_eq!(
            client.endpoint_url.lock().await.as_ref().unwrap(),
            "http://localhost:8081/messages"
        );
    }

    #[tokio::test]
    async fn test_send_request_without_connection() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let method = "test/method";
        let params = Some(json!({"param1": "value1"}));

        let result = client.send_request(method, params).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_connect_state_checks() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        // 在已连接状态下尝试连接应该失败
        client.base.update_state(ClientState::Connected).await;
        let result = client.connect().await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_disconnect_state_checks() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        // 在未连接状态下尝试断开应该失败
        let result = client.disconnect().await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_list_tools_requires_connection() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let result = client.list_tools().await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_call_tool_requires_connection() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let result = client.call_tool("test_tool", json!({})).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_list_windows_requires_connection() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let result = client.list_windows().await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_list_resources_page_4015_when_capability_absent() {
        // INT-04 #78：连接后若 server 未声明 `resources` 能力 → 在发请求前返回 CapabilityNotSupported
        // （上层映射 4015），与 stdio 一致，不再退化为 ProtocolError。门控先于网络发送。
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };
        let client = SseMCPClient::new(params);
        client.base.update_state(ClientState::Connected).await;
        *client.capabilities_resources.lock().await = Some(false);

        let err = client.list_resources_page(None).await.unwrap_err();
        assert!(
            matches!(err, MCPClientError::CapabilityNotSupported(ref c) if c == "resources"),
            "expected CapabilityNotSupported(resources), got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_list_resources_page_passes_gate_when_capability_present() {
        // 声明了 `resources` → 预检通过；后续因无真实 SSE 通道而失败于 ConnectionError（非 4015），
        // 证明能力门控不误伤支持 resources 的 server。
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };
        let client = SseMCPClient::new(params);
        client.base.update_state(ClientState::Connected).await;
        *client.capabilities_resources.lock().await = Some(true);

        let err = client.list_resources_page(None).await.unwrap_err();
        assert!(
            matches!(err, MCPClientError::ConnectionError(_)),
            "gate should pass for declared resources; got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_get_window_detail_requires_connection() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let resource = make_resource("window://123", "Test Window", None, None);

        let result = client.get_window_detail(resource).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_start_sse_connection_url_formatting() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let result = client.start_sse_connection().await;
        assert!(result.is_ok());

        // 验证通道已创建
        let request_tx = client.request_tx.lock().await;
        assert!(request_tx.is_some());

        let response_rx = client.response_rx.lock().await;
        assert!(response_rx.is_some());
    }

    #[tokio::test]
    async fn test_start_sse_connection_url_formatting_with_query() {
        let params = SseServerParameters {
            url: "http://localhost:8081?param=value".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let result = client.start_sse_connection().await;
        assert!(result.is_ok());

        let request_tx = client.request_tx.lock().await;
        assert!(request_tx.is_some());

        let response_rx = client.response_rx.lock().await;
        assert!(response_rx.is_some());
    }

    #[tokio::test]
    async fn test_disconnect_cleanup() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        // 设置会话ID 和 endpoint URL
        *client.session_id.lock().await = Some("session123".to_string());
        *client.endpoint_url.lock().await = Some("http://localhost:8081/messages".to_string());

        // 设置为已连接状态
        client.base.update_state(ClientState::Connected).await;

        let _ = client.disconnect().await;

        // 验证清理
        assert!(client.session_id.lock().await.is_none());
        assert!(client.endpoint_url.lock().await.is_none());
        assert_eq!(client.base.get_state().await, ClientState::Disconnected);
    }

    #[tokio::test]
    async fn test_request_response_channels() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let request_tx = client.request_tx.lock().await;
        assert!(request_tx.is_none());
        drop(request_tx);

        let response_rx = client.response_rx.lock().await;
        assert!(response_rx.is_none());
    }

    #[tokio::test]
    async fn test_initialize_session_request_format() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let result = client.initialize_session().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_error_handling_in_list_tools() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        client.base.update_state(ClientState::Connected).await;

        let result = client.list_tools().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_error_handling_in_call_tool() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        client.base.update_state(ClientState::Connected).await;

        let result = client
            .call_tool("test_tool", json!({"param": "value"}))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_sse_client_debug_format() {
        let params = SseServerParameters {
            url: "http://localhost:8081".to_string(),
            headers: HashMap::new(),
        };

        let client = SseMCPClient::new(params);

        let debug_str = format!("{:?}", client);
        assert!(debug_str.contains("SseMCPClient"));
    }

    // =========================================================================
    // #254 S2：SSE 流任务所有权（CI-safe in-process hyper mock）
    // =========================================================================

    use futures_util::stream::unfold;
    use http_body_util::{BodyExt, Full, StreamBody};
    use hyper::body::{Bytes, Frame};
    use hyper::service::service_fn;
    use hyper::{Method, Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use tokio::net::TcpListener;

    /// 有界 SSE body 通道（#263 复审）：高频供流测试不得无界积压 → 内存上界固定。
    const TEST_SSE_CHANNEL_CAPACITY: usize = 32;
    type TestSseSender = mpsc::Sender<Result<Frame<Bytes>, Infallible>>;
    type TestSseBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

    struct TestSseMock {
        port: u16,
        active: Arc<AtomicUsize>,
        connections: Arc<StdMutex<Vec<TestSseSender>>>,
        /// 所有 POST /messages 的 JSON-RPC method 序列（#254 复审：断言 disconnect 的实际投递）。
        post_methods: Arc<StdMutex<Vec<String>>>,
        /// #267 S4 审查 🟡1：GET 流已关闭（active==0）后才到达的 shutdown/exit。
        late_lifecycle: Arc<StdMutex<Vec<String>>>,
        /// 当前挂起中的 shutdown/exit POST 数量（#267 S4 审查 🟡3：并发 supervisor 判据）。
        lifecycle_active: Arc<AtomicUsize>,
    }

    impl TestSseMock {
        async fn spawn(initialize_status: StatusCode) -> Self {
            Self::spawn_with(initialize_status, true, false, false).await
        }

        /// GET /sse 建立连接但**不发 endpoint 事件**——用于 endpoint 超时清理测试。
        async fn spawn_silent() -> Self {
            Self::spawn_with(StatusCode::OK, false, false, false).await
        }

        /// shutdown/exit 的 POST 永不响应——用于 disconnect 的 1s 上限测试。
        async fn spawn_with_hanging_lifecycle() -> Self {
            Self::spawn_with(StatusCode::OK, true, true, false).await
        }

        /// GET 流关闭后到达的 shutdown/exit 回 404（审查 🟡1：真实服务端可能失效 POST endpoint）。
        async fn spawn_with_rejecting_late_lifecycle() -> Self {
            Self::spawn_with(StatusCode::OK, true, false, true).await
        }

        async fn spawn_with(
            initialize_status: StatusCode,
            send_endpoint: bool,
            hang_lifecycle: bool,
            reject_late_lifecycle: bool,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let active = Arc::new(AtomicUsize::new(0));
            let connections: Arc<StdMutex<Vec<TestSseSender>>> =
                Arc::new(StdMutex::new(Vec::new()));
            let post_methods: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
            let late_lifecycle: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
            let lifecycle_active: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

            let active_for_server = active.clone();
            let connections_for_server = connections.clone();
            let post_methods_for_server = post_methods.clone();
            let late_lifecycle_for_server = late_lifecycle.clone();
            let lifecycle_active_for_server = lifecycle_active.clone();
            tokio::spawn(async move {
                loop {
                    let (stream, _) = match listener.accept().await {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    let io = TokioIo::new(stream);
                    let active = active_for_server.clone();
                    let connections = connections_for_server.clone();
                    let post_methods = post_methods_for_server.clone();
                    let late_lifecycle = late_lifecycle_for_server.clone();
                    let lifecycle_active = lifecycle_active_for_server.clone();
                    tokio::spawn(async move {
                        let service = service_fn(move |req| {
                            let active = active.clone();
                            let connections = connections.clone();
                            let post_methods = post_methods.clone();
                            let late_lifecycle = late_lifecycle.clone();
                            let lifecycle_active = lifecycle_active.clone();
                            async move {
                                sse_test_handler(
                                    req,
                                    active,
                                    connections,
                                    post_methods,
                                    late_lifecycle,
                                    lifecycle_active,
                                    initialize_status,
                                    send_endpoint,
                                    hang_lifecycle,
                                    reject_late_lifecycle,
                                )
                                .await
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, service)
                            .await;
                    });
                }
            });

            Self {
                port,
                active,
                connections,
                post_methods,
                late_lifecycle,
                lifecycle_active,
            }
        }

        fn post_methods(&self) -> Vec<String> {
            self.post_methods
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn late_lifecycle(&self) -> Vec<String> {
            self.late_lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn lifecycle_active(&self) -> usize {
            self.lifecycle_active.load(Ordering::SeqCst)
        }

        fn sse_url(&self) -> String {
            format!("http://127.0.0.1:{}/sse", self.port)
        }

        fn active_connections(&self) -> usize {
            self.active.load(Ordering::SeqCst)
        }

        fn push_notification(&self, index: usize, value: &serde_json::Value) {
            let tx = self.connections.lock().unwrap().get(index).cloned();
            if let Some(tx) = tx {
                let frame = format!(
                    "event: message\ndata: {}\n\n",
                    serde_json::to_string(value).unwrap()
                );
                // 有界通道：队列满即丢本条通知（测试按需推进消费，不阻塞同步 helper）。
                let _ = tx.try_send(Ok(Frame::data(Bytes::from(frame))));
            }
        }
    }

    /// 挂起中 lifecycle POST 计数守卫：请求 future 被取消/连接关闭时递减。
    struct ActiveLifecycleGuard(Arc<AtomicUsize>);

    impl Drop for ActiveLifecycleGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// 活跃连接计数守卫：响应体被 drop（客户端断开 / 任务取消）时递减。
    struct ActiveConnectionGuard(Arc<AtomicUsize>);

    impl Drop for ActiveConnectionGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    // 测试专用 handler：状态/开关按值传入，参数数量随 mock 行为开关增长。
    #[allow(clippy::too_many_arguments)]
    async fn sse_test_handler(
        req: Request<hyper::body::Incoming>,
        active: Arc<AtomicUsize>,
        connections: Arc<StdMutex<Vec<TestSseSender>>>,
        post_methods: Arc<StdMutex<Vec<String>>>,
        late_lifecycle: Arc<StdMutex<Vec<String>>>,
        lifecycle_active: Arc<AtomicUsize>,
        initialize_status: StatusCode,
        send_endpoint: bool,
        hang_lifecycle: bool,
        reject_late_lifecycle: bool,
    ) -> Result<Response<TestSseBody>, Infallible> {
        let method = req.method().clone();
        let path = req.uri().path().to_string();

        if method == Method::GET && path == "/sse" {
            active.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) =
                mpsc::channel::<Result<Frame<Bytes>, Infallible>>(TEST_SSE_CHANNEL_CAPACITY);
            connections.lock().unwrap().push(tx.clone());
            if send_endpoint {
                let _ = tx
                    .send(Ok(Frame::data(Bytes::from(
                        "event: endpoint\ndata: /messages\n\n",
                    ))))
                    .await;
            }
            let guard = ActiveConnectionGuard(active);
            let stream = unfold((rx, guard), |(mut rx, guard)| async move {
                rx.recv().await.map(|item| (item, (rx, guard)))
            });
            let boxed: TestSseBody = BodyExt::boxed(StreamBody::new(stream));
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "text/event-stream")
                .header("Cache-Control", "no-cache")
                .body(boxed)
                .unwrap());
        }

        if method == Method::POST && path == "/messages" {
            let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value =
                serde_json::from_slice(&body_bytes).unwrap_or(serde_json::json!({}));
            let rpc_method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(serde_json::json!(0));
            post_methods
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(rpc_method.to_string());
            // #267 S4 审查 🟡1：GET 流已关闭后才到达的 lifecycle 消息 → 模拟服务端 404。
            if matches!(rpc_method, "shutdown" | "exit") && active.load(Ordering::SeqCst) == 0 {
                late_lifecycle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(rpc_method.to_string());
                if reject_late_lifecycle {
                    return Ok(Response::builder()
                        .status(StatusCode::NOT_FOUND)
                        .body(empty_test_body())
                        .unwrap());
                }
            }

            if hang_lifecycle && matches!(rpc_method, "shutdown" | "exit") {
                // 永不响应：覆盖 disconnect 直接 POST 的 1s 上限（旧 30s send_request 会超 5s 外层断言）。
                lifecycle_active.fetch_add(1, Ordering::SeqCst);
                let _guard = ActiveLifecycleGuard(lifecycle_active.clone());
                std::future::pending::<()>().await;
            }

            if rpc_method.starts_with("notifications/") {
                return Ok(Response::builder()
                    .status(StatusCode::ACCEPTED)
                    .body(empty_test_body())
                    .unwrap());
            }
            if rpc_method == "initialize" && initialize_status != StatusCode::OK {
                return Ok(Response::builder()
                    .status(initialize_status)
                    .body(empty_test_body())
                    .unwrap());
            }

            let result = match rpc_method {
                "initialize" => serde_json::json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {}, "resources": {} },
                    "serverInfo": { "name": "test-sse-mock", "version": "0.1.0" }
                }),
                _ => serde_json::json!({}),
            };
            let resp = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
            let bytes = serde_json::to_vec(&resp).unwrap();
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/json")
                .body(full_test_body(bytes))
                .unwrap());
        }

        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(empty_test_body())
            .unwrap())
    }

    fn full_test_body(bytes: Vec<u8>) -> TestSseBody {
        BodyExt::boxed(Full::new(Bytes::from(bytes)))
    }

    fn empty_test_body() -> TestSseBody {
        full_test_body(Vec::new())
    }

    fn sse_test_params(mock: &TestSseMock) -> SseServerParameters {
        SseServerParameters {
            url: mock.sse_url(),
            headers: HashMap::new(),
        }
    }

    async fn wait_for_no_active_connections(mock: &TestSseMock) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while mock.active_connections() != 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for_one_active_connection(mock: &TestSseMock) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while mock.active_connections() != 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// #267 S4：lifecycle 投递改为后台任务后，投递观测必须轮询（无同步等待点）。
    async fn wait_for_lifecycle_methods(mock: &TestSseMock, expected: &[&str]) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let lifecycle: Vec<String> = mock
                .post_methods()
                .into_iter()
                .filter(|method| !method.starts_with("notifications/"))
                .collect();
            if expected
                .iter()
                .all(|method| lifecycle.iter().any(|seen| seen == method))
            {
                return lifecycle;
            }
            if tokio::time::Instant::now() >= deadline {
                return lifecycle;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// #254 复审：connect 失败 / disconnect 后五处连接态必须全部清空。
    async fn assert_stream_state_cleared(client: &SseMCPClient) {
        assert!(
            client.request_tx.lock().await.is_none(),
            "request_tx must be cleared"
        );
        assert!(
            client.response_rx.lock().await.is_none(),
            "response_rx must be cleared"
        );
        assert!(
            client.endpoint_url.lock().await.is_none(),
            "endpoint_url must be cleared"
        );
        assert!(
            client.session_id.lock().await.is_none(),
            "session_id must be cleared"
        );
        assert!(
            client.capabilities_resources.lock().await.is_none(),
            "capabilities_resources must be cleared"
        );
    }

    #[tokio::test]
    async fn disconnect_cancels_stream_task_and_clears_response_rx() {
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");
        assert_eq!(mock.active_connections(), 1);
        assert!(client.response_rx.lock().await.is_some());

        client.disconnect().await.expect("disconnect failed");

        wait_for_no_active_connections(&mock).await;
        assert_eq!(
            mock.active_connections(),
            0,
            "the SSE stream task must be cancelled on disconnect"
        );
        assert_stream_state_cleared(&client).await;
        assert_eq!(client.base.get_state().await, ClientState::Disconnected);
    }

    /// #322 S5：服务端关闭 GET 流 → 流任务自然结束；下一次请求惰性置 Error；disconnect 可清理。
    #[tokio::test]
    async fn stream_eof_marks_error_on_next_request() {
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");

        // 服务端关闭 GET 流（丢弃全部 sender → unfold stream 结束 → 客户端 next() 返回 None）。
        mock.connections.lock().unwrap().clear();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let finished = client
                    .stream_owner
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|owner| owner.task.is_finished());
                if finished {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("SSE stream task should end after the server closes the GET stream");
        assert_eq!(
            client.state(),
            ClientState::Connected,
            "natural death is detected lazily; no resident watcher updates state"
        );

        let error = client.list_tools().await.unwrap_err();
        assert!(
            matches!(error, MCPClientError::ConnectionError(_)),
            "{error:?}"
        );
        assert_eq!(client.state(), ClientState::Error);

        client
            .disconnect()
            .await
            .expect("disconnect from Error must succeed");
        assert_eq!(client.state(), ClientState::Disconnected);
        assert_stream_state_cleared(&client).await;
    }

    #[tokio::test]
    async fn disconnect_from_error_without_stream_is_allowed() {
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        client.base.update_state(ClientState::Error).await;
        assert!(client.base.can_disconnect().await);

        client
            .disconnect()
            .await
            .expect("disconnect from Error without a stream must succeed");
        assert_eq!(client.state(), ClientState::Disconnected);
        assert_stream_state_cleared(&client).await;
    }

    #[tokio::test]
    async fn connect_failure_cleans_up_stream_task() {
        let mock = TestSseMock::spawn(StatusCode::INTERNAL_SERVER_ERROR).await;
        let client = SseMCPClient::new(sse_test_params(&mock));

        let result = tokio::time::timeout(Duration::from_secs(5), client.connect()).await;
        assert!(
            matches!(result, Ok(Err(_))),
            "connect must fail fast when initialize is rejected"
        );

        wait_for_no_active_connections(&mock).await;
        assert_eq!(
            mock.active_connections(),
            0,
            "a failed connect must retire the stream task"
        );
        assert_stream_state_cleared(&client).await;
    }

    #[tokio::test]
    async fn connect_invalid_url_cleans_stream_state() {
        // 失败路径 1/3：URL 非法（http::Uri 无法解析）——连接器构造即失败，五处连接态必须为空。
        let client = SseMCPClient::new(SseServerParameters {
            url: "http://[::1".to_string(),
            headers: HashMap::new(),
        });
        let result = tokio::time::timeout(Duration::from_secs(2), client.connect()).await;
        assert!(matches!(result, Ok(Err(_))), "invalid URL must fail fast");
        assert_stream_state_cleared(&client).await;
    }

    #[tokio::test]
    async fn connect_invalid_header_cleans_stream_state() {
        // 失败路径 2/3：header 非法——builder.header 失败，五处连接态必须为空。
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let mut headers = HashMap::new();
        headers.insert("bad header name".to_string(), "x".to_string());
        let client = SseMCPClient::new(SseServerParameters {
            url: mock.sse_url(),
            headers,
        });
        let result = tokio::time::timeout(Duration::from_secs(2), client.connect()).await;
        assert!(
            matches!(result, Ok(Err(_))),
            "invalid header must fail fast"
        );
        assert_stream_state_cleared(&client).await;
    }

    #[tokio::test]
    async fn connect_endpoint_timeout_cleans_stream_task() {
        // 失败路径 3/3：endpoint 事件迟迟不到——超时后必须取消任务并清五处连接态。
        let mock = TestSseMock::spawn_silent().await;
        let mut client = SseMCPClient::new(sse_test_params(&mock));
        client.endpoint_ready_timeout = Duration::from_millis(300);

        let result = tokio::time::timeout(Duration::from_secs(5), client.connect()).await;
        assert!(
            matches!(result, Ok(Err(MCPClientError::TimeoutError(_)))),
            "endpoint wait must time out"
        );
        wait_for_no_active_connections(&mock).await;
        assert_eq!(
            mock.active_connections(),
            0,
            "endpoint timeout must retire the stream task"
        );
        assert_stream_state_cleared(&client).await;
    }

    #[tokio::test]
    async fn disconnect_clears_resource_cache() {
        // #254 复审：teardown 清资源缓存——断连后旧 server 的 resources 不得继续被判为可用。
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");
        client
            .resource_cache
            .set(
                "res://cached".to_string(),
                serde_json::json!({ "ok": true }),
                None,
            )
            .await;
        assert!(client.get_cached_resource("res://cached").await.is_some());

        client.disconnect().await.expect("disconnect failed");

        assert!(
            client.get_cached_resource("res://cached").await.is_none(),
            "teardown must clear the resource cache"
        );
        assert_eq!(client.resource_cache.size().await, 0);
    }

    #[test]
    fn sse_stream_select_must_not_use_biased_polling() {
        // #254 复审回归：`select!` 若恢复 `biased`（cancel→stream→request），高频流下 request_rx
        // 会被饿死（工具调用排到 30s 超时）。真实 HTTP 栈的 chunk 间隙使行为级复现不稳定，
        // 这里以源码为锚做确定性守卫；行为级用例见 continuous_stream_traffic_does_not_starve_tool_requests。
        let source = include_str!("sse_client.rs");
        // 排除 `#[cfg(test)]` 之后的测试自身（本文件测试代码含 "biased" 字面量）。
        let production = source
            .split_once("#[cfg(test)]")
            .map_or(source, |(production, _)| production);
        let select_offsets: Vec<usize> = production
            .match_indices("tokio::select! {")
            .map(|(offset, _)| offset)
            .collect();
        assert_eq!(
            select_offsets.len(),
            1,
            "expected exactly one production `tokio::select!` in sse_client.rs"
        );
        let select_at = select_offsets[0];
        // 扫描**整个 `tokio::select!` 块**（而非固定 160 chars）——`biased;` 若被插到块内更靠后
        // 的合法位置（宏首行之后）也必须被抓到。
        let block = select_block(production, select_at);
        assert!(
            !block.contains("biased"),
            "SSE stream select! must not use `biased`: it can starve request_rx"
        );
    }

    /// 从 `tokio::select!` 起始偏移按花括号配对截取完整块（字符串中的 `{}` 亦成对，不影响配对）。
    fn select_block(text: &str, start: usize) -> &str {
        let mut depth = 0i32;
        for (offset, ch) in text[start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &text[start..start + offset + 1];
                    }
                }
                _ => {}
            }
        }
        panic!("unterminated `tokio::select!` block");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continuous_stream_traffic_does_not_starve_tool_requests() {
        // #254 复审测试缺口 / #263 复审：SSE 流持续就绪时 request_rx 不得被饿死。
        // 供流**有界**：mock 的 SSE body 使用有界 mpsc（`TEST_SSE_CHANNEL_CAPACITY`），泵任务
        // `send().await` 受背压限制——高频流下积压有确定上界，不会 OOM/SIGKILL。
        // 本用例是**公平调度下的行为 smoke**：fair select 下 `list_tools` 必须在 3s 内完成。
        // `biased` 回归的**确定性判据**是源码锚 `sse_stream_select_must_not_use_biased_polling`
        // （已实测加回 `biased` 即红）；2 线程调度下行为级可能因队列短暂排空而通过，故不单靠它。
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");

        let pump_tx = mock.connections.lock().unwrap()[0].clone();
        let event = format!(
            "event: message\ndata: {}\n\n",
            serde_json::to_string(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/resources/updated",
                "params": { "uri": "window://mock/1", "data": { "v": 1 } }
            }))
            .unwrap()
        );
        // 每个 body 帧打包多个 SSE 事件：解析器一次读入后会连续 Ready，逼近生产的「流持续就绪」。
        let big_frame = event.repeat(500);
        // 预置缓存初值：`refresh` 只更新既有条目，用它观测「首个 resources/updated 已被消费」。
        client
            .resource_cache
            .set(
                "window://mock/1".to_string(),
                serde_json::json!({ "v": 0 }),
                None,
            )
            .await;
        // 有界背压：通道满时 `send().await` 阻塞，队列至多 `TEST_SSE_CHANNEL_CAPACITY` 帧。
        let pump = tokio::spawn(async move {
            loop {
                if pump_tx
                    .send(Ok(Frame::data(Bytes::from(big_frame.clone()))))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        // 等到流**真正热起来**（首个 resources/updated 已刷新缓存）再发请求，确保 request 入队时
        // stream 分支已持续就绪——否则请求可能赶在首帧到达前被服务，测不出饥饿。
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if client.get_cached_resource("window://mock/1").await
                    == Some(serde_json::json!({ "v": 1 }))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the bounded stream pump did not feed the client");

        let tools = tokio::time::timeout(Duration::from_secs(3), client.list_tools())
            .await
            .expect("tool request must not be starved by continuous stream traffic")
            .expect("list_tools failed");
        assert!(tools.is_empty());

        pump.abort();
        client.disconnect().await.expect("disconnect failed");
    }

    #[tokio::test]
    async fn disconnect_posts_shutdown_then_exit() {
        // #254 复审测试缺口：disconnect 必须**实际发出** shutdown、exit 两个 POST（直接投递）。
        // #267 S4 起改为后台投递（fire-and-forget），因此用轮询观察投递结果。
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");

        client.disconnect().await.expect("disconnect failed");
        // `notifications/initialized` 是 connect 期间发出的通知 POST，可能晚于 disconnect 落达；
        // 这里只核对**请求**序列（initialize 之后的 lifecycle 消息必须实际投递，且顺序固定）。
        let lifecycle = wait_for_lifecycle_methods(&mock, &["shutdown", "exit"]).await;
        assert_eq!(
            lifecycle,
            vec![
                "initialize".to_string(),
                "shutdown".to_string(),
                "exit".to_string()
            ],
            "disconnect must POST shutdown then exit"
        );
    }

    #[tokio::test]
    async fn disconnect_is_bounded_when_lifecycle_posts_hang() {
        // #267 S4：shutdown/exit 改为后台投递（每条仍带 1s 上限）。挂起的 server 不得把 disconnect
        // 拖到逐条等待（E4 修复前 2.0s）；现硬上界 ≈1.5s（500ms 下发窗口 + ≤1s 流关闭）。
        let mock = TestSseMock::spawn_with_hanging_lifecycle().await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");

        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(5), client.disconnect())
            .await
            .expect("disconnect must be bounded when lifecycle POSTs hang")
            .expect("disconnect failed");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1500),
            "disconnect must not await lifecycle POSTs; took {elapsed:?}"
        );

        // 失败只 warn、不阻塞：两条 POST 仍被尝试投递（后台任务各自 1s 上限）。
        let lifecycle = wait_for_lifecycle_methods(&mock, &["shutdown", "exit"]).await;
        assert!(
            lifecycle.iter().any(|method| method == "shutdown"),
            "shutdown must still be attempted in the background"
        );
        assert!(
            lifecycle.iter().any(|method| method == "exit"),
            "exit must still be attempted in the background"
        );
    }

    #[tokio::test]
    async fn lifecycle_post_timeout_is_bounded_and_reported() {
        // #267 S4：单条 lifecycle POST 的有界性由返回的失败信号承载（后台任务据此只 warn，
        // 不向 disconnect 传播）。
        let mock = TestSseMock::spawn_with_hanging_lifecycle().await;
        let http = reqwest::Client::new();
        let endpoint = format!("http://127.0.0.1:{}/messages", mock.port);
        let started = std::time::Instant::now();
        let delivered = post_lifecycle_message(
            &http,
            &endpoint,
            &std::collections::HashMap::new(),
            "shutdown",
            SSE_LIFECYCLE_POST_TIMEOUT,
        )
        .await;
        let elapsed = started.elapsed();
        assert!(
            !delivered,
            "a hanging server must be reported as a failed delivery"
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "lifecycle POST must be bounded (1s cap), took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn new_disconnect_aborts_previous_lifecycle_supervisor() {
        // #267 S4：快速 stop→start→stop 不得无界累积后台投递任务——新 supervisor 必须 abort 旧的。
        // 命中判据：被顶替的 supervisor 在 shutdown（mock 挂起 1s）期间被取消，因此绝不会发出 exit；
        // 新 supervisor 正常走完 shutdown→exit。
        //
        // 这里直接调用 `spawn_lifecycle_notifications` 两次（同一连接、无重连握手），避免把
        // 「SSE 重连在 1s 内完成」当测试窗口（审查 🟡：并行负载下会 flaky）。
        let mock = TestSseMock::spawn_with_hanging_lifecycle().await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        // 直接给 endpoint，跳过 connect：本用例只测 supervisor 去重。
        *client.endpoint_url.lock().await =
            Some(format!("http://127.0.0.1:{}/messages", mock.port));

        // supervisor#1 发出 shutdown（mock 记录后挂起）。
        drop(client.spawn_lifecycle_notifications().await);
        wait_for_lifecycle_methods(&mock, &["shutdown"]).await;

        // 立即顶替：supervisor#1 被 abort（远早于其 1s 超时），supervisor#2 接管。
        drop(client.spawn_lifecycle_notifications().await);

        let lifecycle = wait_for_lifecycle_methods(&mock, &["shutdown", "exit"]).await;
        let shutdowns = lifecycle
            .iter()
            .filter(|method| *method == "shutdown")
            .count();
        let exits = lifecycle.iter().filter(|method| *method == "exit").count();
        assert_eq!(
            shutdowns, 2,
            "each supervisor must issue shutdown; got {lifecycle:?}"
        );
        assert_eq!(
            exits, 1,
            "the superseded supervisor must be aborted before exit; got {lifecycle:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_lifecycle_supervisors_do_not_accumulate() {
        // #267 S4 审查 🟡3：两个并发 disconnect 不得各自 spawn 出长期存活的任务——take/abort/spawn/store
        // 必须在同一临界区。命中判据：只有一个 supervisor 能走到 exit。
        let mock = TestSseMock::spawn_with_hanging_lifecycle().await;
        let mut client = SseMCPClient::new(sse_test_params(&mock));
        // 注入长下发上限：两个 supervisor 都不会在断言前超时推进到 exit（消除 1s 调度假设）。
        client.lifecycle_post_timeout = Duration::from_secs(10);
        let client = Arc::new(client);
        *client.endpoint_url.lock().await =
            Some(format!("http://127.0.0.1:{}/messages", mock.port));
        let first = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                drop(client.spawn_lifecycle_notifications().await);
            })
        };
        let second = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                drop(client.spawn_lifecycle_notifications().await);
            })
        };
        let _ = tokio::join!(first, second);

        // 判据：被顶替者的 in-flight POST 必须被取消——挂起中的 lifecycle POST 只剩存活者这一条。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while mock.lifecycle_active() != 1 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // 稳定窗口：确认没有第二条在途 POST 在稍后才出现。
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            mock.lifecycle_active(),
            1,
            "concurrent spawns must leave exactly one in-flight supervisor POST"
        );
    }

    #[tokio::test]
    async fn disconnect_delivers_lifecycle_before_closing_stream() {
        // #267 S4 审查 🟡1：服务端可能在 GET 流关闭后失效 POST endpoint（→ 404）。有界下发窗口
        // 必须让 shutdown/exit 在关流前完成下发。
        let mock = TestSseMock::spawn_with_rejecting_late_lifecycle().await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");

        client.disconnect().await.expect("disconnect failed");

        let lifecycle = wait_for_lifecycle_methods(&mock, &["shutdown", "exit"]).await;
        assert_eq!(
            lifecycle,
            vec![
                "initialize".to_string(),
                "shutdown".to_string(),
                "exit".to_string()
            ],
            "lifecycle must be delivered in order"
        );
        assert!(
            mock.late_lifecycle().is_empty(),
            "lifecycle POSTs must not arrive after the GET stream closed: {:?}",
            mock.late_lifecycle()
        );
    }

    #[tokio::test]
    async fn reconnect_suppresses_stale_lifecycle_delivery() {
        // #267 S4 审查 🟡2：重新连接后，旧 supervisor 的迟到 exit 不得打到新会话（epoch 闸门）。
        let mock = TestSseMock::spawn_with_hanging_lifecycle().await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");
        client.disconnect().await.expect("disconnect failed");
        wait_for_lifecycle_methods(&mock, &["shutdown"]).await;

        // 快照必须在 connect **之前**：若旧 exit 在快照前落达，会在前后两次计数里同时出现而假绿。
        let exits_before = mock
            .post_methods()
            .iter()
            .filter(|method| *method == "exit")
            .count();
        assert_eq!(
            exits_before, 0,
            "no exit may be delivered before the new connection"
        );

        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("reconnect timed out")
            .expect("reconnect failed");
        // 旧 supervisor 的 shutdown 会在 1s 后超时并在 exit 前撞上 epoch 闸门——等待超过该窗口，
        // 断言没有任何 exit 到达（负向观察，deadline 而非 sleep 竞态）。
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let exits_after = mock
            .post_methods()
            .iter()
            .filter(|method| *method == "exit")
            .count();
        assert_eq!(
            exits_after, 0,
            "a superseded supervisor must not deliver exit after a new connection"
        );

        client.disconnect().await.expect("second disconnect failed");
        let lifecycle = wait_for_lifecycle_methods(&mock, &["shutdown", "exit"]).await;
        assert!(
            lifecycle.iter().any(|method| method == "exit"),
            "the current supervisor must still deliver exit; got {lifecycle:?}"
        );
    }

    #[tokio::test]
    async fn lifecycle_delivery_survives_client_drop_after_disconnect() {
        // #267 S4（审查 🔴）：manager 的 stop 路径在 disconnect 前移除 client、返回后立即 drop 最后
        // 一个 Arc。fire-and-forget 投递不得因此被静默掐断——shutdown 与 exit 都必须仍被尝试发出。
        let mock = TestSseMock::spawn_with_hanging_lifecycle().await;
        let client = Arc::new(SseMCPClient::new(sse_test_params(&mock)));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");

        client.disconnect().await.expect("disconnect failed");
        // 复现生产 stop 路径：disconnect 返回后 client 立即被 drop（supervisor 仍在 shutdown 挂起中）。
        drop(client);

        let lifecycle = wait_for_lifecycle_methods(&mock, &["shutdown", "exit"]).await;
        assert!(
            lifecycle.iter().any(|method| method == "shutdown"),
            "shutdown must still be delivered after client drop; got {lifecycle:?}"
        );
        assert!(
            lifecycle.iter().any(|method| method == "exit"),
            "exit must still be delivered after client drop; got {lifecycle:?}"
        );
    }

    #[tokio::test]
    async fn reconnect_ignores_stale_connection_notifications() {
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let notify = ClientNotifyCtx {
            bundle_id: BundleId::try_from("sse-test").unwrap(),
            tx: notify_tx,
        };
        let client = SseMCPClient::new(sse_test_params(&mock)).with_notify(Some(notify));
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed"
        });

        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");
        mock.push_notification(0, &notification);
        let first = tokio::time::timeout(Duration::from_secs(2), notify_rx.recv())
            .await
            .expect("the first connection's notification must be forwarded");
        assert!(first.is_some());

        client.disconnect().await.expect("disconnect failed");
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("reconnect timed out")
            .expect("reconnect failed");
        wait_for_one_active_connection(&mock).await;
        assert_eq!(
            mock.active_connections(),
            1,
            "reconnect must keep exactly one live SSE stream"
        );

        // 旧连接（index 0）的帧不得进入新连接。
        mock.push_notification(0, &notification);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), notify_rx.recv())
                .await
                .is_err(),
            "stale connection notifications must not be forwarded"
        );

        mock.push_notification(1, &notification);
        let second = tokio::time::timeout(Duration::from_secs(2), notify_rx.recv())
            .await
            .expect("the new connection's notification must be forwarded");
        assert!(second.is_some());
    }

    #[tokio::test]
    async fn stale_generation_frames_are_not_forwarded() {
        // #254 复审：直测代际围栏——模拟「新一代已接管」后，旧任务的帧不得再转发。
        // （上面的重连用例证明旧连接不可达；本用例证明代际检查本身可证伪。）
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel();
        let notify = ClientNotifyCtx {
            bundle_id: BundleId::try_from("sse-test").unwrap(),
            tx: notify_tx,
        };
        let client = SseMCPClient::new(sse_test_params(&mock)).with_notify(Some(notify));

        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");
        client.stream_generation.fetch_add(1, Ordering::SeqCst);

        mock.push_notification(
            0,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed"
            }),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), notify_rx.recv())
                .await
                .is_err(),
            "frames from a stale generation must not be forwarded"
        );
    }

    #[tokio::test]
    async fn drop_cancels_stream_task() {
        // #254 复审：client 被直接 drop（clear_all / stale retire）时，流任务与连接必须关闭。
        let mock = TestSseMock::spawn(StatusCode::OK).await;
        let client = SseMCPClient::new(sse_test_params(&mock));
        tokio::time::timeout(Duration::from_secs(5), client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");
        assert_eq!(mock.active_connections(), 1);

        drop(client);

        wait_for_no_active_connections(&mock).await;
        assert_eq!(
            mock.active_connections(),
            0,
            "dropping the client must abort the SSE stream task"
        );
    }
}
