/*!
* 文件名: office_rejoin_test
* 作者: JQQ
* 描述: Agent「自动重连后恢复 Office 成员关系」的**真设施**端到端测试（#219）/ Real-facility
*       end-to-end tests for office-membership recovery after an automatic reconnect.
*
* 为什么必须跑真设施（Phase 4 触发器 ②）：本特性的承重契约是**传输层**的——Socket.IO 房间成员关系
* 随会话销毁、自动重连产生新 SID、以及 `server:join_office` 在恢复路径上被拒后的有界退避。把
* transport 或 socket 换成 mock 就等于把被测契约本身换掉（同义反复）。
*
* 故此处起一台**裸 socketioxide** 服务端（真实 Socket.IO 栈）+ 一层 TCP proxy，用**真实 TCP 中断**
* 触发客户端底层自动重连；服务端侧的房间裁决语义可控（按到达序号接受 / 以指定协议码拒绝 / 延迟回
* ack），从而在同一套真设施上稳定复现四类恢复路径：
*
*   ① 重连后重放 `server:join_office` 并恢复已确认成员关系；
*   ② 撞上瞬态冲突（`4101`；`4105` 已随 protocol#66 转预留码、收到即判协议违规不重试）⇒ 退避重试后恢复；
*   ③ 预算耗尽 / 永久拒绝（`4106`）⇒ 清空意图、状态回退到 `Connected`、派发 lost 回调，且不再重试；
*   ④ 在途回房被第二次断连打断 ⇒ 陈旧 ack 不得落账（generation 守卫）。
*
* 另覆盖两条边界：无意图时不重放；Agent 换房须先显式退房（本地 `4106`，且**零请求**打到服务端）。
*
* 与「真实 SMCP 服务端」的入房 ack 契约测试（`room_ack_wiring_test.rs`）互为补充：那边钉协议报文与
* 错误码接线，这边钉**恢复路径的状态机**。
*/

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http_body_util::Full;
use hyper::body::Bytes;
use serde_json::{json, Value};
use socketioxide::extract::{AckSender, Data, SocketRef, TryData};
use socketioxide::handler::ConnectHandler;
use socketioxide::SocketIo;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::{sleep, timeout};
use tower::Layer;

use smcp_agent::auth::{AgentConfig, AuthProvider};
use smcp_agent::{
    AsyncAgentEventHandler, AsyncSmcpAgent, DefaultAuthProvider, OfficeMembershipState,
    SmcpAgentConfig, SmcpAgentError,
};

/// 服务端对单次 `server:join_office` 的裁决 / the capture server's verdict for one join attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinOutcome {
    /// 回空 ack（协议 v0.5.0 的成功形态）。
    Accept,
    /// 回 flat `ErrorPayload`，`code` 取该协议码。
    Reject(i64),
}

/// 按「`server:join_office` 的到达序号（自 1 起）」给出裁决的策略。
type JoinPolicy = Arc<dyn Fn(usize) -> JoinOutcome + Send + Sync>;

fn policy(f: impl Fn(usize) -> JoinOutcome + Send + Sync + 'static) -> JoinPolicy {
    Arc::new(f)
}

/// 零参 Socket.IO ack（线格式 `[]`），与 v0.5.0 服务端 `EmptyAck` 同款。
///
/// socketioxide 的 `AckSender::send` 只接受单个实参，`send(&())` 会被包成 1-tuple（`[null]`）；
/// 直接 `serialize_tuple(0)` 才能产出与 python-socketio 参考实现逐字节一致的零参 ACK。
struct ZeroArgAck;

impl serde::Serialize for ZeroArgAck {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeTuple;
        serializer.serialize_tuple(0)?.end()
    }
}

/// 一次 namespace CONNECT 捕获：`auth` dict + 开场 HTTP header（#309）。
#[derive(Debug, Clone)]
struct CapturedConnect {
    auth: Value,
    /// `x-route` 开场 header——验证重连时 `ReconnectSettings::opening_header` 被重新求值。
    route: Option<String>,
    /// 本次 namespace 会话的 sid——自动重连必须产生新会话。
    sid: String,
}

/// 可事件驱动观测 CONNECT auth 与 `server:join_office`、并能用**真实 TCP 中断**触发自动重连的服务端。
struct RejoinCaptureServer {
    url: String,
    auth_rx: mpsc::UnboundedReceiver<CapturedConnect>,
    /// #309：非 `None` 时强校验 CONNECT `auth.token`；不匹配立即断开会话（模拟 token 过期拒绝）。
    required_token: Arc<Mutex<Option<String>>>,
    join_rx: mpsc::UnboundedReceiver<Value>,
    calls_rx: mpsc::UnboundedReceiver<()>,
    sockets_rx: mpsc::UnboundedReceiver<SocketRef>,
    ack_tools: Arc<AtomicBool>,
    /// 房间事件到达顺序（`"join"` / `"leave"`）——用于断言并发 join/leave 与服务端的全序一致。
    room_events_rx: mpsc::UnboundedReceiver<&'static str>,
    connection_tasks: Arc<Mutex<Vec<AbortHandle>>>,
    reject_connections: Arc<AtomicBool>,
    rejected_connection: Arc<tokio::sync::Notify>,
    backend_shutdown_tx: oneshot::Sender<()>,
    proxy_shutdown_tx: oneshot::Sender<()>,
}

impl RejoinCaptureServer {
    /// 等下一次 namespace CONNECT（每次自动重连都会产生一次）。
    async fn next_connect(&mut self) -> CapturedConnect {
        timeout(Duration::from_secs(15), self.auth_rx.recv())
            .await
            .expect("timed out waiting for Socket.IO CONNECT")
            .expect("capture server stopped before receiving auth")
    }

    /// 既有用例只关心 auth dict：保留原入口，避免改动全部调用点。
    async fn next_auth(&mut self) -> Value {
        self.next_connect().await.auth
    }

    /// #309：设置服务端当前有效 token；之后不匹配的 CONNECT 会被断开。
    fn require_token(&self, token: impl Into<String>) {
        *self.required_token.lock().unwrap() = Some(token.into());
    }

    /// 关闭 token 强校验（用于让 fail-closed 的空 auth 进入 namespace 以观测 headers）。
    fn allow_any_token(&self) {
        *self.required_token.lock().unwrap() = None;
    }

    /// 等下一次 `server:join_office` 载荷。
    async fn next_join(&mut self) -> Value {
        timeout(Duration::from_secs(15), self.join_rx.recv())
            .await
            .expect("timed out waiting for server:join_office")
            .expect("capture server stopped before receiving join_office")
    }

    /// 等下一次房间事件（`"join"` / `"leave"`）并返回其名称——按**到达顺序**。
    async fn next_room_event(&mut self) -> &'static str {
        timeout(Duration::from_secs(15), self.room_events_rx.recv())
            .await
            .expect("timed out waiting for a room event")
            .expect("capture server stopped before receiving a room event")
    }

    /// 反证：在给定时窗内**不得**再收到任何 `server:join_office`（用于「不再重试」的断言）。
    async fn assert_no_join_for(&mut self, window: Duration) {
        assert!(
            timeout(window, self.join_rx.recv()).await.is_err(),
            "expected no further server:join_office attempts"
        );
    }

    /// 反证：在给定时窗内**不得**再收到任何 namespace CONNECT（#309 N2：tf 对 namespace
    /// 鉴权拒绝不会自动重试）。
    async fn assert_no_connect_for(&mut self, window: Duration) {
        assert!(
            timeout(window, self.auth_rx.recv()).await.is_err(),
            "expected no further Socket.IO CONNECT"
        );
    }

    /// 中止当前所有客户端 TCP 连接（同时关掉 client / backend 两侧 socket）——制造**真实**网络断开，
    /// 同时让 Socket.IO 服务端可立即接受自动重连。（tf-rust-socketio 不为此提供测试接口，故走 proxy。）
    fn force_network_disconnect(&self) {
        let handles = std::mem::take(&mut *self.connection_tasks.lock().unwrap());
        assert!(
            !handles.is_empty(),
            "capture server must have at least one TCP connection to interrupt"
        );
        for handle in handles {
            handle.abort();
        }
    }

    fn shutdown(self) {
        let _ = self.proxy_shutdown_tx.send(());
        let _ = self.backend_shutdown_tx.send(());
    }
}

/// 起一台 capture server：裸 socketioxide 后端 + TCP proxy（客户端只连 proxy）。
async fn start_rejoin_capture_server(
    policy: JoinPolicy,
    delay_attempt: Option<(usize, Duration)>,
) -> RejoinCaptureServer {
    start_capture_server(policy, delay_attempt, false).await
}

async fn start_capture_server(
    policy: JoinPolicy,
    delay_attempt: Option<(usize, Duration)>,
    disconnect_on_reconnect: bool,
) -> RejoinCaptureServer {
    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    let (auth_tx, auth_rx) = mpsc::unbounded_channel();
    let (join_tx, join_rx) = mpsc::unbounded_channel();
    let (calls_tx, calls_rx) = mpsc::unbounded_channel();
    let (sockets_tx, sockets_rx) = mpsc::unbounded_channel();
    let ack_tools = Arc::new(AtomicBool::new(false));
    let handler_ack_tools = ack_tools.clone();
    let required_token = Arc::new(Mutex::new(None::<String>));
    let handler_required_token = Arc::clone(&required_token);
    let connections = Arc::new(AtomicUsize::new(0));
    let (room_events_tx, room_events_rx) = mpsc::unbounded_channel();
    let join_attempts = Arc::new(AtomicUsize::new(0));

    let (layer, io) = SocketIo::new_layer();
    io.ns(
        "/smcp",
        move |_socket: SocketRef, TryData(auth): TryData<Option<Value>>| {
            let auth_tx = auth_tx.clone();
            let calls_tx = calls_tx.clone();
            let sockets_tx = sockets_tx.clone();
            let ack_tools = handler_ack_tools.clone();
            let required_token = Arc::clone(&handler_required_token);
            let connections = connections.clone();
            let join_tx = join_tx.clone();
            let room_events_tx = room_events_tx.clone();
            let join_attempts = Arc::clone(&join_attempts);
            let policy = Arc::clone(&policy);
            async move {
                // #309：先捕获（auth + 开场 header）再校验 token——即使随后拒绝，测试也能断言
                // 本次 CONNECT 实际携带了什么，红态是断言失败而非超时。
                let route = _socket
                    .req_parts()
                    .headers
                    .get("x-route")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                // `Option<Value>` 区分「未发送 auth」与「发送了空 auth dict」：
                // 前者 capture 为 Null，后者为 `{}`（#309 N1）。
                let auth_value = auth.ok().flatten();
                let _ = auth_tx.send(CapturedConnect {
                    auth: auth_value.clone().unwrap_or(Value::Null),
                    route,
                    sid: _socket.id.to_string(),
                });
                if disconnect_on_reconnect && connections.fetch_add(1, Ordering::SeqCst) > 0 {
                    _socket.disconnect().unwrap();
                    return;
                }
                if let Some(expected) = required_token.lock().unwrap().clone() {
                    let actual = auth_value
                        .as_ref()
                        .and_then(|value| value.get("token"))
                        .and_then(Value::as_str);
                    if actual != Some(expected.as_str()) {
                        let _ = _socket.disconnect();
                        return;
                    }
                }
                // 故意不返回 ACK：用于验证旧连接关闭时在途调用被唤醒。
                _socket.on(
                    "client:get_tools",
                    move |Data(data): Data<Value>, ack: AckSender| {
                        let calls_tx = calls_tx.clone();
                        let ack_tools = ack_tools.clone();
                        async move {
                            let _ = calls_tx.send(());
                            if ack_tools.load(Ordering::SeqCst) {
                                ack.send(&json!({"req_id": data["req_id"], "tools": []}))
                                    .unwrap();
                            }
                        }
                    },
                );
                // #309：重连后的工具调用往返——证明 namespace 恢复后调用路径可用。
                _socket.on(
                    "client:tool_call",
                    move |Data(data): Data<Value>, ack: AckSender| async move {
                        let _ = ack.send(&json!({
                            "req_id": data["req_id"],
                            "content": [{"type": "text", "text": "ok"}],
                            "isError": false,
                        }));
                    },
                );
                // 房间事件顺序记录器的**独立副本**：下面两个 handler 各持一份（互不移动对方）。
                let leave_events_tx = room_events_tx.clone();
                _socket.on(
                    "server:join_office",
                    move |_socket: SocketRef, Data::<Value>(data), ack: AckSender| {
                        let join_tx = join_tx.clone();
                        let room_events_tx = room_events_tx.clone();
                        let join_attempts = Arc::clone(&join_attempts);
                        let policy = Arc::clone(&policy);
                        async move {
                            let attempt = join_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                            let _ = join_tx.send(data.clone());
                            let _ = room_events_tx.send("join");
                            if let Some((nth, delay)) = delay_attempt {
                                if nth == attempt {
                                    sleep(delay).await;
                                }
                            }
                            match policy(attempt) {
                                JoinOutcome::Accept => {
                                    let _ = ack.send(&ZeroArgAck);
                                }
                                JoinOutcome::Reject(code) => {
                                    // flat ErrorPayload（协议 v0.5.0 的失败形态）：`code` 顶层平铺，
                                    // code-specific 上下文进 `details`。
                                    let _ = ack.send(&json!({
                                        "code": code,
                                        "message": "rejoin rejected",
                                        "details": {
                                            "office_id": data
                                                .get("office_id")
                                                .cloned()
                                                .unwrap_or(Value::Null),
                                        },
                                    }));
                                }
                            }
                        }
                    },
                );
                // 真实服务端对 `server:leave_office` 恒回空 ack（协议 v0.5.0：有/无房均幂等成功）。
                // 必须一并接线：否则该事件**无人 ack**，客户端会一直等（tf-rust-socketio 的 ack 超时
                // 只在 ack 到达时判过期），测试将挂死——这正是被测 SDK 需要自带真 deadline 的原因。
                _socket.on(
                    "server:leave_office",
                    move |_socket: SocketRef, Data::<Value>(_data), ack: AckSender| {
                        let room_events_tx = leave_events_tx.clone();
                        async move {
                            let _ = room_events_tx.send("leave");
                            let _ = ack.send(&ZeroArgAck);
                        }
                    },
                );
                let _ = sockets_tx.send(_socket);
            }
        },
    );

    let fallback = tower::service_fn(|_req: hyper::Request<hyper::body::Incoming>| async move {
        Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::<Bytes>::new(Bytes::new())))
    });
    let service = layer.layer(fallback);

    let (backend_shutdown_tx, mut backend_shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                accepted = backend_listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        let tio = hyper_util::rt::TokioIo::new(stream);
                        let svc = hyper_util::service::TowerToHyperService::new(service.clone());
                        tokio::spawn(async move {
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(tio, svc)
                                .with_upgrades()
                                .await;
                        });
                    }
                }
                _ = &mut backend_shutdown_rx => break,
            }
        }
    });

    let proxy = start_tcp_proxy(backend_addr).await;
    RejoinCaptureServer {
        url: proxy.url,
        auth_rx,
        required_token,
        join_rx,
        calls_rx,
        sockets_rx,
        ack_tools,
        room_events_rx,
        connection_tasks: proxy.connection_tasks,
        reject_connections: proxy.reject_connections,
        rejected_connection: proxy.rejected_connection,
        backend_shutdown_tx,
        proxy_shutdown_tx: proxy.shutdown_tx,
    }
}

struct TcpProxy {
    url: String,
    reject_connections: Arc<AtomicBool>,
    rejected_connection: Arc<tokio::sync::Notify>,
    connection_tasks: Arc<Mutex<Vec<AbortHandle>>>,
    active_connections: Arc<AtomicUsize>,
    connection_closed: Arc<tokio::sync::Notify>,
    shutdown_tx: oneshot::Sender<()>,
}

/// 跟踪真实 TCP 存活数：取消任务、EOF、错误三种退出均计入连接释放。
struct ActiveConnection(Arc<AtomicUsize>, Arc<tokio::sync::Notify>);

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
        self.1.notify_one();
    }
}

async fn start_tcp_proxy(backend_addr: std::net::SocketAddr) -> TcpProxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connection_tasks = Arc::new(Mutex::new(Vec::new()));
    let task_handles = Arc::clone(&connection_tasks);
    let active_connections = Arc::new(AtomicUsize::new(0));
    let active = Arc::clone(&active_connections);
    let connection_closed = Arc::new(tokio::sync::Notify::new());
    let closed = Arc::clone(&connection_closed);
    let reject_connections = Arc::new(AtomicBool::new(false));
    let reject = Arc::clone(&reject_connections);
    let rejected_connection = Arc::new(tokio::sync::Notify::new());
    let rejected = Arc::clone(&rejected_connection);
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    if let Ok((mut downstream, _)) = accepted {
                        if reject.load(Ordering::SeqCst) {
                            drop(downstream);
                            rejected.notify_one();
                            continue;
                        }
                        active.fetch_add(1, Ordering::SeqCst);
                        let connection = ActiveConnection(Arc::clone(&active), Arc::clone(&closed));
                        let task = tokio::spawn(async move {
                            let _connection = connection;
                            if let Ok(mut upstream) = TcpStream::connect(backend_addr).await {
                                let _ = copy_bidirectional(&mut downstream, &mut upstream).await;
                            }
                        });
                        task_handles.lock().unwrap().push(task.abort_handle());
                    }
                }
                _ = &mut shutdown_rx => break,
            }
        }
    });
    TcpProxy {
        url: format!("http://{addr}"),
        reject_connections,
        rejected_connection,
        connection_tasks,
        active_connections,
        connection_closed,
        shutdown_tx,
    }
}

/// 外层取消发生在 namespace 等待期时，也必须释放此次尝试的真实 TCP 连接。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_namespace_connect_releases_uncommitted_transport() {
    let mut agent = agent_for("agent-cancel", "office-cancel", default_config());
    cancel_stalled_connect(&mut agent).await;
    assert_eq!(
        agent.office_membership(),
        OfficeMembershipState::Disconnected
    );
}

async fn cancel_stalled_connect(agent: &mut AsyncSmcpAgent) {
    let (proxy, _shutdown, entered) = start_stalled_namespace_server_with_signal().await;
    {
        let connecting = agent.connect(&proxy.url);
        tokio::pin!(connecting);
        tokio::select! {
            _ = entered.notified() => {},
            result = &mut connecting => panic!("stalled namespace unexpectedly completed: {result:?}"),
            _ = sleep(Duration::from_secs(120)) => panic!("namespace middleware was never reached"),
        }
        // 从已到达 namespace 中间件开始计时，避免启动/握手延迟导致尚未分配资源就取消的假绿。
        assert!(timeout(Duration::from_secs(1), &mut connecting)
            .await
            .is_err());
    }
    timeout(Duration::from_secs(2), async {
        while proxy.active_connections.load(Ordering::SeqCst) != 0 {
            proxy.connection_closed.notified().await;
        }
    })
    .await
    .expect("cancelled connect must release all uncommitted TCP streams");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_replacement_keeps_the_committed_connection_and_membership() {
    let server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    // CI 上同一测试二进制会并行启动多台 capture server，默认 5s ack 预算偶发被调度挤占
    // （run 47825598420，Test Individual Crates）。本用例只验证 replace-cancel 语义，
    // 不验证 ack 预算，故为它显式给 15s，并在两处 join 失败时给出明确上下文。
    let mut agent = agent_for(
        "agent-keep-cancel",
        "office-keep-cancel",
        default_config().with_default_timeout(15),
    );
    agent.connect(&server.url).await.unwrap();
    agent
        .join_office("agent-keep-cancel")
        .await
        .expect("initial join must be acknowledged within the replace-cancel test budget");
    cancel_stalled_connect(&mut agent).await;
    assert_eq!(
        agent.confirmed_office_id().as_deref(),
        Some("office-keep-cancel")
    );
    agent.leave_office().await.unwrap();
    agent
        .join_office("agent-keep-cancel")
        .await
        .expect("rejoin after leave must be acknowledged within the replace-cancel test budget");
    assert_eq!(
        agent.confirmed_office_id().as_deref(),
        Some("office-keep-cancel")
    );
    server.shutdown();
}

struct LeaveOnMembershipLoss(mpsc::UnboundedSender<Result<(), SmcpAgentError>>);

#[async_trait::async_trait]
impl AsyncAgentEventHandler for LeaveOnMembershipLoss {
    async fn on_office_membership_lost(
        &self,
        _office: &str,
        _reason: &str,
        agent: &AsyncSmcpAgent,
    ) -> Result<(), SmcpAgentError> {
        let _ = self.0.send(agent.leave_office().await);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_budget_attempts_once_and_loss_hook_can_reenter_office_operations() {
    let mut server = start_rejoin_capture_server(
        policy(|attempt| {
            if attempt == 1 {
                JoinOutcome::Accept
            } else {
                JoinOutcome::Reject(4101)
            }
        }),
        None,
    )
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut agent = agent_for(
        "agent-hook",
        "office-hook",
        default_config().with_office_rejoin_budget_secs(0),
    )
    .with_event_handler(LeaveOnMembershipLoss(tx));
    agent.connect(&server.url).await.unwrap();
    agent.join_office("agent-hook").await.unwrap();
    server.next_join().await;
    server.force_network_disconnect();
    server.next_join().await;
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("loss callback must not hold the office operation lock")
        .unwrap()
        .unwrap();
    assert_eq!(agent.office_membership(), OfficeMembershipState::Connected);
    server.assert_no_join_for(Duration::from_millis(1200)).await;
    server.shutdown();
}

/// 显式入房等 ACK 占用操作门期间，恢复预算到期后不能继续发起重试。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejoin_retry_does_not_start_after_budget_spent_waiting_for_join() {
    let mut server = start_rejoin_capture_server(
        policy(|attempt| {
            if attempt == 1 {
                JoinOutcome::Accept
            } else {
                JoinOutcome::Reject(4101)
            }
        }),
        Some((3, Duration::from_secs(3))),
    )
    .await;
    let config = default_config().with_office_rejoin_budget_secs(2);
    let mut agent = agent_for("agent-deadline", "office-deadline", config);
    agent.connect(&server.url).await.unwrap();
    agent.join_office("agent-deadline").await.unwrap();
    server.next_join().await;
    server.force_network_disconnect();
    server.next_join().await; // 首次恢复被拒，进入 1s 退避。
    let explicit = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.join_office("agent-deadline").await })
    };
    server.next_join().await; // 显式入房等 3s 后被拒，generation 不变。
    assert!(explicit.await.unwrap().is_err());
    server.assert_no_join_for(Duration::from_millis(500)).await;
    server.shutdown();
}

/// 轮询直到状态满足谓词（替代固定 sleep，时序一就绪即返回）。
///
/// 另起一台「transport 可达、但 `/smcp` namespace 中间件**永不完成**」的服务端，用于验证
/// `connect()` 的后置条件失败路径（namespace 会话未建立 ⇒ 如实报错并回滚）。
async fn start_stalled_namespace_server() -> (TcpProxy, oneshot::Sender<()>) {
    let (proxy, shutdown, _) = start_stalled_namespace_server_with_signal().await;
    (proxy, shutdown)
}

async fn start_stalled_namespace_server_with_signal(
) -> (TcpProxy, oneshot::Sender<()>, Arc<tokio::sync::Notify>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (layer, io) = SocketIo::new_layer();
    // namespace 中间件挂起 ⇒ 服务端永不下发 namespace CONNECT 帧 ⇒ 客户端 `Event::Connect` 不触发。
    let entered = Arc::new(tokio::sync::Notify::new());
    let middleware_entered = Arc::clone(&entered);
    let middleware = move || {
        let entered = Arc::clone(&middleware_entered);
        async move {
            entered.notify_one();
            std::future::pending::<Result<(), std::convert::Infallible>>().await
        }
    };
    io.ns("/smcp", (|| {}).with(middleware));

    let fallback = tower::service_fn(|_req: hyper::Request<hyper::body::Incoming>| async move {
        Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::<Bytes>::new(Bytes::new())))
    });
    let service = layer.layer(fallback);

    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted {
                        let tio = hyper_util::rt::TokioIo::new(stream);
                        let svc = hyper_util::service::TowerToHyperService::new(service.clone());
                        tokio::spawn(async move {
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(tio, svc)
                                .with_upgrades()
                                .await;
                        });
                    }
                }
                _ = &mut shutdown_rx => break,
            }
        }
    });

    (start_tcp_proxy(addr).await, shutdown_tx, entered)
}

/// 轮询直到状态满足谓词（替代固定 sleep，时序一就绪即返回）。
async fn wait_until(mut probe: impl FnMut() -> bool, what: &str) {
    timeout(Duration::from_secs(15), async {
        loop {
            if probe() {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn agent_for(name: &str, office: &str, config: SmcpAgentConfig) -> AsyncSmcpAgent {
    let auth = DefaultAuthProvider::new(name.to_string(), office.to_string());
    AsyncSmcpAgent::new(auth, config)
}

fn default_config() -> SmcpAgentConfig {
    SmcpAgentConfig::new()
        .with_default_timeout(5)
        .with_office_rejoin_timeout(3)
}

/// 记录 `on_office_membership_lost` 派发的处理器 / handler recording membership-loss notifications.
#[derive(Default, Clone)]
struct LossRecorder {
    losses: Arc<Mutex<Vec<(String, String)>>>,
}

impl LossRecorder {
    fn count(&self) -> usize {
        self.losses.lock().unwrap().len()
    }

    fn offices(&self) -> Vec<String> {
        self.losses
            .lock()
            .unwrap()
            .iter()
            .map(|(office, _)| office.clone())
            .collect()
    }
}

#[async_trait::async_trait]
impl AsyncAgentEventHandler for LossRecorder {
    async fn on_office_membership_lost(
        &self,
        office_id: &str,
        reason: &str,
        _agent: &AsyncSmcpAgent,
    ) -> Result<(), SmcpAgentError> {
        self.losses
            .lock()
            .unwrap()
            .push((office_id.to_string(), reason.to_string()));
        Ok(())
    }
}

fn joined(office: &str) -> OfficeMembershipState {
    OfficeMembershipState::JoinedOffice {
        office_id: office.to_string(),
    }
}

/// ① 真实 TCP 中断 ⇒ 底层自动重连 ⇒ 重放 `server:join_office` ⇒ 成员关系恢复。
///
/// 用**多线程**运行时（生产同款）跑本用例：`connect()` 的「返回时首个 Connected 已绑定」这一后置
/// 条件只在多线程下才真的可能被违反（单线程 runtime 里放行信号与绑定同处一个任务、无并发窗口）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_reconnect_replays_join_and_restores_membership() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let mut agent = agent_for("agent-rejoin", "office-rejoin", default_config());
    agent.connect(&server.url).await.expect("connect agent");
    // 后置条件：`connect()` 返回时成员状态**已绑定**（否则紧随其后的 `join_office` 会捕获尚未绑定的
    // 会话标识，合法 ack 被会话校验丢弃）。
    assert_eq!(
        agent.office_membership(),
        OfficeMembershipState::Connected,
        "connect() 返回时首个 Connected 的状态绑定必须已完成"
    );
    let _ = server.next_auth().await;

    agent
        .join_office("agent-rejoin")
        .await
        .expect("initial join");
    let initial = server.next_join().await;
    assert_eq!(initial["office_id"], "office-rejoin");
    // protocol#64：Agent 入房 MUST NOT 携带 computer_id 键——断言真实生产载荷，而非结构体形状。
    assert!(
        initial.get("computer_id").is_none(),
        "Agent 显式 join 的 server:join_office 载荷 MUST NOT 含 computer_id，实际: {initial}"
    );
    assert_eq!(agent.office_membership(), joined("office-rejoin"));
    assert_eq!(
        agent.confirmed_office_id().as_deref(),
        Some("office-rejoin")
    );

    server.force_network_disconnect();

    // 自动重连：先重放 CONNECT auth，再重放入房。
    let _ = server.next_auth().await;
    let replay = server.next_join().await;
    assert_eq!(replay["office_id"], "office-rejoin");
    assert_eq!(replay["name"], "agent-rejoin");
    assert_eq!(replay["role"], "agent");
    // 重放走的是另一处生产构造（`replay_join`），同样不得携带该键。
    assert!(
        replay.get("computer_id").is_none(),
        "Agent 自动回房重放的 server:join_office 载荷 MUST NOT 含 computer_id，实际: {replay}"
    );
    wait_until(
        || agent.office_membership() == joined("office-rejoin"),
        "office membership restored after reconnect",
    )
    .await;

    server.shutdown();
}

/// `RotatingAuthProvider` 的测试控制柄。
struct RotatingControls {
    generation: Arc<AtomicUsize>,
    auth_samples: Arc<AtomicUsize>,
    /// 最近一次 auth 采样读取到的代次——用于确定某次尝试实际带的是哪一代 token。
    last_generation: Arc<AtomicUsize>,
    /// 下一次 `get_connection_auth` 注入 panic（模拟 provider 内部异常）。
    panic_next: Arc<AtomicBool>,
    /// 下一次 `get_connection_headers` 注入 panic（验证 headers 求值期兜底）。
    panic_headers_next: Arc<AtomicBool>,
    /// false 时 `get_connection_headers` 返回空（验证 #312 空集合清空旧 headers）。
    headers_enabled: Arc<AtomicBool>,
    /// true 时 `get_connection_headers` 额外返回一个非法 header（验证 N3 预校验）。
    invalid_header: Arc<AtomicBool>,
    /// true 时 `get_connection_auth` 返回 `None`（模拟登出 / 刷新失败）。
    auth_none: Arc<AtomicBool>,
}

/// #309：token / 开场 header 随「代次」切换、可注入 None / panic / 空 headers 的 provider。
struct RotatingAuthProvider {
    config: AgentConfig,
    generation: Arc<AtomicUsize>,
    auth_samples: Arc<AtomicUsize>,
    last_generation: Arc<AtomicUsize>,
    panic_next: Arc<AtomicBool>,
    panic_headers_next: Arc<AtomicBool>,
    headers_enabled: Arc<AtomicBool>,
    invalid_header: Arc<AtomicBool>,
    auth_none: Arc<AtomicBool>,
}

impl RotatingAuthProvider {
    fn new(agent: &str, office: &str) -> (Self, RotatingControls) {
        let generation = Arc::new(AtomicUsize::new(1));
        let auth_samples = Arc::new(AtomicUsize::new(0));
        let last_generation = Arc::new(AtomicUsize::new(0));
        let panic_next = Arc::new(AtomicBool::new(false));
        let panic_headers_next = Arc::new(AtomicBool::new(false));
        let headers_enabled = Arc::new(AtomicBool::new(true));
        let invalid_header = Arc::new(AtomicBool::new(false));
        let auth_none = Arc::new(AtomicBool::new(false));
        (
            Self {
                config: AgentConfig {
                    agent: agent.to_string(),
                    office_id: office.to_string(),
                },
                generation: Arc::clone(&generation),
                auth_samples: Arc::clone(&auth_samples),
                last_generation: Arc::clone(&last_generation),
                panic_next: Arc::clone(&panic_next),
                panic_headers_next: Arc::clone(&panic_headers_next),
                headers_enabled: Arc::clone(&headers_enabled),
                invalid_header: Arc::clone(&invalid_header),
                auth_none: Arc::clone(&auth_none),
            },
            RotatingControls {
                generation,
                auth_samples,
                last_generation,
                panic_next,
                panic_headers_next,
                headers_enabled,
                invalid_header,
                auth_none,
            },
        )
    }
}

impl AuthProvider for RotatingAuthProvider {
    fn get_agent_config(&self) -> &AgentConfig {
        &self.config
    }

    fn get_connection_auth(&self) -> Option<Value> {
        if self.panic_next.swap(false, Ordering::SeqCst) {
            panic!("RotatingAuthProvider: injected panic (test)");
        }
        let generation = self.generation.load(Ordering::SeqCst);
        self.last_generation.store(generation, Ordering::SeqCst);
        self.auth_samples.fetch_add(1, Ordering::SeqCst);
        if self.auth_none.load(Ordering::SeqCst) {
            return None;
        }
        Some(json!({ "token": format!("token-{generation}") }))
    }

    fn get_connection_headers(&self) -> HashMap<String, String> {
        if self.panic_headers_next.swap(false, Ordering::SeqCst) {
            panic!("RotatingAuthProvider: injected headers panic (test)");
        }
        let generation = self.generation.load(Ordering::SeqCst);
        if self.invalid_header.load(Ordering::SeqCst) {
            return HashMap::from([
                ("x-route".to_string(), format!("route-{generation}")),
                // 换行符是非法 HeaderValue：预校验必须跳过它而非 panic。
                ("x-bad".to_string(), "bad\nvalue".to_string()),
            ]);
        }
        if !self.headers_enabled.load(Ordering::SeqCst) {
            return HashMap::new();
        }
        HashMap::from([("x-route".to_string(), format!("route-{generation}"))])
    }
}

/// #309：真实 TCP 中断后的自动重连必须**逐次**从 AuthProvider 求值 auth 与 opening headers，
/// 而不是复用 `connect()` 时的静态快照。服务端强校验当前 token（旧 token 拒绝）。
///
/// 红态判据：修复前重连 CONNECT 确定性携带 token-1；断言 token-2 立即失败（非超时）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_refreshes_auth_and_headers_from_auth_provider() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) =
        RotatingAuthProvider::new("agent-auth-refresh", "office-auth-refresh");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let initial = server.next_connect().await;
    assert_eq!(
        initial.auth["token"], "token-1",
        "首次连接必须携带 provider 当前 token"
    );
    assert_eq!(
        initial.route.as_deref(),
        Some("route-1"),
        "首次连接必须携带 provider 当前开场 header"
    );
    assert_eq!(
        controls.auth_samples.load(Ordering::SeqCst),
        1,
        "首次连接只应求值一次 auth"
    );

    agent
        .join_office("agent-auth-refresh")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    controls.generation.store(2, Ordering::SeqCst);
    server.require_token("token-2");
    server.force_network_disconnect();

    let reconnect = server.next_connect().await;
    assert_eq!(
        reconnect.auth["token"], "token-2",
        "重连 CONNECT MUST 重新求值 AuthProvider；仍是旧 token 说明未注册 on_reconnect"
    );
    assert_eq!(
        reconnect.route.as_deref(),
        Some("route-2"),
        "重连开场 header MUST 重新求值（ReconnectSettings::opening_header）"
    );
    assert_ne!(
        reconnect.sid, initial.sid,
        "自动重连必须建立新的 namespace 会话"
    );
    assert_eq!(
        controls.auth_samples.load(Ordering::SeqCst),
        2,
        "一次成功的重连尝试只能求值一次 auth（exact-once）"
    );

    let replay = server.next_join().await;
    assert_eq!(replay["office_id"], "office-auth-refresh");
    wait_until(
        || agent.office_membership() == joined("office-auth-refresh"),
        "office membership restored after credential refresh",
    )
    .await;

    let result = agent
        .tool_call("computer-refresh", "echo", json!({"value": 1}), None)
        .await
        .expect("tool call must work after credential refresh");
    assert_eq!(result["content"][0]["text"], "ok");

    // 第二次自动重连：证明回调在**每次**重连尝试都被重新调用，而非一次性生效。
    controls.generation.store(3, Ordering::SeqCst);
    server.require_token("token-3");
    server.force_network_disconnect();
    let second = server.next_connect().await;
    assert_eq!(
        second.auth["token"], "token-3",
        "第二次重连同样 MUST 重新求值 AuthProvider"
    );
    assert_eq!(
        second.route.as_deref(),
        Some("route-3"),
        "第二次重连的开场 header MUST 同步刷新"
    );
    assert_ne!(
        second.sid, reconnect.sid,
        "第二次自动重连同样必须建立新会话"
    );
    assert_eq!(
        controls.auth_samples.load(Ordering::SeqCst),
        3,
        "第二次成功重连同样只应求值一次 auth"
    );
    let replay_again = server.next_join().await;
    assert_eq!(replay_again["office_id"], "office-auth-refresh");
    wait_until(
        || agent.office_membership() == joined("office-auth-refresh"),
        "office membership restored after second credential refresh",
    )
    .await;

    server.shutdown();
}

/// #309 核心失败语义：provider 返回 `None`（登出 / 刷新失败）时，重连 MUST NOT 回放旧 token；
/// fail-closed 为空 auth dict，由服务端拒绝，且不得以旧凭据维持 Office 成员关系。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_with_none_auth_fails_closed_without_replaying_stale_token() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) = RotatingAuthProvider::new("agent-auth-none", "office-auth-none");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let initial = server.next_connect().await;
    assert_eq!(initial.auth["token"], "token-1");
    agent
        .join_office("agent-auth-none")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    controls.auth_none.store(true, Ordering::SeqCst);
    server.force_network_disconnect();

    let reconnect = server.next_connect().await;
    assert_eq!(
        reconnect.auth,
        json!({}),
        "provider None MUST fail closed as an empty auth dict, never replay stale token-1"
    );
    // 服务端只接受 token-1：空 auth 被拒绝 ⇒ 不得以旧凭据恢复 Office。
    // #309 N2 已知边界：tf 语义是「CONNECT 发出即成功」；namespace 鉴权拒绝后不会自动重试
    // （reconnect_on_disconnect=false），因此这里同时断言不再出现 CONNECT / join。
    // 已列 tf 上游 follow-up（namespace 鉴权拒绝的自动重试语义）。
    server
        .assert_no_connect_for(Duration::from_millis(500))
        .await;
    server.assert_no_join_for(Duration::from_millis(500)).await;
    wait_until(
        || agent.office_membership() != joined("office-auth-none"),
        "stale credentials must not keep the office membership alive",
    )
    .await;

    server.shutdown();
}

/// #309 N1：provider 从未提供 auth 的匿名连接，重连仍保持匿名且可回房。
///
/// Socket.IO 服务端把「未发送 auth」与 `{}` 都解析为空对象，因此 wire 级「不发送」由
/// transport 单测 `never_authenticated_provider_keeps_auth_absent_on_reconnect` 锁定；
/// 本用例验证匿名重连的功能终态。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_without_prior_auth_stays_anonymous() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let (provider, controls) = RotatingAuthProvider::new("agent-anon", "office-anon");
    controls.auth_none.store(true, Ordering::SeqCst);
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let initial = server.next_connect().await;
    assert_eq!(
        initial.auth,
        json!({}),
        "anonymous first connect carries no credentials"
    );
    agent.join_office("agent-anon").await.expect("initial join");
    let _ = server.next_join().await;

    server.force_network_disconnect();
    let reconnect = server.next_connect().await;
    assert_eq!(
        reconnect.auth,
        json!({}),
        "anonymous reconnect must not gain credentials"
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-anon"),
        "anonymous office membership restored",
    )
    .await;

    server.shutdown();
}

/// #309 N3：provider 返回非法 header 值时，预校验应脱敏记录并跳过，重连不被中断；
/// 合法 header 仍生效。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_opening_header_is_skipped_without_breaking_reconnect() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) = RotatingAuthProvider::new("agent-bad-header", "office-bad-header");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let initial = server.next_connect().await;
    assert_eq!(initial.route.as_deref(), Some("route-1"));
    agent
        .join_office("agent-bad-header")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    controls.generation.store(2, Ordering::SeqCst);
    controls.invalid_header.store(true, Ordering::SeqCst);
    server.require_token("token-2");
    server.force_network_disconnect();

    let reconnect = server.next_connect().await;
    assert_eq!(reconnect.auth["token"], "token-2");
    assert_eq!(
        reconnect.route.as_deref(),
        Some("route-2"),
        "valid headers must still apply; the invalid one must be skipped instead of panicking"
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-bad-header"),
        "office membership restored despite an invalid header",
    )
    .await;

    server.shutdown();
}

/// #309：单次重连窗口内先失败一次、再成功——每次内层尝试都必须重新求值，最终携带最新值。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_resamples_on_each_inner_attempt_and_uses_latest_value() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) = RotatingAuthProvider::new("agent-auth-retry", "office-auth-retry");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_connect().await;
    agent
        .join_office("agent-auth-retry")
        .await
        .expect("initial join");
    let _ = server.next_join().await;
    assert_eq!(controls.auth_samples.load(Ordering::SeqCst), 1);

    controls.generation.store(2, Ordering::SeqCst);
    server.reject_connections.store(true, Ordering::SeqCst);
    server.force_network_disconnect();
    timeout(
        Duration::from_secs(15),
        server.rejected_connection.notified(),
    )
    .await
    .expect("the rejected reconnect attempt must reach the proxy");
    assert!(
        controls.auth_samples.load(Ordering::SeqCst) >= 2,
        "a rejected inner attempt must still sample the provider"
    );

    controls.generation.store(3, Ordering::SeqCst);
    server.require_token("token-3");
    // 串行重连下，等下一次采样实际读取到代次 3：这证明上一 token-2 尝试已结束，
    // 此时仍在拒绝代理连接，随后放行的连接只会携带 token-3。
    wait_until(
        || controls.last_generation.load(Ordering::SeqCst) == 3,
        "provider must be sampled after rotating to the next generation",
    )
    .await;
    server.reject_connections.store(false, Ordering::SeqCst);

    let reconnect = server.next_connect().await;
    assert_eq!(
        reconnect.auth["token"], "token-3",
        "the successful attempt must carry the newest provider value"
    );
    assert_eq!(reconnect.route.as_deref(), Some("route-3"));
    assert!(
        controls.auth_samples.load(Ordering::SeqCst) >= 3,
        "every inner attempt (including the rejected one) must be sampled"
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-auth-retry"),
        "office membership restored after a failed inner attempt",
    )
    .await;

    server.shutdown();
}

/// #309：provider panic 必须被兜底为 fail-closed settings，且不得静默终止重连循环。
///
/// 本用例用 TCP proxy 在 **transport 层**拒绝 panic 后的连接，因此重连循环会继续；
/// namespace 鉴权拒绝受 tf「CONNECT 发出即成功」语义限制不会自动重试——
/// 该已知边界由 `reconnect_with_none_auth_fails_closed_without_replaying_stale_token` 锁定。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_panic_is_caught_and_next_attempt_recovers() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) = RotatingAuthProvider::new("agent-auth-panic", "office-auth-panic");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_connect().await;
    agent
        .join_office("agent-auth-panic")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    controls.generation.store(2, Ordering::SeqCst);
    controls.panic_next.store(true, Ordering::SeqCst);
    server.require_token("token-2");
    // 让 panic 之后的连接在传输层被拒（不触达服务端 namespace），重连循环必须继续；
    // 若 panic 逃逸杀死了 reader task，就不会再有后续尝试被采样。
    server.reject_connections.store(true, Ordering::SeqCst);
    server.force_network_disconnect();
    wait_until(
        || controls.last_generation.load(Ordering::SeqCst) == 2,
        "a later reconnect attempt must be sampled after the provider panic",
    )
    .await;
    server.reject_connections.store(false, Ordering::SeqCst);

    let reconnect = server.next_connect().await;
    assert_eq!(
        reconnect.auth["token"], "token-2",
        "the attempt after the panic must recover with the current provider value"
    );
    assert_eq!(reconnect.route.as_deref(), Some("route-2"));
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-auth-panic"),
        "office membership restored after provider panic recovery",
    )
    .await;

    server.shutdown();
}

/// #312：provider panic 的 fail-closed 兜底也必须清空上一轮 headers（不能沿用 stale 路由头）；
/// 恢复后下一轮重连重新下发当前 headers（空→非空迁移）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_panic_fails_closed_clears_headers_and_later_readds() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) =
        RotatingAuthProvider::new("agent-panic-headers", "office-panic-headers");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let initial = server.next_connect().await;
    assert_eq!(initial.route.as_deref(), Some("route-1"));
    agent
        .join_office("agent-panic-headers")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    controls.generation.store(2, Ordering::SeqCst);
    controls.panic_next.store(true, Ordering::SeqCst);
    // 关闭 token 校验，让 fail-closed 的空 auth 进入 namespace 以观测 headers。
    server.allow_any_token();
    server.force_network_disconnect();

    let panic_attempt = server.next_connect().await;
    assert_eq!(
        panic_attempt.auth,
        json!({}),
        "panic fallback must fail closed on auth"
    );
    assert!(
        panic_attempt.route.is_none(),
        "panic fallback MUST clear previous opening headers; server still received {:?}",
        panic_attempt.route
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-panic-headers"),
        "membership restored on the fail-closed panic attempt",
    )
    .await;

    // 恢复后：下一轮重连重新下发当前 headers（空→非空）。
    server.require_token("token-2");
    server.force_network_disconnect();
    let recovered = server.next_connect().await;
    assert_eq!(recovered.auth["token"], "token-2");
    assert_eq!(
        recovered.route.as_deref(),
        Some("route-2"),
        "a later reconnect must re-add the current provider headers after a cleared generation"
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-panic-headers"),
        "membership restored after headers were re-added",
    )
    .await;

    server.shutdown();
}

/// #312：headers 求值期 panic 必须被同一兜底捕获——本次重连不发送任何 opening headers
/// （不能回放旧 x-route），下一次尝试重新求值并恢复。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_headers_panic_fails_closed_without_stale_headers() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) =
        RotatingAuthProvider::new("agent-panic-headers-eval", "office-panic-headers-eval");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let initial = server.next_connect().await;
    assert_eq!(initial.route.as_deref(), Some("route-1"));
    agent
        .join_office("agent-panic-headers-eval")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    controls.generation.store(2, Ordering::SeqCst);
    controls.panic_headers_next.store(true, Ordering::SeqCst);
    server.allow_any_token();
    server.force_network_disconnect();

    let panic_attempt = server.next_connect().await;
    assert_eq!(
        panic_attempt.auth,
        json!({}),
        "headers panic fallback must fail closed on auth"
    );
    assert!(
        panic_attempt.route.is_none(),
        "headers panic fallback MUST not send any opening headers; server still received {:?}",
        panic_attempt.route
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-panic-headers-eval"),
        "membership restored on the headers-panic fail-closed attempt",
    )
    .await;

    server.require_token("token-2");
    server.force_network_disconnect();
    let recovered = server.next_connect().await;
    assert_eq!(recovered.auth["token"], "token-2");
    assert_eq!(
        recovered.route.as_deref(),
        Some("route-2"),
        "the next attempt must re-evaluate headers after the panic"
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-panic-headers-eval"),
        "membership restored after headers re-evaluation",
    )
    .await;

    server.shutdown();
}

/// #312（follow-up #309）：provider 返回空 headers 时，自动重连必须清空旧 opening headers。
///
/// 服务端从 `req_parts().headers` 实收断言 `x-route` **不存在**（不是只断言客户端未发送）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_clears_opening_headers_when_provider_returns_empty() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    server.require_token("token-1");
    let (provider, controls) =
        RotatingAuthProvider::new("agent-clear-headers", "office-clear-headers");
    let mut agent = AsyncSmcpAgent::new(provider, default_config());

    agent.connect(&server.url).await.expect("connect agent");
    let initial = server.next_connect().await;
    assert_eq!(
        initial.route.as_deref(),
        Some("route-1"),
        "first connect must carry the provider header"
    );
    agent
        .join_office("agent-clear-headers")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    controls.headers_enabled.store(false, Ordering::SeqCst);
    server.force_network_disconnect();

    let reconnect = server.next_connect().await;
    assert_eq!(
        reconnect.auth["token"], "token-1",
        "auth stays valid in this scenario"
    );
    assert!(
        reconnect.route.is_none(),
        "a reconnect with empty provider headers must clear the previous opening headers; server still received {:?}",
        reconnect.route
    );
    let _ = server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-clear-headers"),
        "office membership restored after headers were cleared",
    )
    .await;

    server.shutdown();
}

/// ② 重连重放撞上**瞬态冲突**（`4101`）⇒ 有界退避重试后在预算内恢复。
#[tokio::test]
async fn transient_conflict_on_replay_is_retried_and_recovers() {
    let _ = tracing_subscriber::fmt::try_init();
    // 第 2 次 join（重连后的重放）以 4101 拒绝，第 3 次（退避重试）接受。
    let mut server = start_rejoin_capture_server(
        policy(|attempt| {
            if attempt == 2 {
                JoinOutcome::Reject(4101)
            } else {
                JoinOutcome::Accept
            }
        }),
        None,
    )
    .await;
    let mut agent = agent_for("agent-retry", "office-retry", default_config());
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent
        .join_office("agent-retry")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    server.force_network_disconnect();
    let _ = server.next_auth().await;

    // 重放（第 2 次）被 4101 拒绝 ⇒ SDK 必须退避后再来一次（第 3 次）——这一次被接受。
    let rejected = server.next_join().await;
    let rejected_at = tokio::time::Instant::now();
    assert_eq!(rejected["office_id"], "office-retry");
    let retried = server.next_join().await;
    let retried_at = tokio::time::Instant::now();
    assert_eq!(
        retried["office_id"], "office-retry",
        "瞬态冲突后必须重放（单次尝试正是本特性的成因）"
    );
    // 退避曲线首档 1s：两次重放之间必须真的等过退避间隔（否则「退避」名不副实，成了紧循环重试）。
    let gap = retried_at - rejected_at;
    assert!(
        gap >= Duration::from_millis(900),
        "瞬态冲突后的重放 MUST 等过退避间隔（首档 1s），实测间隔 {gap:?}"
    );
    wait_until(
        || agent.confirmed_office_id().as_deref() == Some("office-retry"),
        "membership restored by the retried replay",
    )
    .await;

    server.shutdown();
}

/// ③ 预算耗尽 ⇒ 清空意图、状态回退 `Connected`、派发 lost 回调，且**不再**重试。
#[tokio::test]
async fn exhausted_budget_falls_back_to_connected_and_stops_retrying() {
    let _ = tracing_subscriber::fmt::try_init();
    // 首次入房接受；此后的每次重放都以 4101（席位冲突，唯一可重试码）拒绝。
    let mut server = start_rejoin_capture_server(
        policy(|attempt| {
            if attempt >= 2 {
                JoinOutcome::Reject(4101)
            } else {
                JoinOutcome::Accept
            }
        }),
        None,
    )
    .await;
    let recorder = LossRecorder::default();
    let config = default_config()
        .with_office_rejoin_timeout(1)
        // 预算 2s + 1s→2s 退避 ⇒ 恰好一次重试后耗尽：第 1 次重放后 `elapsed(<1s) + 1s ≤ 2s` 通过，
        // 第 2 次重放后 `elapsed(≥1s) + 2s > 2s` 判预算耗尽（单次尝试为下限，绝不无界重试）。
        .with_office_rejoin_budget_secs(2);
    let mut agent =
        agent_for("agent-budget", "office-budget", config).with_event_handler(recorder.clone());
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent
        .join_office("agent-budget")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    server.force_network_disconnect();
    let _ = server.next_auth().await;
    // 第 2 次（重放）与第 3 次（唯一一次退避重试）都被拒。
    let _ = server.next_join().await;
    let _ = server.next_join().await;

    wait_until(
        || agent.office_membership() == OfficeMembershipState::Connected,
        "membership falls back to Connected after budget exhaustion",
    )
    .await;
    assert_eq!(
        agent.confirmed_office_id(),
        None,
        "回房失败后 MUST NOT 继续宣称在房"
    );

    // 派发「失去成员关系」回调（不静默）：恰一次、带房号。
    wait_until(|| recorder.count() == 1, "membership-lost hook").await;
    assert_eq!(recorder.offices(), vec!["office-budget".to_string()]);

    // 意图已清空 ⇒ 不得再有重放（负向断言）。
    server.assert_no_join_for(Duration::from_secs(2)).await;

    server.shutdown();
}

/// ③b 永久拒绝（`4106`）**不**重试：重试不改变结果，须立即回退并报错。
#[tokio::test]
async fn permanent_rejection_is_not_retried() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(
        policy(|attempt| {
            if attempt == 2 {
                JoinOutcome::Reject(4106)
            } else {
                JoinOutcome::Accept
            }
        }),
        None,
    )
    .await;
    let recorder = LossRecorder::default();
    let mut agent = agent_for("agent-perm", "office-perm", default_config())
        .with_event_handler(recorder.clone());
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent.join_office("agent-perm").await.expect("initial join");
    let _ = server.next_join().await;

    server.force_network_disconnect();
    let _ = server.next_auth().await;
    let _ = server.next_join().await;

    wait_until(
        || agent.office_membership() == OfficeMembershipState::Connected,
        "membership falls back to Connected after a permanent rejection",
    )
    .await;
    wait_until(|| recorder.count() == 1, "membership-lost hook").await;
    server.assert_no_join_for(Duration::from_secs(2)).await;

    server.shutdown();
}

/// ④ 在途回房被**第二次断连**打断 ⇒ 不回假在线、新会话另行重放并恢复。
///
/// 覆盖面说明（诚实标注）：真实 TCP 中断会同时掐掉 ack 的通路，故本用例断言的是**端到端行为**——
/// 第二次断连后不得残留「已入房」的假象、不得误报「失去成员关系」、新会话能自行恢复。「迟到成功 ack
/// 被丢弃」这条**提交点守卫本身**由 `office.rs::commit_join_is_discarded_when_the_session_was_replaced`
/// 系列单测钉死（去掉世代/epoch 校验即转红）。
#[tokio::test]
async fn in_flight_rejoin_is_aborted_by_the_next_disconnect() {
    let _ = tracing_subscriber::fmt::try_init();
    // 第 2 次 join 的 ack 延迟 1.5s 后才回（制造在途窗口），且延迟后**接受**——若陈旧结果被误采纳，
    // 状态会在旧会话上宣称在房。
    let mut server = start_rejoin_capture_server(
        policy(|_| JoinOutcome::Accept),
        Some((2, Duration::from_millis(1500))),
    )
    .await;
    let recorder = LossRecorder::default();
    let mut agent = agent_for("agent-stale", "office-stale", default_config())
        .with_event_handler(recorder.clone());
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent
        .join_office("agent-stale")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    // 第一次断连 ⇒ 重连并发出在途重放（第 2 次 join，ack 被服务端拖延）。
    server.force_network_disconnect();
    let _ = server.next_auth().await;
    let in_flight = server.next_join().await;
    assert_eq!(in_flight["office_id"], "office-stale");

    // 在途期间再断一次：该重放所属会话已死 ⇒ 其（迟到的）成功 ack 不得落账。
    server.force_network_disconnect();
    wait_until(
        || agent.confirmed_office_id().is_none(),
        "membership withdrawn when the in-flight rejoin's session dies",
    )
    .await;

    // 新会话（第 3 次）重放并恢复。
    let _ = server.next_auth().await;
    let fresh = server.next_join().await;
    assert_eq!(fresh["office_id"], "office-stale");
    wait_until(
        || agent.confirmed_office_id().as_deref() == Some("office-stale"),
        "membership restored by the fresh session's replay",
    )
    .await;
    assert_eq!(
        recorder.count(),
        0,
        "被断连打断的回房不构成「失去」——新会话仍在自愈"
    );

    server.shutdown();
}

/// ❌B2 后置条件失败路径：namespace 会话未建立时，`connect()` 必须**如实失败并回滚**，
/// 不得放行「可继续使用的半初始化状态」。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespace_connect_timeout_fails_and_rolls_back() {
    let _ = tracing_subscriber::fmt::try_init();
    let (proxy, _shutdown) = start_stalled_namespace_server().await;
    let mut agent = agent_for("agent-stalled", "office-stalled", default_config());

    let error = agent
        .connect(&proxy.url)
        .await
        .expect_err("namespace 会话未建立时 connect MUST 失败，而非放行半初始化状态");
    assert!(
        matches!(error, SmcpAgentError::Connection(_)),
        "必须是连接类错误: {error:?}"
    );

    wait_until(
        || proxy.active_connections.load(Ordering::SeqCst) == 0,
        "failed connection must close all TCP streams",
    )
    .await;

    // 回滚：成员状态为 Disconnected，且槽位已清空（后续房间操作如实报「未连接」）。
    assert_eq!(
        agent.office_membership(),
        OfficeMembershipState::Disconnected
    );
    let join = agent
        .join_office("agent-stalled")
        .await
        .expect_err("回滚后不得仍能在该连接上发起房间请求");
    assert!(matches!(join, SmcpAgentError::Connection(_)), "{join:?}");
}

/// ❌B3 回归：已连接后再次 `connect()` **握手失败** ⇒ MUST NOT 破坏既有连接。
///
/// `connect()` 是**事务性**的：在后置条件成立之前不触碰既有槽位与后台 task，故失败的新尝试只丢弃本次
/// 新建的资源。本用例断言既有连接仍可用（房间请求照常）且其生命周期仍被消费（真实 TCP 中断后仍自动回房）。
#[tokio::test]
async fn failed_reconnect_keeps_the_existing_connection_usable() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let mut agent = agent_for("agent-keep", "office-keep", default_config());
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent.join_office("agent-keep").await.expect("initial join");
    let _ = server.next_join().await;
    assert_eq!(agent.office_membership(), joined("office-keep"));

    // 不可达地址：握手阶段即失败（既有状态自始至终未被触碰）。
    agent
        .connect("http://127.0.0.1:9")
        .await
        .expect_err("不可达地址 MUST 连接失败");
    assert_eq!(
        agent.office_membership(),
        joined("office-keep"),
        "失败的新连接 MUST NOT 动既有成员状态"
    );

    // 既有连接仍可用：房间请求照常（同一会话、同一服务端）。
    agent.leave_office().await.expect("既有连接仍可发房间请求");
    agent
        .join_office("agent-keep")
        .await
        .expect("既有连接仍可重新入房");
    assert_eq!(server.next_join().await["office_id"], "office-keep");

    // 既有连接的生命周期仍被消费：真实 TCP 中断后仍会重放回房（证明旧生命周期 task 未被误停）。
    server.force_network_disconnect();
    let _ = server.next_auth().await;
    assert_eq!(server.next_join().await["office_id"], "office-keep");
    wait_until(
        || agent.confirmed_office_id().as_deref() == Some("office-keep"),
        "rejoin still works on the preserved connection",
    )
    .await;

    server.shutdown();
}

/// ❌B3 回归：已连接后再次 `connect()` **namespace 超时** ⇒ MUST NOT 破坏既有连接。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn namespace_timeout_on_reconnect_keeps_the_existing_connection_usable() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let mut agent = agent_for(
        "agent-keep-stalled",
        "office-keep-stalled",
        default_config(),
    );
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent
        .join_office("agent-keep-stalled")
        .await
        .expect("initial join");
    let _ = server.next_join().await;

    // transport 可达、但 namespace 永不建立 ⇒ 新尝试超时失败；既有连接与成员状态必须原封不动。
    let (stalled_proxy, _stalled_shutdown) = start_stalled_namespace_server().await;
    agent
        .connect(&stalled_proxy.url)
        .await
        .expect_err("namespace 未建立时新的 connect MUST 失败");
    assert_eq!(
        agent.office_membership(),
        joined("office-keep-stalled"),
        "失败的新连接 MUST NOT 动既有成员状态"
    );
    agent.leave_office().await.expect("既有连接仍可发房间请求");
    assert_eq!(
        agent.office_membership(),
        OfficeMembershipState::Connected,
        "既有连接上退房成功 ⇒ 会话仍被服务端接受"
    );

    server.shutdown();
}

/// ❌B4 回归：并发 `leave_office` 必须与在途 `join_office` 在**操作门内**全序化。
///
/// 清意图若发生在取门之前，退房就能插进在途 join 的「发请求 → 落账」之间：那会作废一次**合法**的入房
/// 裁决（或反向造成「服务端已退房、本地仍报在房」）。本用例把第 2 次 join 的 ack 延迟 500ms 制造在途
/// 窗口再并发退房，断言：① 在途 join 的裁决**不被作废**（返回 Ok）；② 服务端最后收到的房间操作是
/// `leave`，且本地状态与之一致（不在房）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_leave_does_not_invalidate_an_in_flight_join() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(
        policy(|_| JoinOutcome::Accept),
        Some((2, Duration::from_millis(500))),
    )
    .await;
    let mut agent = agent_for("agent-order", "office-order", default_config());
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent
        .join_office("agent-order")
        .await
        .expect("initial join");
    assert_eq!(server.next_room_event().await, "join");

    // 第 2 次 join：服务端延迟 ack ⇒ 它**持门**等待。
    let joining = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.join_office("agent-order").await })
    };
    assert_eq!(
        server.next_room_event().await,
        "join",
        "必须先观测到在途 join 到达服务端"
    );

    // 并发退房：必须在在途 join 完成后才清意图 / 发请求（否则会作废其合法裁决）。
    agent.leave_office().await.expect("concurrent leave");
    joining
        .await
        .expect("join task")
        .expect("在途 join 的合法裁决 MUST NOT 被并发退房作废");

    assert_eq!(
        server.next_room_event().await,
        "leave",
        "退房请求必须排在在途 join 之后到达服务端"
    );
    assert_eq!(
        agent.office_membership(),
        OfficeMembershipState::Connected,
        "服务端最后一次房间操作是 leave ⇒ 本地不得仍宣称在房"
    );

    server.shutdown();
}

/// 边界：从未入房（无意图）时，重连**不得**重放任何 join。
#[tokio::test]
async fn reconnect_without_intent_does_not_replay() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let mut agent = agent_for("agent-no-intent", "office-no-intent", default_config());
    agent.connect(&server.url).await.expect("connect agent");
    assert_eq!(agent.office_membership(), OfficeMembershipState::Connected);
    let _ = server.next_auth().await;

    server.force_network_disconnect();
    let _ = server.next_auth().await;
    server.assert_no_join_for(Duration::from_secs(2)).await;
    assert_eq!(agent.confirmed_office_id(), None);

    server.shutdown();
}

/// `office_id` 可在运行期切换的 provider（模拟「Agent 换房」的调用方）。
///
/// `AuthProvider::get_agent_config` 返回**引用**，故配置必须存放在稳定位置——用固定数组 + 原子下标，
/// 而不是锁内可变值（后者无法返回引用）。
struct SwitchableAuthProvider {
    configs: [AgentConfig; 2],
    index: Arc<AtomicUsize>,
}

impl SwitchableAuthProvider {
    /// 返回 `(provider, 切换柄)`——provider 会被移入 Agent，故切换柄单独交回测试。
    fn new(agent: &str, first: &str, second: &str) -> (Self, Arc<AtomicUsize>) {
        let index = Arc::new(AtomicUsize::new(0));
        (
            Self {
                configs: [
                    AgentConfig {
                        agent: agent.to_string(),
                        office_id: first.to_string(),
                    },
                    AgentConfig {
                        agent: agent.to_string(),
                        office_id: second.to_string(),
                    },
                ],
                index: Arc::clone(&index),
            },
            index,
        )
    }
}

impl AuthProvider for SwitchableAuthProvider {
    fn get_agent_config(&self) -> &AgentConfig {
        &self.configs[self.index.load(Ordering::SeqCst)]
    }
}

/// 边界（协议 room-model §Agent 加入规则 1）：Agent 换房 MUST 先显式退房。
///
/// 本地以 canonical `4106` 快速失败（`details.office_id` = **当前**所在房），且**零请求**打到服务端；
/// 随后显式 `leave_office` → `join_office` 的两步语义得以为继（不适用 Computer 的自动换房规则）。
#[tokio::test]
async fn room_switch_requires_an_explicit_leave_first() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let (auth, office_switch) =
        SwitchableAuthProvider::new("agent-switch", "office-one", "office-two");
    let mut agent = AsyncSmcpAgent::new(auth, default_config());
    agent.connect(&server.url).await.expect("connect agent");
    let _ = server.next_auth().await;
    agent
        .join_office("agent-switch")
        .await
        .expect("join first office");
    assert_eq!(server.next_join().await["office_id"], "office-one");

    // 调用方把配置切到另一个房后直接入房 ⇒ 本地 4106，且不得发出任何请求。
    office_switch.store(1, Ordering::SeqCst);
    let rejection = agent
        .join_office("agent-switch")
        .await
        .expect_err("换房必须先显式退房（协议 room-model §Agent 加入规则 1）");
    match &rejection {
        SmcpAgentError::Protocol(protocol) => {
            assert_eq!(protocol.code, 4106, "{protocol:?}");
            assert_eq!(protocol.message, "Agent already in another room");
            assert_eq!(
                protocol.details.get("office_id").and_then(Value::as_str),
                Some("office-one"),
                "4106 的 details.office_id 必须是**当前**所在房，而非被拒的目标房"
            );
        }
        other => panic!("expected protocol 4106 rejection, got {other:?}"),
    }
    server.assert_no_join_for(Duration::from_secs(1)).await;

    // 显式两步：先退旧房，再入新房。
    agent.leave_office().await.expect("explicit leave");
    agent
        .join_office("agent-switch")
        .await
        .expect("join second office after leave");
    assert_eq!(server.next_join().await["office_id"], "office-two");
    assert_eq!(agent.confirmed_office_id().as_deref(), Some("office-two"));

    server.shutdown();
}

/// 在途首次入房与连接替换必须全序：先取得的操作门覆盖请求、ACK 和落账。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_replacement_waits_for_in_flight_join() {
    let mut server = start_rejoin_capture_server(
        policy(|_| JoinOutcome::Accept),
        Some((1, Duration::from_millis(700))),
    )
    .await;
    let mut agent = agent_for("agent-publish", "office-publish", default_config());
    agent.connect(&server.url).await.unwrap();
    server.next_auth().await;
    let joining = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.join_office("agent-publish").await })
    };
    server.next_join().await; // join 已发出，仍在等待 ACK
    agent.connect(&server.url).await.unwrap();
    joining
        .await
        .unwrap()
        .expect("replacement must not invalidate an in-flight join");
    let replay = server.next_join().await;
    assert_eq!(replay["office_id"], "office-publish");
    wait_until(
        || agent.confirmed_office_id().is_some(),
        "replacement membership",
    )
    .await;
    server.shutdown();
}

/// 主动关闭旧连接应立即唤醒在途非房间调用，不能继续等待永不到达的 ACK。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_connection_interrupts_old_in_flight_calls() {
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let mut agent = agent_for("agent-call", "office-call", default_config());
    agent.connect(&server.url).await.unwrap();
    let calling = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.get_tools("computer").await })
    };
    timeout(Duration::from_secs(5), server.calls_rx.recv())
        .await
        .unwrap()
        .unwrap();
    agent.connect(&server.url).await.unwrap();
    let error = timeout(Duration::from_secs(1), calling)
        .await
        .expect("retired connection must wake in-flight calls")
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, SmcpAgentError::Connection(_)), "{error:?}");
    server.shutdown();
}

/// 真实 Socket.IO 重连后立即被服务端断开，最终必须保持 Disconnected。
/// 回调乱序的确定性排列由状态机单测补充，避免靠调度概率验证守卫。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_disconnect_on_reconnect_does_not_leave_a_connected_session() {
    let mut server = start_capture_server(policy(|_| JoinOutcome::Accept), None, true).await;
    let mut agent = agent_for("agent-kicked", "office-kicked", default_config());
    agent.connect(&server.url).await.unwrap();
    server.next_auth().await;
    agent.join_office("agent-kicked").await.unwrap();
    server.next_join().await;
    server.force_network_disconnect();
    server.next_auth().await;
    wait_until(
        || agent.office_membership() == OfficeMembershipState::Disconnected,
        "server disconnect must be reflected",
    )
    .await;
    // 给已经派生的生命周期回调执行机会，检查没有迟到 Connect 复活状态。
    sleep(Duration::from_millis(500)).await;
    assert_eq!(
        agent.office_membership(),
        OfficeMembershipState::Disconnected
    );
    assert_eq!(agent.confirmed_office_id(), None);
    server.shutdown();
}

/// The synchronous facade must keep its runtime alive while idle, replay membership
/// after a real transport loss, and allow explicit leave to cancel recovery intent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_facade_replays_and_leave_cancels_recovery() {
    for reject_replay in [false, true] {
        let mut server = start_rejoin_capture_server(
            policy(move |attempt| {
                if reject_replay && attempt > 1 {
                    JoinOutcome::Reject(4101)
                } else {
                    JoinOutcome::Accept
                }
            }),
            None,
        )
        .await;
        let url = server.url.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        let (leave_tx, leave_rx) = oneshot::channel();
        let (left_tx, left_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let auth = DefaultAuthProvider::new("sync-rejoin".into(), "sync-office".into());
            let mut agent = smcp_agent::SyncSmcpAgent::new(auth, default_config()).unwrap();
            agent.connect(&url).unwrap();
            agent.join_office("sync-rejoin").unwrap();
            assert_eq!(agent.confirmed_office_id().as_deref(), Some("sync-office"));
            ready_tx.send(()).unwrap();
            // No active block_on: background recovery must still run on the owned runtime.
            leave_rx.blocking_recv().unwrap();
            if !reject_replay {
                // The server has observed the replay request, but its ACK may still
                // be in flight. Verify the synchronous facade commits recovery
                // before leave can erase the evidence of a missing state update.
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while agent.confirmed_office_id().as_deref() != Some("sync-office") {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "successful replay must restore the synchronous facade's confirmed office"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(agent.confirmed_office_id().as_deref(), Some("sync-office"));
                assert_eq!(
                    agent.office_membership(),
                    OfficeMembershipState::JoinedOffice {
                        office_id: "sync-office".into(),
                    }
                );
            }
            agent.leave_office().unwrap();
            assert_eq!(agent.office_membership(), OfficeMembershipState::Connected);
            left_tx.send(()).unwrap();
            finish_rx.blocking_recv().unwrap();
        });
        timeout(Duration::from_secs(10), ready_rx)
            .await
            .unwrap()
            .unwrap();
        server.next_auth().await;
        server.next_join().await;
        assert_eq!(server.next_room_event().await, "join");
        server.force_network_disconnect();
        server.next_auth().await;
        let replay = server.next_join().await;
        assert_eq!(replay["office_id"], "sync-office");
        assert_eq!(replay["name"], "sync-rejoin");
        assert_eq!(server.next_room_event().await, "join");
        leave_tx.send(()).unwrap();
        timeout(Duration::from_secs(10), left_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server.next_room_event().await, "leave");
        server.assert_no_join_for(Duration::from_secs(1)).await;
        finish_tx.send(()).unwrap();
        timeout(Duration::from_secs(10), worker)
            .await
            .unwrap()
            .unwrap();
        server.shutdown();
    }
}

/// Replacing an offline connection must stop its reconnect owner, including an
/// already-entered retry loop. Restoring the old endpoint must not resurrect it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_offline_connection_does_not_resurrect_retired_transport() {
    let mut old = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let mut new = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let mut agent = agent_for("agent-retirement", "office-retirement", default_config());
    agent.connect(&old.url).await.unwrap();
    old.next_auth().await;
    agent.join_office("agent-retirement").await.unwrap();
    old.next_join().await;

    old.reject_connections.store(true, Ordering::SeqCst);
    old.force_network_disconnect();
    timeout(Duration::from_secs(5), old.rejected_connection.notified())
        .await
        .expect("old client must actually attempt to reconnect while offline");
    agent.connect(&new.url).await.unwrap();
    new.next_auth().await;
    new.next_join().await;
    wait_until(
        || agent.confirmed_office_id().is_some(),
        "replacement membership",
    )
    .await;
    old.reject_connections.store(false, Ordering::SeqCst);
    // Negative observation window exceeds the dependency's 5s maximum backoff
    // plus its jitter; no polling is used to establish the broken behavior.
    assert!(
        timeout(Duration::from_secs(8), old.auth_rx.recv())
            .await
            .is_err(),
        "retired transport reconnected to the old endpoint"
    );
    assert_eq!(
        agent.confirmed_office_id().as_deref(),
        Some("office-retirement")
    );
    agent.leave_office().await.unwrap();
    old.shutdown();
    new.shutdown();
}

#[tokio::test]
async fn natural_disconnect_unblocks_auto_tools_and_later_notifications() {
    struct ToolsReceived(mpsc::UnboundedSender<String>);
    #[async_trait::async_trait]
    impl AsyncAgentEventHandler for ToolsReceived {
        async fn on_tools_received(
            &self,
            computer: &str,
            _tools: Vec<smcp::SMCPTool>,
            _agent: &AsyncSmcpAgent,
        ) -> Result<(), SmcpAgentError> {
            self.0.send(computer.to_string()).unwrap();
            Ok(())
        }
    }
    let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut config = default_config();
    config.auto_fetch_tools = true;
    config.get_timeout = 60; // Completion must come from disconnect, not the ACK timeout.
    let mut agent =
        agent_for("agent-natural", "office-natural", config).with_event_handler(ToolsReceived(tx));
    agent.connect(&server.url).await.unwrap();
    agent.join_office("agent-natural").await.unwrap();
    server.next_join().await;
    let socket = timeout(Duration::from_secs(3), server.sockets_rx.recv())
        .await
        .unwrap()
        .unwrap();
    socket
        .emit(
            "notify:update_tool_list",
            &json!({"computer":"computer-old"}),
        )
        .unwrap();
    timeout(Duration::from_secs(3), server.calls_rx.recv())
        .await
        .unwrap()
        .unwrap();
    server.force_network_disconnect();
    server.next_join().await;
    wait_until(
        || agent.office_membership() == joined("office-natural"),
        "automatic rejoin",
    )
    .await;
    server.ack_tools.store(true, Ordering::SeqCst);
    let socket = timeout(Duration::from_secs(3), server.sockets_rx.recv())
        .await
        .unwrap()
        .unwrap();
    socket
        .emit(
            "notify:update_tool_list",
            &json!({"computer":"computer-new"}),
        )
        .unwrap();
    let received = timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("old ACK wait blocked the notification consumer after rejoin")
        .unwrap();
    assert_eq!(received, "computer-new");
    assert!(
        rx.try_recv().is_err(),
        "retired call must not deliver tools"
    );
    agent.leave_office().await.unwrap();
    server.shutdown();
}

#[tokio::test]
async fn natural_disconnect_cancels_calls_without_membership_subscription() {
    use smcp_agent::transport::SocketIoTransport;
    for handlers in [false, true] {
        let mut server = start_rejoin_capture_server(policy(|_| JoinOutcome::Accept), None).await;
        let (transport, _notifications) = if handlers {
            SocketIoTransport::connect_with_handlers(&server.url, "/smcp", None, Default::default())
                .await
                .unwrap()
        } else {
            SocketIoTransport::connect(&server.url, "/smcp", None, Default::default())
                .await
                .unwrap()
        };
        let transport = Arc::new(transport);
        let calling = {
            let transport = transport.clone();
            tokio::spawn(async move { transport.call("client:get_tools", json!({}), 60).await })
        };
        timeout(Duration::from_secs(3), server.calls_rx.recv())
            .await
            .unwrap()
            .unwrap();
        server.force_network_disconnect();
        let error = timeout(Duration::from_secs(3), calling)
            .await
            .expect(
                "natural disconnect must invalidate calls without an Agent lifecycle subscriber",
            )
            .unwrap()
            .unwrap_err();
        assert!(matches!(error, SmcpAgentError::Connection(_)), "{error:?}");
        // The measured call must fail with Connection above. Cleanup after a forced
        // TCP break may additionally report a failed CLOSE write; retirement still runs.
        let cleanup = timeout(
            Duration::from_secs(3),
            Arc::try_unwrap(transport).ok().unwrap().disconnect(),
        )
        .await
        .expect("transport retirement must finish");
        match cleanup {
            Ok(()) => {}
            Err(SmcpAgentError::Network(error)) => {
                eprintln!("CLOSE write after forced disconnect: {error}")
            }
            Err(error) => panic!("unexpected cleanup failure: {error}"),
        }
        server.shutdown();
    }
}
