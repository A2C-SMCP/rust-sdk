//! #322 S5 —— 真实 Streamable HTTP 传输自然死亡 → 惰性 Error 收敛 + 可拆除（CI-safe）。
//!
//! 覆盖 code review 🔴：rmcp 2.2 `StreamableHttpClientWorker` 在连接后请求失败时只把
//! `ServiceError::TransportSend` 返回单个请求，worker/service loop 与 Peer 通道保持存活；
//! `is_closed()/is_transport_closed()` 不翻转。因此必须在 HTTP RPC 错误路径识别连接级错误并置 Error。
//!
//! 使用 in-process mock（`127.0.0.1:0`），关闭监听模拟服务器下线；所有真实 socket 操作均有 time-box。

#[path = "common/streamable_mock.rs"]
mod streamable_mock;

use std::collections::HashMap;
use std::time::Duration;

use hyper::StatusCode;
use smcp_computer::mcp_clients::http_client::HttpMCPClient;
use smcp_computer::mcp_clients::model::{
    BundleId, ClientState, HttpServerParameters, MCPClientError, MCPClientProtocol,
    MCPServerConnectionState,
};
use smcp_computer::mcp_clients::{HttpServerConfig, MCPServerConfig, MCPServerManager};
use streamable_mock::{spawn_streamable_mock_with_handle, MockOpts};

const TIMEOUT: Duration = Duration::from_secs(10);

fn mock_params(mock: &streamable_mock::StreamableMockHandle) -> HttpServerParameters {
    HttpServerParameters {
        url: format!("http://127.0.0.1:{}", mock.port),
        headers: HashMap::new(),
    }
}

/// 真实 `HttpMCPClient`：服务器下线后下一次 RPC 识别连接级错误 → 惰性置 Error → 可 disconnect。
#[tokio::test]
async fn http_real_transport_death_marks_client_error_and_disconnect_succeeds() {
    let mock = spawn_streamable_mock_with_handle(MockOpts::default()).await;
    let client = HttpMCPClient::new(mock_params(&mock));
    tokio::time::timeout(TIMEOUT, client.connect())
        .await
        .expect("connect timed out")
        .expect("connect failed");
    assert_eq!(client.state(), ClientState::Connected);

    mock.shutdown().await;

    let error = tokio::time::timeout(TIMEOUT, client.list_tools())
        .await
        .expect("list_tools timed out")
        .expect_err("server shut down; list_tools must fail");
    assert!(
        matches!(
            &error,
            MCPClientError::ConnectionError(_) | MCPClientError::ProtocolError(_)
        ),
        "unexpected error: {error:?}"
    );
    assert_eq!(
        client.state(),
        ClientState::Error,
        "real HTTP transport death must lazily mark ClientState::Error (error: {error:?})"
    );

    tokio::time::timeout(TIMEOUT, client.disconnect())
        .await
        .expect("disconnect timed out")
        .expect("disconnect from Error must succeed");
    assert_eq!(client.state(), ClientState::Disconnected);
}

/// manager 端到端：真实 HTTP 传输死亡 → 状态回调收敛 remembered Error → stop 可正常拆除。
#[tokio::test]
async fn manager_converges_http_natural_death_and_stop_succeeds() {
    let mock = spawn_streamable_mock_with_handle(MockOpts::default()).await;
    let bundle_id = BundleId::try_from("nt-http".to_string()).unwrap();
    let mut config = HttpServerConfig::new("nt-http", mock_params(&mock));
    config.bundle_id = Some(bundle_id.clone());
    let manager = MCPServerManager::new();
    manager
        .initialize(vec![MCPServerConfig::Http(config)])
        .await
        .expect("manager initialize failed");
    tokio::time::timeout(TIMEOUT, manager.start_client_by_id(&bundle_id))
        .await
        .expect("start timed out")
        .expect("start failed");

    let rows = manager.get_server_runtime_statuses().await;
    let row = rows
        .iter()
        .find(|row| row.bundle_id == bundle_id)
        .expect("status row must exist");
    assert!(row.is_connected(), "initial projection must be Connected");

    mock.set_dead(true);

    // 真实 RPC 触发传输死亡识别（health_check 默认调用 list_tools）。
    let _health = tokio::time::timeout(TIMEOUT, manager.check_server_health(&bundle_id)).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if manager.remembered_connection_state(&bundle_id).await
                == Some(MCPServerConnectionState::Error)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("manager remembered state did not converge to Error after HTTP natural death");
    assert_eq!(
        manager.remembered_connection_state(&bundle_id).await,
        Some(MCPServerConnectionState::Error),
        "real transport death must converge manager remembered state to Error"
    );
    let rows = manager.get_server_runtime_statuses().await;
    let row = rows
        .iter()
        .find(|row| row.bundle_id == bundle_id)
        .expect("status row must exist after natural death");
    assert_eq!(row.connection, MCPServerConnectionState::Error);

    // #322 review 🔴1：自然死亡后公开 start_client_by_id / start_all 不得永久复用 Error 态缓存 client。
    mock.set_dead(false);
    tokio::time::timeout(TIMEOUT, manager.start_client_by_id(&bundle_id))
        .await
        .expect("recovery start timed out")
        .expect("start after HTTP natural death must recover (must not reuse Error client)");
    assert_eq!(
        manager.remembered_connection_state(&bundle_id).await,
        Some(MCPServerConnectionState::Connected)
    );
    let rows = manager.get_server_runtime_statuses().await;
    let row = rows
        .iter()
        .find(|row| row.bundle_id == bundle_id)
        .expect("status row must exist after recovery");
    assert!(row.is_connected(), "recovered client must be Connected");
    assert!(
        !manager.list_available_tools().await.is_empty(),
        "recovered client must re-expose its tools"
    );

    let stopped = tokio::time::timeout(TIMEOUT, manager.stop_client_by_id(&bundle_id))
        .await
        .expect("stop timed out")
        .expect("stop after recovery must succeed");
    assert!(stopped, "stop must report an actual stop");
    let rows = manager.get_server_runtime_statuses().await;
    let row = rows
        .iter()
        .find(|row| row.bundle_id == bundle_id)
        .expect("status row must exist after stop");
    assert_eq!(row.connection, MCPServerConnectionState::Disconnected);
    assert_eq!(
        manager.remembered_connection_state(&bundle_id).await,
        Some(MCPServerConnectionState::Disconnected)
    );
    mock.shutdown().await;
}

/// #322 review：活服务器的 HTTP 错误状态（含 5xx 维护页）不得置 Error；401/403 后仍 Connected。
#[tokio::test]
async fn http_error_statuses_keep_client_connected() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
    ] {
        let mock = spawn_streamable_mock_with_handle(MockOpts {
            reject_status: status,
            ..MockOpts::default()
        })
        .await;
        let client = HttpMCPClient::new(mock_params(&mock));
        tokio::time::timeout(TIMEOUT, client.connect())
            .await
            .expect("connect timed out")
            .expect("connect failed");
        let result = tokio::time::timeout(
            TIMEOUT,
            client.call_tool("protected", serde_json::json!({})),
        )
        .await
        .expect("call_tool timed out");
        assert!(result.is_err(), "HTTP {status} must reject tools/call");
        assert_eq!(
            client.state(),
            ClientState::Connected,
            "live HTTP status {status} must not mark the client Error"
        );
        tokio::time::timeout(TIMEOUT, client.disconnect())
            .await
            .expect("disconnect timed out")
            .expect("disconnect failed");
        mock.shutdown().await;
    }
}
