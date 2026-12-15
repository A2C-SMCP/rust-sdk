//! #149 共享 Streamable HTTP mock —— `bundle_id_addressing_conformance` /
//! `auth_error_real_transport` / `python_rust_alignment::test_auto_reconnect_semantics` 共用。
//!
//! 合并自上述三测试此前各自滚的同构 mock 脚手架（`full_body`/`empty_body`/`*_handler`/`spawn_*`），
//! 差异收敛进 [`MockOpts`] 三开关。**非 cli 门控**：本文件不依赖 `cli` feature，经各测试文件
//! `#[path = "common/streamable_mock.rs"] mod streamable_mock;` 引入，故 `test-ws`（无 cli）下亦可编译。
//!
//! 行为保真要点（验收「行为不变含 WWW-Authenticate 开关」）：
//! - 默认 [`MockOpts::default()`] 逐字复现 `bundle_id_addressing_conformance` 原 mock（403 / 无 WWW-Authenticate /
//!   有 `resources/list`）；
//! - `auth_error_real_transport` 的 HTTP 段用可配 `reject_status` + `with_www_authenticate` 开关，**完整保留**
//!   401 + `WWW-Authenticate` 触发 rmcp `AuthRequired` 短路这一形态（不可简化掉）。
#![allow(dead_code)]

use std::convert::Infallible;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

pub type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

pub fn full_body(s: impl Into<Bytes>) -> BoxBody {
    Full::new(s.into()).map_err(|never| match never {}).boxed()
}

pub fn empty_body() -> BoxBody {
    full_body(Bytes::new())
}

/// Streamable HTTP mock 行为开关。
///
/// - `reject_status`：`tools/call` 返回的状态码（寻址对拍用 403；AUTH-01 用 401/403）。
/// - `with_www_authenticate`：拒绝响应是否带 `WWW-Authenticate` 头（rmcp 401 短路成 `AuthRequired` 的触发条件）。
/// - `expose_resources`：是否声明 resources capability 并响应 `resources/list`（寻址对拍需；AUTH-01 不需）。
/// - `tool_meta`：`tools/list` 产出的 `protected` 工具携带的 `_meta`（#200 ToolMeta 三层合并对拍用）。
///   `None`（默认）= 不带 `_meta` —— 与既有测试逐字一致。
/// - `hang_session_cleanup`：非-POST 的 rmcp 会话清理 DELETE 在响应前阻塞，直到测试显式释放
///   （#267 S4：断言 disconnect 有界返回后清理仍由分离任务完成）。默认 `false` → 逐字保持 405 快速降级。
#[derive(Debug, Clone)]
pub struct MockOpts {
    pub reject_status: StatusCode,
    pub with_www_authenticate: bool,
    pub expose_resources: bool,
    pub tool_meta: Option<serde_json::Value>,
    pub hang_session_cleanup: bool,
}

impl Default for MockOpts {
    fn default() -> Self {
        Self {
            reject_status: StatusCode::FORBIDDEN,
            with_www_authenticate: false,
            expose_resources: true,
            tool_meta: None,
            hang_session_cleanup: false,
        }
    }
}

/// 运行中的 mock 句柄：提供端口与「阻塞中的会话清理 DELETE」观测/释放闸门（#267 S4）。
pub struct StreamableMockHandle {
    pub port: u16,
    cleanup_active: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    cleanup_release: std::sync::Arc<tokio::sync::Semaphore>,
    /// #322：关闭监听并停止接受新连接；`shutdown().await` 会等待 accept loop 退出（listener 已释放）。
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    accept_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// #322：服务端不可达开关——接受连接后立即断开（无需释放端口，便于测试恢复）。
    dead: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl StreamableMockHandle {
    /// 当前阻塞中的会话清理 DELETE 数量。
    pub fn cleanup_active(&self) -> usize {
        self.cleanup_active
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 释放所有阻塞中的 DELETE（返回 405，rmcp 映射为"服务器不支持删除会话"后 worker 收敛）。
    /// 用 Semaphore 而非 Notify：许可会留存，消除「先放行后挂起」的丢失唤醒窗口。
    pub fn release_cleanup(&self) {
        self.cleanup_release.add_permits(1024);
    }

    /// #322：停止接受新连接并等待 listener 真正释放（再次请求将得到连接拒绝）。
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        let task = self
            .accept_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// #322：切换「服务端不可达」——为 true 时接受连接后立即断开（连接级错误），false 即可恢复。
    pub fn set_dead(&self, dead: bool) {
        self.dead.store(dead, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 统计一次阻塞 DELETE 的生命周期：进入 +1，返回/被取消时 -1。
struct CleanupGuard(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 握手放行、仅 `tools/call` 返 [`MockOpts::reject_status`] 的 Streamable HTTP mock handler。
async fn streamable_handler(
    req: Request<hyper::body::Incoming>,
    opts: MockOpts,
    cleanup_active: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    cleanup_release: std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<Response<BoxBody>, Infallible> {
    if req.method() != Method::POST {
        // 非-POST（rmcp 打开的 GET SSE 通知流）→ 405。rmcp 据此立即降级为
        // `ServerDoesNotSupportSse`（`streamable_http_client.rs:429`），不耗超时——见 #149 第 3 项结论。
        if opts.hang_session_cleanup && req.method() == Method::DELETE {
            cleanup_active.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _guard = CleanupGuard(cleanup_active);
            // Semaphore 许可留存：即使 release 早于等待也生效。
            let _permit = cleanup_release
                .acquire()
                .await
                .expect("cleanup release semaphore must stay open");
        }
        return Ok(Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(empty_body())
            .unwrap());
    }

    let body_bytes = req.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value =
        serde_json::from_slice(&body_bytes).unwrap_or(serde_json::json!({}));
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = body.get("id").cloned().unwrap_or(serde_json::json!(0));

    if method.starts_with("notifications/") {
        return Ok(Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(empty_body())
            .unwrap());
    }

    // 仅 tools/call 被拒 —— 复现「已连接但调用需授权」的生产形态。
    if method == "tools/call" {
        let mut builder = Response::builder()
            .status(opts.reject_status)
            .header("Content-Type", "text/plain");
        if opts.with_www_authenticate {
            builder = builder.header("WWW-Authenticate", "Bearer realm=\"mcp\"");
        }
        return Ok(builder
            .body(full_body(
                opts.reject_status.canonical_reason().unwrap_or("denied"),
            ))
            .unwrap());
    }

    let capabilities = if opts.expose_resources {
        serde_json::json!({ "tools": {}, "resources": {} })
    } else {
        serde_json::json!({ "tools": {} })
    };
    let result = match method {
        "initialize" => serde_json::json!({
            "protocolVersion": "2024-11-05",
            "serverInfo": { "name": "streamable-mock", "version": "0.1.0" },
            "capabilities": capabilities,
        }),
        "tools/list" => {
            // 默认（tool_meta=None）与既有逐字一致：不带 `meta` key（rmcp 解析为 None）。
            let mut tool = serde_json::json!({
                "name": "protected",
                "description": "Requires upstream auth",
                "inputSchema": { "type": "object" }
            });
            if let Some(meta) = &opts.tool_meta {
                tool["_meta"] = meta.clone();
            }
            serde_json::json!({ "tools": [tool] })
        }
        "resources/list" if opts.expose_resources => serde_json::json!({
            "resources": [{
                "uri": "window://streamable-mock/main",
                "name": "main window",
                "mimeType": "text/plain"
            }]
        }),
        _ => serde_json::json!({}),
    };

    let resp_json = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json");
    if method == "initialize" {
        builder = builder.header("mcp-session-id", "streamable-mock-session-001");
    }
    Ok(builder
        .body(full_body(serde_json::to_vec(&resp_json).unwrap()))
        .unwrap())
}

/// 起一台 Streamable HTTP mock，返回监听端口（`127.0.0.1:0` 随机端口）。
pub async fn spawn_streamable_mock(opts: MockOpts) -> u16 {
    let handle = spawn_streamable_mock_with_handle(opts).await;
    let port = handle.port;
    // 兼容旧语义：调用方只拿端口无句柄；泄漏 handle 使 accept task 与 shutdown_tx 存活到进程结束。
    std::mem::forget(handle);
    port
}

/// 起一台 Streamable HTTP mock，返回可观测/可释放会话清理阻塞的句柄（#267 S4）。
pub async fn spawn_streamable_mock_with_handle(opts: MockOpts) -> StreamableMockHandle {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cleanup_active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cleanup_release = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let dead = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dead_for_server = dead.clone();
    let cleanup_active_for_server = cleanup_active.clone();
    let cleanup_release_for_server = cleanup_release.clone();
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let accept_task = tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let accepted = tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() { break; }
                    continue;
                }
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _)) = accepted else {
                break;
            };
            if dead_for_server.load(std::sync::atomic::Ordering::SeqCst) {
                // 接受后立即断开（连接级错误），不释放端口，便于测试恢复路径。
                drop(stream);
                continue;
            }
            let io = TokioIo::new(stream);
            // MockOpts 非 Copy（#200 加 tool_meta 后 Clone 化）：循环内每连接 clone 一份，供服务闭包按值持有。
            let opts = opts.clone();
            let cleanup_active = cleanup_active_for_server.clone();
            let cleanup_release = cleanup_release_for_server.clone();
            tokio::spawn(async move {
                // service_fn 要求 Fn：每请求再 clone 供 handler 按值消费。
                let service = service_fn(move |req| {
                    let opts = opts.clone();
                    let cleanup_active = cleanup_active.clone();
                    let cleanup_release = cleanup_release.clone();
                    async move { streamable_handler(req, opts, cleanup_active, cleanup_release).await }
                });
                // reqwest 0.13 may optimistically reuse a just-closed test connection under
                // parallel load; advertise close explicitly so auth status assertions observe
                // the intended 401/403 response instead of a transient IncompleteMessage.
                let mut builder = hyper::server::conn::http1::Builder::new();
                builder.keep_alive(false);
                let _ = builder.serve_connection(io, service).await;
            });
        }
        // listener 随本任务结束而 drop → 端口释放；shutdown().await 可据此确认。
        drop(listener);
    });
    StreamableMockHandle {
        port,
        cleanup_active,
        cleanup_release,
        shutdown_tx,
        accept_task: std::sync::Mutex::new(Some(accept_task)),
        dead,
    }
}
