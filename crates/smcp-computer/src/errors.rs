/*!
* 文件名: errors.rs
* 作者: JQQ
* 创建日期: 2025/12/15
* 最后修改日期: 2025/12/15
* 版权: 2023 JQQ. All rights reserved.
* 依赖: thiserror
* 描述: Computer模块的错误定义 / Error definitions for Computer module
*/

use smcp::utils::office_rejoin::{RejoinError, RejoinErrorKind};
use thiserror::Error;

/// Computer模块的Result类型别名 / Result type alias for Computer module
pub type ComputerResult<T> = Result<T, ComputerError>;

/// Computer模块的错误类型 / Error type for Computer module
#[derive(Debug, Error)]
pub enum ComputerError {
    #[error("Input not found: {input_id}")]
    /// 输入项未找到 / Input not found
    InputNotFound { input_id: String },

    #[error("Server {bundle_id} is not active")]
    /// 服务器未激活 / Server not active。
    /// 字段 `bundle_id`：目标 server 身份键（**非** display 名，协议 0.3.0 §身份正交性 #18）。
    ServerNotActive { bundle_id: String },

    #[error("MCP server not found: {0}")]
    /// 目标 MCP Server 未注册（`get_resources` → 处理器映射 4014）/ target MCP server not registered
    /// (`get_resources` → handler maps 4014)。对标 Python `MCPServerNotFoundError`。
    McpServerNotFound(String),

    #[error("MCP capability '{capability}' not supported by server '{bundle_id}'")]
    /// MCP Server 未声明所需 capability（`get_resources` → 处理器映射 4015）/ required capability not
    /// declared (`get_resources` → handler maps 4015)。对标 Python `MCPCapabilityNotSupportedError`。
    /// 结构化分流字段：`bundle_id`（server 身份键，协议 0.3.0 §身份正交性 #18）+ `capability` 供 handler 直接平铺为
    /// flat ErrorPayload 顶层 `mcp_server`/`capability`（`with_mcp_server`/`with_capability`），无需再解析字符串。
    McpCapabilityNotSupported {
        /// 目标 MCP Server 的 bundle_id（顶层 `mcp_server`）。
        bundle_id: String,
        /// 缺失的 capability 名（顶层 `capability`，如 `"resources"`）。
        capability: String,
    },

    #[error("VRL syntax error: {message}")]
    /// VRL语法错误 / VRL syntax error
    VrlSyntaxError { message: String },

    #[error("Tool execution timeout after {timeout}s")]
    /// 工具执行超时 / Tool execution timeout
    ToolExecutionTimeout { timeout: u64 },

    #[error("MCP client error: {0}")]
    /// MCP客户端错误 / MCP client error
    McpClientError(#[from] McpClientError),

    #[error("IO error: {0}")]
    /// IO错误 / IO error
    IoError(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    /// 序列化错误 / Serialization error
    SerializationError(#[from] serde_json::Error),

    #[error("Transport error: {0}")]
    /// 传输层错误 / Transport error
    TransportError(String),

    #[error("Invalid configuration: {0}")]
    /// 无效配置 / Invalid configuration
    InvalidConfiguration(String),

    #[error("Connection error: {0}")]
    /// 连接错误 / Connection error
    ConnectionError(String),

    /// Structured stdio child-process initialization diagnostics.
    ///
    /// **透传内层文案**（#226 复审 🟡8）：内层 `StdioInitializationError` 已按失败相位写好类别前缀
    /// （`InitializeTimeout` ⇒ `Timeout error: …`，其余 ⇒ `Connection error: …`）。此处若再套一层
    /// `"Connection error: "`，非超时相位会产出 `Connection error: Connection error: …` 的重复前缀，
    /// 而超时相位会被**错误分类**为连接错误——与变体语义不符，故不再包裹。
    #[error("{0}")]
    StdioInitialization(#[from] crate::mcp_clients::StdioInitializationError),

    #[error("HTTP authentication error: {0}")]
    /// Structured HTTP authentication negotiation result.
    HttpAuthentication(#[from] crate::mcp_clients::HttpAuthenticationError),

    #[error("Protocol version mismatch: {0}")]
    /// 协议版本握手不匹配 / Protocol-version handshake mismatch (HS-02 #22)。
    ///
    /// 连接 URL 携带 [`smcp::PROTOCOL_VERSION`] 后，服务端版本握手判定不兼容：HTTP 400 body
    /// 中携带 4008 [`smcp::ErrorPayload`]（polling 握手），经
    /// [`smcp::utils::handshake::build_protocol_version_error`] 映射为强类型
    /// [`smcp::ProtocolVersionError`]。镜像 Python `a2c_smcp/computer/socketio/client.py`。
    ProtocolVersionMismatch(#[from] smcp::ProtocolVersionError),

    #[error("Runtime error: {0}")]
    /// 运行时错误 / Runtime error
    RuntimeError(String),

    #[error("Permission error: {0}")]
    /// 权限错误 / Permission error
    PermissionError(String),

    #[error("Timeout error: {0}")]
    /// 超时错误 / Timeout error
    TimeoutError(String),

    #[error("Protocol error: {0}")]
    /// 协议错误 / Protocol error
    ProtocolError(String),

    /// 对端在 ack 上回传的**结构化协议拒绝**（房间/身份类）：协议码与 `details` **原样保留**。
    ///
    /// 与 [`Self::ProtocolError`] 的分工（#226 复审 🟡4）：`ProtocolError(String)` 是**本端**发现的
    /// 协议违约（字符串描述即可，没有对端码）；本变体承载**对端裁决**，故必须让消费方**按码分流**——
    /// 协议 §建议的重试策略把 `4101`（本 role 席位被占，protocol#66 泛化后含 Computer 席）定为
    /// 传输层重连后的瞬态冲突（可有界退避重试），`4106` / `400` 为永久失败；`4105` 已转预留码
    /// （收到即协议违规，绝不重试）。历史实现把整包 `format!` 成 `"room join rejected (4101): …"`，
    /// 消费方只能靠字符串解析（#219 的按码退避因此无从实现）。
    ///
    /// Carries the peer's structured rejection verbatim so consumers can dispatch on `code` instead of
    /// parsing a formatted string.
    #[error("Protocol rejection ({code}): {message}")]
    ProtocolRejection {
        /// 对端 flat `ErrorPayload.code`（如 `4101` / `4106`；`4105` 为预留码，仅可能来自违规对端）。
        code: i64,
        /// 对端 `message`（协议 canonical 文案）。
        message: String,
        /// 对端 `details` 原样保留（诊断容器；`Agent` 侧同款字段语义见 `SmcpProtocolError::details`）。
        details: Option<serde_json::Value>,
    },

    /// The requested name differs from the immutable connection identity.
    #[error(
        "Connection identity is immutable: this connection declares `{current}`, not `{requested}` \
         — create a new connection to change the name"
    )]
    IdentityMismatch {
        /// 本连接身份（建立该 Socket.IO 连接时声明的名字）。
        current: String,
        /// 本次请求要声明的名字。
        requested: String,
    },

    #[error("Socket.IO error: {0}")]
    /// Socket.IO错误 / Socket.IO error
    SocketIoError(String),

    #[error("Validation error: {0}")]
    /// 验证错误 / Validation error
    ValidationError(String),

    #[error("Invalid state: {0}")]
    /// 无效状态 / Invalid state
    InvalidState(String),

    #[error("Render error: {0}")]
    /// 渲染错误 / Render error
    RenderError(String),

    #[error("Input resolution error: {0}")]
    /// D1 运行期 input/secret 解析错误（#112 S5）：必填 input 未解析且无默认值 → 结构化错误（**非仅日志**），
    /// 由 client 经 `RuntimeOptions.input_resolver` / `secret_resolver` 补录。SDK 不落盘明文值/secret。
    /// Structured input-resolution error surfaced instead of silently defaulting to an empty string。
    InputResolution(#[from] crate::inputs::runtime_resolver::InputResolutionError),

    #[error("Config persistence error: {0}")]
    /// #113 S6：SDK-owned config CRUD 落盘失败（只读 origin / synthesized bundled / 文件锁 / I/O / 损坏文件）。
    /// 消息由 [`crate::settings::config::ConfigCrudError`] 的 Display 派生——**只含写目标 / 路径 / 原因，无 secret
    /// 值**（落盘的是原始 `${input:*}` 引用，D1/§4.6.6）。runtime mutate（add_or_update/remove_server）经此报错。
    /// Config-layer persistence failure surfaced from `update_config`; carries no secret values。
    ConfigPersist(String),

    /// protocol#64：Computer 稳定身份持久化失败（不可读 / 损坏 / 空 / 无法创建）。
    ///
    /// **本地**错误（`error_code` 500），不上 wire：身份文件损坏时必须 fail-fast，不得静默重生成
    /// 或覆写（重置身份是显式入口）。`reason` 只含路径与原因，不含任何 secret。
    /// Local-only identity-store failure (HTTP-500 analogue); never sent on the wire. Corrupt or
    /// unreadable identity MUST fail fast — never silently regenerate or overwrite.
    ///
    /// 处置指引由**具体原因**决定（写在 `reason` 里）：只有「文件内容无效 / 非 UTF-8」才提示
    /// 运行 `smcp-computer identity reset`（或删除文件）重建；非绝对路径 / 权限 / 路径是目录等
    /// 重试或删文件都无效，不能给同一句 hint（否则用户会照抄未展开的哨兵路径去删真实身份文件）。
    /// Remediation belongs to the specific `reason`, not to every identity-store error.
    #[error("Computer identity store error at {path}: {reason}")]
    IdentityStore {
        /// 身份文件路径 / identity file path.
        path: String,
        /// 失败原因 / failure reason.
        reason: String,
    },
}

impl From<Box<dyn std::error::Error + Send + Sync>> for ComputerError {
    fn from(err: Box<dyn std::error::Error + Send + Sync>) -> Self {
        ComputerError::RuntimeError(err.to_string())
    }
}

impl From<crate::mcp_clients::RenderError> for ComputerError {
    fn from(err: crate::mcp_clients::RenderError) -> Self {
        ComputerError::RenderError(err.to_string())
    }
}

/// Computer 错误 → 回房类别的适配 / adapter from `ComputerError` to the shared rejoin policy.
///
/// 生产 join 路径上的「绑定会话失效」由 [`ComputerError::SocketIoError`] 承载：`emit_with_ack`
/// 发送失败在该错误生成时即被包成 `AckCallError::Interrupted`，随后映射为
/// `JoinOfficeFailure::Interrupted`（`socketio_client.rs` join 路径），**在进入本分类前**就分流为
/// 「保留重放意图、不重试」——见前置分流测试
/// `classified_join_reports_interrupted_when_transport_is_closed` /
/// `interrupted_rejoin_preserves_intent_and_pending_updates`。
///
/// 因此分类层必须把 [`ComputerError::SocketIoError`] 保持为永久失败：同一个变体也承载 ACK 超时
/// 与坏形状（这些重试不改变结果）。[`ComputerError::ConnectionError`] 臂是防御映射，join 路径
/// **不可达**。对端 [`ComputerError::ProtocolRejection`] 按其码交公共裁决（仅 `4101` 可退避重试）；
/// 其余一律永久失败。
///
/// 白名单、退避曲线与预算判据见 [`smcp::utils::office_rejoin`]（单一权威，不得在此复制）。
impl RejoinError for ComputerError {
    fn rejoin_error_kind(&self) -> RejoinErrorKind {
        match self {
            ComputerError::ConnectionError(_) => RejoinErrorKind::Connection,
            ComputerError::ProtocolRejection { code, .. } => RejoinErrorKind::Protocol(*code),
            _ => RejoinErrorKind::Other,
        }
    }
}

impl ComputerError {
    /// 获取错误码 / Get error code
    /// 参考 A2C-SMCP 协议错误码规范 / Reference A2C-SMCP protocol error code spec
    pub fn error_code(&self) -> i32 {
        match self {
            // 工具相关错误 / Tool related errors
            ComputerError::ToolExecutionTimeout { .. } => 4004, // TOOL_TIMEOUT

            // 输入相关错误 / Input related errors
            ComputerError::InputNotFound { .. } => 404, // NOT_FOUND

            // 服务器相关错误 / Server related errors
            ComputerError::ServerNotActive { .. } => 404, // NOT_FOUND

            // MCP get_resources 路由错误 / MCP get_resources routing errors
            ComputerError::McpServerNotFound(_) => smcp::ErrorCode::McpServerNotFound.code(), // 4014
            ComputerError::McpCapabilityNotSupported { .. } => {
                smcp::ErrorCode::McpCapabilityNotSupported.code() // 4015
            }

            // 语法/验证错误 / Syntax/Validation errors
            ComputerError::VrlSyntaxError { .. } => 400, // BAD_REQUEST
            ComputerError::ValidationError(_) => 400,    // BAD_REQUEST
            ComputerError::InvalidConfiguration(_) => 400, // BAD_REQUEST
            ComputerError::RenderError(_) => 400,        // BAD_REQUEST
            ComputerError::InputResolution(_) => 400, // BAD_REQUEST（client 须补录 input/secret）

            // 连接错误 / Connection errors
            ComputerError::ConnectionError(_) => 500, // INTERNAL_ERROR
            ComputerError::StdioInitialization(_) => 500, // INTERNAL_ERROR
            ComputerError::HttpAuthentication(error) => match error {
                crate::mcp_clients::HttpAuthenticationError::Forbidden => 403,
                crate::mcp_clients::HttpAuthenticationError::OAuthRequired
                | crate::mcp_clients::HttpAuthenticationError::StaticCredentialsRejected
                | crate::mcp_clients::HttpAuthenticationError::UnsupportedChallenge
                | crate::mcp_clients::HttpAuthenticationError::OAuthDiscoveryFailed
                | crate::mcp_clients::HttpAuthenticationError::Unauthorized => 401,
            },
            ComputerError::TransportError(_) => 500, // INTERNAL_ERROR
            ComputerError::SocketIoError(_) => 500,  // INTERNAL_ERROR

            // 协议版本握手不匹配 / Protocol version mismatch (4008)
            ComputerError::ProtocolVersionMismatch(_) => {
                smcp::ErrorCode::ProtocolVersionMismatch.code()
            }

            // 超时错误 / Timeout errors
            ComputerError::TimeoutError(_) => 408, // TIMEOUT

            // 权限错误 / Permission errors
            ComputerError::PermissionError(_) => 403, // FORBIDDEN

            // 协议错误 / Protocol errors
            ComputerError::ProtocolError(_) => 500, // INTERNAL_ERROR
            // 对端结构化拒绝：码空间就是协议码本身（4101/4102/4105/4106…），原样透出以便按码分流。
            ComputerError::ProtocolRejection { code, .. } => *code as i32,
            // 本地身份不变量（#224）：与对端对同一违约的裁决同码，消费方分流口径不变。
            ComputerError::IdentityMismatch { .. } => 403, // FORBIDDEN

            // 状态错误 / State errors
            ComputerError::InvalidState(_) => 400, // BAD_REQUEST

            // MCP客户端错误 / MCP client errors
            ComputerError::McpClientError(e) => e.error_code(),

            // IO和序列化错误 / IO and serialization errors
            ComputerError::IoError(_) => 500, // INTERNAL_ERROR
            ComputerError::SerializationError(_) => 400, // BAD_REQUEST

            // 运行时错误 / Runtime errors
            ComputerError::RuntimeError(_) => 500, // INTERNAL_ERROR

            // #113 S6：config 落盘错误（只读 origin / synthesized / I/O）/ config persistence errors
            ComputerError::ConfigPersist(_) => 400, // BAD_REQUEST（写目标不可写 / 非法实体）

            // protocol#64：本地身份存储错误（不上 wire）/ local identity-store error (never on the wire)
            ComputerError::IdentityStore { .. } => 500, // INTERNAL_ERROR
        }
    }
}

impl McpClientError {
    /// 获取错误码 / Get error code
    pub fn error_code(&self) -> i32 {
        match self {
            McpClientError::NotConnected => 500,        // INTERNAL_ERROR
            McpClientError::ConnectionFailed(_) => 500, // INTERNAL_ERROR
            McpClientError::ConnectionError(_) => 500,  // INTERNAL_ERROR
            McpClientError::ToolCallFailed(_) => 4003,  // TOOL_EXECUTION_FAILED
            McpClientError::InvalidState(_) => 400,     // BAD_REQUEST
            McpClientError::ProcessError(_) => 500,     // INTERNAL_ERROR
            McpClientError::TimeoutError(_) => 408,     // TIMEOUT
            McpClientError::ProtocolError(_) => 500,    // INTERNAL_ERROR
            McpClientError::ToolError(_) => 4003,       // TOOL_EXECUTION_FAILED
            McpClientError::ConfigError(_) => 400,      // BAD_REQUEST
            McpClientError::InternalError(_) => 500,    // INTERNAL_ERROR
        }
    }
}

/// MCP客户端错误 / MCP client error
#[derive(Debug, Error)]
pub enum McpClientError {
    #[error("Not connected to server")]
    /// 未连接到服务器 / Not connected
    NotConnected,

    #[error("Connection failed: {0}")]
    /// 连接失败 / Connection failed
    ConnectionFailed(String),

    #[error("Connection error: {0}")]
    /// 连接错误 / Connection error
    ConnectionError(String),

    #[error("Tool call failed: {0}")]
    /// 工具调用失败 / Tool call failed
    ToolCallFailed(String),

    #[error("Invalid state: {0}")]
    /// 无效状态 / Invalid state
    InvalidState(String),

    #[error("Process error: {0}")]
    /// 进程错误 / Process error
    ProcessError(String),

    #[error("Timeout error: {0}")]
    /// 超时错误 / Timeout error
    TimeoutError(String),

    #[error("Protocol error: {0}")]
    /// 协议错误 / Protocol error
    ProtocolError(String),

    #[error("Tool error: {0}")]
    /// 工具错误 / Tool error
    ToolError(String),

    #[error("Config error: {0}")]
    /// 配置错误 / Config error
    ConfigError(String),

    #[error("Internal error: {0}")]
    /// 内部错误 / Internal error
    InternalError(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #226 复审 🟡4：对端结构化拒绝 MUST 保留 `code` / `details`，使消费方**按码分流**
    /// （瞬态 `4101` vs 永久 `4106` / `400`；`4105` 为预留码，收到即协议违规、绝不重试），
    /// 而不是解析 `"room join rejected (4101): …"` 这类格式化字符串。
    #[test]
    fn protocol_rejection_preserves_code_message_and_details() {
        let err = ComputerError::ProtocolRejection {
            code: 4101,
            message: "Room already has an agent".to_string(),
            details: Some(serde_json::json!({"office_id": "office-a"})),
        };

        // ① 码原样透出（`error_code()` 不再是笼统 500）。
        assert_eq!(err.error_code(), 4101);
        // ② 结构化字段可直接 match，无需字符串解析。
        match &err {
            ComputerError::ProtocolRejection {
                code,
                message,
                details,
            } => {
                assert_eq!(*code, 4101);
                assert_eq!(message, "Room already has an agent");
                assert_eq!(
                    details
                        .as_ref()
                        .and_then(|d| d.get("office_id"))
                        .and_then(|v| v.as_str()),
                    Some("office-a")
                );
            }
            other => panic!("expected ProtocolRejection, got {other:?}"),
        }
        // ③ Display 仍携带码与文案（日志可读）。
        let displayed = err.to_string();
        assert!(displayed.contains("4101"), "{displayed}");
        assert!(
            displayed.contains("Room already has an agent"),
            "{displayed}"
        );
    }

    #[test]
    fn test_protocol_version_mismatch_from_payload() {
        // HS-02 #22: 4008 body → ProtocolVersionError → ComputerError::ProtocolVersionMismatch
        // 经 #[from] 自动转换；error_code() 返回 4008；Display 透传诊断字段。
        let body = r#"{"code":4008,"message":"Protocol version mismatch","server_version":"0.3.0","client_version":"0.2.0","min_supported":"0.3.0","max_supported":"0.3.999"}"#;
        let payload = smcp::utils::handshake::extract_4008_payload(body).expect("4008 应被识别");
        let pve = smcp::utils::handshake::build_protocol_version_error(&payload);
        let err: ComputerError = pve.into();
        assert_eq!(err.error_code(), 4008);
        match err {
            ComputerError::ProtocolVersionMismatch(e) => {
                assert_eq!(e.server_version.as_deref(), Some("0.3.0"));
                assert_eq!(e.client_version.as_deref(), Some("0.2.0"));
                let s = e.to_string();
                assert!(s.contains("server=0.3.0"));
                assert!(s.contains("client=0.2.0"));
            }
            other => panic!("expected ProtocolVersionMismatch, got {other:?}"),
        }
    }
}
