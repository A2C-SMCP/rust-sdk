/**
* 文件名: stdio_client
* 作者: JQQ
* 创建日期: 2025/12/15
* 最后修改日期: 2025/12/15
* 版权: 2023 JQQ. All rights reserved.
* 依赖: tokio, rmcp
* 描述: STDIO类型的MCP客户端实现，委托 rmcp SDK
*/
use super::base_client::{close_service_bounded, service_unavailable, BaseMCPClient};
use super::model::*;
use super::{ResourceCache, SubscriptionManager};
use crate::settings::redaction::redact_git_urls_in_text;
use async_trait::async_trait;
use regex::Regex;
use rmcp::model::{
    CallToolRequest, CancelledNotificationParam, ClientInfo, ClientRequest, Implementation,
    ListResourcesRequest, ListResourcesResult, ListToolsRequest, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequest, ReadResourceRequestParams,
    ResourceUpdatedNotificationParam, ServerResult, SubscribeRequest, SubscribeRequestParams,
    UnsubscribeRequest, UnsubscribeRequestParams,
};
use rmcp::service::{
    ClientInitializeError, NotificationContext, PeerRequestOptions, RequestHandle, RunningService,
    ServiceExt,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::{ClientHandler, RoleClient};
use std::collections::BTreeSet;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// STDIO 客户端连接超时时间（秒）
/// Connect timeout for STDIO client (seconds)
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 30;

/// 库级别默认 cwd 子目录名 / Library-level default cwd subdirectory name
const DEFAULT_CWD_DIR_NAME: &str = ".a2c-smcp";

/// Maximum stderr retained for one failed initialization attempt.
pub const MAX_STDIO_STDERR_BYTES: usize = 16 * 1024;
const STDERR_REDACTION_CONTEXT_BYTES: usize = 4096;

struct StderrCapture {
    raw_tail: String,
    tail: String,
    env_values: Vec<String>,
}

struct ReapedChild {
    status: Option<std::process::ExitStatus>,
    exited_before_cleanup: bool,
}

impl StderrCapture {
    fn new(env: &std::collections::HashMap<String, String>, args: &[String]) -> Self {
        // The child inherits the parent environment unless explicitly cleared. Include both
        // configured and inherited values so a child that echoes an ambient token cannot expose
        // it through the diagnostic tail.
        let mut values = BTreeSet::new();
        values.extend(
            std::env::vars_os()
                .map(|(_, value)| value.to_string_lossy().into_owned())
                .chain(env.values().cloned())
                .chain(args.iter().cloned())
                .filter(|value| !value.is_empty()),
        );
        let mut env_values: Vec<_> = values.into_iter().collect();
        env_values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        Self {
            raw_tail: String::new(),
            tail: String::new(),
            env_values,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        self.raw_tail.push_str(&String::from_utf8_lossy(bytes));
        trim_tail(
            &mut self.raw_tail,
            MAX_STDIO_STDERR_BYTES + STDERR_REDACTION_CONTEXT_BYTES,
        );

        // Redact credential syntax before environment values can obscure its keys.
        let mut sanitized = redact_stderr_key_values(&self.raw_tail);
        for value in &self.env_values {
            sanitized = sanitized.replace(value, "<redacted>");
        }
        sanitized = redact_git_urls_in_text(&sanitized);
        self.tail = sanitized;
        trim_tail(&mut self.tail, MAX_STDIO_STDERR_BYTES);
    }
}

fn trim_tail(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let excess = text.len() - max_bytes;
    let boundary = text
        .char_indices()
        .find(|(index, _)| *index >= excess)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    text.drain(..boundary);
}

fn redact_stderr_key_values(text: &str) -> String {
    // Keep the key for useful diagnostics, but never expose the value. This is intentionally
    // conservative: stderr is untrusted child-process output and may echo credentials in forms
    // that are not present in the configured environment map.
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    static FLAG_PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(
            r"(?i)\b([a-z0-9_-]*(?:authorization|bearer|token|password|passwd|secret|api[_-]?key|access[_-]?key)[a-z0-9_-]*)\b\s*[:=]\s*(?:bearer\s+)?[^\s,;]+",
        )
        .expect("static stderr redaction pattern must compile")
    });
    let sanitized = pattern.replace_all(text, "$1=<redacted>");
    let flag_pattern = FLAG_PATTERN.get_or_init(|| {
        Regex::new(
            r"(?i)(--?[a-z0-9_-]*(?:token|secret|password|passwd|api[-_]?key|access[-_]?key))\s+(?:bearer\s+)?[^\s,;]+",
        )
        .expect("static stderr flag redaction pattern must compile")
    });
    flag_pattern
        .replace_all(&sanitized, "$1 <redacted>")
        .into_owned()
}

fn diagnostic_status(status: Option<std::process::ExitStatus>) -> (Option<i32>, Option<bool>) {
    status
        .map(|status| (status.code(), Some(status.success())))
        .unwrap_or((None, None))
}

/// 解析子进程工作目录：优先使用显式配置，否则 fallback 到 ~/.a2c-smcp
/// Resolve child process cwd: use explicit value if provided, otherwise fallback to ~/.a2c-smcp
fn resolve_cwd(explicit_cwd: Option<&String>) -> Option<std::path::PathBuf> {
    if let Some(cwd) = explicit_cwd {
        return Some(std::path::PathBuf::from(cwd));
    }
    dirs::home_dir().map(|home| home.join(DEFAULT_CWD_DIR_NAME))
}

/// STDIO 客户端的 rmcp `ClientHandler`（#106）：把服务器主动通知转成 [`McpServerNotification`] 上报 channel。
///
/// 替换 rmcp 裸 `ClientInfo`（其 `ClientHandler` 三个 `on_*` 均 no-op，导致 tools/resources 变化被收到即丢弃）。
/// 回调**只发 channel、不做任何 peer 请求**——刷新/emit 由 event-loop 外的 Computer 消费者任务承担，
/// 从根上规避"在通知回调里内联 list_tools"的会话级重入风险（虽 rmcp 0.11 的通知在 event loop 外的 detached
/// task 执行、内联本不会死锁，但解耦更稳、且可串行去抖突发通知）。`get_info` 返回构造时的 `ClientInfo`。
#[derive(Clone)]
pub(crate) struct A2cClientHandler {
    info: ClientInfo,
    notify: Option<ClientNotifyCtx>,
}

impl A2cClientHandler {
    /// 用 A2C 默认 `ClientInfo`（name=`a2c-smcp-rust`, version=CARGO_PKG_VERSION）+ 可选通知接缝构造。
    /// 供 stdio/http 两个 rmcp 客户端共享（#106）。
    pub(crate) fn new(notify: Option<ClientNotifyCtx>) -> Self {
        Self {
            info: ClientInfo::new(
                Default::default(),
                Implementation::new("a2c-smcp-rust", env!("CARGO_PKG_VERSION")),
            ),
            notify,
        }
    }
}

impl ClientHandler for A2cClientHandler {
    fn get_info(&self) -> ClientInfo {
        self.info.clone()
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if let Some(n) = &self.notify {
            debug!(bundle_id = %n.bundle_id, "MCP tools/list_changed received");
            n.notify(McpChangeKind::ToolListChanged);
        }
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        if let Some(n) = &self.notify {
            debug!(bundle_id = %n.bundle_id, "MCP resources/list_changed received");
            n.notify(McpChangeKind::ResourceListChanged);
        }
    }

    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        if let Some(n) = &self.notify {
            debug!(bundle_id = %n.bundle_id, uri = %params.uri, "MCP resources/updated received");
            n.notify(McpChangeKind::ResourceUpdated { uri: params.uri });
        }
    }
}

/// STDIO MCP客户端 / STDIO MCP client
pub struct StdioMCPClient {
    /// 基础客户端 / Base client
    base: BaseMCPClient<StdioServerParameters>,
    /// rmcp 运行服务 / rmcp running service
    running_service: Arc<Mutex<Option<RunningService<RoleClient, A2cClientHandler>>>>,
    /// stderr 消费任务 / Background task draining child stderr
    stderr_drain_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Child process retained separately from rmcp transport so exit status is observable.
    child_process: Arc<Mutex<Option<Child>>>,
    /// Bounded, sanitized stderr from the current initialization attempt.
    stderr_capture: Arc<Mutex<StderrCapture>>,
    /// Serialize connect/disconnect attempts so diagnostics cannot cross-contaminate retries.
    lifecycle_lock: Arc<Mutex<()>>,
    /// 订阅管理器 / Subscription manager
    subscription_manager: SubscriptionManager,
    /// 资源缓存 / Resource cache
    resource_cache: ResourceCache,
    /// 运行期变化通知上报接缝（#106，None=不转发）/ runtime change-notification seam。
    notify: Option<ClientNotifyCtx>,
    /// 初始化握手超时时间（秒）/ initialization handshake timeout in seconds.
    connect_timeout_secs: u64,
}

impl std::fmt::Debug for StdioMCPClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioMCPClient")
            .field("command", &self.base.params.command)
            .field("args", &self.base.params.args)
            .field("state", &self.base.state())
            .finish()
    }
}

impl StdioMCPClient {
    /// 创建新的STDIO客户端 / Create new STDIO client
    pub fn new(params: StdioServerParameters) -> Self {
        Self::new_with_connect_timeout_secs(params, None)
    }

    /// 创建带有 per-server 初始化连接超时的 STDIO 客户端。
    /// Create a STDIO client with a per-server initialization connect timeout.
    pub fn new_with_connect_timeout_secs(
        params: StdioServerParameters,
        connect_timeout_secs: Option<u64>,
    ) -> Self {
        let stderr_capture = StderrCapture::new(&params.env, &params.args);
        Self {
            base: BaseMCPClient::new(params),
            running_service: Arc::new(Mutex::new(None)),
            stderr_drain_task: Arc::new(Mutex::new(None)),
            child_process: Arc::new(Mutex::new(None)),
            stderr_capture: Arc::new(Mutex::new(stderr_capture)),
            lifecycle_lock: Arc::new(Mutex::new(())),
            subscription_manager: SubscriptionManager::new(),
            resource_cache: ResourceCache::new(Duration::from_secs(60)),
            notify: None,
            // Typed in-memory configs can bypass serde validation; keep the runtime safe and
            // preserve the documented default for an invalid zero value.
            connect_timeout_secs: connect_timeout_secs
                .filter(|seconds| *seconds > 0)
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS),
        }
    }

    /// 注入运行期变化通知上报接缝（#106）/ attach the runtime change-notification seam。
    ///
    /// 由 [`client_factory`](super::utils::client_factory) 在 manager 启动客户端时调用；须在 `connect` 前设置
    /// （`connect` 据此构造 `A2cClientHandler` 传给 `.serve()`）。
    pub fn with_notify(mut self, notify: Option<ClientNotifyCtx>) -> Self {
        self.notify = notify;
        self
    }

    async fn reap_child(&self) -> ReapedChild {
        let child = self.child_process.lock().await.take();
        let Some(mut child) = child else {
            return ReapedChild {
                status: None,
                exited_before_cleanup: false,
            };
        };

        match child.try_wait() {
            Ok(Some(status)) => ReapedChild {
                status: Some(status),
                exited_before_cleanup: true,
            },
            Ok(None) => {
                let _ = child.kill().await;
                ReapedChild {
                    status: child.wait().await.ok(),
                    exited_before_cleanup: false,
                }
            }
            Err(_) => {
                // A failed status probe must not leak the child. Drop does not terminate a
                // tokio Child, so make the same best-effort kill/wait attempt as the running
                // branch and keep the status if wait succeeds.
                let _ = child.kill().await;
                ReapedChild {
                    status: child.wait().await.ok(),
                    exited_before_cleanup: false,
                }
            }
        }
    }

    async fn finish_stderr_capture(&self) -> String {
        if let Some(mut handle) = self.stderr_drain_task.lock().await.take() {
            // Descendants can retain stderr after the direct child is reaped. Drain
            // buffered output, but never wait indefinitely for their pipe handles.
            if tokio::time::timeout(Duration::from_millis(250), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
        self.stderr_capture.lock().await.tail.clone()
    }

    async fn initialization_error(
        &self,
        phase: StdioInitializationPhase,
        upgrade_to_process_exit: bool,
        message: impl Into<String>,
    ) -> MCPClientError {
        let reaped = self.reap_child().await;
        let phase = if upgrade_to_process_exit && reaped.exited_before_cleanup {
            StdioInitializationPhase::ProcessExitedBeforeInitialize
        } else {
            phase
        };
        let (exit_code, exit_success) = diagnostic_status(if reaped.exited_before_cleanup {
            reaped.status
        } else {
            None
        });
        let diagnostic = StdioInitializationDiagnostic {
            phase,
            stderr_tail: self.finish_stderr_capture().await,
            exit_code,
            exit_success,
        };
        let message = message.into();
        let message = match phase {
            StdioInitializationPhase::InitializeTimeout => format!("Timeout error: {message}"),
            _ => format!("Connection error: {message}"),
        };
        MCPClientError::StdioInitialization(StdioInitializationError::new(message, diagnostic))
    }

    async fn terminate_child(&self) {
        let _ = self.reap_child().await;
        if let Some(handle) = self.stderr_drain_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
    }

    fn initialize_phase(error: &ClientInitializeError) -> (StdioInitializationPhase, bool) {
        match error {
            ClientInitializeError::ConnectionClosed(_) => {
                (StdioInitializationPhase::InitializeConnectionClosed, true)
            }
            ClientInitializeError::ExpectedInitResponse(_)
            | ClientInitializeError::ExpectedInitResult(_)
            | ClientInitializeError::ConflictInitResponseId(_, _)
            | ClientInitializeError::JsonRpcError(_)
            | ClientInitializeError::Cancelled => {
                (StdioInitializationPhase::InitializeProtocolError, false)
            }
            ClientInitializeError::TransportError { .. } => {
                (StdioInitializationPhase::InitializeProtocolError, true)
            }
            _ => (StdioInitializationPhase::InitializeProtocolError, false),
        }
    }

    fn safe_initialize_message(error: &ClientInitializeError) -> String {
        match error {
            ClientInitializeError::ConnectionClosed(context) => {
                format!("connection closed: {context}")
            }
            ClientInitializeError::TransportError { .. } => {
                "transport error during initialize".to_string()
            }
            ClientInitializeError::JsonRpcError(_) => {
                "MCP server returned an initialize JSON-RPC error".to_string()
            }
            ClientInitializeError::Cancelled => "initialize cancelled".to_string(),
            ClientInitializeError::ExpectedInitResponse(_)
            | ClientInitializeError::ExpectedInitResult(_)
            | ClientInitializeError::ConflictInitResponseId(_, _)
            | _ => "MCP server returned an invalid initialize response".to_string(),
        }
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

    /// 清空所有缓存
    pub async fn clear_cache(&self) {
        self.resource_cache.clear().await
    }

    /// 获取所有缓存的 URI 列表
    pub async fn cache_keys(&self) -> Vec<String> {
        self.resource_cache.keys().await
    }

    /// 获取 running service 的 guard，验证 service 可用
    /// Get running service guard, verifying service is available
    async fn get_service(
        &self,
    ) -> Result<
        tokio::sync::MutexGuard<'_, Option<RunningService<RoleClient, A2cClientHandler>>>,
        MCPClientError,
    > {
        let guard = self.running_service.lock().await;
        let closed = match guard.as_ref() {
            None => {
                return Err(MCPClientError::ConnectionError(
                    "Service not available".to_string(),
                ))
            }
            Some(service) => service_unavailable(service),
        };
        if closed {
            // #322 S5：传输自然死亡惰性检测——仅 Connected -> Error（CAS），避免覆盖显式
            // disconnect 的最终 Disconnected 写入。保持 guard 跨状态迁移，与 connect/disconnect
            // 对 service 换代串行（回调不触碰 running_service，无死锁）。
            self.base.mark_error_if_connected().await;
            return Err(MCPClientError::ConnectionError(
                "MCP service is closed".to_string(),
            ));
        }
        Ok(guard)
    }
}

#[async_trait]
impl MCPClientProtocol for StdioMCPClient {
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
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        if !self.base.can_connect().await {
            return Err(MCPClientError::ConnectionError(format!(
                "Cannot connect in state: {}",
                self.base.get_state().await
            )));
        }

        let params = &self.base.params;
        *self.stderr_capture.lock().await = StderrCapture::new(&params.env, &params.args);

        let mut cmd = Command::new(&params.command);
        cmd.args(&params.args);
        for (key, value) in &params.env {
            cmd.env(key, value);
        }
        if let Some(cwd) = resolve_cwd(params.cwd.as_ref()) {
            if !cwd.exists() {
                if let Err(e) = std::fs::create_dir_all(&cwd) {
                    warn!("Failed to create default cwd {:?}: {}", cwd, e);
                }
            }
            cmd.current_dir(&cwd);
            debug!("Child process cwd: {:?}", cwd);
        }

        // Arguments may contain bearer tokens or URLs with embedded credentials; do not log
        // them verbatim. The bounded stderr diagnostic applies the same redaction policy.
        debug!(
            "Starting command: {} ({} args)",
            params.command,
            params.args.len()
        );

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Preserve rmcp's child cleanup semantics if the client is dropped without an
            // explicit disconnect (manager replacement, cancellation, or caller shutdown).
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            MCPClientError::StdioInitialization(StdioInitializationError::new(
                format!("Connection error: Failed to start process: {}", e),
                StdioInitializationDiagnostic {
                    phase: StdioInitializationPhase::SpawnFailed,
                    stderr_tail: String::new(),
                    exit_code: None,
                    exit_success: None,
                },
            ))
        })?;
        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(MCPClientError::StdioInitialization(
                    StdioInitializationError::new(
                        "Connection error: Failed to start process: child stdout was not piped",
                        StdioInitializationDiagnostic {
                            phase: StdioInitializationPhase::SpawnFailed,
                            stderr_tail: String::new(),
                            exit_code: None,
                            exit_success: None,
                        },
                    ),
                ));
            }
        };
        let stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(MCPClientError::StdioInitialization(
                    StdioInitializationError::new(
                        "Connection error: Failed to start process: child stdin was not piped",
                        StdioInitializationDiagnostic {
                            phase: StdioInitializationPhase::SpawnFailed,
                            stderr_tail: String::new(),
                            exit_code: None,
                            exit_success: None,
                        },
                    ),
                ));
            }
        };
        let stderr = child.stderr.take();
        *self.child_process.lock().await = Some(child);
        let transport = AsyncRwTransport::new_client(stdout, stdin);

        // Spawn background task to drain stderr, preventing pipe buffer deadlock
        let stderr_task = stderr.map(|stderr| {
            let capture = Arc::clone(&self.stderr_capture);
            let cmd_name = params.command.clone();
            tokio::spawn(async move {
                let mut stderr = stderr;
                let mut buffer = [0_u8; 4096];
                loop {
                    match stderr.read(&mut buffer).await {
                        Ok(0) => break,
                        Ok(size) => {
                            capture.lock().await.append(&buffer[..size]);
                            debug!(target: "mcp_stderr", command = %cmd_name, bytes = size, "drained child stderr");
                        }
                        Err(error) => {
                            debug!(target: "mcp_stderr", command = %cmd_name, %error, "child stderr drain ended");
                            break;
                        }
                    }
                }
            })
        });
        *self.stderr_drain_task.lock().await = stderr_task;

        // #106：用自定义 handler 取代裸 ClientInfo，使运行期 tools/resources 变化通知被转发给 Computer 消费者。
        let handler = A2cClientHandler::new(self.notify.clone());

        let connect_timeout_secs = self.connect_timeout_secs;
        let service_result = tokio::time::timeout(
            Duration::from_secs(connect_timeout_secs),
            handler.serve(transport),
        )
        .await;
        let service = match service_result {
            Ok(Ok(service)) => service,
            Ok(Err(error)) => {
                let (phase, upgrade_to_process_exit) = Self::initialize_phase(&error);
                return Err(self
                    .initialization_error(
                        phase,
                        upgrade_to_process_exit,
                        format!(
                            "Initialize failed: {}",
                            Self::safe_initialize_message(&error)
                        ),
                    )
                    .await);
            }
            Err(_) => {
                return Err(self
                    .initialization_error(
                        StdioInitializationPhase::InitializeTimeout,
                        false,
                        format!("STDIO connect timed out after {}s", connect_timeout_secs),
                    )
                    .await)
            }
        };

        *self.running_service.lock().await = Some(service);
        self.base.update_state(ClientState::Connected).await;
        info!("STDIO client connected successfully");

        Ok(())
    }

    async fn disconnect(&self) -> Result<(), MCPClientError> {
        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        if !self.base.can_disconnect().await {
            return Err(MCPClientError::ConnectionError(format!(
                "Cannot disconnect in state: {}",
                self.base.get_state().await
            )));
        }

        let service = self.running_service.lock().await.take();
        if let Some(mut service) = service {
            // #267 S4：关闭有界——服务任务不终止时不得挂起 disconnect。超时后 rmcp 已取消
            // cancellation token 并分离任务；下面的 `terminate_child` 仍会 SIGKILL 子进程，
            // 让分离的服务任务随 stdout 关闭而收敛。
            close_service_bounded(&mut service).await;
        }

        self.terminate_child().await;

        self.base.update_state(ClientState::Disconnected).await;
        info!("STDIO client disconnected successfully");

        Ok(())
    }

    async fn list_tools(&self) -> Result<Vec<Tool>, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        // #178：分页循环内 guard 仅覆盖「下发请求」（`send_request_with_option` 返回 owned handle
        // 即释放），响应等待（`rx.await`）全程无锁——挂起的远端不再阻塞同 server 的
        // connect/disconnect（对齐 `call_tool_cancellable` 参考模式）。
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let guard = self.get_service().await?;
            let request = ClientRequest::ListToolsRequest(ListToolsRequest::with_param(
                PaginatedRequestParams::default().with_cursor(cursor.clone()),
            ));
            let handle: RequestHandle<RoleClient> = guard
                .as_ref()
                .unwrap()
                .send_request_with_option(request, PeerRequestOptions::no_options())
                .await
                .map_err(|e| MCPClientError::ProtocolError(format!("List tools error: {}", e)))?;
            drop(guard);
            let page: ListToolsResult = match handle.rx.await {
                Ok(Ok(ServerResult::ListToolsResult(r))) => r,
                Ok(Ok(_)) => {
                    return Err(MCPClientError::ProtocolError(format!(
                        "List tools error: {}",
                        rmcp::ServiceError::UnexpectedResponse
                    )));
                }
                Ok(Err(e)) => {
                    return Err(MCPClientError::ProtocolError(format!(
                        "List tools error: {}",
                        e
                    )));
                }
                Err(_) => {
                    return Err(MCPClientError::ProtocolError(format!(
                        "List tools error: {}",
                        rmcp::ServiceError::TransportClosed
                    )));
                }
            };
            tools.extend(page.tools);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }

        info!("Found {} tools", tools.len());
        Ok(tools)
    }

    async fn call_tool(
        &self,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<CallToolResult, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        // #178：guard 仅覆盖「下发请求」，响应等待（rx.await）无锁。
        let guard = self.get_service().await?;
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(
            super::utils::call_tool_request_params(tool_name, params),
        ));
        let handle: RequestHandle<RoleClient> = guard
            .as_ref()
            .unwrap()
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await
            .map_err(MCPClientError::ToolCallError)?;
        drop(guard);

        match handle.rx.await {
            Ok(Ok(ServerResult::CallToolResult(r))) => Ok(r),
            // 与原高层 `call_tool` 的 `map_err(MCPClientError::ToolCallError)` 逐字保持：
            // 非 CallToolResult 变体 → ToolCallError(UnexpectedResponse)。
            Ok(Ok(_)) => Err(MCPClientError::ToolCallError(
                rmcp::ServiceError::UnexpectedResponse,
            )),
            Ok(Err(e)) => Err(MCPClientError::ToolCallError(e)),
            Err(_) => Err(MCPClientError::ToolCallError(
                rmcp::ServiceError::TransportClosed,
            )),
        }
    }

    /// 可取消 tool_call（INT-02 #70「最后一公里」的 **full-feasible** rmcp 路径）。
    ///
    /// rmcp 0.11 经 [`RequestHandle`] 暴露了客户端 `request_id`（Python 官方 SDK 不暴露——
    /// modelcontextprotocol/python-sdk#1410/#1419，故 Python 侧只能本地中断不补发；Rust 在此**领先**）。
    /// 因此用低层 [`Peer::send_request_with_option`](rmcp::service::Peer::send_request_with_option) 下发
    /// `tools/call` 以捕获 `request_id`，再把「等待响应（`rx`）」与「取消信号」`select!` 竞速：
    /// - 响应先到 → [`CancellableCallOutcome::Completed`]；
    /// - 取消先到 → 经捕获的 `request_id` best-effort 补发 MCP `notifications/cancelled`（time-box 2s，
    ///   防 teardown 卡住），返回 [`CancellableCallOutcome::Cancelled`]。MCP 取消为**协作式**：远端**可忽略**该
    ///   通知跑完，不作硬保证（协议 SHOULD）。`rx` 与 `peer` 由 `RequestHandle` 拆解后各自独立持有，
    ///   使两分支互不消费 `self`。
    async fn call_tool_cancellable(
        &self,
        tool_name: &str,
        params: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<CancellableCallOutcome, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        let guard = self.get_service().await?;

        // 低层下发以捕获 rmcp 分配的 request_id（高层 service.call_tool 不暴露 id）。
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(
            super::utils::call_tool_request_params(tool_name, params),
        ));
        // 内联 service 借用：`send_request_with_option` 返回后即结束对 guard 的借用。
        let handle: RequestHandle<RoleClient> = guard
            .as_ref()
            .unwrap()
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await
            .map_err(MCPClientError::ToolCallError)?;
        // handle 已 owned（id/rx/peer 均独立于 service）→ 立即释放 RunningService 互斥锁，放开同一 stdio
        // server 上的并发在途调用/取消（可取消调用可长/无界，绝不应在 select! 全程持锁）。RunningService
        // 由 self.running_service 的 Arc<Mutex> 保活，drop guard 仅释放锁、不析构 service，peer 仍可用。
        drop(guard);
        let request_id = handle.id.clone();
        // 拆解：rx（等待响应）与 peer（取消补发）各自独立，避免 await_response/cancel 互相消费 handle。
        let RequestHandle { rx, peer, .. } = handle;

        tokio::select! {
            biased;
            resp = rx => match resp {
                Ok(Ok(ServerResult::CallToolResult(r))) => Ok(CancellableCallOutcome::Completed(r)),
                Ok(Ok(_)) => Err(MCPClientError::ProtocolError(
                    "Unexpected response variant for tools/call".to_string(),
                )),
                Ok(Err(e)) => Err(MCPClientError::ToolCallError(e)),
                Err(_) => Err(MCPClientError::ConnectionError("MCP transport closed".to_string())),
            },
            _ = cancel.cancelled() => {
                // best-effort 协作式取消：补发 notifications/cancelled（远端可忽略）；time-box 防 teardown 卡死。
                // 保持行内 await（与 HTTP 侧刻意不同）：stdio 管道写不受 rmcp 2.2 streamable
                // worker 的串行 outbound 队列影响（#208），行内 2s 上限即可，延时通常为 0。
                let notify = peer.notify_cancelled(CancelledNotificationParam::new(
                    Some(request_id),
                    Some(smcp::tool_meta::A2C_DEFAULT_CANCEL_REASON.to_string()),
                ));
                if tokio::time::timeout(Duration::from_secs(2), notify).await.is_err() {
                    warn!("emit MCP notifications/cancelled timed out (best-effort, ignored)");
                }
                Ok(CancellableCallOutcome::Cancelled)
            }
        }
    }

    async fn list_windows(&self) -> Result<Vec<Resource>, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        let guard = self.get_service().await?;
        let service = guard.as_ref().unwrap();

        // 能力校验：未声明 `resources` → CapabilityNotSupported（上层映射 4015）。
        // #161：与下方 `list_resources_page` 共用同一能力门——窗口枚举聚合层（manager
        // `list_windows_with_diagnostics`）依赖此信号区分「capability 缺失」与「成功空集」。
        // Capability gate: no `resources` → CapabilityNotSupported (mapped to 4015 upstream).
        let supports_resources = service
            .peer_info()
            .map(|info| info.capabilities.resources.is_some())
            .unwrap_or(false);
        if !supports_resources {
            return Err(MCPClientError::CapabilityNotSupported(
                "resources".to_string(),
            ));
        }
        drop(guard);

        // #178：分页循环内 guard 仅覆盖「下发请求」，响应等待（rx.await）无锁。
        let mut all_resources = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let guard = self.get_service().await?;
            let request = ClientRequest::ListResourcesRequest(ListResourcesRequest::with_param(
                PaginatedRequestParams::default().with_cursor(cursor.clone()),
            ));
            let handle: RequestHandle<RoleClient> = guard
                .as_ref()
                .unwrap()
                .send_request_with_option(request, PeerRequestOptions::no_options())
                .await
                .map_err(|e| {
                    MCPClientError::ProtocolError(format!("List resources error: {}", e))
                })?;
            drop(guard);
            let page: ListResourcesResult = match handle.rx.await {
                Ok(Ok(ServerResult::ListResourcesResult(r))) => r,
                Ok(Ok(_)) => {
                    return Err(MCPClientError::ProtocolError(format!(
                        "List resources error: {}",
                        rmcp::ServiceError::UnexpectedResponse
                    )));
                }
                Ok(Err(e)) => {
                    return Err(MCPClientError::ProtocolError(format!(
                        "List resources error: {}",
                        e
                    )));
                }
                Err(_) => {
                    return Err(MCPClientError::ProtocolError(format!(
                        "List resources error: {}",
                        rmcp::ServiceError::TransportClosed
                    )));
                }
            };
            all_resources.extend(page.resources);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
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

        let guard = self.get_service().await?;
        let service = guard.as_ref().unwrap();

        // 能力校验：未声明 `resources` → CapabilityNotSupported（上层映射 4015）。
        // Capability gate: no `resources` → CapabilityNotSupported (mapped to 4015 upstream).
        let supports_resources = service
            .peer_info()
            .map(|info| info.capabilities.resources.is_some())
            .unwrap_or(false);
        if !supports_resources {
            return Err(MCPClientError::CapabilityNotSupported(
                "resources".to_string(),
            ));
        }
        drop(guard);

        // 单页透传：cursor 进/出，不聚合、不过滤、不返回 resourceTemplates。
        // Single-page passthrough: cursor in/out, no aggregation/filter, no resourceTemplates.
        let param = cursor.map(|c| PaginatedRequestParams::default().with_cursor(Some(c)));

        // #178：guard 仅覆盖「下发请求」，响应等待（rx.await）无锁。
        let guard = self.get_service().await?;
        let request = match param {
            Some(p) => ClientRequest::ListResourcesRequest(ListResourcesRequest::with_param(p)),
            None => ClientRequest::ListResourcesRequest(ListResourcesRequest::default()),
        };
        let handle: RequestHandle<RoleClient> = guard
            .as_ref()
            .unwrap()
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await
            .map_err(|e| MCPClientError::ProtocolError(format!("List resources error: {}", e)))?;
        drop(guard);

        let result: ListResourcesResult = match handle.rx.await {
            Ok(Ok(ServerResult::ListResourcesResult(r))) => r,
            Ok(Ok(_)) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "List resources error: {}",
                    rmcp::ServiceError::UnexpectedResponse
                )));
            }
            Ok(Err(e)) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "List resources error: {}",
                    e
                )));
            }
            Err(_) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "List resources error: {}",
                    rmcp::ServiceError::TransportClosed
                )));
            }
        };

        Ok((result.resources, result.next_cursor))
    }

    async fn get_window_detail(
        &self,
        resource: Resource,
    ) -> Result<ReadResourceResult, MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        // #178：guard 仅覆盖「下发请求」，响应等待（rx.await）无锁。
        let guard = self.get_service().await?;
        let request = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(
            ReadResourceRequestParams::new(resource.uri.clone()),
        ));
        let handle: RequestHandle<RoleClient> = guard
            .as_ref()
            .unwrap()
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await
            .map_err(|e| MCPClientError::ProtocolError(format!("Read resource error: {}", e)))?;
        drop(guard);

        match handle.rx.await {
            Ok(Ok(ServerResult::ReadResourceResult(r))) => Ok(r),
            Ok(Ok(_)) => Err(MCPClientError::ProtocolError(format!(
                "Read resource error: {}",
                rmcp::ServiceError::UnexpectedResponse
            ))),
            Ok(Err(e)) => Err(MCPClientError::ProtocolError(format!(
                "Read resource error: {}",
                e
            ))),
            Err(_) => Err(MCPClientError::ProtocolError(format!(
                "Read resource error: {}",
                rmcp::ServiceError::TransportClosed
            ))),
        }
    }

    async fn subscribe_window(&self, resource: Resource) -> Result<(), MCPClientError> {
        if self.base.get_state().await != ClientState::Connected {
            return Err(MCPClientError::ConnectionError("Not connected".to_string()));
        }

        // #178：guard 仅覆盖「下发请求」，响应等待（rx.await）无锁（订阅成功响应为 EmptyResult）。
        let guard = self.get_service().await?;
        let request = ClientRequest::SubscribeRequest(SubscribeRequest::new(
            SubscribeRequestParams::new(resource.uri.clone()),
        ));
        let handle: RequestHandle<RoleClient> = guard
            .as_ref()
            .unwrap()
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await
            .map_err(|e| {
                MCPClientError::ProtocolError(format!("Subscribe resource error: {}", e))
            })?;
        drop(guard);

        match handle.rx.await {
            Ok(Ok(ServerResult::EmptyResult(_))) => {}
            Ok(Ok(_)) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "Subscribe resource error: {}",
                    rmcp::ServiceError::UnexpectedResponse
                )));
            }
            Ok(Err(e)) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "Subscribe resource error: {}",
                    e
                )));
            }
            Err(_) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "Subscribe resource error: {}",
                    rmcp::ServiceError::TransportClosed
                )));
            }
        }

        // 订阅成功后，更新本地订阅状态
        let _ = self
            .subscription_manager
            .add_subscription(resource.uri.clone())
            .await;

        // 立即获取并缓存资源数据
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

        // #178：guard 仅覆盖「下发请求」，响应等待（rx.await）无锁。
        let guard = self.get_service().await?;
        let request = ClientRequest::UnsubscribeRequest(UnsubscribeRequest::new(
            UnsubscribeRequestParams::new(resource.uri.clone()),
        ));
        let handle: RequestHandle<RoleClient> = guard
            .as_ref()
            .unwrap()
            .send_request_with_option(request, PeerRequestOptions::no_options())
            .await
            .map_err(|e| {
                MCPClientError::ProtocolError(format!("Unsubscribe resource error: {}", e))
            })?;
        drop(guard);

        match handle.rx.await {
            Ok(Ok(ServerResult::EmptyResult(_))) => {}
            Ok(Ok(_)) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "Unsubscribe resource error: {}",
                    rmcp::ServiceError::UnexpectedResponse
                )));
            }
            Ok(Err(e)) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "Unsubscribe resource error: {}",
                    e
                )));
            }
            Err(_) => {
                return Err(MCPClientError::ProtocolError(format!(
                    "Unsubscribe resource error: {}",
                    rmcp::ServiceError::TransportClosed
                )));
            }
        }

        // 取消订阅成功后，移除本地订阅状态
        let _ = self
            .subscription_manager
            .remove_subscription(&resource.uri)
            .await;

        // 清理缓存
        self.resource_cache.remove(&resource.uri).await;
        info!("Unsubscribed and removed cache: {}", resource.uri);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn test_stdio_client_creation() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["hello".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);
        assert_eq!(client.state(), ClientState::Initialized);
        assert_eq!(client.base.params.command, "echo");
        assert_eq!(client.connect_timeout_secs, DEFAULT_CONNECT_TIMEOUT_SECS);
    }

    #[test]
    fn test_stdio_client_custom_connect_timeout() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec![],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new_with_connect_timeout_secs(params, Some(75));
        assert_eq!(client.connect_timeout_secs, 75);

        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec![],
            env: HashMap::new(),
            cwd: None,
        };
        let client = StdioMCPClient::new_with_connect_timeout_secs(params, Some(0));
        assert_eq!(client.connect_timeout_secs, DEFAULT_CONNECT_TIMEOUT_SECS);
    }

    #[tokio::test]
    async fn test_stdio_client_with_env() {
        let mut env = HashMap::new();
        env.insert("TEST_VAR".to_string(), "test_value".to_string());
        env.insert("PATH".to_string(), "/usr/bin".to_string());

        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env,
            cwd: Some("/tmp".to_string()),
        };

        let client = StdioMCPClient::new(params);
        assert_eq!(
            client.base.params.env.get("TEST_VAR"),
            Some(&"test_value".to_string())
        );
        assert_eq!(client.base.params.cwd, Some("/tmp".to_string()));
    }

    #[tokio::test]
    async fn test_connect_state_checks() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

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
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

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
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

        let result = client.list_tools().await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_call_tool_requires_connection() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

        let result = client.call_tool("test_tool", serde_json::json!({})).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_list_windows_requires_connection() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

        let result = client.list_windows().await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_get_window_detail_requires_connection() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

        let resource = make_resource("window://123", "Test Window", None, None);

        let result = client.get_window_detail(resource).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            MCPClientError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn test_disconnect_cleanup() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

        // 设置为已连接状态
        client.base.update_state(ClientState::Connected).await;

        // 断开连接
        let _ = client.disconnect().await;

        // 验证 running_service 被清理
        let guard = client.running_service.lock().await;
        assert!(guard.is_none());
        drop(guard);

        // 验证 stderr_drain_task 被清理
        let guard = client.stderr_drain_task.lock().await;
        assert!(guard.is_none());
        drop(guard);

        // 验证状态变为已断开
        assert_eq!(client.base.get_state().await, ClientState::Disconnected);
    }

    #[test]
    fn stderr_redacts_credentials_before_overlapping_environment_values() {
        let mut capture = StderrCapture {
            raw_tail: String::new(),
            tail: String::new(),
            // Short inherited values must not destroy credential keys before matching.
            env_values: vec!["KEY".to_string(), "token".to_string()],
        };
        capture
            .append(b"AWS_SECRET_ACCESS_KEY=hidden-one token=hidden-two --api-key hidden-three\n");
        assert!(!capture.tail.contains("hidden-"));
        assert!(capture.tail.contains("<redacted>"));
    }

    #[test]
    fn test_resolve_cwd_explicit_value() {
        let explicit = "/tmp/my-cwd".to_string();
        let result = resolve_cwd(Some(&explicit));
        assert_eq!(result, Some(std::path::PathBuf::from("/tmp/my-cwd")));
    }

    #[test]
    fn test_resolve_cwd_defaults_to_a2c_smcp() {
        let result = resolve_cwd(None);
        assert!(result.is_some(), "resolve_cwd(None) should return Some");
        let path = result.unwrap();
        assert!(
            path.ends_with(DEFAULT_CWD_DIR_NAME),
            "default cwd should end with {}, got {:?}",
            DEFAULT_CWD_DIR_NAME,
            path
        );
    }

    #[test]
    fn test_resolve_cwd_returns_path_under_home() {
        let result = resolve_cwd(None);
        let home = dirs::home_dir().expect("HOME should be available in test");
        let path = result.unwrap();
        assert_eq!(path, home.join(DEFAULT_CWD_DIR_NAME));
    }

    #[tokio::test]
    async fn test_stdio_client_debug_format() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec!["test".to_string()],
            env: HashMap::new(),
            cwd: None,
        };

        let client = StdioMCPClient::new(params);

        let debug_str = format!("{:?}", client);
        assert!(debug_str.contains("StdioMCPClient"));
    }

    /// #322 S5：连接后传输自然关闭 → 下一次 RPC 惰性置 Error；随后 disconnect 清理并回 Disconnected。
    #[tokio::test]
    async fn closed_running_service_marks_error_on_next_rpc() {
        let params = StdioServerParameters {
            command: "echo".to_string(),
            args: vec![],
            env: HashMap::new(),
            cwd: None,
        };
        let client = StdioMCPClient::new(params);
        // 空读 + sink 写：serve 循环立即观察到 EOF 并以 Closed 结束（transport 关闭但未 cancel token）。
        let transport = AsyncRwTransport::new_client(tokio::io::empty(), tokio::io::sink());
        let service: RunningService<RoleClient, A2cClientHandler> =
            rmcp::service::serve_directly(A2cClientHandler::new(None), transport, None);
        *client.running_service.lock().await = Some(service);
        client.base.update_state(ClientState::Connected).await;

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let guard = client.running_service.lock().await;
                if guard.as_ref().is_some_and(service_unavailable) {
                    break;
                }
                drop(guard);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("running service should observe transport EOF");

        let error = client.list_tools().await.unwrap_err();
        assert!(
            matches!(error, MCPClientError::ConnectionError(_)),
            "{error:?}"
        );
        assert_eq!(client.state(), ClientState::Error);
        assert!(client.base.can_disconnect().await);
        client
            .disconnect()
            .await
            .expect("disconnect from Error must succeed");
        assert_eq!(client.state(), ClientState::Disconnected);
        assert!(client.running_service.lock().await.is_none());
    }
}
