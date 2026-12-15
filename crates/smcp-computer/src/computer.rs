/*!
* 文件名: computer
* 作者: JQQ
* 创建日期: 2025/12/16
* 最后修改日期: 2025/12/16
* 版权: 2023 JQQ. All rights reserved.
* 依赖: tokio, async-trait, serde, tracing
* 描述: Computer核心模块实现 / Core Computer module implementation
*/

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::Weak;
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

// INT-01 #68：SKILL / blob 子系统编排 / SKILL & blob subsystem orchestration。
use crate::blob::{
    build_protected_paths, decode_blob_handle, default_thresholds, encode_toolspool_handle,
    resolve_for_pull, resolve_path as resolve_read_path_core,
    resolve_read_roots_and_landing_root_with_policy, resolve_read_roots_with_policy,
    BlobHandleError, BlobResolver, BlobThresholds, BlobTooLargeError, BlobUploadStore,
    DecodedHandle, PathAccessPolicy, PathHandlePayload, PathResolveError, ProtectedPaths, ReadRoot,
    ResolveReason, ResolvedBlob, ResolvedPath, SkillBlobResolver, SkillRootLookup,
    ToolspoolBlobResolver, ToolspoolBlobStore,
};
use smcp::utils::path_norm::{native_platform, PathPlatform};
// 治理生命周期：只导入类型；自由函数全限定调用以免与同名 Computer 方法混淆 / types only; call free fns FQ.
use crate::governance::{
    resolve_governance_snapshot, GovernanceArgs, GovernanceQueryError, GovernanceRuntimeOverlay,
    GovernanceSnapshot, ListPluginsOptions, MarketplaceSnapshot, PluginSnapshot, PluginStatus,
};
use crate::inventory::{McpOwnership, McpServerWithMetadata};
use crate::settings::config::{
    import_mcp_servers as import_mcp_servers_cfg, load_config, preflight_mcp_import, update_config,
    ConfigContext, ConfigEdit, ConfigEntity, EditIntent, PlannedServer, PreflightReport,
    ProvenanceScope, WriteScope, WriteTargetError, WriteTargetOptions,
};
use crate::settings::installer::{
    DisableOptions, EnableOptions, InstallOptions, McpInstallHooks, PluginInstallError,
    UninstallOptions,
};
use crate::settings::lifecycle::{
    AddMarketplaceParams, GovernanceError, MarketplaceAddOutcome, MarketplaceRefreshRow,
    MarketplaceRemoveOutcome, RemoveMarketplaceParams,
};
use crate::settings::mcp_config::{
    canonicalize_persist_body, mcp_server_status, McpApprovalStatus,
};
use crate::settings::policy::resolve_settings_with_policy;
use crate::settings::reconciler::InstalledPluginRecord;
use crate::settings::recovery::{
    plugin_enabled_origin, BundledServerRecord, GovernanceRecoveryReport,
};
use crate::settings::schema::{
    SettingsScope, FIELD_DISABLED_MCPJSON_SERVERS, FIELD_ENABLED_MCPJSON_SERVERS,
    FIELD_ENABLED_PLUGINS, FIELD_ENABLE_ALL_PROJECT_MCP, FIELD_EXTRA_KNOWN_MARKETPLACES,
    FIELD_LANDING_ROOT, POLICY_ONLY_FIELDS,
};
use crate::settings::scope::EnvMap;
use crate::skills::{
    resolve_skill_home, resolve_skill_view, stage_user_skills, user_dropin_root, AsyncCallback,
    CallbackResult, McpSkillRefreshReport, McpSkillRefresher, OnChange, SkillEventDebouncer,
    SkillFileWatcher, SkillRegistry, SkillResourceView, SkillSandboxError, SkillSourceConflict,
    MCP_SKILL_DISCOVERY_TIMEOUT, MCP_SKILL_STAGING_ARTIFACT_MAX_AGE, MCP_SKILL_STAGING_TIMEOUT,
    SOURCE_USER,
};
use smcp::utils::env_truthy;
use smcp::A2CSkillRef;

use smcp::{ErrorPayload, PutBlobReq, PutBlobRet};

use crate::errors::{ComputerError, ComputerResult};
// #162：结构化 Runtime diagnostics 词汇（记录 / 清除接线全走 `RuntimeStatus` 的键控集）。
use crate::diagnostics::{
    classify_recovery, DiagnosticCode, DiagnosticOperation, DiagnosticSeverity, DiagnosticSource,
    DiagnosticTarget, RuntimeDiagnostic,
};
use crate::inputs::handler::InputHandler;
use crate::inputs::load_env_file;
use crate::inputs::model::InputValue;
use crate::inputs::plugin_pool::PluginScope;
use crate::inputs::runtime_resolver::{
    validate_resolved_value, InputKind, InputResolutionError, InputValueResolver,
    SecretValueResolver,
};
use crate::inputs::{env_var_name, utils::run_command};
use crate::mcp_clients::{
    manager::MCPServerManager,
    model::{
        content_as_text, is_call_tool_error, BundleId, CallToolResult, CancellableCallOutcome,
        Content, MCPServerConfig, MCPServerInput, MCPServerRuntimeStatus, McpChangeKind,
        McpServerNotification, ReadResourceResult, Resource, ServerName, Tool,
        WindowEnumerationReport,
    },
    ConfigRender, RenderError,
};
use crate::oauth::{InMemoryOAuthCredentialStore, OAuthCredentialStore};
use crate::socketio_client::{
    SmcpComputerClient, SmcpComputerClientBuilder, DEFAULT_NAMESPACE_CONNECT_TIMEOUT,
    DEFAULT_OFFICE_REJOIN_BUDGET,
};
use crate::status::{ComputerEvent, ComputerStatusSnapshot, LifecycleState, RuntimeStatus};

/// 确认回调函数类型 / Confirmation callback function type
type ConfirmCallbackType = Arc<dyn Fn(&str, &str, &str, &serde_json::Value) -> bool + Send + Sync>;

/// Process-unique tokens fence stale Socket.IO clients from publishing Computer lifecycle changes.
static NEXT_SOCKETIO_LIFECYCLE_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Private dependency boundary for Socket.IO slot lifecycle operations.
///
/// Keeping transport teardown and lifecycle ownership behind one interface makes the failure
/// invariants deterministic to test without weakening the public client API or adding production
/// failpoints.
#[async_trait]
trait SocketIoInstallClient: Send + Sync {
    fn has_active_runtime_lifecycle(
        &self,
        status: &Arc<RuntimeStatus>,
        owner: &Arc<StdMutex<u64>>,
    ) -> bool;

    fn claim_runtime_lifecycle(
        &self,
        status: Arc<RuntimeStatus>,
        owner: Arc<StdMutex<u64>>,
        token: u64,
    ) -> bool;

    fn activate_runtime_lifecycle(&self, token: u64) -> bool;

    fn release_runtime_lifecycle_claim(&self, token: u64);

    fn deactivate_runtime_lifecycle(&self);

    /// Completion is terminal even on a wire-send error; cancellation may leave
    /// the caller's slot populated until another teardown attempt completes.
    async fn disconnect_transport(&self) -> ComputerResult<()>;
}

#[async_trait]
impl SocketIoInstallClient for SmcpComputerClient {
    fn has_active_runtime_lifecycle(
        &self,
        status: &Arc<RuntimeStatus>,
        owner: &Arc<StdMutex<u64>>,
    ) -> bool {
        self.has_active_runtime_lifecycle(status, owner)
    }

    fn claim_runtime_lifecycle(
        &self,
        status: Arc<RuntimeStatus>,
        owner: Arc<StdMutex<u64>>,
        token: u64,
    ) -> bool {
        self.claim_runtime_lifecycle(status, owner, token)
    }

    fn activate_runtime_lifecycle(&self, token: u64) -> bool {
        self.activate_runtime_lifecycle(token)
    }

    fn release_runtime_lifecycle_claim(&self, token: u64) {
        self.release_runtime_lifecycle_claim(token);
    }

    fn deactivate_runtime_lifecycle(&self) {
        self.deactivate_runtime_lifecycle();
    }

    async fn disconnect_transport(&self) -> ComputerResult<()> {
        self.disconnect().await
    }
}

/// Retire a slot while its write lock and the Computer lifecycle gate are held.
/// A completed disconnect has stopped the transport even if its CLOSE frame failed.
async fn retire_socketio_slot<C: SocketIoInstallClient>(
    slot: &mut Option<Arc<C>>,
) -> ComputerResult<()> {
    let result = if let Some(client) = slot.as_ref() {
        let result = client.disconnect_transport().await;
        client.deactivate_runtime_lifecycle();
        result
    } else {
        Ok(())
    };
    *slot = None;
    result
}

/// Install one already-connected client while the Computer Socket.IO lifecycle gate is held.
async fn install_socketio_client_locked<C>(
    socketio_client: Arc<RwLock<Option<Arc<C>>>>,
    status: Arc<RuntimeStatus>,
    owner: Arc<StdMutex<u64>>,
    client: Arc<C>,
) -> ComputerResult<()>
where
    C: SocketIoInstallClient + 'static,
{
    let mut socketio_ref = socketio_client.write().await;
    if socketio_ref
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &client))
    {
        if status.state() == LifecycleState::Shutdown {
            return Err(ComputerError::InvalidState(
                "Computer is shut down".to_string(),
            ));
        }
        return client
            .has_active_runtime_lifecycle(&status, &owner)
            .then_some(())
            .ok_or_else(|| {
                ComputerError::InvalidState(
                    "Socket.IO client is retired or has lost its lifecycle ownership; create a new client"
                        .to_string(),
                )
            });
    }

    // The reservation is atomic inside the client, unlike a separate check followed by bind.
    // Different Computers have different lifecycle gates, so only this client-local claim can
    // prevent concurrent installation of the same standalone Arc into two slots.
    let lifecycle_token = NEXT_SOCKETIO_LIFECYCLE_TOKEN.fetch_add(1, Ordering::Relaxed);
    if !client.claim_runtime_lifecycle(Arc::clone(&status), Arc::clone(&owner), lifecycle_token) {
        return Err(ComputerError::InvalidState(
            "Socket.IO client is already installed in another Computer".to_string(),
        ));
    }

    // Claim before cleanup so a shut-down Computer cannot disconnect a candidate currently owned
    // by another Computer. An unowned candidate is still retired before the rejection returns.
    if status.state() == LifecycleState::Shutdown {
        let cleanup = client.disconnect_transport().await;
        client.release_runtime_lifecycle_claim(lifecycle_token);
        cleanup?;
        return Err(ComputerError::InvalidState(
            "Computer is shut down".to_string(),
        ));
    }

    // A tf-rust-socketio reader owns an internal Client clone, so dropping the old public Arc does
    // not close it. Teardown stops its reconnect owner before publishing a replacement.
    // Even a failed CLOSE send is terminal: never retain a retired Arc as the current slot.
    if let Err(error) = retire_socketio_slot(&mut socketio_ref).await {
        if let Err(cleanup_error) = client.disconnect_transport().await {
            warn!(
                error = %cleanup_error,
                "replacement Socket.IO client cleanup failed after old teardown error"
            );
        }
        client.release_runtime_lifecycle_claim(lifecycle_token);
        return Err(error);
    }

    if !client.activate_runtime_lifecycle(lifecycle_token) {
        let _ = client.disconnect_transport().await;
        client.release_runtime_lifecycle_claim(lifecycle_token);
        return Err(ComputerError::RuntimeError(
            "Socket.IO lifecycle ownership was lost during installation".to_string(),
        ));
    }
    *socketio_ref = Some(client);
    Ok(())
}

/// 解析 "key:value,foo:bar" 格式的 headers 字符串为 HashMap
/// Parse "key:value,foo:bar" format headers string into HashMap
fn parse_headers_string(headers: &str) -> HashMap<String, String> {
    headers
        .split(',')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, ':');
            match (parts.next(), parts.next()) {
                (Some(k), Some(v)) if !k.trim().is_empty() => {
                    Some((k.trim().to_string(), v.trim().to_string()))
                }
                _ => None,
            }
        })
        .collect()
}

/// 异步 Socket.IO auth provider。每次调用返回下一次 CONNECT 使用的完整 auth JSON。
/// Async Socket.IO auth provider returning the complete auth JSON for the next CONNECT.
///
/// Provider 自行负责凭证获取、刷新、等待与重试；本 SDK 不为 Provider 定义失败或取消语义。
/// The provider owns credential acquisition, refresh, waiting, and retry behavior; the SDK does
/// not define provider failure or cancellation semantics.
pub type SocketIoAuthProvider = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = serde_json::Value> + Send + 'static>> + Send + Sync,
>;

/// [`Computer::connect_socketio`] 的连接可选项 / Options for [`Computer::connect_socketio`].
///
/// 用具名字段替代位置参。#86 起连接面鉴权**唯一**走 Socket.IO auth dict
/// （[`auth_payload`](Self::auth_payload)，如 `{"token":"<jwt>"}`，server 默认读 `token` 字段）；
/// HTTP header 仅用于路由（[`headers`](Self::headers)，如 `X-TF-*`，**非鉴权**）。A2C-SMCP auth-agnostic。
///
/// Named-field options. Since #86 connection auth lives **only** in the Socket.IO auth dict
/// (`auth_payload`); HTTP headers are routing-only.
#[derive(Clone)]
pub struct ConnectOptions {
    /// 动态 Socket.IO auth provider；配置时优先于 [`auth_payload`](Self::auth_payload)，并在首次连接及
    /// 每次自动重连的 CONNECT 前调用。
    /// Dynamic Socket.IO auth provider. When configured, it takes precedence over
    /// [`auth_payload`](Self::auth_payload) and is called before the initial CONNECT and every
    /// automatic reconnect CONNECT.
    pub auth_provider: Option<SocketIoAuthProvider>,
    /// Socket.IO CONNECT `auth` 字段负载（连接面鉴权唯一信道）；auth-agnostic，整个 JSON 由调用方决定。
    /// Socket.IO CONNECT `auth` payload (the sole connection-auth channel; caller owns the JSON).
    pub auth_payload: Option<serde_json::Value>,
    /// 路由 HTTP upgrade headers，`"k:v,foo:bar"` 串（沿用 `parse_headers_string`；**非鉴权**）。
    /// Routing HTTP upgrade headers as a `"k:v,foo:bar"` string (NOT for auth).
    pub headers: Option<String>,
    /// 应用层 namespace；[`Default`] 为 [`smcp::SMCP_NAMESPACE`] (`/smcp`)。
    /// Application-layer namespace; defaults to `/smcp`.
    pub namespace: String,
    /// Maximum total wait for initial Engine.IO establishment and Socket.IO namespace readiness.
    /// Defaults to 30 seconds.
    pub namespace_connect_timeout: std::time::Duration,
    /// #234：自动回房遇到 `4101`（本 role 席位被占）时的有界退避总预算。
    ///
    /// 缺省 [`DEFAULT_OFFICE_REJOIN_BUDGET`]（60s）；`Duration::ZERO` = 单次尝试。只作用于传输层
    /// 重连后的自动回放，显式 `join_office` 从不重试。若通过
    /// [`Computer::with_office_rejoin_budget`] 注入了覆盖，则以覆盖为准。
    /// Total budget for bounded backoff retries when an automatic rejoin hits `4101`.
    pub office_rejoin_budget: std::time::Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            auth_provider: None,
            auth_payload: None,
            headers: None,
            namespace: smcp::SMCP_NAMESPACE.to_string(),
            namespace_connect_timeout: DEFAULT_NAMESPACE_CONNECT_TIMEOUT,
            office_rejoin_budget: DEFAULT_OFFICE_REJOIN_BUDGET,
        }
    }
}

impl std::fmt::Debug for ConnectOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectOptions")
            .field(
                "auth_provider",
                &self.auth_provider.as_ref().map(|_| "<provider>"),
            )
            .field(
                "auth_payload",
                &self.auth_payload.as_ref().map(|_| "<redacted>"),
            )
            .field("headers", &self.headers)
            .field("namespace", &self.namespace)
            .field("namespace_connect_timeout", &self.namespace_connect_timeout)
            .field("office_rejoin_budget", &self.office_rejoin_budget)
            .finish()
    }
}

/// 将 InputValue 转换为 serde_json::Value / Convert InputValue to serde_json::Value
fn input_value_to_json(value: InputValue) -> serde_json::Value {
    match value {
        InputValue::String(s) => serde_json::Value::String(s),
        InputValue::Number(n) => serde_json::Value::Number(serde_json::Number::from(n)),
        InputValue::Float(f) => serde_json::Value::Number(
            serde_json::Number::from_f64(f).unwrap_or(serde_json::Number::from(0)),
        ),
        InputValue::Bool(b) => serde_json::Value::Bool(b),
    }
}

/// 将 serde_json::Value 转换为 InputValue / Convert serde_json::Value to InputValue
fn json_to_input_value(value: serde_json::Value) -> ComputerResult<InputValue> {
    match value {
        serde_json::Value::String(s) => Ok(InputValue::String(s)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(InputValue::Number(i))
            } else if let Some(u) = n.as_u64() {
                Ok(InputValue::Number(u as i64))
            } else if let Some(f) = n.as_f64() {
                Ok(InputValue::Float(f))
            } else {
                Err(ComputerError::ValidationError(
                    "Invalid number value".to_string(),
                ))
            }
        }
        serde_json::Value::Bool(b) => Ok(InputValue::Bool(b)),
        serde_json::Value::Null => Err(ComputerError::ValidationError(
            "Null value not supported".to_string(),
        )),
        _ => Err(ComputerError::ValidationError(
            "Unsupported value type".to_string(),
        )),
    }
}

/// 工具调用历史记录 / Tool call history record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    /// 时间戳 / Timestamp
    pub timestamp: DateTime<Utc>,
    /// 请求ID / Request ID
    pub req_id: String,
    /// 服务器名称 / Server name
    pub server: String,
    /// 工具名称 / Tool name
    pub tool: String,
    /// 参数 / Parameters
    pub parameters: serde_json::Value,
    /// 超时时间 / Timeout
    pub timeout: Option<f64>,
    /// 是否成功 / Success
    pub success: bool,
    /// 错误信息 / Error message
    pub error: Option<String>,
}

/// Session trait - 用于抽象不同的交互环境（CLI、GUI、Web）
/// Session trait - Abstract different interaction environments (CLI, GUI, Web)
#[async_trait]
pub trait Session: Send + Sync {
    /// 解析输入值 / Resolve input value
    async fn resolve_input(&self, input: &MCPServerInput) -> ComputerResult<serde_json::Value>;

    /// 获取会话ID / Get session ID
    fn session_id(&self) -> &str;
}

/// 默认的静默Session实现 / Default silent session implementation
///
/// `Clone`：socketio 接线（#72）的 `Computer::clone_for_handlers` 需克隆 Session 以构造
/// socketio-detached 句柄；`SilentSession` 仅持 `id`，克隆无副作用。自定义 Session 若要接 socketio
/// blob/skill/cancel handler，亦须可 `Clone`（handler 路径**不**触碰 session，克隆体仅占位）。
#[derive(Clone)]
pub struct SilentSession {
    id: String,
}

impl SilentSession {
    /// 创建新的静默Session / Create new silent session
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}

#[async_trait]
impl Session for SilentSession {
    async fn resolve_input(&self, input: &MCPServerInput) -> ComputerResult<serde_json::Value> {
        // 静默Session只使用默认值 / Silent session only uses default values
        match input {
            MCPServerInput::PromptString(input) => Ok(serde_json::Value::String(
                input.default.clone().unwrap_or_default(),
            )),
            MCPServerInput::PickString(input) => Ok(serde_json::Value::String(
                input.default.clone().unwrap_or_else(|| {
                    input
                        .options
                        .first()
                        .map(|option| option.value.clone())
                        .unwrap_or_default()
                }),
            )),
            MCPServerInput::Command(input) => {
                // 静默Session执行命令并返回输出 / Silent session executes command and returns output
                let args: Vec<String> = input
                    .args
                    .as_ref()
                    .map(|m| {
                        let mut sorted_pairs: Vec<_> = m.iter().collect();
                        sorted_pairs.sort_by_key(|(k, _)| *k);
                        sorted_pairs.into_iter().map(|(_, v)| v.clone()).collect()
                    })
                    .unwrap_or_default();
                match run_command(&input.command, &args).await {
                    Ok(output) => Ok(serde_json::Value::String(output)),
                    Err(e) => Err(ComputerError::RuntimeError(format!(
                        "Failed to execute command '{}': {}",
                        input.command, e
                    ))),
                }
            }
        }
    }

    fn session_id(&self) -> &str {
        &self.id
    }
}

/// Computer核心结构体 / Core Computer struct
#[derive(Clone)]
struct RawMcpServerEntry {
    config: MCPServerConfig,
    input_scope: Option<PluginScope>,
}

pub struct Computer<S: Session> {
    /// 计算机名称 / Computer name
    name: Arc<String>,
    /// MCP服务器管理器 / MCP server manager
    mcp_manager: Arc<RwLock<Option<MCPServerManager>>>,
    /// 输入定义映射 / Input definitions map (id -> input)
    /// 使用 Arc 以便与 Socket.IO 客户端共享
    /// Using Arc to share with Socket.IO client
    inputs: Arc<RwLock<HashMap<String, MCPServerInput>>>,
    /// MCP 服务器配置映射（键 = `bundle_id`，server 唯一身份）/ MCP server configs keyed by bundle_id。
    ///
    /// #127：键从 display `name` 改为 `bundle_id`——协议 §身份正交性规定 `name` 允许碰撞、永不做键。
    /// name-keyed 时两个同名 + 显式不同 `bundle_id` 的合法共存 server 会在此**折叠**（后写覆盖先写），
    /// 使 `list_mcp_servers` / inventory 归属 / CLI `status` 少一条身份、并令 `server rm <bundle_id>`
    /// 删错对象。存 **raw** config（保留 `${input:*}` 引用，与落盘一致）；键取 `render_server_config`
    /// 已 stamp 的值（从 raw 派生，#117：不在此重派生，避免 raw/rendered 连接身份漂移）。
    /// Config and its input scope form one atomic desired-state entry: a concurrent start must never
    /// observe a new raw config with an old plugin scope (or vice versa).
    mcp_servers: Arc<RwLock<HashMap<BundleId, RawMcpServerEntry>>>,
    /// Global gate around Manager replacement. Per-server operations take a read guard before their
    /// keyed lock; boot/shutdown take the write guard before installing or removing the Manager.
    mcp_lifecycle_gate: Arc<RwLock<()>>,
    /// Serializes the complete boot and shutdown transactions, including background task setup and
    /// teardown. This is separate from `mcp_lifecycle_gate` because boot-time governance may mount
    /// declarations after the Manager has been installed.
    mcp_boot_shutdown: Arc<Mutex<()>>,
    /// Actual process lifecycle is closed before boot and after terminal shutdown. Raw declaration
    /// mount/unmount remains available before boot; only a successful first boot opens this flag.
    mcp_operations_open: Arc<std::sync::atomic::AtomicBool>,
    /// Serializes Computer-owned desired state with the Manager declaration/process state for one
    /// bundle. Every per-server lifecycle path takes this lock before entering the Manager's own
    /// lifecycle lock, so mount/unmount cannot leave a raw-only or declaration-only split state.
    mcp_lifecycle_locks: Arc<crate::weak_registry::WeakRegistry<BundleId, Mutex<()>>>,
    /// #214：Computer 级 MCP 启动并发门控——单启/批量启动/Plugin 治理恢复共享同一把，
    /// 任意时刻总在途启动事务数 ≤ 配置上限。未配置记录 in-flight 但不限流。
    mcp_start_gate: Arc<crate::mcp_start_gate::McpStartGate>,
    /// #214：shutdown 取消尚未进入生命周期读锁的启动事务，避免关闭写锁与排队读锁互相等待。
    mcp_start_shutdown: CancellationToken,
    /// #214：Input 解析全局串行锁——并发启动期间 **只允许一个交互请求在飞**
    /// （协议 §5.13 每实际启动重解析 Input；交互式 resolver 不得并行触发多个提示）。
    mcp_input_resolve_lock: Arc<Mutex<()>>,
    /// #147/S14：宿主构造入参 `Computer::new(mcp_servers=…)` 的 **frozen 声明快照**（embed 层）。
    ///
    /// 与 `mcp_servers`（运行期可变物化集，随 mount/unmount/add 变动）**分离**——本字段构造后**不可变**、
    /// 每次 resolve 作 embed 层重投影、**不落盘**（协议 §2.5-5「origin 可从当次 boot 输入重建、MUST NOT
    /// 落盘为快照」）。**消费方 = 回收判据(#139) + remove 守卫**：二者经 `resolve_snapshot(embed_servers=…)`
    /// 读 `origin=embed`（#139 过滤 `origin != Plugin` 永不连坐 embed；remove 见只读 embed 声明 →
    /// `ReadOnlyOrigin`）。注：`managedBy`(F1) 走 `self.mcp_servers`+账本、**不经**本层（embed 现归
    /// `managedBy=User`）。CLI 空集构造下恒空（协议 §2.5-4）。
    embed_servers: Vec<MCPServerConfig>,
    /// #139：`--mcp-config <file>` 的 **flag 层** mcp.json 路径（当次 boot 的声明式输入，与 `embed_servers` 同族）。
    ///
    /// 协议 §2.5-5 要求 origin 集「可从当次 boot 的声明式输入重建」——Computer 即该 boot 对象，故 flag 与 embed
    /// 同住于此，经 [`non_plugin_declared_bundle_ids`](Self::non_plugin_declared_bundle_ids) 一并投影。
    /// **回收判据 MUST 含本层**：漏传会让经 `--mcp-config` 声明的用户 server 退回「非用户声明」而被连坐停摘
    /// （#153 遗留缺口形状）。镜像 python `Computer(mcp_flag_config=)`。构造期归一失败时置 `None`
    /// （fail-closed），原因见 [`Self::mcp_flag_config_error`]。
    mcp_flag_config: Option<PathBuf>,
    /// #248 复审：`with_mcp_flag_config` 归一失败的原因（`Some` = flag 层 mcp.json 已 fail-closed 置空）。
    ///
    /// `--mcp-config` 的 flag origin 受信（可免批准直挂 stdio server）；归一失败若回退原始 `~...` 串，
    /// 被 clone 的仓库可植入 `<cwd>/~alice/mcp.json` 冒充受信 flag。CLI 启动边界经
    /// [`Self::mcp_flag_config_error`] `eprintln!`。
    mcp_flag_config_error: Option<String>,
    /// #248：`--settings <file>` 的 **flag 层** settings.json 路径（`Computer` 运行期解析 `readRoots` /
    /// `landingRoot` 的 flag 作用域来源；与 `mcp_flag_config` 组成 flag scope 文件对，协议 §2.5-3）。
    ///
    /// 缺省 `None` = 无 flag 层（既有行为不变）。构造期经 [`with_flag_settings_path`](Self::with_flag_settings_path)
    /// 归一为绝对路径——flag 文件的读取（每次请求按 settings cwd 解析）、拒绝集条目（flag 文件本身
    /// 必须被 [`Self::path_access_policy`] 挡住）与合并视图三处必须始终指向**同一文件**；否则宿主
    /// `chdir` 后相对路径会漂移到另一份文件，读授权与拒绝集随 cwd 变化而不一致。归一失败时本字段
    /// 保持 `None`（fail-closed），原因见 [`Self::flag_settings_path_error`]。
    /// clone 语义同 `mcp_flag_config`：不可变构造入参，随 `Clone` / `clone_for_handlers` 保留。
    flag_settings_path: Option<PathBuf>,
    /// #248：`with_flag_settings_path` 归一失败的原因（`Some` = flag 层已 fail-closed 置空，不静默
    /// 退回相对串 / `<cwd>/~/...`）。CLI 启动边界经 [`Self::flag_settings_path_error`] 取值 `eprintln!`。
    flag_settings_path_error: Option<String>,
    /// #324：实例 policy 层注入（构造期受信 seam，测试/宿主显式策略）。
    ///
    /// `Some(map)` 时完整替代 ambient OS/remote policy（`Some(空 map)` = 显式无 policy）；`None` =
    /// 既有 ambient `resolve_policy_settings(config_env, None, None)`。实例所有运行期解析点（config
    /// 快照、governance、ownership、landingRoot/readRoots、marketplace 引用守卫）共用该视图；调用方
    /// per-call `policy_settings` 仍被实例视图覆盖。随 `Clone` / `clone_for_handlers` 保留。
    policy_settings_override: Option<serde_json::Map<String, serde_json::Value>>,
    /// #324 复审：policy-scope `managed-mcp.json` 路径覆盖（MCP 定义层，测试/宿主 hermetic 隔离；
    /// 缺省按平台路径解析，不随 `with_policy_settings` 切换）。构造期经
    /// [`with_managed_mcp_path`](Self::with_managed_mcp_path) 归一为绝对路径，失败 fail-closed 置
    /// `None`；随 `Clone` / handler 克隆保留。
    managed_mcp_path_override: Option<PathBuf>,
    /// #324 复审：`with_managed_mcp_path` 归一失败的原因（`Some` = policy managed MCP 层已 fail-closed
    /// 置空，不静默退回相对串 / `<cwd>/~/...`）。
    managed_mcp_path_error: Option<String>,
    /// 输入处理器 / Input handler
    input_handler: Arc<RwLock<InputHandler>>,
    /// 自动连接标志 / Auto connect flag
    auto_connect: bool,
    /// 自动重连标志 / Auto reconnect flag
    auto_reconnect: bool,
    /// MCP client factory override（#152 测试接缝；缺省 `None` 用真实 `client_factory`）/ client factory override.
    ///
    /// 经 [`with_client_factory`](Self::with_client_factory) 注入；[`new_manager`](Self::new_manager)（boot_up /
    /// mount_server 惰性建 manager 处）应用到 manager，使 hermetic 测试能注入假 client 测「mount→running」。
    client_factory_override: Option<crate::mcp_clients::manager::ClientFactory>,
    /// OAuth credential storage is host-owned and explicitly injectable. The default is process-local
    /// memory, so constructing a `Computer` never probes an OS keyring or cloud secret service.
    oauth_credential_store: Arc<dyn OAuthCredentialStore>,
    /// 工具调用历史 / Tool call history
    tool_history: Arc<Mutex<Vec<ToolCallRecord>>>,
    /// Session实例 / Session instance
    session: S,
    /// Socket.IO客户端引用 / Socket.IO client reference
    /// 使用 Arc 而不是 Weak 以确保 client 生命周期
    /// Using Arc instead of Weak to ensure client lifetime
    socketio_client: Arc<RwLock<Option<Arc<SmcpComputerClient>>>>,
    /// Serializes connect/install/disconnect/shutdown and owns their cancellation boundary.
    socketio_lifecycle_gate: Arc<Mutex<()>>,
    /// Active Socket.IO client's lifecycle publication token.
    socketio_lifecycle_owner: Arc<StdMutex<u64>>,
    /// #234：自动回房预算覆盖（`Some` 时优先于 `ConnectOptions::office_rejoin_budget`）。
    office_rejoin_budget_override: Option<std::time::Duration>,
    /// 确认回调函数 / Confirmation callback function
    confirm_callback: Option<ConfirmCallbackType>,

    // ── INT-01 #68：SKILL 子系统 / SKILL subsystem ──────────────────────────
    /// SKILL 物化索引（name → A2CSkillRef）。`tokio::RwLock`：读路径（get_skills）取读锁、
    /// stage/reconcile 取写锁跨 await（async 守卫 `Send`，安全）/ materialized Registry。
    skill_registry: Arc<RwLock<SkillRegistry>>,
    /// SKILL Home 绝对根（boot_up 解析；`std::RwLock` 配置态、同步访问不跨 await）/ SKILL Home root。
    skill_home: Arc<StdRwLock<Option<PathBuf>>>,
    /// SKILL Home 覆盖（测试/部署注入）/ home override。
    skill_home_override: Option<PathBuf>,
    /// 多源 SKILL 变更去抖器（标脏 → 窗口合并 → invalidate 重扫 + 单次 emit）；`Arc` 供 watcher 线程共享。
    skill_debouncer: Arc<SkillEventDebouncer>,
    /// MCP 源 SKILL 刷新引擎（#308：生命周期收敛 + per-source 惰性首装 + 结构化结果）。
    skill_refresher: Arc<McpSkillRefresher>,
    /// #318：SKILL 刷新后台任务（惰性 / 通知 / 生命周期触发）的 shutdown 取消令牌。
    skill_refresh_shutdown: CancellationToken,
    /// MCP SKILL 单轮物化超时（默认 [`MCP_SKILL_STAGING_TIMEOUT`]；测试可注入更短预算）。
    mcp_skill_staging_timeout: std::time::Duration,
    /// user 源 DropIn 文件 watcher（boot 启、shutdown 停）/ file watcher。
    skill_watcher: Arc<Mutex<Option<SkillFileWatcher>>>,
    /// 原生 Observer 不支持的 FS 切 polling 兜底 / polling fallback flag。
    skill_watch_polling: bool,

    // ── INT-01 #68：通用二进制传输 / generic blob transfer ───────────────────
    /// `.blobspool` 缓存根覆盖（缺省 `~/.a2c`）；boot 时建 store / blob cache root override。
    blob_cache_root_override: Option<PathBuf>,
    /// SKILL / blob 阈值（inline / too_large / chunk_max）/ thresholds。
    blob_thresholds: BlobThresholds,
    /// 内容寻址暂存（boot 时建；mint 时写入）/ toolspool store (built at boot)。
    toolspool_store: Arc<RwLock<Option<Arc<ToolspoolBlobStore>>>>,
    /// kind → resolver 派发表（boot 时装配 toolspool；skill 由 resolve_blob async 处理）/ resolver table.
    blob_resolvers: Arc<RwLock<HashMap<String, Arc<dyn BlobResolver>>>>,
    /// `client:put_blob` 落盘根（v0.4.0 #195）：§7 config-first lazy——已配置进程内缓存、未配置每次
    /// 重查（镜像 python `computer.py::landing_root` 热启用语义）/ landing root (lazy-resolved).
    landing_root: Arc<RwLock<Option<PathBuf>>>,
    /// 上传会话 store（lazy 双检锁构造；仅 landing root 已配置才缓存——None-root store 拒绝一切上传）/
    /// upload-session store (double-checked lazy construction).
    blob_upload_store: Arc<RwLock<Option<Arc<BlobUploadStore>>>>,
    /// lazy 双检锁（store 构造串行化）/ double-check construction lock.
    blob_upload_lock: Arc<tokio::sync::Mutex<()>>,
    /// 落盘根注入覆盖（测试/部署；短路 settings 查询）/ landing-root injection override.
    landing_root_override: Option<PathBuf>,

    // ── INT-02 #70：tool_call 取消最后一公里 / tool_call cancellation last-mile ──────────
    /// 在途可取消工具调用注册表（`req_id` → [`CancellationToken`]），响应 `notify:tool_call_cancel`。
    /// `std::sync::Mutex`：临界区仅 HashMap 增删查、**不跨 await**（故 RAII 退场守卫可同步注销）；
    /// `Arc` 共享——clone 体与原 Computer 命中**同一**注册表，使任意 clone 上的 `acancel_tool` 生效。
    /// In-flight cancellable tool-call registry; `acancel_tool` fires the matching token.
    inflight_tool_tasks: Arc<StdMutex<HashMap<String, CancellationToken>>>,

    // ── #106：MCP 运行期变化检测 / runtime MCP change detection ──────────────────
    /// 上次已知的 `window://` URI 集合（desktop 集合去抖缓存）。`ResourceListChanged` 到达时与新集合比较，
    /// 仅集合变化才 emit `server:update_desktop`（对齐 desktop.md §变化检测）；`Arc` 供消费者任务共享。
    /// Last-known window:// URI set for desktop set-diff debouncing.
    desktop_window_uris: Arc<RwLock<HashSet<String>>>,
    /// MCP 变化通知单消费者任务句柄（boot 起、disconnect 停）/ MCP change-notification consumer task handle。
    mcp_notify_task: Arc<Mutex<Option<JoinHandle<()>>>>,

    // ── #112 S5：D1 运行期 input/secret 注入契约 / D1 runtime input/secret injection ──────────
    /// client 注入的 input 值 resolver（= `RuntimeOptions.input_resolver`；缺省 None）。D1：SDK 不落盘明文值，
    /// server-start 渲染 `${input:*}` 时经此向 client 取值 / client-provided input resolver。
    input_resolver: Option<Arc<dyn InputValueResolver>>,
    /// client 注入的 secret resolver（= `RuntimeOptions.secret_resolver`；缺省 None）。仅 `password:true` input 走此，
    /// SDK 不落盘 secret 明文 / client-provided secret resolver。
    secret_resolver: Option<Arc<dyn SecretValueResolver>>,

    // ── #114 S7：runtime status / observability / runtime status surface ──────────
    /// runtime 生命周期状态 + 分离单调 revision（config ⊥ capability）+ 公开诊断 + 事件广播。`Arc` 跨 clone 共享，
    /// 使 handler-detached 克隆与本体观测同一视图。见 [`crate::status`] / status snapshot + monotonic revisions。
    status: Arc<RuntimeStatus>,

    // ── #113 S6：config 落盘锚点 / config persistence anchor ──────────────────
    /// SDK-owned config CRUD 的 project 锚点目录（缺省进程 cwd，#98；测试/部署可经 [`with_config_dir`] 注入）。
    /// runtime mutate（`add_or_update_server`/`remove_server`）落盘经此锚点的 project/local scope，**只碰
    /// project 含 local、不碰 home**（D1/§2.3 四根边界）。构造期 seam，跨 clone 保留（与 `skill_home_override` 同）。
    config_dir: Option<PathBuf>,

    // ── #121：per-Computer User-config 环境上下文 / per-instance User-config env context ──────────
    /// SDK-owned config 解析的 **User-scope 环境映射**（HOME / XDG_CONFIG_HOME）。缺省 `None` → 走进程环境
    /// （CLI / ambient，与今日一致）。嵌入式多实例 client 经 [`with_config_env`] 注入，使 runtime add/update/remove
    /// 的**来源解析 + 写目标 + 重载**、以及 ownership inventory / boot 恢复，全部锚定**本实例**的 User config，
    /// **绝不**读/改/删宿主或其他实例的 `~/.config/a2c/mcp.json`（补 #113 只锚 project 的 env-context 洞）。
    /// 构造期 seam，跨 clone 保留（与 `config_dir` / `skill_home_override` 同）。
    config_env: Option<EnvMap>,
}

/// 孤儿对账（按源谓词限定）：当前活跃、`source_pred(source)` 命中、但本轮 `present` 未出现的 SKILL →
/// `mark_orphan`（消失即从 `get_skills` 排除；恢复由 staging 的 `register_or_update` 命中孤儿自动完成）。
/// 自由函数——供去抖器 `invalidate` 回调（无 `self`）与 [`Computer`] 方法共用 / shared free fn (no `self`)。
fn reconcile_orphans_in(
    registry: &mut SkillRegistry,
    present: &HashSet<String>,
    source_pred: impl Fn(&str) -> bool,
) {
    let to_orphan: Vec<String> = registry
        .active_refs()
        .into_iter()
        .filter(|r| !r.name.is_empty() && !present.contains(&r.name) && source_pred(&r.source))
        .map(|r| r.name)
        .collect();
    for name in to_orphan {
        registry.mark_orphan(&name);
    }
}

/// #275：SKILL 源冲突 → 被拒 pid（`<plugin>@<marketplace>`）/ Rejected pid from a source conflict。
fn skill_source_conflict_pid(conflict: &SkillSourceConflict) -> Option<String> {
    let plugin = conflict.name.split_once(':')?.0;
    let marketplace = conflict.rejected_source.strip_prefix("marketplace:")?;
    Some(format!("{plugin}@{marketplace}"))
}

/// #275：过滤仍成立的 SKILL 源冲突（kept source 仍是 owner ∧ rejected marketplace 仍 known）。
///
/// add/refresh 即时诊断与 reconcile 的 prior 复核共用，避免把 uninstall/remove 后的 stale 记录
/// 重新发成诊断。
fn live_skill_source_conflicts(
    registry: &SkillRegistry,
    known: &crate::settings::reconciler::KnownMarketplaces,
    conflicts: &[SkillSourceConflict],
) -> Vec<SkillSourceConflict> {
    conflicts
        .iter()
        .filter(|c| {
            registry.source_of(&c.name) == Some(c.kept_source.as_str())
                && c.rejected_source
                    .strip_prefix("marketplace:")
                    .is_some_and(|mp| known.marketplaces.contains_key(mp))
        })
        .cloned()
        .collect()
}

/// #326 八轮 🟡4：add 阶段冲突诊断的 known 视图解析——strict known 读失败时保守保留已记录的源冲突，
/// 不得回退空 known 过滤后丢失 live 冲突（与 refresh/reconcile 同口径）。
fn resolve_add_source_conflicts(
    registry: &SkillRegistry,
    known: Result<crate::settings::KnownMarketplaces, crate::settings::SettingsStoreError>,
) -> Vec<SkillSourceConflict> {
    match known {
        Ok(known) => live_skill_source_conflicts(registry, &known, registry.source_conflicts()),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "add_marketplace: known_marketplaces.json strict read failed; preserving recorded source conflicts"
            );
            registry.source_conflicts().to_vec()
        }
    }
}

/// 递归扫描配置 JSON，收集所有 `${input:<id>}` 引用的 input id（#112 S5）/ collect referenced input ids。
///
/// 与 [`ConfigRender`](crate::mcp_clients::ConfigRender) 同一占位符文法（`\$\{input:<id>}`）。供
/// [`render_server_config`](Computer::render_server_config) **只解析被引用的 input**——未被引用者不 resolve，从而不触发
/// 其 resolver / keyring / command 副作用，也天然容忍其缺失。占位符替换不递归到替换值内，故单次扫描原始配置即完整。
fn collect_referenced_input_ids(config: &serde_json::Value) -> HashSet<String> {
    // 文法权威已收口至 `mcp_clients::render::collect_input_placeholder_ids`（#151：renderer/resolve/preflight
    // 共用单一 `${input:}` 文法，避免分叉）。这里塑形为 HashSet（去重，供只解析被引用 input）。
    crate::mcp_clients::render::collect_input_placeholder_ids(config)
        .into_iter()
        .collect()
}

/// 合并 VS Code 风格 `envFile` 的 `KEY=VALUE` 进 stdio `server_parameters.env`（显式 env 胜，§9.1）/
/// merge a VS Code-style envFile's KEY=VALUE into a stdio server's env (explicit env wins)。
///
/// 在 [`render_server_config`](Computer::render_server_config) 渲染后、反序列化前作用于 JSON 值：envFile
/// 路径此时已展开（`${input:...}` / `${userHome}` 等）。仅对 stdio（`server_parameters` 含 `env`/`command`）生效；
/// 置于 sse/http 上记 WARN + 原样返回。envFile 缺失 / 空 / 文件为空 → 原样返回。对标 Python `_apply_env_file`。
fn apply_env_file(mut rendered: serde_json::Value) -> serde_json::Value {
    let Some(env_file) = rendered
        .get("envFile")
        .or_else(|| rendered.get("env_file"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return rendered;
    };

    // stdio 判定：server_parameters 为对象且含 `env` 或 `command`（sse/http 无此二者）。
    let is_stdio = rendered
        .get("server_parameters")
        .and_then(|p| p.as_object())
        .is_some_and(|p| p.contains_key("env") || p.contains_key("command"));
    if !is_stdio {
        let name = rendered
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let srv_type = rendered
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        warn!("envFile 在非 stdio（{srv_type}）server 上不适用，已忽略: {name} / envFile ignored on non-stdio");
        return rendered;
    }

    let file_env = load_env_file(std::path::Path::new(&env_file));
    if file_env.is_empty() {
        return rendered;
    }

    if let Some(params) = rendered
        .get_mut("server_parameters")
        .and_then(|p| p.as_object_mut())
    {
        // 显式 env 同名项胜：先铺 envFile，再以显式 env 覆盖 / explicit env wins.
        let explicit = params
            .get("env")
            .and_then(|e| e.as_object())
            .cloned()
            .unwrap_or_default();
        let mut merged = serde_json::Map::new();
        for (k, v) in file_env {
            merged.insert(k, serde_json::Value::String(v));
        }
        for (k, v) in explicit {
            merged.insert(k, v);
        }
        params.insert("env".to_string(), serde_json::Value::Object(merged));
    }
    rendered
}

/// 构造 SKILL 去抖器（回调捕获共享 `Arc` 句柄克隆，非 `Computer` 本体——杜绝强引用环）/ Build the debouncer。
///
/// `on_emit` → 读 Socket.IO 客户端发 `server:update_skills`；`invalidate` → 重扫 user 源 DropIn + 对账孤儿。
/// `new()` 与 `Clone` 共用（`SkillEventDebouncer` 非 `Clone`，clone 时按相同共享句柄重建）。
fn build_skill_debouncer(
    skill_registry: &Arc<RwLock<SkillRegistry>>,
    skill_home: &Arc<StdRwLock<Option<PathBuf>>>,
    socketio_client: &Arc<RwLock<Option<Arc<SmcpComputerClient>>>>,
) -> SkillEventDebouncer {
    let emit_client = socketio_client.clone();
    let on_emit: AsyncCallback = Arc::new(
        move || -> Pin<Box<dyn Future<Output = CallbackResult> + Send>> {
            let client_ref = emit_client.clone();
            Box::pin(async move {
                let guard = client_ref.read().await;
                if let Some(client) = guard.as_ref() {
                    if let Err(e) = client.emit_update_skills().await {
                        debug!(error = %e, "emit_update_skills failed, skipped");
                    }
                }
                Ok(())
            })
        },
    );

    let inv_registry = skill_registry.clone();
    let inv_home = skill_home.clone();
    let invalidate: AsyncCallback = Arc::new(
        move || -> Pin<Box<dyn Future<Output = CallbackResult> + Send>> {
            let registry = inv_registry.clone();
            let home_cell = inv_home.clone();
            Box::pin(async move {
                let home = home_cell.read().expect("skill_home poisoned").clone();
                let Some(home) = home else {
                    return Ok(());
                };
                let mut reg = registry.write().await;
                let discovered: HashSet<String> =
                    stage_user_skills(&mut reg, &home).into_iter().collect();
                reconcile_orphans_in(&mut reg, &discovered, |s| s == SOURCE_USER);
                Ok(())
            })
        },
    );

    SkillEventDebouncer::builder(on_emit)
        .invalidate(invalidate)
        .build()
}

/// `mint_toolspool_handle` 失败 / toolspool mint failure。
#[derive(Debug, thiserror::Error)]
pub enum BlobMintError {
    /// 超 `too_large_cap` —— 拒绝铸造、**不写盘**（DoS 防御，blob-transfer §3）/ too large, no write。
    #[error(transparent)]
    TooLarge(#[from] BlobTooLargeError),
    /// blob 子系统未初始化（须先 `boot_up`）/ subsystem not initialized。
    #[error("blob subsystem not initialized (call boot_up first)")]
    NotBooted,
    /// toolspool 写盘失败 / store write failed。
    #[error("toolspool store error: {0}")]
    Store(String),
}

/// 默认 blob 缓存根 `~/.a2c`（`.blobspool/` 挂其下）/ default blob cache root (`~/.a2c`)。
/// #140 迁移诊断：若已废止的旧 env 名 `A2C_INPUT_<UPPER>` 在环境中存在而新名不存在 → WARN 教改名。
///
/// **仅检测存在性（`var_os`），绝不用旧值解析**——F5 硬切、无双读、无过渡期，旧名恒被忽略。旧名派生
/// 复刻 0.3.0 前的 `A2C_INPUT_` + `to_uppercase()` + 非 `[A-Z0-9]`→`_`（仅供匹配盘上残留，非新契约）。
fn warn_if_legacy_env_var_present(input_id: &str, current_var: &str) {
    let legacy: String = input_id
        .to_uppercase()
        .chars()
        .map(|c| {
            if c.is_ascii_uppercase() || c.is_ascii_digit() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let legacy = format!("A2C_INPUT_{legacy}");
    if std::env::var_os(&legacy).is_some() && std::env::var_os(current_var).is_none() {
        warn!(
            legacy = %legacy, current = %current_var,
            "#140: legacy input env var is set but retired (A2C_INPUT_ → A2C_SMCP_, case-preserved); \
             it is IGNORED — set {current_var:?} instead (no dual-read, F5)"
        );
    }
}

fn default_blob_cache_root() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".a2c")
}

/// 一次性根 lookup（把 sync [`SkillRootLookup`] 适配到 async 锁的 registry：[`Computer::resolve_blob`] 先
/// async 解析 skill 根再注入此 lookup）/ A one-shot root lookup adapting the sync trait to the locked registry。
struct PreresolvedRoot(Option<PathBuf>);

impl SkillRootLookup for PreresolvedRoot {
    fn lookup_root(&self, _name: &str) -> Option<PathBuf> {
        self.0.clone()
    }
}

/// 在 rmcp [`CallToolResult`] 的**结果级** `meta` 写取消标记（SMCP-07 键，data-structures.md §结果级 meta）。
///
/// computer.rs 的结果流是 rmcp `CallToolResult`（其 `meta` 为 `rmcp::model::Meta`，**非** smcp
/// `ToolCallRet`），故不能直接调用 [`smcp::ToolCallRet::mark_cancelled`]；本 helper 用**同名键**就地写入。
///
/// ⚠️ wire 形态注意（#92）：rmcp `CallToolResult.meta` 为 `#[serde(rename = "_meta")]`（**无条件**），
/// 故本 helper 写入的标记**直接序列化为 `_meta.a2c_*`**，**并非**协议规范的 `meta`。协议合规的出线
/// `meta.a2c_*` 由 tool_call ack 边界的 `promote_result_meta_to_meta`（socketio_client.rs）把顶层
/// `_meta` 提升为 `meta` 而产生（对齐 Python `result.meta=` + `model_dump`，data-structures.md §234）。
fn mark_result_cancelled(result: &mut CallToolResult, reason: &str) {
    let meta = result.meta.get_or_insert_with(rmcp::model::Meta::new);
    meta.insert(
        smcp::tool_meta::A2C_CANCELLED_KEY.to_string(),
        serde_json::Value::Bool(true),
    );
    meta.insert(
        smcp::tool_meta::A2C_CANCEL_REASON_KEY.to_string(),
        serde_json::Value::String(reason.to_string()),
    );
}

/// 在 rmcp [`CallToolResult`] 的结果级 `meta` 写超时标记 `a2c_timeout=true`（SHOULD）/ mark timeout。
fn mark_result_timeout(result: &mut CallToolResult) {
    result
        .meta
        .get_or_insert_with(rmcp::model::Meta::new)
        .insert(
            smcp::tool_meta::A2C_TIMEOUT_KEY.to_string(),
            serde_json::Value::Bool(true),
        );
}

/// RAII 守卫：[`Computer::execute_tool_cancellable`] 从**任意**路径退出（正常完成 / `?` 早返回 / 本 future
/// 被 drop 的「外层断连/teardown」）时注销其在途取消令牌，使注册表不泄露。Drop 即便在 future 被 drop 时
/// 也会运行——这正是 tokio 下「外层取消」的判别：本 future 消失 ⇒ 无取消态结果被产生（不伪装），与 Python
/// 用 `current_task().cancelling()` 区分外层取消等效。
struct InflightCancelGuard {
    registry: Arc<StdMutex<HashMap<String, CancellationToken>>>,
    req_id: String,
}

impl Drop for InflightCancelGuard {
    fn drop(&mut self) {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.req_id);
    }
}

impl<S: Session> Computer<S> {
    /// 创建新的Computer实例 / Create new Computer instance
    ///
    /// **`mcp_servers` 入参键被忽略（#127）**：内部投影按 `bundle_id`（server 唯一身份）建键，键由每条
    /// config **自身**经 `resolve_bundle_id` 派生，**不采信调用方给的键**。历史契约是 `name -> config`，
    /// 而调用方通常直接从 name-keyed 的 `mcp.json`（协议 §9.1 合法 name-keyed）播种；若原样搬入，键 ≠
    /// 真身份时（`name` 含 `.`/CJK、或配置显式设了 `bundle_id`）会污染整个投影——`BundleId = String` 是类型
    /// 别名，编译期无信号。派生而非采信亦与 `boot_up` 一致（它一贯忽略键、只读 config）。
    ///
    /// 同一 `bundle_id` 的多条 config 会互相覆盖（入参 `HashMap` 本就无序，无稳定 first-wins 可言）；
    /// 需要确定性 no-double-open 语义请改走 [`mount_server`](Self::mount_server) 或 boot 后的
    /// `MCPServerManager::initialize`（按配置顺序 first-wins + 诊断）。
    pub fn new(
        name: impl Into<String>,
        session: S,
        inputs: Option<HashMap<String, MCPServerInput>>,
        mcp_servers: Option<HashMap<String, MCPServerConfig>>,
        auto_connect: bool,
        auto_reconnect: bool,
    ) -> Self {
        let name = Arc::new(name.into());
        let inputs = inputs.unwrap_or_default();
        let raw_mcp_servers = mcp_servers.unwrap_or_default();
        // #147/S14：frozen embed 声明快照 = 构造入参**原样**（存储层不折叠，保留同 display 名异显式 bundle_id
        // 的多条）。注意 resolve 的 embed 层是 **name-keyed** 投影（`raw_servers.insert(cfg.name())`，last-wins，
        // 与 python `_embed_layer` dict 及所有文件层同构）⇒ 同名多条在**声明面**按 name 归一。构造后不可变，
        // 与下方运行期可变物化集分离。
        let embed_servers: Vec<MCPServerConfig> = raw_mcp_servers.values().cloned().collect();
        // 按 bundle_id 重建键（丢弃调用方键，见上方 rustdoc）。
        let mcp_servers: HashMap<BundleId, RawMcpServerEntry> = raw_mcp_servers
            .into_values()
            .map(|config| {
                (
                    crate::mcp_clients::bundle_id::resolve_bundle_id(&config),
                    RawMcpServerEntry {
                        config,
                        input_scope: None,
                    },
                )
            })
            .collect();

        // 共享 Arc 句柄先建，供去抖器回调捕获（避免 Computer ↔ debouncer 强引用环）。
        // Pre-create shared handles so debouncer callbacks capture clones, not Computer itself.
        let skill_registry: Arc<RwLock<SkillRegistry>> =
            Arc::new(RwLock::new(SkillRegistry::new()));
        let skill_home: Arc<StdRwLock<Option<PathBuf>>> = Arc::new(StdRwLock::new(None));
        let socketio_client: Arc<RwLock<Option<Arc<SmcpComputerClient>>>> =
            Arc::new(RwLock::new(None));

        let skill_debouncer = Arc::new(build_skill_debouncer(
            &skill_registry,
            &skill_home,
            &socketio_client,
        ));
        // #308：刷新引擎持 manager `Weak`（断 sender 自持环）+ 共享 registry/home/debouncer，
        // 并直接向 RuntimeStatus 落 SDK-local 刷新诊断。
        let mcp_manager: Arc<RwLock<Option<MCPServerManager>>> = Arc::new(RwLock::new(None));
        let status = Arc::new(RuntimeStatus::new());
        let mcp_skill_staging_timeout = MCP_SKILL_STAGING_TIMEOUT;
        // #318：独立的 SKILL 刷新停机令牌（不与启动事务的 mcp_start_shutdown 混用）。
        let skill_refresh_shutdown = CancellationToken::new();
        let skill_refresher = Arc::new(McpSkillRefresher::new(
            Arc::downgrade(&mcp_manager),
            Arc::clone(&skill_registry),
            Arc::clone(&skill_home),
            Arc::downgrade(&skill_debouncer),
            Arc::clone(&status),
            mcp_skill_staging_timeout,
            skill_refresh_shutdown.clone(),
        ));

        Self {
            name,
            mcp_manager,
            inputs: Arc::new(RwLock::new(inputs)),
            mcp_servers: Arc::new(RwLock::new(mcp_servers)),
            mcp_lifecycle_gate: Arc::new(RwLock::new(())),
            mcp_boot_shutdown: Arc::new(Mutex::new(())),
            mcp_operations_open: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mcp_lifecycle_locks: Arc::new(crate::weak_registry::WeakRegistry::default()),
            mcp_start_gate: crate::mcp_start_gate::McpStartGate::new(None),
            mcp_start_shutdown: CancellationToken::new(),
            mcp_input_resolve_lock: Arc::new(Mutex::new(())),
            embed_servers,
            mcp_flag_config: None,
            mcp_flag_config_error: None,
            flag_settings_path: None,
            flag_settings_path_error: None,
            policy_settings_override: None,
            managed_mcp_path_override: None,
            managed_mcp_path_error: None,
            input_handler: Arc::new(RwLock::new(InputHandler::new())),
            auto_connect,
            auto_reconnect,
            client_factory_override: None,
            oauth_credential_store: Arc::new(InMemoryOAuthCredentialStore::default()),
            tool_history: Arc::new(Mutex::new(Vec::new())),
            session,
            socketio_client,
            socketio_lifecycle_gate: Arc::new(Mutex::new(())),
            socketio_lifecycle_owner: Arc::new(StdMutex::new(0)),
            office_rejoin_budget_override: None,
            confirm_callback: None,
            skill_registry,
            skill_home,
            skill_home_override: None,
            skill_debouncer,
            skill_refresher,
            skill_refresh_shutdown,
            mcp_skill_staging_timeout,
            skill_watcher: Arc::new(Mutex::new(None)),
            skill_watch_polling: env_truthy("A2C_SKILL_WATCH_POLLING"),
            blob_cache_root_override: None,
            blob_thresholds: default_thresholds(),
            toolspool_store: Arc::new(RwLock::new(None)),
            blob_resolvers: Arc::new(RwLock::new(HashMap::new())),
            landing_root: Arc::new(RwLock::new(None)),
            blob_upload_store: Arc::new(RwLock::new(None)),
            blob_upload_lock: Arc::new(tokio::sync::Mutex::new(())),
            landing_root_override: None,
            inflight_tool_tasks: Arc::new(StdMutex::new(HashMap::new())),
            desktop_window_uris: Arc::new(RwLock::new(HashSet::new())),
            mcp_notify_task: Arc::new(Mutex::new(None)),
            input_resolver: None,
            secret_resolver: None,
            config_dir: None,
            config_env: None,
            // #114 S7：初始生命周期 = Created（尚未 boot 初始化本地资源）/ status starts at Created。
            status,
        }
    }

    /// 注入 SKILL Home 覆盖（测试/部署）/ Inject a SKILL Home override。
    #[must_use]
    pub fn with_skill_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.skill_home_override = Some(home.into());
        self
    }

    /// #308（测试接缝）：覆盖单轮 MCP SKILL 物化总超时。
    ///
    /// 生产默认 [`MCP_SKILL_STAGING_TIMEOUT`]（15s）；集成测试用更短预算确定性触发「部分注册后超时」。
    #[doc(hidden)]
    #[must_use]
    pub fn with_mcp_skill_staging_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.mcp_skill_staging_timeout = timeout;
        self.skill_refresher.set_staging_timeout(timeout);
        self
    }

    /// #318（测试接缝）：覆盖物化失败惰性重试的退避基数（生产默认 1s，指数增长至 60s 封顶）。
    #[doc(hidden)]
    #[must_use]
    pub fn with_mcp_skill_materialization_retry_base(self, base: std::time::Duration) -> Self {
        self.skill_refresher.set_materialization_retry_base(base);
        self
    }

    /// 注入 blob 缓存根覆盖（缺省 `~/.a2c`）/ Inject a blob cache-root override。
    #[must_use]
    pub fn with_blob_cache_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.blob_cache_root_override = Some(root.into());
        self
    }

    /// 注入 `client:put_blob` 落盘根覆盖（测试/部署；短路 settings `landingRoot` 查询）。
    /// Inject a landing-root override (tests/deployment; short-circuits the settings query).
    #[must_use]
    pub fn with_landing_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.landing_root_override = Some(root.into());
        self
    }

    /// #234：注入自动回房 `4101` 有界退避的预算覆盖。
    ///
    /// 优先于 [`ConnectOptions::office_rejoin_budget`]（与其它 `with_*` 注入覆盖语义一致）；
    /// `Duration::ZERO` = 单次尝试。仅作用于传输层重连后的自动回放，显式 `join_office` 从不重试。
    /// Override the bounded backoff budget for automatic rejoin after `4101`; takes precedence
    /// over `ConnectOptions::office_rejoin_budget`. `Duration::ZERO` disables retries.
    #[must_use]
    pub fn with_office_rejoin_budget(mut self, budget: std::time::Duration) -> Self {
        self.office_rejoin_budget_override = Some(budget);
        self
    }

    /// 本实例的回房预算覆盖值（供 CLI 的 `identity reset` 回房复用同一预算口径）。
    ///
    /// `None` 表示未覆盖——调用方应回退到 CLI 参数/默认值。crate 内部读取。
    #[cfg(feature = "cli")]
    pub(crate) fn office_rejoin_budget_override_value(&self) -> Option<std::time::Duration> {
        self.office_rejoin_budget_override
    }

    /// 注入 MCP client factory override（#152 测试接缝）/ Inject a client factory override（test seam）。
    ///
    /// 缺省不注入 → manager 用真实 `client_factory`（stdio/sse/http 真实连接）。注入后由内部 `new_manager`
    /// 应用到 boot/mount 建出的 manager，使 hermetic 测试能注入假 client（如 `MockSkillClient`）复现
    /// 「mount→running」。**生产路径不调用**。
    #[must_use]
    pub fn with_client_factory(
        mut self,
        factory: crate::mcp_clients::manager::ClientFactory,
    ) -> Self {
        self.client_factory_override = Some(factory);
        self
    }

    /// Inject the host-owned OAuth credential store shared by every manager this computer creates.
    ///
    /// The default is an in-memory store. Hosts that require cross-process resume may inject their
    /// own durable implementation without changing the SDK's storage policy. Rebuilding a
    /// `Computer` restores credentials when the new instance receives the same durable store (or
    /// another handle to the same backend) and the OAuth bundle/resource/issuer/grant key is
    /// unchanged.
    ///
    /// Multi-tenant hosts should bind trusted tenant/principal context when constructing `store`;
    /// that context does not belong in serializable server configuration. An explicitly injected
    /// store is authoritative: backend failures are returned and never trigger a silent in-memory
    /// fallback.
    #[must_use]
    pub fn with_oauth_credential_store(mut self, store: Arc<dyn OAuthCredentialStore>) -> Self {
        self.oauth_credential_store = store;
        self
    }

    /// 注入 blob 阈值（inline / too_large / chunk_max）/ Inject blob thresholds。
    #[must_use]
    pub fn with_blob_thresholds(mut self, thresholds: BlobThresholds) -> Self {
        self.blob_thresholds = thresholds;
        self
    }

    /// 注入 config 落盘锚点（缺省进程 cwd）/ Inject the config-persistence anchor (default: process cwd)。
    ///
    /// #113 S6：`add_or_update_server` / `remove_server` 落盘经此目录的 project/local scope（#98 project 锚点）。
    /// 测试/部署据此定向落盘目录，避免污染真实进程 cwd。**只碰 project 含 local、不碰 home**。
    ///
    /// **不隔离 `computer_id`**：user-scope（含 `a2c/computer-id`）只由 [`Self::with_config_env`]
    /// 或进程环境决定；仅设置本方法不会改变身份落盘位置。
    #[must_use]
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(dir.into());
        self
    }

    /// 注入 User-config 环境上下文（HOME / XDG_CONFIG_HOME）/ Inject the User-config env context。
    ///
    /// #121：嵌入式多实例 client 为**单个** `Computer` 提供固定的 User-scope 解析环境。注入后，runtime
    /// `add_or_update_server` / `remove_server` 的来源解析与写目标、`list_mcp_servers_with_metadata` 的归属门控、
    /// 以及 boot 的 `reconcile_governance` 恢复，全部锚定**本实例** User config，**不**回退宿主进程 `$HOME`/`$XDG`。
    /// 缺省（未注入）→ `None` → 走进程环境（CLI / ambient，行为与今日一致，守 #121 DoD「未注入保持 ambient」）。
    ///
    /// **protocol#64**：该 env 同时决定持久化 `computer_id` 的位置（`<config>/a2c/computer-id`）。若宿主
    /// 为每次会话注入不同的临时 env，每次启动都会得到**新身份**，基于 `computer://<computer_id>/…` 的
    /// 持久引用会静默失效——需要稳定身份时请对同一宿主复用同一 env。
    ///
    /// 注入映射必须包含**绝对** `HOME` 或**绝对** `XDG_CONFIG_HOME`：否则 `connect_socketio` 以
    /// [`ComputerError::IdentityStore`] 拒绝（绝不回退宿主进程 `$HOME`）。
    /// The injected map MUST contain an absolute `HOME` or `XDG_CONFIG_HOME`; otherwise
    /// `connect_socketio` fails with `IdentityStore` instead of falling back to the host `$HOME`.
    /// This env also anchors the persisted `computer_id`; per-session env maps silently change the
    /// identity every start. Reuse one env per host when identity stability matters.
    #[must_use]
    pub fn with_config_env(mut self, env: impl Into<EnvMap>) -> Self {
        self.config_env = Some(env.into());
        self
    }

    /// #324：注入本实例 policy 层视图（测试/宿主构造期受信 seam）。
    ///
    /// 注入后本实例所有运行期 settings 解析（config 快照、governance、ownership、landingRoot、
    /// readRoots、marketplace 引用守卫、reconcile/pending/enable 诊断等）统一使用该 policy map，
    /// **完整替代** ambient OS/MDM/remote policy 解析；传入空 map 表示**显式无 policy**（便于 hermetic
    /// 测试，不受宿主企业 policy 干扰）。未调用时保持既有 ambient 行为（`resolve_policy_settings` 按实例 env）。
    ///
    /// **整层替代语义（#324 复审）**：即使注入的是**非空 partial map**，也不会与 ambient OS/MDM policy
    /// 合并——未在注入 map 中列出的 ambient 规则（如 `deniedMcpServers` / `allowedMcpServers`）全部失效；
    /// 需要保留企业规则时请传入完整 resolved policy（或调用方自行合并）。
    ///
    /// **安全边界**：仅构造期宿主/测试可信输入；`Computer::add_marketplace` 等仍以实例视图覆盖调用方
    /// per-call `policy_settings`，不得用不可信外部数据构造。随 `Clone` / handler 克隆保留。
    ///
    /// **覆盖边界**：只覆盖 settings 五层中的 policy 层（`resolve_policy_settings` 结果）；policy-scope
    /// `managed-mcp.json`（MCP 定义层）由 [`with_managed_mcp_path`](Self::with_managed_mcp_path) 独立覆盖，
    /// 不随本 seam 切换；未注入时仍按平台路径解析。
    #[must_use]
    pub fn with_policy_settings(
        mut self,
        policy_settings: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        self.policy_settings_override = Some(policy_settings);
        // #324 审查：policy 变更后 landingRoot / upload store 的派生缓存不再可信；重置为新 Arc，
        // 避免旧缓存忽略注入或经 Clone 共享 Arc 污染其他实例。
        self.landing_root = Arc::new(RwLock::new(None));
        self.blob_upload_store = Arc::new(RwLock::new(None));
        self
    }

    /// #324 复审：覆盖本实例 policy-scope `managed-mcp.json` 路径（MCP 定义层，测试/宿主隔离平台路径）。
    ///
    /// 与 [`with_policy_settings`](Self::with_policy_settings)（settings 五层中的 policy 层）相互独立：
    /// 传入不存在的临时文件路径即可隔离 ambient OS/MDM `managed-mcp.json`；随 `Clone` / handler 克隆保留。
    ///
    /// **构造期归一 + fail-closed**（与 [`with_flag_settings_path`](Self::with_flag_settings_path) /
    /// [`with_mcp_flag_config`](Self::with_mcp_flag_config) 同款）：`~` 展开（注入 env 优先、进程 env
    /// 次之）、相对路径绝对化；空路径 / `~user` / 无 HOME 无法展开等失败 → 置 `None` 并记录
    /// [`managed_mcp_path_error`](Self::managed_mcp_path_error)，绝不静默退回相对串。需要 `~` 锚定注入
    /// HOME 时请先 [`with_config_env`](Self::with_config_env) 再调用本方法。
    #[must_use]
    pub fn with_managed_mcp_path(mut self, path: impl Into<PathBuf>) -> Self {
        let raw = path.into();
        match normalize_flag_path(&raw, self.config_env()) {
            Ok(normalized) => {
                self.managed_mcp_path_override = Some(normalized);
                self.managed_mcp_path_error = None;
            }
            Err(reason) => {
                let message = flag_path_diagnostic(
                    "managed mcp",
                    &raw,
                    reason,
                    "policy managed MCP layer disabled",
                );
                error!("{message}");
                self.managed_mcp_path_override = None;
                self.managed_mcp_path_error = Some(message);
            }
        }
        self
    }

    /// #324 复审：`with_managed_mcp_path` 的归一失败诊断（`Some` = policy managed MCP 层已 fail-closed 置空）。
    pub fn managed_mcp_path_error(&self) -> Option<&str> {
        self.managed_mcp_path_error.as_deref()
    }

    /// #324 复审：归一后的 policy-scope `managed-mcp.json` 绝对路径（`None` = 无 override 或归一失败）。
    ///
    /// `None` 且 [`managed_mcp_path_error`](Self::managed_mcp_path_error) 为 `None` 表示未设置 override
    /// （按平台默认路径解析）；`None` 且 error 为 `Some` 表示显式输入归一失败——实例内部解析按
    /// fail-closed 禁用 policy MCP 层（见 `managed_mcp_path_for_resolution`），不会回退平台默认路径或原始串。
    pub fn normalized_managed_mcp_path(&self) -> Option<&Path> {
        self.managed_mcp_path_override.as_deref()
    }

    /// 内部解析用 policy managed-mcp 路径（#324 三审 fail-closed 语义）：
    /// - 未调用 override → `None`（按平台默认路径）；
    /// - 归一成功 → 归一后的绝对路径；
    /// - 显式 override 归一失败 → `Some("")`（不存在的空路径，使 `resolve_mcp_config` 跳过 policy 层，
    ///   绝不回退平台默认 `managed-mcp.json`）。
    pub(crate) fn managed_mcp_path_for_resolution(&self) -> Option<&Path> {
        if self.managed_mcp_path_error.is_some() {
            Some(Path::new(""))
        } else {
            self.managed_mcp_path_override.as_deref()
        }
    }

    /// 本实例 effective policy 视图：构造期注入优先，否则按实例 env 现解析。
    pub(crate) fn effective_policy_settings(
        &self,
    ) -> std::borrow::Cow<'_, serde_json::Map<String, serde_json::Value>> {
        crate::settings::policy::effective_policy_settings(
            self.config_env(),
            self.policy_settings_override.as_ref(),
        )
    }

    // ── #113 S6：config 落盘锚点解析 / config anchor resolution ──────────────────
    /// 解析 config 落盘锚点：override > 进程 cwd（#98：`Computer` 不再持有 workspace，project/local 锚进程 cwd）。
    pub(crate) fn config_dir(&self) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    // ── #121：User-config 环境上下文解析 / User-config env resolution ──────────────────
    /// 本实例的 User-config 环境映射（`None` → 进程环境，与今日一致）/ this instance's User-config env (None → process env)。
    pub(crate) fn config_env(&self) -> Option<&EnvMap> {
        self.config_env.as_ref()
    }

    /// #121：以本实例上下文（project 锚点 + User env + Skill Home）组装 [`ConfigContext`]，供 runtime config CRUD。
    ///
    /// 补 #113 只锚 project 的洞：`env` 注入使 User-scope（`~/.config/a2c/mcp.json`）解析锚定**本实例**、不回退宿主
    /// 进程 `$HOME`/`$XDG`；`home` 注入使 home DropIn / 账本源亦锚定本实例。`config_dir` / `home` 借用须与返回的
    /// context 同域存活（调用方持有 owned `PathBuf` 局部）。
    ///
    /// #123（协议#19 加固）：`upsert_new_scope` 决定**新** server 声明的落盘 scope——公开 CRUD 默认 `Local`
    /// （`mcp.local.json`，不入 git；仍 boot 读取→重启存活），避免 API/UI 加的 server 静默污染团队共享层；
    /// `remove` 不 upsert，此参数对其无影响。
    /// 注入 `--mcp-config <file>` 的 flag 层路径（#139）/ inject the `--mcp-config` flag-layer path。
    ///
    /// 与 `Computer::new(mcp_servers=…)`（embed 层）同属**当次 boot 的声明式输入**（§2.5-5）：二者共同构成
    /// 回收判据的「非用户声明」数据源。CLI `--mcp-config` 与嵌入宿主均应注入，否则该层声明的用户 server 会在
    /// plugin uninstall/disable/gc 时被**连坐**停摘。镜像 python `Computer(mcp_flag_config=)`。
    ///
    /// **构造期归一 + fail-closed**（#248 复审）：与 `--settings` 同款（`~` 展开 / 绝对化；失败置 `None`
    /// 并记录 [`mcp_flag_config_error`](Self::mcp_flag_config_error)）——`--mcp-config` 的 flag origin 受信、
    /// 可免批准直挂 server，回读原始相对串会允许仓库植入 `<cwd>/~alice/mcp.json` 提权。信任层消费者
    /// MUST 用 [`normalized_mcp_flag_config`](Self::normalized_mcp_flag_config)。路径含 `~` 且需注入 env 时，
    /// 请先 [`with_config_env`](Self::with_config_env) 再调用本方法。
    #[must_use]
    pub fn with_mcp_flag_config(mut self, path: impl Into<PathBuf>) -> Self {
        let raw = path.into();
        match normalize_flag_path(&raw, self.config_env()) {
            Ok(normalized) => {
                self.mcp_flag_config = Some(normalized);
                self.mcp_flag_config_error = None;
            }
            Err(reason) => {
                let message =
                    flag_path_diagnostic("mcp config", &raw, reason, "flag MCP layer disabled");
                error!("{message}");
                self.mcp_flag_config = None;
                self.mcp_flag_config_error = Some(message);
            }
        }
        self
    }

    /// #248 复审：`with_mcp_flag_config` 的归一失败诊断（`Some` = flag 层 mcp.json 已 fail-closed 置空）。
    pub fn mcp_flag_config_error(&self) -> Option<&str> {
        self.mcp_flag_config_error.as_deref()
    }

    /// #248 复审：归一后的 `--mcp-config` 绝对路径（`None` = 无 flag 层或归一失败）。
    ///
    /// 信任层消费者（启动批准框的 `resolve_mcp_config`）必须用它，不得回读原始串。
    pub fn normalized_mcp_flag_config(&self) -> Option<&Path> {
        self.mcp_flag_config.as_deref()
    }

    /// #248：注入 `--settings <file>` 的 flag 层 settings.json 路径（运行期 `readRoots` / `landingRoot`、
    /// 治理恢复重挂（[`reconcile_governance`](Self::reconcile_governance)）、待批准列表
    /// （[`list_pending_bundled_approvals`](Self::list_pending_bundled_approvals)）、归属视图与 config CRUD
    /// 快照（`instance_config_context`）的 flag 作用域统一来源）/ inject the `--settings` flag-layer settings path。
    ///
    /// 与 [`with_mcp_flag_config`](Self::with_mcp_flag_config) 同属 flag scope 文件对（协议 §2.5-3）。
    /// **构造期归一为绝对路径**（对齐 python `Computer._absolute_path`）：拒绝集 / 文件读取 / settings
    /// 合并三处必须看到同一路径。`~` 优先用**注入 env**、其次**进程 env**；每套 env 内 Windows
    /// `USERPROFILE` 优先、`HOME` 次之（对齐 python `ntpath.expanduser`），POSIX 只读 `HOME`
    /// （不读 `USERPROFILE`）。两者皆无、`~user` 形态（rust 无 NSS expanduser）或无法绝对化时
    /// **fail-closed**：flag 层置空，
    /// 失败原因经 [`flag_settings_path_error`](Self::flag_settings_path_error) 呈现（CLI 启动时
    /// `eprintln!`），**不**退回相对串或 `<cwd>/~/...` 的错误文件。需要 `~` 锚定**注入** HOME 时，
    /// 请先 [`with_config_env`](Self::with_config_env) 再调用本方法。缺省 `None` = 无 flag 层。
    #[must_use]
    pub fn with_flag_settings_path(mut self, path: impl Into<PathBuf>) -> Self {
        let raw = path.into();
        match normalize_flag_path(&raw, self.config_env()) {
            Ok(normalized) => {
                self.flag_settings_path = Some(normalized);
                self.flag_settings_path_error = None;
            }
            Err(reason) => {
                let message =
                    flag_path_diagnostic("flag settings", &raw, reason, "flag scope disabled");
                error!("{message}");
                self.flag_settings_path = None;
                self.flag_settings_path_error = Some(message);
            }
        }
        self
    }

    /// #248：`with_flag_settings_path` 的归一失败诊断（`Some` = flag 层已 fail-closed 置空）。
    ///
    /// CLI 在启动边界把它打到 stderr；库宿主可自行呈现。成功后恒 `None`。
    pub fn flag_settings_path_error(&self) -> Option<&str> {
        self.flag_settings_path_error.as_deref()
    }

    /// #248 复审：归一后的 flag settings 绝对路径（`None` = 无 flag 层或归一失败）。
    ///
    /// **信任层消费者必须用它，不得回读原始 `--settings` 串**：原始相对串（如 `~alice/x.json`）
    /// 会按进程 cwd 解析，仓库可植入 `<cwd>/~alice/...` 冒充受信 flag 层；归一失败时这里恒
    /// `None`，调用方须按「无 flag 层」处理。CLI 的治理重挂与启动批准框即经此取值。
    pub fn normalized_flag_settings_path(&self) -> Option<&Path> {
        self.flag_settings_path.as_deref()
    }

    /// #214：安装 Computer 级 MCP **最大并发启动数**（构造期策略，`0` 按 `1` 处理）。
    ///
    /// 该上限约束**单个启动、批量启动（含 `start all`）与 Plugin 治理恢复**全路径——三者共享同一
    /// Computer 级控制器；任意时刻总在途启动事务数 ≤ 本值。**未配置**（缺省）= 保持既有行为：
    /// 批量仍逐项串行，不新增并发。
    ///
    /// - 并发许可覆盖**完整启动事务**（Input 重解析 → manager start 全链），Drop 即释放；
    ///   重叠批次与单启/恢复交叉调用也维持上限。
    /// - **Input 解析保持串行**：交互式 resolver 不会并行触发多个请求（协议 §5.11/§5.13 语义）。
    /// - 属于宿主运行时策略（下游接入：tfrobot-client 产品默认 5），不落盘、不成为用户配置。
    #[must_use]
    pub fn with_mcp_start_concurrency(self, max: usize) -> Self {
        self.mcp_start_gate.set_max(max);
        self
    }

    /// 宿主构造入参的 frozen embed 声明快照（#147）——供 CLI boot 审批的 resolve embed 层投影。
    /// CLI 空集构造下恒空；SDK 嵌入宿主传 `Computer::new(mcp_servers=…)` 时非空。非 CLI 路径直接读
    /// `self.embed_servers`（如 #139 回收判据），故本访问器随其唯一用户 `cli` feature 门控。
    #[cfg(feature = "cli")]
    pub(crate) fn embed_servers(&self) -> &[MCPServerConfig] {
        &self.embed_servers
    }

    /// 以实例上下文组装 [`ConfigContext`]（runtime config CRUD 的单一收口）。
    ///
    /// #248（v0.5.1）：接实例 `--settings` flag 层（构造期归一后的
    /// [`normalized_flag_settings_path`](Self::normalized_flag_settings_path)），使 config 快照的治理视图
    /// （`plugins.enabled` / revision）与其余运行期解析点同源。
    ///
    /// #324：接实例 effective policy（[`with_policy_settings`](Self::with_policy_settings) 注入或按实例 env
    /// 现解析），使 config 快照与 ownership/governance 使用**同一** policy 来源；`policy_settings` 借用须由
    /// 调用方经 `effective_policy_settings()` 取得并与返回的 context 同域存活。
    ///
    /// **刻意不接**：`flag_mcp_config_path`：与 Python `upsert_mcp_server` 的「origin 快照不含 flag/embed、
    /// 写后遮蔽 WARN」口径一致（python `computer.py` 已知代价）；接入会让 rust 把 flag 声明直接判
    /// `ReadOnlyOrigin`，比对称 SDK 更严。flag/embed 声明面另经
    /// [`non_plugin_declared_bundle_ids`](Self::non_plugin_declared_bundle_ids) / `declared_mcp_servers` 消费。
    fn instance_config_context<'a>(
        &'a self,
        config_dir: &'a std::path::Path,
        home: &'a std::path::Path,
        upsert_new_scope: WriteScope,
        policy_settings: &'a serde_json::Map<String, serde_json::Value>,
    ) -> ConfigContext<'a> {
        ConfigContext {
            env: self.config_env(),
            home: Some(home),
            // #248：实例 flag settings 参与快照合并（settings 读面生效；写目标仍只认可写 scope）。
            flag_settings_path: self.normalized_flag_settings_path(),
            // #324：实例 effective policy 参与快照合并（与 ownership/governance 同源）。
            policy_settings: Some(policy_settings),
            // #324 复审：policy-scope managed-mcp.json 覆盖路径（测试/宿主隔离平台路径）。
            managed_mcp_path: self.managed_mcp_path_for_resolution(),
            // #147：remove 守卫按 origin 判定须能看见 embed 声明（否则宿主构造 server 被判「无声明的纯运行期
            // 投影」误拒/误判）。frozen 快照，与 mcp.json/durable 同入声明面。
            embed_servers: &self.embed_servers,
            opts: WriteTargetOptions {
                upsert_new_scope,
                ..WriteTargetOptions::default()
            },
            ..ConfigContext::new(config_dir)
        }
    }

    // ── INT-01 #68：SKILL Home 解析 / SKILL Home resolution ──────────────────
    /// 读**已解析**的 SKILL Home，不触发解析/建目录 / read the cached SKILL Home without side effects。
    ///
    /// 与 [`ensure_skill_home`](Self::ensure_skill_home) 的区别是**无副作用**：后者会解析并落缓存（且下游
    /// `skill_home()` 会建目录）。只读路径（如 #141 的 CLI 候选表）用本方法——boot 后恒已解析，boot 前
    /// 返回 `None` 而不是凭空造出一个 home。对齐 python `collect_candidates` 读裸 `_skill_home` 的约定。
    #[cfg(feature = "cli")]
    fn skill_home_opt(&self) -> Option<PathBuf> {
        self.skill_home
            .read()
            .expect("skill_home poisoned")
            .clone()
            .or_else(|| self.skill_home_override.clone())
    }

    /// 解析并缓存 SKILL Home（override > env 链）/ Resolve & cache the SKILL Home root。
    fn ensure_skill_home(&self) -> PathBuf {
        {
            let guard = self.skill_home.read().expect("skill_home poisoned");
            if let Some(home) = guard.as_ref() {
                return home.clone();
            }
        }
        let resolved = self
            .skill_home_override
            .clone()
            .unwrap_or_else(|| resolve_skill_home(None));
        *self.skill_home.write().expect("skill_home poisoned") = Some(resolved.clone());
        resolved
    }

    // ── SKILL 通道委托 / SKILL channel delegation（#68，skill.md §9）────────────
    /// 当前活跃 SKILL（排除孤儿；不排序/不去重）—— `client:get_skills` 数据源 / active skills。
    pub async fn get_skills(&self) -> Vec<A2CSkillRef> {
        self.skill_registry.read().await.active_refs()
    }

    /// O(1) 活跃精确解析 `name` → [`A2CSkillRef`]（孤儿/未注册 → `None`；handler 据此回 4014）/ resolve one。
    pub async fn get_skill_ref(&self, name: &str) -> Option<A2CSkillRef> {
        self.skill_registry.read().await.resolve(name)
    }

    /// 沙箱解析 SKILL 包内资源 → 消费字节视图（§9.2 包根**仅**取自 `ref.path`；带 too_large 守卫）/ read resource。
    ///
    /// # Errors
    /// 沙箱拒绝（traversal/forbidden/not_found）或 too_large → [`SkillSandboxError`]（handler 映射 4017）。
    pub fn read_skill_resource(
        &self,
        skill_ref: &A2CSkillRef,
        rel_path: Option<&str>,
    ) -> Result<SkillResourceView, SkillSandboxError> {
        let root = std::path::Path::new(&skill_ref.path);
        resolve_skill_view(root, rel_path, Some(self.blob_thresholds.too_large_cap))
    }

    /// 标记 SKILL 集合变更 → 去抖器窗口合并触发单次 `emit_update_skills`（CLI marketplace 变更后调）/ mark dirty。
    pub fn mark_skills_dirty(&self) {
        self.skill_debouncer.mark_dirty();
    }

    /// 是否有挂起未结算的 SKILL 去抖窗口（[`mark_skills_dirty`](Self::mark_skills_dirty) 已触发、尚未 emit）/
    /// whether a SKILL settlement window is pending。
    ///
    /// 内省 / 测试用：治理封装（marketplace/plugin lifecycle、[`reconcile_governance`](Self::reconcile_governance)）
    /// 成功后应标脏、空恢复不应标脏，本访问器使该接线可被断言（默认窗口 300ms，调用后同步可见）。
    #[must_use]
    pub fn skill_settlement_pending(&self) -> bool {
        self.skill_debouncer.has_pending()
    }

    /// SKILL Home 绝对根（CLI marketplace/skill 命令经此取物化根）/ the SKILL Home root。
    pub fn skill_home(&self) -> PathBuf {
        self.ensure_skill_home()
    }

    /// SKILL registry 的共享句柄 / shared SKILL registry handle。
    ///
    /// CLI REPL 的 governance 命令（marketplace/plugin add/install/...）经此取写锁拿到 `&mut SkillRegistry`
    /// 调 handler（installer/staging 直收 `&mut SkillRegistry`，不再回锁 registry；与 [`add_or_update_server`]
    /// 等只触 `mcp_servers`/`mcp_manager` 的方法无锁序冲突）。
    ///
    /// [`add_or_update_server`]: Self::add_or_update_server
    pub fn skill_registry_arc(&self) -> Arc<RwLock<SkillRegistry>> {
        Arc::clone(&self.skill_registry)
    }

    // ── Computer 级 marketplace / plugin 生命周期 API（#94）/ governance lifecycle API ──────
    //
    // 把 marketplace/plugin 生命周期编排从 `cli` feature 抬到 `Computer` 级（#93 北极星）：GUI/Tauri 产品
    // client 无需启用 `cli` feature、无需直接触碰 `SkillRegistry`，即可在**构造期固定的 `skill_home` 边界内**
    // 完成治理。统一锁纪律：取 `skill_registry` 写锁 → 调非 CLI 编排核心（[`crate::settings::lifecycle`] /
    // [`crate::settings::installer`]）→ 成功后 `mark_skills_dirty()`。`home` 恒取自 `skill_home()`（运行期
    // 只读，**无** setter），`env = None`（进程环境）。`McpInstallHooks` 保持可注入，让产品 client 把 plugin
    // bundled MCP server 物化到自己的 MCP 配置模型。**不**含 boot 恢复 / `reconcile_governance()`（归 Sub-B）。

    /// #124：治理声明式内容变更后统一发信号——bump **config** revision（经 [`subscribe_events`](Self::subscribe_events)
    /// 发 [`ComputerEvent::ConfigRevisionBumped`]，使 GUI 无需轮询内部文件即可观察治理生命周期变更）+ fire-and-forget
    /// socketio `update_config` 通知（未连接 → `InvalidState` 静默，绝不 panic）。
    ///
    /// **调用契约（无虚假 bump）**：仅在 mutator **成功且确有内容变更**的路径调用——`add_marketplace` 对
    /// 同名异源 / 未知等目标返 `Err`、**同源重复 add 幂等返回 `changed=false`**（调用方据此跳过本函数）、
    /// `remove_marketplace` 对未知目标返 `Err`、`install_plugin` 成功即真实（重）物化账本、
    /// `uninstall_plugin` 仅在 `Ok(true)` 或 `Err(mutated)`（失败前已发生部分变更）调用；零变更 `Err`
    /// （Precondition / 首个根删除失败）不 bump。这与 `enable/disable_plugin` **刻意**用 `changed` 门控
    /// （#115 R1：re-enable 已启用者是返 `Ok` 的**真 no-op**、须避免虚假 bump）的差异**是有意的**——
    /// install/uninstall/add/remove 的成功语义本身已排除 no-op。§12 R2：config ⊥ capability——bundled
    /// server 重挂的能力变化由 MCP start/stop 各自 bump capability，与此正交。
    async fn emit_governance_config_change(&self) {
        self.bump_config_revision();
        let _ = self.emit_update_config().await;
    }

    /// 添加 marketplace（clone → 读清单顶层 `name` 定名 → 账本锁内唯一性/引用认领 → 原子 swap/注册）。
    ///
    /// #272：注册名取清单 `name`；`AddMarketplaceParams.name` 仅作**期望名校验**（不覆盖）。同源重复
    /// add 幂等（`changed=false`）；同名异源 / 同源旧名 / 残留引用 fail-closed；`no_clone` 仅在已有
    /// catalog + 期望名匹配 + 同源可证时成功。信任门（user-scope `trustedMarketplaces`）由产品 client
    /// 在调用前自理——**不**属 `skill_home` 治理边界。
    ///
    /// # Errors
    /// 见 [`GovernanceError`]（非法 URL/名、清单名校验失败、同名冲突、clone/账本失败）。
    pub async fn add_marketplace(
        &self,
        git_url: &str,
        params: AddMarketplaceParams<'_>,
    ) -> Result<MarketplaceAddOutcome, GovernanceError> {
        let home = self.skill_home();
        // #121/#272：引用守卫的 settings 解析必须锚定**本实例**（不是宿主 ambient env/cwd）。
        let instance_dir = self.config_dir();
        // #267 审查 🟡5 / #324：policy 层同样以**本实例** effective 视图（含构造期注入 seam）覆盖——
        // 宿主不得通过 per-call `policy_settings` 注入空/过期视图绕过引用守卫。
        let policy_settings = self.effective_policy_settings();
        let params = AddMarketplaceParams {
            config_cwd: Some(instance_dir.as_path()),
            // #267：flag 层（`--settings`）的同源路径必须是**构造期归一后**的路径（#248 口径）。
            flag_settings_path: self.normalized_flag_settings_path(),
            policy_settings: Some(policy_settings.as_ref()),
            ..params
        };
        let env = self.config_env();
        let (res, conflicts) = {
            let mut reg = self.skill_registry.write().await;
            let res =
                crate::settings::lifecycle::add_marketplace(&mut reg, &home, env, git_url, params)
                    .await;
            // #275：add 阶段被跨源守卫拒绝的 SKILL 不静默——即时写结构化诊断（仅发仍成立的冲突；
            // 保留记录供 reconcile 复核，不在此 drain）。#326 七轮：known strict + 实例 env。
            let known = crate::settings::store::load_known_marketplaces_strict(Some(&home), env)
                .map(|file| file.account);
            let conflicts = resolve_add_source_conflicts(&reg, known);
            (res, conflicts)
        };
        // #272：同源重复 add 幂等（`changed=false`）不得虚假 bump / 标脏 / 重发冲突诊断；
        // 但幂等 add 顺带更新旗标（如 `--auto-update`）属于真实状态变更，仍需通知。
        if res
            .as_ref()
            .is_ok_and(|outcome| outcome.changed || outcome.flags_updated)
        {
            self.record_skill_source_conflicts(&conflicts);
            self.mark_skills_dirty();
            self.emit_governance_config_change().await;
        }
        res
    }

    /// 刷新 marketplace（`git pull` 失败则全量重 clone；逐 marketplace 对账分类）/ refresh marketplaces。
    ///
    /// `target == "all"` → 全部已知 marketplace；否则单个目标。未知目标 → `missing` 行（不整体报错）。
    pub async fn refresh_marketplace(&self, target: &str) -> Vec<MarketplaceRefreshRow> {
        let home = self.skill_home();
        // #326 七轮 🟡3：公开 API 与 CLI/REPL 同源——lifecycle 与冲突诊断都使用本实例 env。
        let env = self.config_env();
        let (rows, conflicts) = {
            let mut reg = self.skill_registry.write().await;
            let rows =
                crate::settings::lifecycle::refresh_marketplaces(&mut reg, &home, env, target)
                    .await;
            let conflicts = match crate::settings::store::load_known_marketplaces_strict(
                Some(&home),
                env,
            ) {
                Ok(file) => {
                    live_skill_source_conflicts(&reg, &file.account, reg.source_conflicts())
                }
                Err(e) => {
                    tracing::warn!(error = %e, "refresh_marketplace: known_marketplaces.json strict read failed; preserving recorded source conflicts");
                    reg.source_conflicts().to_vec()
                }
            };
            (rows, conflicts)
        };
        // #275：refresh 阶段被跨源守卫拒绝的 SKILL 即时写结构化诊断（记录保留给 reconcile 复核）。
        self.record_skill_source_conflicts(&conflicts);
        // refresh 即便全 unchanged 也可能翻活孤儿 / 重挂；统一标脏交去抖器判定。
        self.mark_skills_dirty();
        rows
    }

    /// 移除 marketplace（默认级联卸载其下 installed plugin + prune clone；`keep_plugins` 仅 prune）/ remove。
    ///
    /// trust 撤销（user-scope）由产品 client 自理。`hooks` 提供 `remove_server` 供级联卸载摘除 bundled server。
    ///
    /// # Errors
    /// 未知 marketplace → [`GovernanceError::UnknownMarketplace`]。级联卸载或 prune 失败时返回
    /// `Err`，但**失败 victim 自身与此前 victim 均可能已部分变更**（独占 clone 已删 / hook 停摘已尝试 /
    /// 账本/intent 已写；内部 `RemoveMarketplaceFailure::mutated_plugins` 非空时本方法已标脏并广播
    /// `update_config`；零变更 Err 不广播）。已发生的变更不回滚，重试 remove 可收敛。
    pub async fn remove_marketplace(
        &self,
        name: &str,
        params: RemoveMarketplaceParams<'_>,
    ) -> Result<MarketplaceRemoveOutcome, GovernanceError> {
        let home = self.skill_home();
        // #139：全集回收判据数据源（durable + flag + embed + 实例 config_dir/config_env）——marketplace 级联
        // 卸载 MUST 用全集，否则连坐用户/宿主自有 server（同 uninstall/disable）。
        let env = self.config_env();
        let non_plugin = self.non_plugin_declared_bundle_ids(&home, env);
        let res = {
            let mut reg = self.skill_registry.write().await;
            crate::settings::lifecycle::remove_marketplace_detailed(
                &mut reg,
                &home,
                env,
                name,
                params,
                &non_plugin,
            )
            .await
        };
        // #325：部分 prune 由生命周期层的显式标志驱动（clone 已删 + 外部树失败 → SKILL 已注销、账本保留），
        // 不探测文件系统猜 partial；先校验合法名。部分失败即使 pruned/uninstalled 均为空也须标脏/广播。
        // 四次复审：级联卸载「部分成功 + Err」时 RemoveMarketplaceFailure 携带已卸载 victim，须标脏/广播；
        // 无任何变化（uninstalled 为空，如 Precondition / 首个 victim 即失败）不标脏/不广播。
        match &res {
            Ok((outcome, partial_clone_removed)) => {
                let partial_prune = crate::settings::is_valid_marketplace_name(name)
                    && partial_clone_removed.iter().any(|n| n == name);
                if !outcome.pruned.is_empty()
                    || !outcome.uninstalled_plugins.is_empty()
                    || partial_prune
                {
                    self.mark_skills_dirty();
                    self.emit_governance_config_change().await;
                }
            }
            Err(failure) if !failure.mutated_plugins.is_empty() => {
                self.mark_skills_dirty();
                self.emit_governance_config_change().await;
            }
            Err(failure) => {
                if !failure.uninstalled_plugins.is_empty() {
                    tracing::info!(
                        uninstalled = failure.uninstalled_plugins.len(),
                        "remove_marketplace failed without local mutations"
                    );
                }
            }
        }
        match res {
            Ok((outcome, _)) => Ok(outcome),
            Err(failure) => Err(failure.error),
        }
    }

    /// 安装单个 plugin（外来 MCP 同名硬抛、原子失败，§10.6）/ install a plugin。
    ///
    /// `options.env`/scope 由调用方按上下文给定；`home` 恒取 `skill_home()`。`hooks=None` ⇒ ledger-only。
    ///
    /// # Errors
    /// 见 [`PluginInstallError`]（冲突 / 前置 / manifest / 定位 / 注入 / 账本）。
    pub async fn install_plugin(
        &self,
        plugin_id: &str,
        options: InstallOptions<'_>,
        hooks: Option<&dyn McpInstallHooks>,
    ) -> Result<InstalledPluginRecord, PluginInstallError> {
        let home = self.skill_home();
        // #326 七轮 🟡3：options.env 缺省时回退本实例 config_env（显式传入仍优先）。
        let env = options.env.or_else(|| self.config_env());
        let options = InstallOptions { env, ..options };
        let res = {
            let mut reg = self.skill_registry.write().await;
            crate::settings::installer::install_plugin(plugin_id, &mut reg, &home, options, hooks)
                .await
        };
        if res.is_ok() {
            self.mark_skills_dirty();
            self.emit_governance_config_change().await;
        }
        res
    }

    /// 从 ledger 安装记录解析 plugin 的 enable/disable 落盘 scope（#113 S6，DoD item2）/ resolve enable scope from record。
    ///
    /// `enabledPlugins` 写入 scope **须与安装 scope 一致**（§5.1）。[`installer`](crate::settings::installer) 层刻意
    /// **不**回查（账本可含多 scope 记录、回查有歧义，保 Python 行为），把消解托付给 SDK 接线层——本方法即该层：
    /// **确定性**取该 plugin **首条**安装记录的 `scope`（= 最早安装 / 主 scope）。无安装记录 → `None`（installer
    /// 回退默认 `user`；enable 本就要求已安装，故正常路径必有记录）。**只读**账本，不改任何状态。
    fn resolve_plugin_install_scope(
        &self,
        plugin_id: &str,
        home: &std::path::Path,
        env: Option<&crate::settings::scope::EnvMap>,
    ) -> Option<String> {
        // #326 八轮 🔴1：strict 只读；损坏不得 loose 改名 `.corrupt-*`（后续 installer preflight fail-closed）。
        let installed = match crate::settings::store::load_installed_plugins_strict_gc(
            Some(home),
            env,
        ) {
            Ok(file) => file,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "resolve_plugin_install_scope: installed_plugins.json strict read failed; fallback to default scope"
                );
                return None;
            }
        };
        let records = installed.account.plugins.get(plugin_id)?;
        records.iter().find_map(|r| {
            r.extra
                .get("scope")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
    }

    /// 启用单个 plugin（廉价复原：复活 skills + 重挂 server；hook 失败原子回滚）/ enable a plugin。
    ///
    /// **scope（#113 S6）**：`options.scope` 缺省时从 ledger 安装记录**消解**（`resolve_plugin_install_scope`，
    /// **非恒定 user**，守「与安装 scope 一致」契约）；显式传入则原样尊重。**仅当 `enabledPlugins` 内容真变**时
    /// bump **config** revision + `emit_update_config`（#115 R1：installer 据实际写盘返回 `changed`，幂等 re-enable
    /// 不虚假 bump / 不惊动 robot）；bundled server 若翻活经 hooks 走 [`Self::mount_server`] 另 bump capability（§12 R2 正交）。
    ///
    /// **失败回滚（#286 follow-up；Discussion #82 裁决 C / §2.4）**：经内部 seam 供给运行期权威——
    /// `non_plugin_declared_bundle_ids` 全集（写后失败时对**本次新挂**做 §4.9.1-2 三档判定）、manager 活跃
    /// （已挂载）集（existing-wins 权威）、五层 settings 解析 + gate 锚点（失败回滚后合并视图诊断）。写后失败
    /// 只清理本次尝试新挂（含失败者），registry 回填 staging 前快照，raw 精确恢复 pre-state；有效 prior-true
    /// 失败返回 [`PluginInstallError::EnableFailedRetained`]。remount 对已挂载实例 existing-wins 不覆盖。
    ///
    /// # Errors
    /// 见 [`PluginInstallError`]（未安装 / 冲突 / manifest / settings 写 / 注入）。
    pub async fn enable_plugin(
        &self,
        plugin_id: &str,
        options: EnableOptions<'_>,
        hooks: Option<&dyn McpInstallHooks>,
    ) -> Result<(), PluginInstallError> {
        let home = self.skill_home();
        // #121：`options.env` 缺省时回退**本实例** `config_env`（与 runtime CRUD / boot 迁移同源），避免注入实例
        // 上下文的嵌入式 client 忘传 env 时「enable 写宿主、inventory/reconcile 读实例」的 split-brain；未注入 →
        // None → ambient（CLI 不变）。显式传入 `options.env` 仍优先（override）。
        let env = options.env.or_else(|| self.config_env());
        // scope 缺省 → 按安装记录消解（非恒定 user）；resolved 为本地 String，effective 借其，二者同域存活。
        let resolved_scope = if options.scope.is_none() {
            self.resolve_plugin_install_scope(plugin_id, &home, env)
        } else {
            None
        };
        let effective = EnableOptions {
            scope: options.scope.or(resolved_scope.as_deref()),
            project_path: options.project_path,
            timeout: options.timeout,
            env,
        };
        // #286 复审 🔴1/🟡3/🟡4：MUST 在取 `skill_registry` 写锁**之前**备齐运行期权威（同 disable/uninstall）：
        // ① 「非用户声明」全集——写后失败对**本次新挂**做 §4.9.1-2 三档判定；② manager 活跃（已挂载）集
        //    ——existing-wins 唯一权威，避免声明面（disabled/待审批）被误当已挂载；③ 五层 settings 解析
        //    ——失败诊断的 pre/post 合并视图（含 flag/policy）；④ gate 锚点：调用方 project_path
        //    （写盘锚）回退本实例 config_dir。
        let non_plugin = self.non_plugin_declared_bundle_ids(&home, env);
        // 诊断 provider MUST 现算：写前取 pre-state、回滚写盘后取 post-state（不得在此缓存快照）；🟡2：env
        // 与本次 enable 的读写同源（effective env，而非 config_env）。锚点由 installer 传入
        // （`options.project_path` → 本实例 config_dir），不得固定读 config_dir。
        let resolved_settings =
            |anchor: Option<&str>| self.resolved_runtime_settings_at(env, anchor);
        let config_dir = self.config_dir();
        let gate_project_path = options.project_path.or_else(|| config_dir.to_str());
        let mounted = self.mounted_bundle_ids().await;
        let reclaim_ctx = crate::settings::installer::EnableReclaimContext {
            gate_project_path,
            resolved_settings: Some(&resolved_settings),
            mounted_bundle_ids: Some(&mounted),
            non_plugin_bundle_ids: Some(&non_plugin),
        };
        let res = {
            let mut reg = self.skill_registry.write().await;
            crate::settings::installer::enable_plugin_with_reclaim(
                plugin_id,
                &mut reg,
                &home,
                effective,
                reclaim_ctx,
                hooks,
            )
            .await
        };
        match res {
            Ok(changed) => {
                // skills 可能因孤儿复活而变（installer 无条件 re-stage），故 mark_skills_dirty 不受 changed 门控。
                self.mark_skills_dirty();
                // #115 R1（方案 A）：只在 `enabledPlugins` **内容真变**时 bump config revision + 通知 robot——
                // installer 据实际写盘结果返回 `changed`；幂等 re-enable（已启用）→ false → 不虚假 bump、不惊动
                // robot（对齐 add/remove「真变才 bump」，false-negative 安全：写了即真变）。§12 R2：config ⊥
                // capability——server 重挂的能力变化由 MCP start/stop 各自 bump capability，与此正交。
                if changed {
                    self.bump_config_revision();
                    let _ = self.emit_update_config().await;
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 实例 settings 解析的**唯一收口**（实例 `config_dir` + 实例 env + 实例 `--settings` flag +
    /// #324 effective policy：构造期注入优先，否则实例 env 解析 ambient）。
    ///
    /// 治理恢复（[`reconcile_governance`](Self::reconcile_governance)）、待批准列表
    /// （[`list_pending_bundled_approvals`](Self::list_pending_bundled_approvals)）、归属视图
    /// （[`enabled_bundled_ownership`](Self::enabled_bundled_ownership)）与 enable 回滚 provider
    /// （[`resolved_runtime_settings_at`](Self::resolved_runtime_settings_at)）的**唯一收口**；新增解析参数只改
    /// 此处，防口径漂移。`instance_config_context`（config 快照）与 `landingRoot`/`readRoots` 共用同一
    /// policy/解析配方（`resolve_settings_with_policy`），policy 来源不再分叉。
    fn resolve_instance_settings(
        &self,
        env: Option<&EnvMap>,
    ) -> crate::settings::scope::ResolvedSettings {
        let config_dir = self.config_dir();
        self.resolve_instance_settings_at(env, &config_dir)
    }

    /// 指定 project/local 解析锚的实例 settings（诊断锚点场景；不改变本实例默认 `config_dir`）。
    fn resolve_instance_settings_at(
        &self,
        env: Option<&EnvMap>,
        cwd: &std::path::Path,
    ) -> crate::settings::scope::ResolvedSettings {
        resolve_settings_with_policy(
            Some(cwd),
            env,
            self.normalized_flag_settings_path(),
            self.policy_settings_override.as_ref(),
        )
    }

    /// 指定**诊断锚点**的五层合并视图：`anchor` = 操作 scope 的 project/local 目录
    /// （`options.project_path`）；`None` 回退本实例 `config_dir`。enable 失败诊断 MUST 用操作锚点，
    /// 否则「projectPath != config_dir」时会误报/漏报 retained。
    pub(crate) fn resolved_runtime_settings_at(
        &self,
        env: Option<&EnvMap>,
        anchor: Option<&str>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let config_dir = self.config_dir();
        let cwd = anchor.map(std::path::Path::new).unwrap_or(&config_dir);
        self.resolve_instance_settings_at(env, cwd).settings
    }

    /// 运行期**已挂载**的 bundle_id 集（manager 活跃集；existing-wins 权威，#286 复审 🔴1）。
    pub(crate) async fn mounted_bundle_ids(&self) -> HashSet<BundleId> {
        self.list_mcp_servers()
            .await
            .iter()
            .map(crate::mcp_clients::bundle_id::resolve_bundle_id)
            .collect()
    }

    /// #139/§4.9.1-2 回收判据「X 非用户声明」项的数据源：**带 origin 的运行期权威配置集中 `origin != plugin`
    /// 的 bundle_id 集**（durable scopes + flag `--mcp-config` + embed 构造入参）。每次重算、零持久态（§2.5-5）。
    ///
    /// 传给 disable/uninstall/gc 的回收判据（`reclaimable_mcp_deps`）——**MUST 传全集**：退回只读 mcp.json
    /// 声明面会让经 flag/embed 挂载的用户/宿主 server 被误判「非用户声明」而连坐停摘（#153 缺口形状）。
    /// 经 [`resolve_snapshot`] 消费 [#147](Self::embed_servers) 投影的 `origin=embed`。
    pub(crate) fn non_plugin_declared_bundle_ids(
        &self,
        _home: &std::path::Path,
        env: Option<&EnvMap>,
    ) -> std::collections::HashSet<BundleId> {
        use crate::settings::mcp_config::{resolve_mcp_config, ResolveMcpConfigArgs};
        // project/local 锚点 MUST 用**实例** `config_dir`（与 `governance_snapshot` 同源）——漏传则退回进程 cwd，
        // 嵌入宿主 `with_config_dir(/proj)` 下解析不到 `/proj/.tfrobot/mcp[.local].json` 声明的用户 server，
        // 其 durable(project/local) 声明会被误判「非用户声明」而连坐停摘（#139「永不连坐」覆盖 durable scope）。
        //
        // #325 七次复审 🔴4：直接走 `resolve_mcp_config`（user/project/local/embed/flag/policy 声明面），
        // **不**经 `resolve_snapshot`——snapshot 即使 `home=None` 仍会按 env 解析 home 并 loose 读
        // known_marketplaces/installed_plugins_intent（损坏文件被改名备份）；plugin 投影信息本就过滤掉，
        // 非-plugin 声明集与 mcp 解析结果完全等价。当次 boot 的 flag/embed 声明式输入 MUST 全传（§2.5-5）。
        let config_dir = self.config_dir();
        let resolved = resolve_mcp_config(ResolveMcpConfigArgs {
            cwd: Some(&config_dir),
            env,
            flag_config_path: self.mcp_flag_config.as_deref(),
            managed_mcp_path: self.managed_mcp_path_for_resolution(),
            platform: None,
            embed_servers: &self.embed_servers,
        });
        resolved
            .servers
            .values()
            .map(|s| crate::mcp_clients::bundle_id::resolve_bundle_id(&s.config))
            .collect()
    }

    /// **声明面**：当次 boot 权威配置集里的 server 声明（durable scopes + flag + embed），供 CLI 寻址补全。
    ///
    /// #141：`list_mcp_servers_with_metadata` 的查找空间是「运行期投影 ∪ ledger」，**不含**已落盘但未挂载的
    /// 声明（如卡在审批门外的 pending server）。[`remove_server`](Self::remove_server) 读磁盘快照、本来删得掉
    /// 它们，若 CLI 候选表看不见就会误报「未找到」⇒ display 名不是合法 bundle_id 字面量者从 CLI 无路可删。
    /// 故 CLI 的候选表取二者并集（python `collect_candidates` 决策 1：查找空间 = 运行期活跃集 ∪ 声明面）。
    ///
    /// 与 [`non_plugin_declared_bundle_ids`](Self::non_plugin_declared_bundle_ids) 同源同参（同一次
    /// `resolve_snapshot`、同样必须传全 flag/embed 输入），差别只在此处返回 config、那处返回 bundle_id 集。
    #[cfg(feature = "cli")]
    pub(crate) fn declared_mcp_servers(&self) -> Vec<crate::mcp_clients::model::MCPServerConfig> {
        use crate::settings::config::snapshot::{resolve_snapshot, SnapshotArgs};
        let config_dir = self.config_dir();
        // #324 三审：与 instance_config_context / non_plugin_declared_bundle_ids / governance_snapshot
        // 同源使用实例 env / flag / effective policy / policy managed-mcp 路径，不读宿主进程环境。
        let policy = self.effective_policy_settings();
        let snap = resolve_snapshot(SnapshotArgs {
            cwd: Some(&config_dir),
            env: self.config_env(),
            home: self.skill_home_opt().as_deref(),
            flag_settings_path: self.normalized_flag_settings_path(),
            flag_mcp_config_path: self.normalized_mcp_flag_config(),
            managed_mcp_path: self.managed_mcp_path_for_resolution(),
            policy_settings: Some(policy.as_ref()),
            embed_servers: &self.embed_servers,
            ..Default::default()
        });
        snap.mcp.servers.iter().map(|s| s.config.clone()).collect()
    }

    /// 禁用单个 plugin = 整 plugin 下线（停摘 bundled server + 隐藏 skills；可经 [`Self::enable_plugin`] 复原）/ disable。
    ///
    /// **scope（#113 S6）**：同 [`enable_plugin`](Self::enable_plugin)——缺省时按安装记录消解；**仅当 `enabledPlugins`
    /// 内容真变**时 bump config revision + `emit_update_config`（#115 R1：重复 disable 不虚假 bump）。
    ///
    /// # Errors
    /// 见 [`PluginInstallError`]（id 非法 / settings 写 / `remove_server` 失败）。
    pub async fn disable_plugin(
        &self,
        plugin_id: &str,
        options: DisableOptions<'_>,
        hooks: Option<&dyn McpInstallHooks>,
    ) -> Result<(), PluginInstallError> {
        let home = self.skill_home();
        // #121：同 [`enable_plugin`](Self::enable_plugin)——`options.env` 缺省时回退**本实例** `config_env`，避免
        // 「disable 写宿主、inventory 读实例」的 split-brain；未注入 → None → ambient；显式传入仍优先。
        let env = options.env.or_else(|| self.config_env());
        let resolved_scope = if options.scope.is_none() {
            self.resolve_plugin_install_scope(plugin_id, &home, env)
        } else {
            None
        };
        let effective = DisableOptions {
            scope: options.scope.or(resolved_scope.as_deref()),
            project_path: options.project_path,
            env,
        };
        let non_plugin = self.non_plugin_declared_bundle_ids(&home, env);
        let res = {
            let mut reg = self.skill_registry.write().await;
            crate::settings::installer::disable_plugin(
                plugin_id,
                &mut reg,
                &home,
                effective,
                &non_plugin,
                hooks,
            )
            .await
        };
        match res {
            Ok(changed) => {
                // skills orphan / server 停摘幂等，projection 可能变 → mark_skills_dirty 不受 changed 门控。
                self.mark_skills_dirty();
                // #115 R1（方案 A）：只在 `enabledPlugins` **内容真变**时 bump config revision + 通知 robot——
                // installer 据实际写盘结果返回 `changed`；已禁用再禁用 → false → 不虚假 bump。§12 R2：config ⊥
                // capability——server 停摘的能力变化由 MCP stop 各自 bump capability，与此正交。
                if changed {
                    self.bump_config_revision();
                    let _ = self.emit_update_config().await;
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 卸载单个 plugin（删 plugin 独占外部 clone，共享 catalog 不删 + 注销 skills（**仅该 pid 账本记录全部
    /// 移除时**）+ 按 retained 判据停摘 bundled server + 删账本）/ uninstall。
    ///
    /// 未安装 / 无匹配 scope → `Ok(false)`（no-op）。
    ///
    /// # Errors
    /// 见 [`PluginInstallError`]（id 非法 / `remove_server` 失败 / 账本写失败）。
    pub async fn uninstall_plugin(
        &self,
        plugin_id: &str,
        options: UninstallOptions<'_>,
        hooks: Option<&dyn McpInstallHooks>,
    ) -> Result<bool, PluginInstallError> {
        let home = self.skill_home();
        // #326 七轮 🟡3：缺省 env 回退本实例 config_env，并令 detailed 与 non_plugin 同源。
        let env = options.env.or_else(|| self.config_env());
        let non_plugin = self.non_plugin_declared_bundle_ids(&home, env);
        let options = UninstallOptions { env, ..options };
        let res = {
            let mut reg = self.skill_registry.write().await;
            crate::settings::installer::uninstall_plugin_detailed(
                plugin_id,
                &mut reg,
                &home,
                options,
                &non_plugin,
                hooks,
            )
            .await
        };
        // 五次复审：Ok(true) 或 Err 但已发生部分变更（mutated：独占 clone 已删 / hook 停摘尝试 / 账本或
        // intent 写入 / SKILL 注销）都须标脏 + 广播；零变更 Err（Precondition / 首个 InstallPathRemovalFailed）
        // 不广播。
        let mutated = match &res {
            Ok(outcome) => outcome.mutated,
            Err(failure) => failure.mutated,
        };
        if mutated {
            self.mark_skills_dirty();
            self.emit_governance_config_change().await;
        }
        match res {
            Ok(outcome) => Ok(outcome.removed),
            Err(failure) => Err(failure.error),
        }
    }

    /// #275：把「同裸名 plugin 多 marketplace 已装」与「SKILL 源冲突」写入 Governance 诊断。
    ///
    /// 只读 intent + 本轮 registry 冲突记录；不迁移、不改写 `installedPlugins` / `enabledPlugins`。
    /// 同一被拒 pid 的多条 SKILL 冲突按 `(code, target)` 键聚合为一条。诊断只声明「重复对」，
    /// 不臆测哪一侧可用（被拒侧可能恰是唯一可达源），由宿主/用户自行决定 uninstall 哪一个。
    fn record_cross_marketplace_conflicts(
        &self,
        home: &Path,
        env: Option<&EnvMap>,
        conflicts: &[SkillSourceConflict],
    ) {
        // 1) installedPlugins 意图：同裸名第二个及之后的 pid → PluginNameConflict。
        // #326 七轮 🟡6：strict 读失败只跳过本段（仍须记录 SKILL 源冲突）。
        let intent = match crate::settings::store::load_installed_plugins_intent_strict(
            Some(home),
            env,
        ) {
            Ok(file) => Some(file),
            Err(e) => {
                warn!(error = %e, "governance: installed_plugins_intent.json strict read failed; skipping name-conflict diagnostics");
                None
            }
        };
        if let Some(intent) = intent {
            let mut first_by_plugin: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for pid in &intent.account.installed_plugins {
                let Some((plugin, _)) = crate::settings::schema::split_enabled_plugin_key(pid)
                else {
                    continue;
                };
                match first_by_plugin.get(plugin) {
                    Some(first) => {
                        if first == pid {
                            continue;
                        }
                        self.status.record_diagnostic(RuntimeDiagnostic::new(
                            DiagnosticCode::PluginNameConflict,
                            DiagnosticSeverity::Degraded,
                            DiagnosticSource::Governance,
                            DiagnosticOperation::CheckPluginNameUniqueness,
                            DiagnosticTarget::Plugin(pid.clone()),
                            format!(
                                "plugin name conflict: {plugin:?} is installed from multiple marketplaces \
                                 ({first} and {pid}); keep exactly one and uninstall the rest before \
                                 switching sources"
                            ),
                        ));
                    }
                    None => {
                        first_by_plugin.insert(plugin.to_string(), pid.clone());
                    }
                }
            }
        }

        self.record_skill_source_conflicts(conflicts);
    }

    /// #275：SKILL 源冲突 → 按被拒 pid 聚合的 Governance 诊断（reconcile / add / refresh 共用）。
    fn record_skill_source_conflicts(&self, conflicts: &[SkillSourceConflict]) {
        let mut by_pid: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for conflict in conflicts {
            if let Some(pid) = skill_source_conflict_pid(conflict) {
                by_pid.entry(pid).or_default().push(conflict.name.clone());
            }
        }
        for (pid, mut names) in by_pid {
            names.sort_unstable();
            names.dedup();
            let shown = names.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            let more = names.len().saturating_sub(3);
            self.status.record_diagnostic(RuntimeDiagnostic::new(
                DiagnosticCode::SkillSourceConflict,
                DiagnosticSeverity::Degraded,
                DiagnosticSource::Governance,
                DiagnosticOperation::RegisterSkill,
                DiagnosticTarget::Plugin(pid.clone()),
                format!(
                    "skill source conflict for {pid}: skill(s) {} already owned by another \
                     marketplace source (first registrant wins); resolve the conflicting source \
                     (uninstall its plugin or remove its marketplace)",
                    if more > 0 {
                        format!("{shown} (+{more} more)")
                    } else {
                        shown
                    }
                ),
            ));
        }
    }

    /// 治理状态启动恢复（从 `skill_home` 持久化 ledger 重建边界内派生态）/ governance boot recovery（#95）。
    ///
    /// 冷启动 / 进程重启后，从 `installed_plugins_intent.json`（安装意图，v0.3.0 权威）+ `known_marketplaces.json`
    /// 重挂**已装且启用**（intent ∧ `enabledPlugins==true`）的 marketplace plugin skills；给定 `hooks` 时再经
    /// [`McpInstallHooks`] 重挂其 bundled MCP server（SDK 决定
    /// 「哪些」= 已装且启用 plugin 的 bundled server，client 经 hooks 决定「如何物化」）并**启动**之达 running
    /// （#152：协议 #11「enable 原子激活 servers」）。由 [`boot_up`](Self::boot_up)（`hooks = None`）自动调用，
    /// 亦允许 client 显式调用驱动 MCP 重挂 + 启动。
    ///
    /// - **幂等**：重复调用（boot 自动 + client 显式）结果一致，不重复注册 / 重复 staging。
    /// - **enabled 门控（v0.3.0 翻转）**：仅 `enabledPlugins[pid] == true` 的已装 plugin 恢复——`absent`/`false`
    ///   均**不**激活（install 不再装即活跃；含 disable / #94 enable-rollback 落定 `false` 的半装 plugin）。install-set
    ///   取自 `installedPlugins` 意图（账本 `installed_plugins.json` 仅供 installPath 等 materialization 细节）。
    /// - **降级铁律**：marketplace 源不可达 / clone 树缺失 → WARN 降级、**不**阻断；`register_server` 失败 →
    ///   WARN、**不**阻断（best-effort 重挂）；重挂后 [`start_mcp_client`](Self::start_mcp_client) 失败（#152，
    ///   进程缺失 / 连接拒绝等）→ WARN、**不**阻断（server 留 `pending`，不阻断其余）。
    /// - **边界**（#93 Non-Goal）：只在**构造期固定的 `skill_home`** 内重建派生态，**不**改 `skill_home` /
    ///   配置根 / skill 源根。`home = skill_home()`、`env = None`（进程环境）。
    /// - **锁纪律**：阶段一持 `skill_registry` 写锁重挂 skills；**释放写锁后**再经 hooks 重挂 server，避免
    ///   「skill 写锁 → mcp_manager 锁」相反序死锁（见 [`restage_mcp_skills`](Self::restage_mcp_skills) 锁序）。
    ///
    /// ## 调用方须知 / Caller notes
    /// - **boot 仅恢复 skills 派生态**：[`boot_up`](Self::boot_up) 以 `hooks = None` 调用 → 阶段二跳过，**boot
    ///   不重挂任何 bundled MCP server**（boot 期 SDK 无 hooks 对象）。bundled MCP 恢复由 **client** 承担：要么
    ///   client 在重启时把 bundled server 物化进**自己的 MCP 配置模型**（boot 的 `manager.initialize` 自然重挂），
    ///   要么 client 重启后**显式**调 `reconcile_governance(Some(hooks))` 让 SDK 决定「哪些」、client hooks 物化
    ///   「如何」。**后者（显式 `reconcile_governance(Some(hooks))`）现会一并启动重挂的 bundled server 达 running**
    ///   （#152：协议 #11 enable 激活 servers）——client 无需再单独 `start_all`。此为 #93 point 4「client owns MCP
    ///   config」边界（boot 不擅拉进程）的直接后果，非疏漏；激活发生在 client 显式驱动的恢复路径上。
    /// - **运行期显式调用会阻塞 skill 读**：阶段一对**全部** marketplace 串行 stage 且写锁跨 stage await。常态
    ///   （clone 树已存在、`refresh = false`）仅本地 FS、无网络，开销小；但 clone 树缺失需 clone 时单源最坏
    ///   `DEFAULT_GIT_TIMEOUT`，期间 `get_skills` 等 skill 读阻塞。宜**低频 / 受控**触发（恢复语义本就一次性）。
    /// - **跨重启 enable 语义以 user scope 为准（v0.3.0）**：enabled 门控读合并 `declared`，其 project/local 层来自
    ///   **本实例 `config_dir`**（#248 v0.5.1 起；此前为进程 cwd，#98）。写在**其他目录**的 project/local scope
    ///   的 `enabledPlugins=true` 在恢复时不可见 → 该 plugin **不**激活。**跨重启可靠启用应写 user scope**；
    ///   若每次 boot 都注入同一 `--settings` flag 文件（CLI 参考接线），flag 层启用同样可靠（v0.5.1 起
    ///   boot 的内部解析已消费实例 flag）；
    ///   project/local-scoped plugin 的 enable 天然锚定实例 config_dir（含存量 v0.2.x 迁移到 project scope
    ///   的记录，属 v0.3.0 per-scope 语义，非疏漏——迁移「不熄灯」保证对 user scope 成立、对 project/local 以
    ///   实例 config_dir 为准）。
    ///
    /// ## 参数 / Params
    /// - `hooks`：`None` = skills-only（boot 默认）；`Some` = client 经 hooks 重挂 bundled MCP server。
    /// - `declared`：合并声明视图覆盖（对齐 Python `reconcile_governance(declared=...)`）。恢复阶段读
    ///   `enabledPlugins`（启用门控）**与 `extraKnownMarketplaces`（#295 §5.14 声明面换源检测）**——只传
    ///   `enabledPlugins` 的调用方不会得到换源冲突诊断（声明变更仍被忽略、不报错）。`None` → 内部解析
    ///   （本实例 `config_dir` 的 project/local + 实例 env 的 user/project/local + 实例 `--settings` flag +
    ///   实例 effective policy（注入优先，否则实例 env 解析）；#248 v0.5.1 起 flag 层不再缺席）。
    ///   **受信层覆盖（#324 三审）**：调用方 SHOULD 传 **flag-aware** 合并视图（CLI 参考接线如此）。
    ///   经 [`with_policy_settings`](Self::with_policy_settings) 注入实例 policy seam 时（含 empty /
    ///   partial），实例 **effective policy 是 policy-only 字段唯一权威**：caller `declared` 自带的
    ///   `allowedMcpServers` / `deniedMcpServers` 先被剥离（注入空 policy / partial policy 未提供时
    ///   不会让 caller 旧名单复活）；未注入 seam 时保持既有行为（caller 自带 policy-only 名单生效，
    ///   #169 兼容）。随后按层覆盖：
    ///   - `Flag` 层显式受信字段 `enabledPlugins` / `extraKnownMarketplaces` / `disabledMcpjsonServers` /
    ///     `enabledMcpjsonServers` / `enableAllProjectMcpServers` 覆盖/合并 caller `declared`（#267 / #324）；
    ///   - `Policy` 层最高优先：`allowedMcpServers` / `deniedMcpServers` 原样**整体替换** caller 名单
    ///     （空数组也清空；caller 不得扩宽白名单或撤销拒绝项）；其余字段（含 `enabledPlugins`、
    ///     `extraKnownMarketplaces`、`disabledMcpjsonServers`、`enabledMcpjsonServers`、`readRoots` 等）
    ///     按 `merge_read` 语义合并——对象递归深合并、共享数组低前拼接去重（下层 `disabledMcpjsonServers`
    ///     等禁用项不被高优先级列表/空数组丢弃）、标量/类型变化取高优先级。
    ///
    ///   flag-blind / policy-blind caller 的旧视图不能绕过受信层或安全层；其余键与其他 scope 仍以调用方为准。
    ///   当 flag/policy 无意见且无实例 scope 供给启用（`plugin_enabled_origin == None`）时，调用方
    ///   `declared=true` 仍直挂（宿主显式覆盖与 flag/embed 同属受信层；本可直接 `register_server`）。
    ///
    /// 返回 [`GovernanceRecoveryReport`]（恢复 / 跳过 / 降级明细，供观测与测试）。
    pub async fn reconcile_governance(
        &self,
        hooks: Option<&dyn McpInstallHooks>,
        declared: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> GovernanceRecoveryReport {
        self.reconcile_governance_with_mode(hooks, declared, false)
            .await
    }

    /// [`reconcile_governance`](Self::reconcile_governance) 内部模式（#326 十一轮 🟡2）：
    /// `offline_no_clone=true` 时 recovery 缺 clone 不触网/不写盘（boot preflight 失败只读恢复路径）。
    async fn reconcile_governance_with_mode(
        &self,
        hooks: Option<&dyn McpInstallHooks>,
        declared: Option<&serde_json::Map<String, serde_json::Value>>,
        offline_no_clone: bool,
    ) -> GovernanceRecoveryReport {
        let home = self.skill_home();
        // #121 A：以**本实例** User env 解析 settings / 账本，绝不混入宿主 ambient（守 boot 重启的归属一致）。
        let env = self.config_env();
        // `declared` 覆盖：CLI 参考接线传 **flag-aware** 合并视图（`--settings` scope 生效，对齐 Python
        // `reconcile_governance(declared=...)` kwarg）；`None` → 内部解析（实例 env 的 user +
        // 实例 `config_dir` 的 project/local + **实例 `--settings` flag** + 实例 effective policy（注入优先，
        // 否则实例 env 解析））。
        //
        // #165 Option B：`scope_layers`（per-scope 原始层）用于 project-origin 检测——与 `declared` **解耦**。
        // `declared==None` 时与 declared 同源解析；`declared==Some(flag-aware)` 时单独解析。二者均锚定**本实例
        // `config_dir`**（#113：override > 进程 cwd；与 governance_snapshot 等同源，且令测试 hermetic）——project scope
        // 必在此解析内，故门在所有挂载路径（含 CLI `run_governance_remount`）生效（Python #182 在 declared=Some
        // 路径 per_scope_layers=None ⇒ 门不触发，本实现显式收紧）。#248 v0.5.1：flag 层同样纳入 `scope_layers`——
        // `plugin_enabled_origin` 由 flag 供给时返回 `Flag`（受信、免批准），不再把「flag=true + project=true」
        // 误判为 project-origin 而落 PENDING（安全方向不变：project 单独供给仍走审批门）。
        // 实例 settings 解析走唯一收口（实例 config_dir/env/flag/policy，与 pending/ownership/快照同源）。
        let resolved = self.resolve_instance_settings(env);
        // #267 / #295 残余：settings 校验期整条丢弃的非法 `extraKnownMarketplaces` 声明进入恢复报告
        // （校验/丢弃语义不变；此处只做可观测）。#248 合入后本解析含实例 flag 层：**Flag 校验错误不进
        // report 字段**（CLI 启动边界已单独打印、避免重复）；WARN 仍记录全量（含 Flag），嵌入方可直接
        // `resolve_settings` 取全量校验错误。
        let all_declaration_errors =
            crate::settings::recovery::marketplace_declaration_errors(&resolved.errors);
        for error in &all_declaration_errors {
            tracing::warn!(
                scope = error.scope.as_str(),
                field = %error.field,
                reason = %error.reason,
                source_path = error.source_path.as_deref().unwrap_or(""),
                "governance: invalid marketplace declaration dropped by settings validation \
                 (ignored; existing registration unchanged)"
            );
        }
        let declaration_errors: Vec<_> = all_declaration_errors
            .into_iter()
            .filter(|error| error.scope != SettingsScope::Flag)
            .collect();
        let scope_layers: Vec<(SettingsScope, serde_json::Map<String, serde_json::Value>)> =
            resolved.scope_layers;
        let resolved_declared;
        let overlaid_declared;
        let declared: &serde_json::Map<String, serde_json::Value> = match declared {
            Some(d) => {
                // #267 审查 🟡1 / #324：flag 显式 enabledPlugins 覆盖 + policy 整层最高优先合并覆盖，
                // 防止 flag/policy-blind caller 的 `declared` 绕过受信层或安全层字段；注入 policy seam
                // 激活时 caller 过期 policy-only 名单先剥离（未注入保持 #169 caller 行为兼容）。
                overlaid_declared = overlay_instance_trusted_overrides(
                    d,
                    &scope_layers,
                    self.policy_settings_override.is_some(),
                );
                &overlaid_declared
            }
            None => {
                resolved_declared = resolved.settings;
                &resolved_declared
            }
        };

        // 阶段一：重挂 marketplace skills（持 `skill_registry` 写锁；stage 含 git await，boot 期无并发故安全）。
        // #162：代际重算——开场清上一轮 Governance 源诊断，本轮结果随后重记：上轮失败的 marketplace 本轮
        // 恢复即自然清除（运行期恢复路径，boot 与运行期统一语义）。
        self.status
            .clear_diagnostics_where(|d| d.source == DiagnosticSource::Governance);
        let (mut report, source_conflicts) = {
            let mut reg = self.skill_registry.write().await;
            // #275：上一轮 add/refresh 的冲突记录先取出，本轮 recovery 后逐条复核——仅当 kept source 仍是
            // 该 name 的 owner 且被拒 marketplace 仍 known 才保留（只丢弃可证明已不存在的记录）。
            let prior = reg.drain_source_conflicts();
            let report = crate::settings::recovery::recover_marketplace_skills_with_mode(
                &mut reg,
                &home,
                env,
                declared,
                offline_no_clone,
            )
            .await;
            let known = match crate::settings::store::load_known_marketplaces_strict(
                Some(&home),
                env,
            ) {
                Ok(file) => Some(file.account),
                Err(e) => {
                    warn!(error = %e, "governance: known_marketplaces.json strict read failed; preserving prior source-conflict diagnostics");
                    None
                }
            };
            // #326 七轮 🟡7：strict known 失败时不得用空 known 过滤 prior 后重写为空——保留 prior 并合并本轮。
            let retained = match &known {
                Some(known) => live_skill_source_conflicts(&reg, known, &prior),
                None => prior.clone(),
            };
            let mut conflicts = reg.drain_source_conflicts();
            for conflict in retained {
                if !conflicts.contains(&conflict) {
                    conflicts.push(conflict);
                }
            }
            // 回写 registry：下一轮 reconcile 的 prior drain 才能继续复核（否则二次 reconcile 静默清除）。
            reg.record_source_conflicts(conflicts.iter().cloned());
            (report, conflicts)
        };
        report.marketplace_declaration_errors = declaration_errors;

        // 阶段一·五：账本派生缓存补全（§63 账本删除无损，#104）。**已释放 skill 写锁**、无锁纯 FS/git，故置于
        // phase 1 与 phase 2 之间：意图有 enabled pid 但账本缺记录 → 从意图重物化账本 `installPath`，使随后 phase 2
        // 的 `collect_enabled_bundled_servers` 与 `list_mcp_servers_with_metadata` 归属查询得以重现。**无条件执行**
        // （不看 hooks）：boot 走 `reconcile_governance(None, None)`，须先补回账本供其后查询/重挂读到。
        crate::settings::recovery::rematerialize_missing_ledger_records(
            &home,
            env,
            declared,
            &mut report,
        )
        .await;

        // #162：治理降级进结构化诊断（Degraded 级 + Governance 源；marketplace 键 / plugin 键）。
        for mp in &report.failed_marketplaces {
            self.status.record_diagnostic(RuntimeDiagnostic::new(
                DiagnosticCode::MarketplaceSyncFailed,
                DiagnosticSeverity::Degraded,
                DiagnosticSource::Governance,
                DiagnosticOperation::MarketplaceSync,
                DiagnosticTarget::Marketplace(mp.clone()),
                format!("marketplace source failed to sync: {mp}"),
            ));
        }
        for pid in &report.failed_rematerialize {
            self.status.record_diagnostic(RuntimeDiagnostic::new(
                DiagnosticCode::LedgerRematerializeFailed,
                DiagnosticSeverity::Degraded,
                DiagnosticSource::Governance,
                DiagnosticOperation::LedgerRematerialize,
                DiagnosticTarget::Plugin(pid.clone()),
                format!("ledger rematerialize failed for enabled plugin: {pid}"),
            ));
        }
        // #326 七/八/九轮：strict 读失败走显式字段，不伪装成 marketplace/plugin 失败；同一
        // `(GovernanceStateReadFailed, Runtime)` 键会互相覆盖，故聚合全部（按 file 去重）到单条 message。
        if !report.store_read_failures.is_empty() {
            let mut seen_store_files = std::collections::HashSet::new();
            let mut details: Vec<String> = Vec::new();
            for failure in &report.store_read_failures {
                if !seen_store_files.insert(failure.file.as_str()) {
                    continue;
                }
                details.push(format!(
                    "{}: {}",
                    crate::settings::redaction::untrusted_name_for_display(&failure.file),
                    failure.reason
                ));
            }
            self.status.record_diagnostic(RuntimeDiagnostic::new(
                DiagnosticCode::GovernanceStateReadFailed,
                DiagnosticSeverity::Degraded,
                DiagnosticSource::Governance,
                DiagnosticOperation::ReadGovernanceState,
                DiagnosticTarget::Runtime,
                format!(
                    "governance state strict read failed ({}); recovery degraded (corrupt files left untouched for manual repair/retry)",
                    details.join("; ")
                ),
            ));
        }
        // #275：存量双装（同裸名多 marketplace）与 SKILL 源冲突 → 结构化诊断（Degraded / Governance）。
        self.record_cross_marketplace_conflicts(&home, env, &source_conflicts);

        // 阶段二：重挂 bundled MCP server（**已释放 skill 写锁**）。best-effort、逐个降级。
        // 严格镜像 Python `computer.py::reconcile_governance` remount 臂（PR #119 / #100 设计 Y）：
        // ① 同名冲突 → skip + WARN（additive-only，既有 / 用户配置胜，**不覆盖**）；
        // ② 每 plugin 根仅 `inject_inputs` 一次（bundled server 的 `${input:}` 经 D2 前缀回退前置，与
        //    install/enable 流一致）；注入失败 → **隔离该 server**（不 register、不阻断其余）；
        // ③ 成功后把名字并入 `existing`，使同名 bundled server（跨 plugin）后见者亦被跳过（首见胜）。
        if let Some(h) = hooks {
            // #139：去重按 **bundle_id**（身份键）——name 允许碰撞、非身份。同名不同 bundle_id 的合法 server
            // 不再互相隐身；同 bundle_id 已存在 → 既有/用户配置胜（首见胜，additive-only）。
            // #286 复审 🟡3：挂载权威 = **运行期已挂载集**（声明面 hook 的 `existing_servers` 含
            // disabled/待审批，用它跳过会复现「enabled 但零 server 投影」半态）。
            let mut existing: HashSet<BundleId> = h.mounted_servers();
            let mut injected_roots: HashSet<PathBuf> = HashSet::new();
            // #214：重挂成功的 bundled server 收齐后经**统一批量启动器**一次启动（共享 Computer 级
            // 并发控件，避免恢复路径绕过上限；best-effort 降级语义见循环后 WARN）。
            let mut pending_starts: Vec<BundleId> = Vec::new();
            for rec in
                crate::settings::recovery::collect_enabled_bundled_servers(&home, env, declared)
            {
                let name = rec.config.name().to_string();
                let bid = crate::mcp_clients::bundle_id::resolve_bundle_id(&rec.config);
                if existing.contains(&bid) {
                    warn!(server = %name, bundle_id = %bid.as_str(), plugin = %rec.plugin_id,
                        "reconcile_governance: remount skipped (bundle_id conflicts with an existing server, existing wins)");
                    continue;
                }
                // #169：安全层 Gate 1-3——所有 bundled server（不论 origin）必经（协议指南 §2.3）。
                // policy deny/allow/disabledMcpjson → 拒绝（不挂载、不入 pending）。
                if crate::settings::mcp_config::security_layer_check(bid.as_str(), declared) {
                    warn!(server = %name, bundle_id = %bid.as_str(), plugin = %rec.plugin_id,
                        "reconcile_governance: bundled server disabled by security layer (policy deny/allow/disabledMcpjson) — not mounted");
                    continue;
                }
                // #165 Option B：project-origin bundled server 回落审批门（协议 §5 item 10 条件化 / 指南 §2.2）。
                // 仅 project scope 供给的 `enabledPlugins=true` → PENDING；受信 scope（user/local/flag/policy）免批准。
                // 再过 `mcp_server_status`（F8① 签名未变，bundle_id 作 name 传入）：落 PENDING 才不挂载——
                // 用户手动加入 `enabledMcpjsonServers` → ENABLED 仍挂载；policy `deniedMcpServers` → DISABLED 亦落
                // 既有路径。兑现「作为未决 server 自然落档⑦」（非「进门后改判」，不复活 #131 档④）。
                if plugin_enabled_origin(&scope_layers, &rec.plugin_id)
                    == Some(SettingsScope::Project)
                    && mcp_server_status(bid.as_str(), declared, false)
                        == McpApprovalStatus::Pending
                {
                    info!(server = %name, bundle_id = %bid.as_str(), plugin = %rec.plugin_id,
                        "reconcile_governance: bundled server enabled by project scope — PENDING approval, not auto-mounted");
                    report.pending_bundled_servers.push(rec);
                    continue;
                }
                // 每 plugin 根注入一次 inputs；注入失败 → 隔离该 server（roots 不入集，同根后续 server 会重试）。
                if !injected_roots.contains(&rec.install_path) {
                    if let Err(e) = h.inject_inputs(&rec.install_path).await {
                        warn!(root = %rec.install_path.display(), plugin = %rec.plugin_id, error = %e,
                            "reconcile_governance: remount inject_inputs failed (non-blocking)");
                        continue;
                    }
                    injected_roots.insert(rec.install_path.clone());
                }
                match h
                    .register_server_with_input_scope(rec.config, Some(&rec.plugin_id))
                    .await
                {
                    Ok(()) => {
                        existing.insert(bid.clone());
                        report.remounted_servers.push(name.clone());
                        // #152：enabled bundled MCP 重挂后**启动**达 running（协议 #11「enable 原子激活
                        // servers」；boot 活跃集 = installed ∧ enabled）。#214：执行权收齐到**统一批量
                        // 启动器**——循环只收集，循环后一次 `start_mcp_clients_batch`（受 Computer 级
                        // 并发上限；`start_mcp_client` 幂等：已启动返 Ok、成功自带 capability bump +
                        // 广播 `update_tool_list`——恢复后 plugin tools 立即可见，无需额外接线）。
                        pending_starts.push(bid.clone());
                    }
                    Err(e) => {
                        warn!(server = %name, bundle_id = %bid.as_str(), plugin = %rec.plugin_id, error = %e,
                            "reconcile_governance: remount register_server failed (non-blocking)");
                        // #162：重挂失败进结构化诊断（Degraded + Bundle 键——start 失败由
                        // `start_mcp_client` 自身记录，此处只记 register 臂；`McpHookError` 非
                        // `ComputerError`，恢复属性走缺省 false）。
                        self.status.record_diagnostic(RuntimeDiagnostic::new(
                            DiagnosticCode::BundledRemountFailed,
                            DiagnosticSeverity::Degraded,
                            DiagnosticSource::Governance,
                            DiagnosticOperation::RemountBundledServer,
                            DiagnosticTarget::Bundle(bid.clone()),
                            format!("reconcile remount register failed: {e}"),
                        ));
                    }
                }
            }

            // #214：治理校验、input 注入与挂载**全部完成后**，经统一批量启动器启动全部待启动 bundled
            // server（共享 Computer 级并发上限；结构化 join_all，不逐项独立 spawn）。best-effort 语义
            // 不变：失败仅 WARN、不阻断其余（与 register_server 失败降级铁律一致）；失败的结构化诊断
            // 由 `start_mcp_client` 逐项记录（#162 McpStartFailed + Bundle 键）。
            if !pending_starts.is_empty() {
                let outcomes = self.start_mcp_clients_batch(&pending_starts).await;
                for (bid, outcome) in outcomes {
                    if let Err(e) = outcome {
                        warn!(bundle_id = %bid.as_str(), error = %e,
                            "reconcile_governance: remounted server failed to start (non-blocking; stays pending)");
                    }
                }
            }
        }

        // 派生注册表已变更才标脏（交去抖器 emit `server:update_skills`；boot 期 socketio 未连 → no-op）。
        if !report.restored_skills.is_empty() {
            self.mark_skills_dirty();
        }
        // #162：窄域恢复迁移——上一轮降级（`Degraded`）且本轮诊断集已无 Degraded 级条目（开场代际清除 +
        // 本轮无新失败）→ 恢复 `Started`。**仅出 Degraded**：运行期治理失败只进诊断集、绝不从
        // `Connected`/`JoinedOffice` 迁入 Degraded（运行期降级由诊断集承载，lifecycle 状态机不被打穿）。
        if self.status.state() == LifecycleState::Degraded && !self.status.has_degraded() {
            self.status.transition(LifecycleState::Started);
        }
        report
    }

    /// 单页透传指定 MCP Server 的 `resources/list`（v0.2 `client:get_resources`）/ single-page passthrough。
    ///
    /// Computer 仅作透传层：无 scheme/元数据过滤、无跨 Server 聚合，翻页由调用方经 `cursor` 控制
    /// （首页传 `None`）。
    ///
    /// # Errors
    /// - [`ComputerError::InvalidState`]：MCP Manager 未初始化。
    /// - [`ComputerError::McpServerNotFound`]：`mcp_server` 未注册（handler 映射 4014）。
    /// - [`ComputerError::McpCapabilityNotSupported`]：未声明 `resources` 能力（handler 映射 4015）。
    pub async fn get_resources(
        &self,
        mcp_server: &str,
        cursor: Option<String>,
    ) -> ComputerResult<(Vec<Resource>, Option<String>)> {
        let guard = self.current_manager().await;
        let Some(manager) = guard else {
            return Err(ComputerError::InvalidState(
                "MCP Manager is not initialized".to_string(),
            ));
        };
        manager.list_resources(mcp_server, cursor).await
    }

    // ── 通用二进制传输 / generic blob transfer（#68，blob-transfer.md §3/§5）─────
    /// blob 阈值（inline / too_large / chunk_max）/ the threshold bundle。
    #[must_use]
    pub fn blob_thresholds(&self) -> BlobThresholds {
        self.blob_thresholds
    }

    // ── #195：client:put_blob 上行 / upstream write channel ──────────────────

    /// 解析 `client:put_blob` 落盘根（§7 config-first lazy——镜像 python `computer.py::landing_root`
    /// 热启用语义：已配置进程内缓存；未配置每次重查，事后补配置可即时生效）。
    ///
    /// 优先 `with_landing_root` 注入覆盖；否则从 settings `landingRoot` 取（绝对路径；project scope
    /// 供给已被 [`TRUSTED_SCOPE_ONLY_FIELDS`](crate::settings::schema::TRUSTED_SCOPE_ONLY_FIELDS)
    /// 过滤；flag 层经 [`with_flag_settings_path`](Self::with_flag_settings_path) 同源参与，rust-sdk#248）。
    /// 未配置 → `None` → store fail-closed（`4019 forbidden`，零字节落盘）。
    pub async fn landing_root(&self) -> Option<PathBuf> {
        if let Some(override_root) = self.landing_root_override.clone() {
            return Some(override_root);
        }
        let mut slot = self.landing_root.write().await;
        if let Some(cached) = slot.as_ref() {
            return Some(cached.clone());
        }
        if let Some(root) = resolve_landing_root_settings(
            &self.config_dir(),
            self.config_env(),
            self.flag_settings_path.as_deref(),
            self.policy_settings_override.as_ref(),
        ) {
            *slot = Some(root.clone());
            return Some(root);
        }
        None
    }

    /// `client:put_blob` 上传会话表（lazy 双检锁构造；镜像 python
    /// `computer.py::blob_upload_store`：**已配置 landing root 后进程内单例**——会话状态只在 store
    /// 内存里；**未配置时不缓存**——None-root store 拒绝一切上传（4019 forbidden），重建零代价）。
    pub async fn blob_upload_store(&self) -> Arc<BlobUploadStore> {
        if let Some(store) = self.blob_upload_store.read().await.clone() {
            return store;
        }
        let _guard = self.blob_upload_lock.lock().await;
        if let Some(store) = self.blob_upload_store.read().await.clone() {
            return store;
        }
        let candidate = Arc::new(BlobUploadStore::new(
            self.landing_root().await,
            self.blob_thresholds,
        ));
        if candidate.landing_root().is_some() {
            *self.blob_upload_store.write().await = Some(candidate.clone());
        }
        candidate
    }

    /// 处理单个 `client:put_blob` 块（首块 / 后续块 / 末块统一入口，§3）。
    ///
    /// 委托 [`BlobUploadStore::handle_chunk`]；4019 flat ErrorPayload 处理失败面（语义见 upload.rs）。
    /// 整段同步 IO（`.part` 写 / `fsync` / `rename` / 孤儿 GC / `canonicalize`）经
    /// [`tokio::task::spawn_blocking`] offload 到阻塞池——socketio handler 在 async 线程上
    /// 运行，FS 尾部操作（尤其末块 `fsync`+`rename`）不应霸占 event loop 线程（审查 🟡3 超集：
    /// 全块写路径而非仅 finalize 段；锁粒度不变——闭包内同步、无 await，会话序列化保持）。
    // ErrorPayload 是协议原生 flat 错误结构；此公开入口保持与 BlobUploadStore 一致的返回类型，
    // 避免仅为 lint 装箱而改变 SDK API。与 blob/upload.rs 的模块级取舍保持一致（#210）。
    #[allow(clippy::result_large_err)]
    pub async fn put_blob_chunk(&self, req: &PutBlobReq) -> Result<PutBlobRet, ErrorPayload> {
        // blob_upload_store 恒构造一个 store（None-root 亦拒绝一切上传），此处不做 None 分支。
        let store = self.blob_upload_store().await;
        let req = req.clone();
        tokio::task::spawn_blocking(move || store.handle_chunk(&req))
            .await
            .map_err(|e| {
                // 防御性兜底：任务 panic（handle_chunk 正常路径显式 Err，无 panic；围栏亦 fail-closed）。
                error!(error = %e, "client:put_blob upload task panicked");
                crate::blob::upload::blob_write_error("io_error", "upload service aborted")
            })?
    }

    /// 铸造 `kind=toolspool` 不透明句柄并写盘 / Mint an opaque toolspool handle。
    ///
    /// `tool_call` 超内联预算二进制经此写入 `.blobspool`，返回句柄走 `_meta.a2c_blob_handle` 旁路。
    /// `len > too_large_cap` → 拒绝、**不写盘**（铸造期 DoS 防御，§3）。
    ///
    /// # Errors
    /// [`BlobMintError`]：too_large / 未 boot / 写盘失败。
    pub async fn mint_toolspool_handle(
        &self,
        payload: &[u8],
        mime: &str,
    ) -> Result<String, BlobMintError> {
        let size = payload.len() as u64;
        let cap = self.blob_thresholds.too_large_cap;
        if size > cap {
            return Err(BlobTooLargeError { size, cap }.into());
        }
        let store = self
            .toolspool_store
            .read()
            .await
            .clone()
            .ok_or(BlobMintError::NotBooted)?;
        let cid = store
            .put(payload, mime)
            .map_err(|e| BlobMintError::Store(e.to_string()))?;
        Ok(encode_toolspool_handle(&cid, mime))
    }

    /// 解码 blob 句柄 → 按 kind 路由解析 / decode → route by kind → resolve。
    ///
    /// `toolspool` → 注册表内 resolver（同步）；`skill` → async 读 registry 取根再跑沙箱（适配 BLB-02 的
    /// **同步** [`SkillRootLookup`] 到 async 锁的 registry）。
    ///
    /// # Errors
    /// 句柄非法 / 不可访问 → [`BlobHandleError`]（handler 映射 flat 4018）。
    pub async fn resolve_blob(&self, handle: &str) -> Result<ResolvedBlob, BlobHandleError> {
        let decoded = decode_blob_handle(handle)?;
        match &decoded {
            DecodedHandle::Toolspool(_) => {
                let resolvers = self.blob_resolvers.read().await;
                let resolver = resolvers.get("toolspool").ok_or_else(|| {
                    BlobHandleError::Gone(
                        "toolspool resolver not initialized (call boot_up first)".into(),
                    )
                })?;
                resolver.resolve(&decoded)
            }
            DecodedHandle::Skill(payload) => {
                let root = self
                    .skill_registry
                    .read()
                    .await
                    .resolve(&payload.name)
                    .map(|r| PathBuf::from(r.path));
                SkillBlobResolver::new(PreresolvedRoot(root)).resolve(&decoded)
            }
            // v0.5.0 protocol#65：path 句柄按**当前** readRoots / 文件系统状态重跑第 3–8 步。
            DecodedHandle::Path(payload) => self.pull_path_blob(payload).await,
        }
    }

    // ── v0.5.0 protocol#65：按路径读取 / read-by-path ─────────────────────────

    /// `client:resolve_path` 的授权读根（settings 键 `readRoots`，**默认空 = 不可读**）。
    ///
    /// 每次请求**现算**（settings 可能被另一进程改写、root 符号链接可能换指向）；空根在
    /// path core 第 2 步即 `forbidden`，不触碰目标路径。`flag_settings_path` 非 `None` 时 flag 层
    /// 一并参与合并（受信 scope，rust-sdk#248）。
    pub async fn read_roots(&self) -> Vec<ReadRoot> {
        let config_dir = self.config_dir();
        let env = self.config_env().cloned();
        let flag_settings_path = self.flag_settings_path.clone();
        let policy_settings = self.policy_settings_override.clone();
        tokio::task::spawn_blocking(move || {
            resolve_read_roots_with_policy(
                &config_dir,
                env.as_ref(),
                flag_settings_path.as_deref(),
                policy_settings.as_ref(),
            )
        })
        .await
        .unwrap_or_default()
    }

    /// 一次请求的授权快照（读根 + 固定拒绝集），供 resolve / pull 共用。
    ///
    /// 空 `readRoots` 时短路拒绝集构造（fail-closed，且不产生 SKILL Home 副作用）。flag 层
    /// （`flag_settings_path`）参与读根 / landingRoot 合并，且 flag settings 文件本身进入固定
    /// 拒绝集（rust-sdk#248，与 python `_build_protected_paths` 对齐）。
    pub async fn path_access_policy(&self) -> PathAccessPolicy {
        let config_dir = self.config_dir();
        let env = self.config_env().cloned();
        let flag_settings_path = self.flag_settings_path.clone();
        let policy_settings = self.policy_settings_override.clone();
        // 一次 settings 解析同时得读根 + landingRoot；空根直接短路，不构造拒绝集。
        let (roots, settings_landing) = {
            let config_dir = config_dir.clone();
            let env = env.clone();
            let flag_settings_path = flag_settings_path.clone();
            tokio::task::spawn_blocking(move || {
                resolve_read_roots_and_landing_root_with_policy(
                    &config_dir,
                    env.as_ref(),
                    flag_settings_path.as_deref(),
                    policy_settings.as_ref(),
                )
            })
            .await
            .unwrap_or_default()
        };
        if roots.is_empty() {
            return PathAccessPolicy {
                roots,
                protected: ProtectedPaths::default(),
            };
        }
        let skill_home = self.skill_home();
        let blob_cache_root = self
            .blob_cache_root_override
            .clone()
            .unwrap_or_else(default_blob_cache_root);
        // 与写入根对齐：override > 进程内已缓存 > 本次 settings 视图（未配置时不缓存 None，
        // 事后补配置即时生效）。
        let landing_root = if let Some(root) = self.landing_root_override.clone() {
            Some(root)
        } else if let Some(cached) = self.landing_root.read().await.clone() {
            Some(cached)
        } else {
            settings_landing
        };
        // `--mcp-config`（flag 层）可含 server 字面量 env / 凭据，必须在拒绝集内。
        let flag_mcp_config = self.mcp_flag_config.clone();
        tokio::task::spawn_blocking(move || {
            build_path_access_policy(
                roots,
                &config_dir,
                env.as_ref(),
                skill_home,
                blob_cache_root,
                landing_root,
                flag_mcp_config.as_deref(),
                flag_settings_path.as_deref(),
                native_platform(),
            )
        })
        .await
        // JoinError → 空策略（fail-closed：无根即 forbidden）。
        .unwrap_or_default()
    }

    /// 执行协议九步 resolve 管线并铸造 path 句柄（`client:resolve_path` 核心）。
    ///
    /// `sha256` 全量流式读取经 [`tokio::task::spawn_blocking`] offload，避免霸占 async 线程。
    ///
    /// # Errors
    /// [`PathResolveError`]（`reason` ∈ invalid_path / forbidden / not_found / not_a_file）→ 4020。
    pub async fn resolve_read_path(&self, path: &str) -> Result<ResolvedPath, PathResolveError> {
        let policy = self.path_access_policy().await;
        let path = path.to_string();
        tokio::task::spawn_blocking(move || {
            resolve_read_path_core(&path, &policy.roots, &policy.protected, native_platform())
        })
        .await
        .map_err(|error| {
            PathResolveError::new(
                ResolveReason::Forbidden,
                format!("resolve task failed: {error}"),
            )
        })?
    }

    /// `client:get_blob` 解析 path 句柄：按当前授权复核并从**同一打开句柄**切片。
    ///
    /// # Errors
    /// [`BlobHandleError`]（4018 `invalid_handle` / `forbidden` / `gone`）。
    pub async fn pull_path_blob(
        &self,
        payload: &PathHandlePayload,
    ) -> Result<ResolvedBlob, BlobHandleError> {
        let policy = self.path_access_policy().await;
        let payload = payload.clone();
        tokio::task::spawn_blocking(move || {
            resolve_for_pull(
                &payload,
                &policy.roots,
                &policy.protected,
                native_platform(),
            )
            .map(|pull| pull.into_resolved_blob())
        })
        .await
        .map_err(|error| BlobHandleError::Forbidden(format!("path pull task failed: {error}")))?
    }

    // ── 编排链：去抖结算 + user 源 watcher（#68，设计 §8）─────────────────────
    /// 全量重扫/重物化后的孤儿对账（限定单一源谓词）/ reconcile orphans after a full rescan。
    pub async fn reconcile_orphans(
        &self,
        present_names: HashSet<String>,
        source_pred: impl Fn(&str) -> bool,
    ) {
        let mut reg = self.skill_registry.write().await;
        reconcile_orphans_in(&mut reg, &present_names, source_pred);
    }

    /// 缓存失效：就地重扫 user 源 DropIn + 对账孤儿（SKILL Home 未就绪 → no-op）/ rescan user-source。
    pub async fn invalidate_user_skills(&self) {
        let Some(home) = self.skill_home.read().expect("skill_home poisoned").clone() else {
            return;
        };
        let mut reg = self.skill_registry.write().await;
        let discovered: HashSet<String> = stage_user_skills(&mut reg, &home).into_iter().collect();
        reconcile_orphans_in(&mut reg, &discovered, |s| s == SOURCE_USER);
    }

    /// 物化 mcp 源 `skill://` → 注册进 Registry（#308 起委托刷新引擎，旧签名保留）。
    ///
    /// `bundle_id`（server 唯一身份，**非** display 名——#127）给定则仅刷新该 server；否则全量刷新。
    /// 语义（协议 `skill.md` §5 / `conformance-tests.md` §4.4）：
    /// - **成功完成的全量列表**是该 source 移除的权威——缺席技能 `unregister`（**非**孤儿；重连不恢复）；
    /// - 枚举失败/超时（连接存活）保留既有 active refs，不标孤儿、不移除；
    /// - 孤儿仅由**确认断开**触发（stop/remove/unmount/transport down），文档化去抖窗口内完成。
    ///
    /// SKILL Home 未就绪 / 无 manager → 空列表；物化失败按技能隔离。返回本轮成功注册/更新的 name。
    /// 需要结构化结果（成功空集合 / 部分失败 / 整体失败 / Superseded）请用
    /// [`refresh_mcp_skills`](Self::refresh_mcp_skills) / [`refresh_mcp_skills_for`](Self::refresh_mcp_skills_for)。
    ///
    /// **持锁语义**：枚举/物化期间不持 lifecycle gate、不持 `mcp_manager` 读锁；仅 finalize 与对账短持
    /// `skill_registry` 写锁（写锁不跨 MCP RPC / 归档网络 await）。per-bundle generation 在写锁内同步校验，
    /// 旧代结果不回写。
    pub async fn restage_mcp_skills(&self, bundle_id: Option<&str>) -> Vec<String> {
        // #308：旧签名保留（tfrobot-client 直接调用）；委托刷新引擎并返回注册/更新名。
        // 语义已按协议 §5 修正：成功完成的全量列表 = 移除权威；枚举失败保留既有 refs（不再误标孤儿）。
        self.skill_refresher
            .refresh(bundle_id)
            .await
            .skills_registered
    }

    /// #308：全量刷新 MCP 源 SKILL，等待完成并返回结构化结果（成功空集合 / 完整成功 / 部分失败 /
    /// 整体失败 / Superseded 可区分，失败按 bundle 定位）。
    pub async fn refresh_mcp_skills(&self) -> McpSkillRefreshReport {
        // 诊断由刷新引擎统一落 RuntimeStatus（惰性/后台/reactor 路径同源），此处只返回报告。
        self.skill_refresher.refresh(None).await
    }

    /// #308：定向刷新单个 server 的 MCP 源 SKILL（等待完成，结构化结果同上）。
    ///
    /// #318：三种寻址结果可机器区分——
    /// - 已启动且枚举成功/失败：`Success` / `SuccessEmpty` / `PartialSuccess` / `AllServersFailed`；
    /// - **已知**（已配置/已声明）但未启动：`SuccessEmpty` +
    ///   [`McpSkillServerOutcome::Inactive`](crate::skills::McpSkillServerOutcome::Inactive)；
    /// - **未知** bundle_id（语法合法但不存在，典型为拼写错误）：`Unavailable` +
    ///   [`UnknownBundle`](crate::skills::McpSkillServerOutcome::UnknownBundle)，不标孤儿、不枚举。
    ///
    /// 语法非法的 id 也返回 `Unavailable`（无 per-server 明细）。
    pub async fn refresh_mcp_skills_for(&self, bundle_id: &str) -> McpSkillRefreshReport {
        self.skill_refresher.refresh(Some(bundle_id)).await
    }

    /// #308：`client:get_skills` 的惰性首装兜底——对「已连接但尚未枚举」的 source 触发枚举并在
    /// [`MCP_SKILL_DISCOVERY_TIMEOUT`] 内等待；超时返回当前活跃集合，后台完成后经 `server:update_skills`
    /// 补齐（协议 skill.md §7/§8.4）。不启动已配置未连接的 server。
    ///
    /// #318：同一 source 的并发惰性枚举合并为单个 in-flight 刷新（协议 §5 SHOULD）；物化失败的
    /// source 以指数退避（1s→60s 封顶）限制惰性重试频率——显式刷新、资源变更通知与重连不受退避限制。
    pub async fn get_skills_with_lazy_discovery(&self) -> Vec<A2CSkillRef> {
        // #318：`ensure_lazy_discovered` 空集即早退，外层不再重复扫描（热路径只取一次状态）。
        let _ = self
            .skill_refresher
            .ensure_lazy_discovered(MCP_SKILL_DISCOVERY_TIMEOUT)
            .await;
        self.get_skills().await
    }

    /// #318（测试接缝）：当前 in-flight 的惰性 SKILL 刷新数（per-source single-flight 断言用）。
    #[doc(hidden)]
    pub fn mcp_skill_inflight_refresh_count(&self) -> usize {
        self.skill_refresher.inflight_count()
    }

    /// #318（测试接缝）：in-flight 惰性刷新的等待方数量（消除测试固定 sleep）。
    #[doc(hidden)]
    pub fn mcp_skill_inflight_waiter_count(&self) -> usize {
        self.skill_refresher.inflight_waiter_count()
    }

    /// #318（测试接缝）：物化退避状态探针 `(attempts, 本次退避时长, 剩余退避时间)`。
    #[doc(hidden)]
    pub fn mcp_skill_materialization_retry_probe(
        &self,
        bundle_id: &str,
    ) -> Option<(u32, std::time::Duration, std::time::Duration)> {
        self.skill_refresher.materialization_retry_probe(bundle_id)
    }

    /// #318（测试接缝）：直接播种一条 mcp 源 ref（不经过物化；用于孤儿/寻址断言）。
    #[doc(hidden)]
    pub async fn mcp_skill_test_seed_ref(&self, name: &str, source: &str, uri: &str, path: &str) {
        let mut registry = self.skill_registry.write().await;
        let _ = registry.register(A2CSkillRef {
            name: name.to_string(),
            source: source.to_string(),
            uri: Some(uri.to_string()),
            path: path.to_string(),
            description: "seeded".to_string(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: None,
            skill_metadata: None,
        });
    }

    /// #308：连接建立/重连后的 eager 首装（有界等待，超时不阻塞回执；后台继续）。
    async fn refresh_mcp_skills_after_connect(&self, id: &BundleId) {
        self.skill_refresher.bump_generation(id.as_str());
        self.skill_refresher.clear_enumerated(id.as_str());
        match self
            .skill_refresher
            .refresh_wait(Some(id.as_str()), MCP_SKILL_DISCOVERY_TIMEOUT)
            .await
        {
            // 引擎已在 refresh 内部记录诊断；成功/部分失败均无需再处理。
            Some(_) => {}
            None => {
                // #318：技能刷新族两码互斥——eager 兜底记枚举码前先清物化码。
                self.status.clear_diagnostics_where(|d| {
                    d.target == DiagnosticTarget::Bundle(id.clone())
                        && d.code == DiagnosticCode::McpSkillMaterializationFailed
                });
                self.status.record_diagnostic(
                    RuntimeDiagnostic::new(
                        DiagnosticCode::McpSkillRefreshFailed,
                        DiagnosticSeverity::Degraded,
                        DiagnosticSource::Mcp,
                        DiagnosticOperation::RefreshMcpSkills,
                        DiagnosticTarget::Bundle(id.clone()),
                        "MCP SKILL discovery did not complete within the documented budget; \
                         continuing in the background"
                            .to_string(),
                    )
                    .with_recovery(true, true),
                );
            }
        }
    }

    /// #308：确认不可用（stop / remove / unmount / OAuth retire）→ 文档化窗口内标孤儿（文件保留）。
    fn mark_mcp_skills_orphaned_after_disconnect(&self, id: &BundleId) {
        self.skill_refresher.bump_generation(id.as_str());
        self.skill_refresher.clear_enumerated(id.as_str());
        self.skill_refresher.schedule_orphan(id.clone());
    }

    /// 直接处理一条 MCP 运行期变化通知（#106）：刷新工具映射 / desktop 集合去抖 / MCP 源 skill 重挂，并触发
    /// 对应 `server:update_*` emit。供**测试直调**与**消费者任务**共用（消费者持 `McpChangeReactor`，
    /// 此方法即时构建等价 reactor）。无 socketio / 未入房间 → emit 均为 no-op。
    pub async fn handle_mcp_notification(&self, notif: McpServerNotification) {
        self.mcp_change_reactor().handle(notif).await;
    }

    /// #308：处理一条 Computer↔MCP 传输层连接状态确认变化（内部消费者与测试共用）。
    #[doc(hidden)]
    pub async fn handle_connection_state_change(&self, bundle_id: &str, connected: bool) {
        self.mcp_change_reactor()
            .on_connection_state_changed(bundle_id, connected)
            .await;
    }

    /// 从 `self` 的共享状态构建一个 [`McpChangeReactor`]（manager 取 `Weak` 以断开 sender 自持环）。
    fn mcp_change_reactor(&self) -> McpChangeReactor {
        McpChangeReactor {
            manager: Arc::downgrade(&self.mcp_manager),
            status: Arc::clone(&self.status),
            socketio_client: Arc::clone(&self.socketio_client),
            skill_refresher: Arc::clone(&self.skill_refresher),
            desktop_window_uris: Arc::clone(&self.desktop_window_uris),
        }
    }

    /// 停止 MCP 变化通知消费者任务（由 [`shutdown`](Self::shutdown) 调用；`disconnect_socketio` **不**调用——
    /// 断开 socket 后重连仍应继续检测 MCP 变化，故消费者只在整机关停时停）/ stop the consumer (called by shutdown)。
    pub async fn stop_mcp_notify_consumer(&self) {
        if let Some(handle) = self.mcp_notify_task.lock().await.take() {
            handle.abort();
            debug!("MCP change-notification consumer aborted");
        }
    }

    /// 去抖器结算末端：推送 `server:update_skills`（无 client / 未入房间 → no-op）/ emit now。
    pub async fn emit_update_skills_now(&self) {
        let guard = self.socketio_client.read().await;
        if let Some(client) = guard.as_ref() {
            if let Err(e) = client.emit_update_skills().await {
                debug!(error = %e, "emit_update_skills failed, skipped");
            }
        }
    }

    /// 给 SKILL 文件 watcher 打内部写标记（避免自写触发重载循环）/ mark an internal write。
    pub async fn mark_skill_internal_write(&self, path: impl AsRef<std::path::Path>) {
        let guard = self.skill_watcher.lock().await;
        if let Some(watcher) = guard.as_ref() {
            watcher.mark_internal_write(path);
        }
    }

    /// 启动 user 源 DropIn 文件 watcher（监控 `<home>/user/`）/ start watcher。
    ///
    /// #98：`Computer` 不再持有 workspace，故仅监控 home 级全局 DropIn 根 `<home>/user/`；workdir 范围
    /// SKILL 改由 MCP 服务经 `mcp` 源 + `skill://` 承载（`ResourceListChanged` 自动重挂）。
    ///
    /// watcher 回调在 notify/Poll 观察者的**独立 OS 线程**触发——该线程**无 Tokio 运行时上下文**。
    /// 去抖器契约（见 [`skills::debouncer`](crate::skills) 线程模型）要求跨线程触发**先 marshal 回运行时**
    /// 再 `mark_dirty`（其内部 `tokio::spawn` 须有运行时上下文）；否则在观察者线程上 panic → 毒化去抖器
    /// 状态锁 + 静默断 SKILL 热重载。故经 `Handle::spawn` 把 `mark_dirty` 调度回运行时。已有 watcher → 先停。
    async fn start_skill_watcher(&self) {
        let Some(home) = self.skill_home.read().expect("skill_home poisoned").clone() else {
            return;
        };
        let debouncer = Arc::clone(&self.skill_debouncer);
        // `start_skill_watcher` 是 async → 必在 Tokio 运行时内，`Handle::current()` 恒有效。
        let rt = tokio::runtime::Handle::current();
        let on_change: OnChange = Arc::new(move || {
            let debouncer = Arc::clone(&debouncer);
            // marshal：从观察者线程把 mark_dirty 调度回运行时线程执行（fire-and-forget）。
            rt.spawn(async move { debouncer.mark_dirty() });
        });
        let mut watcher = SkillFileWatcher::builder(on_change)
            .use_polling(self.skill_watch_polling)
            .build();
        let roots: Vec<PathBuf> = vec![user_dropin_root(&home)];
        if let Err(e) = watcher.watch(roots) {
            warn!(error = %e, "SKILL file watcher start failed, skipped");
            return;
        }
        let mut guard = self.skill_watcher.lock().await;
        if let Some(old) = guard.as_mut() {
            old.stop();
        }
        *guard = Some(watcher);
    }

    /// 设置确认回调函数 / Set confirmation callback function
    pub fn with_confirm_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str, &str, &str, &serde_json::Value) -> bool + Send + Sync + 'static,
    {
        self.confirm_callback = Some(Arc::new(callback));
        self
    }

    /// 注入 D1 运行期 input resolver（#112 S5）/ Inject the client input resolver。
    ///
    /// server-start 渲染 `${input:<id>}` 时，非密钥 input 优先经此向 client 取值；缺省不注入则回退
    /// env / session / 定义默认值，仍缺 → 结构化 [`ComputerError::InputResolution`]。SDK 不落盘明文值。
    #[must_use]
    pub fn with_input_resolver(mut self, resolver: Arc<dyn InputValueResolver>) -> Self {
        self.input_resolver = Some(resolver);
        self
    }

    /// 注入 D1 运行期 secret resolver（#112 S5）/ Inject the client secret resolver。
    ///
    /// 仅 `password:true` input 走此（如 [`KeyringSecretResolver`](crate::inputs::KeyringSecretResolver)）；SDK 不落盘
    /// secret 明文。缺省不注入则该 secret 走 env / session / 默认值，仍缺 → 结构化 [`ComputerError::InputResolution`]。
    #[must_use]
    pub fn with_secret_resolver(mut self, resolver: Arc<dyn SecretValueResolver>) -> Self {
        self.secret_resolver = Some(resolver);
        self
    }

    /// 获取计算机名称 / Get computer name
    pub fn name(&self) -> &str {
        &self.name
    }

    /// CLI naming requires exclusive ownership. Check before leaving the old office.
    #[cfg(feature = "cli")]
    pub(crate) fn ensure_exclusive_name(&mut self) -> ComputerResult<()> {
        Arc::get_mut(&mut self.name).ok_or_else(|| {
            ComputerError::InvalidState(
                "Cannot rename while another Computer handle exists; release its clones first"
                    .to_string(),
            )
        })?;
        Ok(())
    }

    /// CLI-only identity replacement, after disconnect and with no public clones.
    #[cfg(feature = "cli")]
    pub(crate) async fn set_name(&mut self, name: impl Into<String>) -> ComputerResult<()> {
        self.ensure_exclusive_name()?;
        let _gate = self.socketio_lifecycle_gate.lock().await;
        if self.socketio_client.read().await.is_some() {
            return Err(ComputerError::InvalidState(
                "Disconnect Socket.IO before changing the computer name".to_string(),
            ));
        }
        self.name = Arc::new(name.into());
        Ok(())
    }

    /// 获取 Socket.IO 客户端引用 / Get Socket.IO client reference
    /// 返回 Arc 包装的客户端，确保其生命周期
    /// Returns Arc-wrapped client, ensuring its lifetime
    pub fn get_socketio_client(&self) -> Arc<RwLock<Option<Arc<SmcpComputerClient>>>> {
        self.socketio_client.clone()
    }

    /// 当前是否装有 Socket.IO 连接 / Whether a Socket.IO client is installed.
    ///
    /// 即 `status` 命令与 [`Self::join_office`] 的「未连接」分支所依据的口径（连接槽内置否）；
    /// CLI `socket join` / `socket join` 改名路径的前置判据复用本方法。
    pub async fn has_socketio_client(&self) -> bool {
        self.socketio_client.read().await.is_some()
    }

    /// #178：解析当前 MCP 管理器——读锁内仅克隆 `MCPServerManager`（全 Arc 字段，克隆廉价），
    /// 守卫在语句结束即释放。所有 rmcp 调用一律在无锁的克隆上进行；锁只保护槽位替换，
    /// 不保护在途调用。由此消除「挂起 MCP 调用持读锁 → 唯一写者（shutdown/mount）永久排队」
    /// 的冻结链。
    async fn current_manager(&self) -> Option<MCPServerManager> {
        self.mcp_manager.read().await.as_ref().cloned()
    }

    /// 启动Computer / Boot up the computer
    ///
    /// # Errors
    /// Raw declaration validation/manager initialization failures. Input values and commands are not
    /// resolved during boot; their structured errors surface from the next actual start/restart.
    pub async fn boot_up(&self) -> ComputerResult<()> {
        info!("Starting Computer: {}", self.name);
        let _boot_shutdown = self.mcp_boot_shutdown.lock().await;
        if self.lifecycle_state() == LifecycleState::Shutdown {
            return Err(ComputerError::InvalidState(
                "Computer shutdown is terminal; construct a new Computer to boot again".to_string(),
            ));
        }
        if self.mcp_manager.read().await.is_some() {
            if self
                .mcp_operations_open
                .load(std::sync::atomic::Ordering::Acquire)
            {
                // Repeated boot of an already-running Computer is an idempotent no-op. Replacing
                // the live Manager would orphan active processes and background transports.
                return Ok(());
            }
            return Err(ComputerError::InvalidState(
                "MCP Manager already exists but process lifecycle is not running".to_string(),
            ));
        }
        // #140：注册期 env 名坍缩 fail-fast——两 input id 经 ENV_SEGMENT 归一同一完整 env 名（如 `a-b`/`a_b`）
        // 会静默串味（后写的赢，含 `password:true` 密钥）。live 解析只用裸 id ⇒ 检 `self.inputs` 键集即全部活跃
        // env 名（对齐 python `raise_on_env_name_collisions`，接线 server/tool 段时须扩形）。
        {
            let inputs = self.inputs.read().await;
            for input in inputs.values() {
                input
                    .validate()
                    .map_err(ComputerError::InvalidConfiguration)?;
            }
            // 迭代 `values().id()`（value 的权威 id）而非 map key——live resolve 亦用 `input.id()`，二者对齐；
            // 畸形调用方令 key ≠ value.id() 时不致检查落到错误 keyspace。
            smcp::utils::env_segment::raise_on_env_name_collisions(inputs.values().map(|v| v.id()))
                .map_err(|e| ComputerError::InvalidConfiguration(e.to_string()))?;
        }
        let lifecycle_gate = self.mcp_lifecycle_gate.write().await;
        self.mcp_operations_open
            .store(false, std::sync::atomic::Ordering::Release);
        // #114 S7：进入 Starting（加载 config / 解析本地状态 / 启动 MCP 资源，契约 §3）。
        // #162：boot 代际开启——清上一轮 Boot 源残留诊断（重启语义，等价升级自 `set_last_error(None)`）。
        self.status.transition(LifecycleState::Starting);
        self.status
            .clear_diagnostics_where(|d| d.source == DiagnosticSource::Boot);

        // 创建MCP服务器管理器 / Create MCP server manager（#152：经 new_manager 应用 client factory override 接缝）
        let manager = self.new_manager().await;

        // #106：建 MCP 运行期变化通知 channel，并在**客户端启动前**把 sender 注入 manager（start_client 据此
        // 为每个新客户端携带 ClientNotifyCtx）。stdio/sse/http 三传输的服务器主动通知经此 channel 汇聚。
        let (change_tx, change_rx) = mpsc::unbounded_channel::<McpServerNotification>();
        manager.set_change_sender(change_tx).await;
        // #308：连接状态确认变化走独立内部通道（不扩展公共 McpChangeKind）。
        let (connection_tx, connection_rx) = mpsc::unbounded_channel::<(BundleId, bool)>();
        manager.set_connection_sender(connection_tx).await;

        // Raw configs remain Computer-owned. Manager receives only declaration metadata until an
        // actual start/restart supplies a freshly rendered process config.
        let servers = self.mcp_servers.read().await;
        let raw_servers: Vec<MCPServerConfig> =
            servers.values().map(|entry| entry.config.clone()).collect();
        drop(servers);

        // 初始化管理器 / Initialize manager
        // #114 S7：boot 的硬失败点之一（另一为上方 #144 render 阶段的 InputResolution）。失败 → 落 `Error` 状态 +
        // 结构化诊断（#162：Error 级 + Boot 源；不含 secret，仅错误类别码），使观测面反映「boot 失败」而非卡在
        // `Starting`（契约 §3 `error` 语义）。诊断用 `error_code` + 简述，避免透传可能含渲染细节的 Display 全文。
        if let Err(e) = manager.initialize(Vec::new()).await {
            self.status.record_diagnostic(RuntimeDiagnostic::new(
                DiagnosticCode::BootManagerInitFailed,
                DiagnosticSeverity::Error,
                DiagnosticSource::Boot,
                DiagnosticOperation::InitializeManager,
                DiagnosticTarget::Runtime,
                format!(
                    "boot failed to initialize MCP manager (code {})",
                    e.error_code()
                ),
            ));
            self.status.transition(LifecycleState::Error);
            return Err(e);
        }
        for raw in raw_servers {
            if let Err(e) = manager.register_raw_server(raw).await {
                self.status.record_diagnostic(RuntimeDiagnostic::new(
                    DiagnosticCode::BootDeclarationRejected,
                    DiagnosticSeverity::Error,
                    DiagnosticSource::Boot,
                    DiagnosticOperation::RegisterDeclaration,
                    DiagnosticTarget::Runtime,
                    format!(
                        "boot failed to register MCP declaration (code {})",
                        e.error_code()
                    ),
                ));
                self.status.transition(LifecycleState::Error);
                return Err(e);
            }
        }

        // 设置管理器到实例 / Set manager to instance
        *self.mcp_manager.write().await = Some(manager);

        // 健康监控不在此默认启动：`start_health_monitor` 是公开的选择性 API；boot 默认启用属于
        // 生产行为切换（慢 health_check 的下游 server 会被 30s 周期误判收割且不自愈，见 #186
        // 复审裁决），如需默认启用须另行显式推进并通知下游。

        drop(lifecycle_gate);

        // #106：起 MCP 变化通知单消费者任务。reactor 持 Weak manager（断 sender 自持环——sender 存于 manager，
        // 若强持 manager 则 rx 永不关闭）+ 强持 socketio/skill/desktop 缓存；逐条 recv → 反应（刷新工具映射 /
        // desktop 集合去抖 / skill 重挂 → 对应 emit）。
        //
        // **停止契约**：`shutdown()` 显式 abort 本任务（`stop_mcp_notify_consumer`），是**确定性**的停止路径。
        // rx 关闭需所有 sender 克隆 drop：stdio/http 客户端的 sender 随 rmcp `RunningService`（客户端 drop）一并
        // 释放——但 #267 S4 起 `disconnect` 的有界关闭超时后，RunningService 会分离其服务任务，sender 可再多活
        // 至 rmcp 自身的 drain(≤2s)+会话清理(≤5s)；**SSE 客户端的常驻流任务是 detached spawn、持 sender 克隆**，
        // 仅在其 SSE 连接结束或 `disconnect` 时才释放。故「drop 而不 shutdown」时本任务可能滞留到 SSE 流结束
        //（或上述分离清理结束）——推荐经 `shutdown()` 收尾。
        {
            let reactor = self.mcp_change_reactor();
            let mut change_rx = change_rx;
            let mut connection_rx = connection_rx;
            let handle = tokio::spawn(async move {
                let mut change_open = true;
                let mut connection_open = true;
                while change_open || connection_open {
                    tokio::select! {
                        maybe = change_rx.recv(), if change_open => match maybe {
                            Some(notif) => reactor.handle(notif).await,
                            None => change_open = false,
                        },
                        maybe = connection_rx.recv(), if connection_open => match maybe {
                            Some((bundle_id, connected)) => {
                                reactor
                                    .on_connection_state_changed(bundle_id.as_str(), connected)
                                    .await;
                            }
                            None => connection_open = false,
                        },
                    }
                }
                debug!("MCP change-notification consumer exited");
            });
            *self.mcp_notify_task.lock().await = Some(handle);
        }

        // ── INT-01 #68：SKILL / blob 子系统装配 / SKILL & blob subsystem wiring ──
        // blob：建内容寻址暂存 + 装配 resolver 表（toolspool 完整；skill 由 resolve_blob async 处理）。
        // **失败隔离**（对标 Python computer.py「SKILL boot init failed (non-blocking)」+ skill.md §1.5）：
        // 建目录/canonicalize 失败 → 记 ERROR、blob 本会话禁用（mint→NotBooted、resolve_blob toolspool→Gone），
        // **不**阻断 Computer 启动（与同 block `start_skill_watcher` 的 warn!+skip 隔离自洽）。
        let cache_root = self
            .blob_cache_root_override
            .clone()
            .unwrap_or_else(default_blob_cache_root);
        match ToolspoolBlobStore::new(&cache_root) {
            Ok(store) => {
                let store = Arc::new(store);
                self.blob_resolvers.write().await.insert(
                    "toolspool".to_string(),
                    Arc::new(ToolspoolBlobResolver::new(Arc::clone(&store)))
                        as Arc<dyn BlobResolver>,
                );
                *self.toolspool_store.write().await = Some(store);
            }
            Err(e) => {
                error!(error = %e, cache_root = %cache_root.display(),
                    "toolspool blob store init failed (non-blocking); blob disabled this session");
                // #162：非阻断失败进结构化诊断（Degraded：本会话 blob 禁用 = 部分能力受限）。
                self.status.record_diagnostic(RuntimeDiagnostic::new(
                    DiagnosticCode::BlobStoreInitFailed,
                    DiagnosticSeverity::Degraded,
                    DiagnosticSource::Boot,
                    DiagnosticOperation::InitBlobStore,
                    DiagnosticTarget::Runtime,
                    format!("toolspool blob store init failed; blob disabled this session: {e}"),
                ));
            }
        }

        // SKILL：解析 Home + **治理启动恢复**（#95：从 ledger 重挂已装/启用 marketplace plugin skills，
        // boot 不带 hooks → 仅恢复 skills 派生态；bundled MCP 重挂由 client 显式 reconcile_governance(hooks)
        // 或其自身 MCP 配置物化承担，对齐 #93 client-owns-MCP-config 边界）+ 物化 mcp 源（_restage_mcp_skills，
        // boot 时多为空——server 后续接入）+ 初次全量发现 user 源（= invalidate_user_skills）+ 启 watcher。
        // 各自失败隔离。对标 Python boot_up SKILL 子系统初始化。
        self.ensure_skill_home();
        // v0.3.0 一次性迁移（reconcile 之前）：把存量 v0.2.x「装即活跃」账本迁到 installedPlugins 意图 +
        // enabledPlugins=true，避免升级后「absent = 未启用」使既有 plugin 熄灯。幂等靠意图文件存在性；失败仅 WARN
        // （降级：迁移失败不阻断 boot，下次 boot 重试）。#121：settings 写目标经 **本实例** `config_env` 解析
        // （与紧随其后的 `reconcile_governance` 读**同源**）——注入实例上下文时，enabledPlugins 迁移写**本实例**
        // User settings，**绝不**误写宿主 `~/.config/.../settings.json`（守 #121 不变量：未注入 → None → ambient）。
        // #326 九轮 🔴1/🟡4：迁移前先 strict preflight 三治理文件——corrupt known/intent/ledger 不得在
        // 迁移阶段先落空 intent / 写 enabledPlugins；失败零写入并记录独立 GovernanceStateReadFailed 诊断。
        let preflight_error = crate::settings::store::preflight_governance_stores_strict(
            Some(&self.skill_home()),
            self.config_env(),
        )
        .err();
        let preflight_failed = preflight_error.is_some();
        let mut boot_migration_store_error = None;
        let migration_ok = if let Some(e) = preflight_error {
            warn!(
                error = %e,
                "governance boot: strict governance-state preflight failed; skipping migration (files untouched)"
            );
            boot_migration_store_error = Some(e);
            false
        } else {
            match crate::settings::installer::migrate_ledger_to_intent_once(
                &self.skill_home(),
                self.config_env(),
            ) {
                Ok(_) => true,
                Err(e) => {
                    warn!(error = %e, "governance boot: v0.3.0 ledger→intent migration failed (non-blocking)");
                    false
                }
            }
        };
        let intent_exists = crate::settings::store::installed_plugins_intent_path(
            Some(&self.skill_home()),
            self.config_env(),
        )
        .exists();
        let recovery = if migration_ok {
            // #139：丢弃旧格式 `bundledMcpServers`（display-name 数组）——每条发 WARN、不做 name→id 映射；依赖集
            // 由紧随其后的 `reconcile_governance` 从 installedPlugins 意图重建。非幂等风险：无（无旧键 → 0 且不写盘）。
            let discarded = crate::settings::installer::discard_legacy_bundled_mcp_servers(
                &self.skill_home(),
                self.config_env(),
            );
            if discarded > 0 {
                info!(
                    records = discarded,
                    "governance boot: discarded legacy 'bundledMcpServers' ledger fields (#139); rebuilding from intent"
                );
            }
            self.reconcile_governance_with_mode(None, None, false).await
        } else if preflight_failed && intent_exists {
            // #326 十轮/十一轮 🟡3/🟡2：preflight 失败只阻断迁移/legacy cleanup 自身写入；intent 已存在时仍运行
            // fail-closed 只读 recovery/reconcile（如 valid intent + corrupt ledger 仍可恢复既有 clone skills，
            // 同时 report.store_read_failures 产出 GovernanceStateReadFailed 诊断；损坏文件零写）。缺 clone
            // 时 offline_no_clone 直接记 failed_marketplace，绝不触网 clone/新建目录/写盘。
            warn!(
                "governance boot: strict preflight failed; skipping legacy cleanup/migration writes but running fail-closed offline read-only recovery/reconcile"
            );
            self.reconcile_governance_with_mode(None, None, true).await
        } else {
            // #326 五/六轮：迁移失败（如损坏/不可写 legacy 账本）或已存在 intent 内容损坏且 preflight 失败
            // 无 intent 可恢复时不得继续 loose 读账本（legacy cleanup / recovery 会改名备份或写空 intent，
            // 永久跳过迁移）。跳过本轮治理恢复，保持盘上字节不变；记入 Governance Degraded 诊断
            //（生命周期 Degraded），下次启动重试迁移/修复。
            warn!(
                "governance boot: skipping legacy ledger cleanup and governance recovery after migration failure (non-blocking; ledger left untouched for retry)"
            );
            self.status
                .clear_diagnostics_where(|d| d.source == DiagnosticSource::Governance);
            let (code, operation, message) = if let Some(e) = &boot_migration_store_error {
                (
                    DiagnosticCode::GovernanceStateReadFailed,
                    DiagnosticOperation::ReadGovernanceState,
                    format!(
                        "governance state strict preflight failed: {}; bundled server recovery skipped (files left untouched for retry)",
                        crate::settings::redaction::sanitize_settings_reason(&e.to_string())
                    ),
                )
            } else {
                (
                    DiagnosticCode::LedgerRematerializeFailed,
                    DiagnosticOperation::LedgerRematerialize,
                    "governance migration failed; bundled server recovery skipped (files left untouched for retry)".to_string(),
                )
            };
            self.status.record_diagnostic(RuntimeDiagnostic::new(
                code,
                DiagnosticSeverity::Degraded,
                DiagnosticSource::Governance,
                operation,
                DiagnosticTarget::Runtime,
                message,
            ));
            crate::settings::recovery::GovernanceRecoveryReport::default()
        };
        if !recovery.restored_plugins.is_empty()
            || !recovery.failed_marketplaces.is_empty()
            || !recovery.marketplace_source_conflicts.is_empty()
            || !recovery.marketplace_declaration_errors.is_empty()
        {
            info!(
                restored_plugins = recovery.restored_plugins.len(),
                restored_skills = recovery.restored_skills.len(),
                failed_marketplaces = recovery.failed_marketplaces.len(),
                marketplace_source_conflicts = recovery.marketplace_source_conflicts.len(),
                marketplace_declaration_errors = recovery.marketplace_declaration_errors.len(),
                "governance boot recovery complete"
            );
        }
        // #308：boot 时回收崩溃遗留的 `.staging-*` / `.bak-*`（年龄阈值保护在途临时目录）。
        crate::skills::sweep_stale_mcp_staging_artifacts(
            &self.skill_home(),
            MCP_SKILL_STAGING_ARTIFACT_MAX_AGE,
        );
        self.restage_mcp_skills(None).await;
        self.invalidate_user_skills().await;
        self.start_skill_watcher().await;

        // #114 S7：本地 runtime 已初始化 → 能力投影首次就绪，bump capability revision（能力变化计数，§12 R2）。
        // #162：marketplace 源部分失败 → Degraded + 结构化诊断（契约 §3/§5.2「其它 sources 可继续」），否则
        // Started。降级判定 = 诊断集存在 Degraded 级条目（含 marketplace 同步 / 账本重物化 / blob 初始化失败，
        // 均由上方各接线点经 `reconcile_governance` / blob 块写入 Boot/Governance 源）——上一轮残留已在
        // boot 开场代际清除，此处无须再显式清。
        self.status.bump_capability();
        if self.status.has_degraded() {
            self.status.transition(LifecycleState::Degraded);
        } else {
            self.status.transition(LifecycleState::Started);
        }

        self.mcp_operations_open
            .store(true, std::sync::atomic::Ordering::Release);

        info!("Computer {} started successfully", self.name);
        Ok(())
    }

    /// D1（#112 S5）运行期解析单个 input：SDK 不落盘明文值/secret，缺失且无默认值 → 结构化错误（**非仅日志**）。
    ///
    /// 解析序：**client resolver**（`secret_resolver` / `input_resolver`）→ **显式内存 cache** → **env**
    /// `A2C_SMCP_<ENV_SEGMENT(id)>`（编排注入）→ **session**（自定义交互 Session 给真值 /
    /// `SilentSession` 给 default-or-empty；Command 经此执行）→ **定义默认值** →
    /// [`InputResolutionError::Missing`]。每个已存在候选都先校验；非法 PickString 必须直接返回
    /// `InvalidSelection`，不得继续 fallback。cache 仅为当前 Computer 的内存态，本路径不落盘明文。
    async fn resolve_one_input(&self, input: &MCPServerInput) -> ComputerResult<serde_json::Value> {
        input
            .validate()
            .map_err(ComputerError::InvalidConfiguration)?;

        // Command：非交互 subprocess，经 session 执行（无默认值；失败即 Err，不静默）。
        if let MCPServerInput::Command(_) = input {
            return self.session.resolve_input(input).await;
        }

        let kind = InputKind::of(input);

        // 1. client resolver（D1 权威源；keyring 亦作为一种 secret resolver 由 client opt-in 注入）。
        //    resolver 必须先于 SDK legacy cache：client-owned InputEntry / Keychain 是实际值的决策入口，旧 cache
        //    不得绕过 client 的查询、确认或取消。`Ok(None)` 才表示 client 主动不参与，允许继续既有 fallback。
        if matches!(kind, InputKind::Secret) {
            if let Some(resolver) = &self.secret_resolver {
                if let Some(secret) = resolver.resolve_secret(input).await? {
                    return Ok(serde_json::Value::String(secret));
                }
            }
        } else if let Some(resolver) = &self.input_resolver {
            if let Some(value) = resolver.resolve_input(input).await? {
                return Ok(validate_resolved_value(input, value)?);
            }
        }

        // 2. Explicit Computer cache（legacy compatibility fallback）。A present-but-stale selection is an
        //    error, never absence. No resolver, or an explicit resolver `Ok(None)`, preserves existing callers.
        if let Some(value) = self
            .input_handler
            .read()
            .await
            .get_cached_value(input.id())
            .await
        {
            return Ok(validate_resolved_value(input, input_value_to_json(value))?);
        }

        // 3. 环境变量 A2C_SMCP_<ENV_SEGMENT(id)>（编排层注入）。
        let var = env_var_name(input.id());
        if let Ok(env_val) = std::env::var(&var) {
            return Ok(validate_resolved_value(
                input,
                serde_json::Value::String(env_val),
            )?);
        }
        // #140 迁移诊断（UX-gate）：新名未命中但旧 `A2C_INPUT_<UPPER>` 仍在环境 ⇒ WARN 教改名。
        // **仅检测存在性、绝不读旧值**（F5 无双读、无过渡期，旧名恒被忽略）。
        warn_if_legacy_env_var_present(input.id(), &var);

        // 4. session（自定义交互 Session 可给真值；SilentSession 给 default-or-empty）。
        //    - Ok(空串) 仅在「有默认值」时算有意义（显式空默认），否则视作未命中继续回退——区分「无默认值缺失」与「解析到空」。
        //    - Err（自定义 Session 硬失败，如 GUI 关闭 / IPC 断）：有默认值则回退默认（后向兼容），否则**上抛真实错误**
        //      优于误导性 Missing（SilentSession 永不 Err，故仅影响自定义 Session）。
        match self.session.resolve_input(input).await {
            Ok(value) => {
                let is_empty_string =
                    matches!(&value, serde_json::Value::String(s) if s.is_empty());
                if !is_empty_string || input.default().is_some() {
                    return Ok(validate_resolved_value(input, value)?);
                }
            }
            Err(e) => {
                if input.default().is_none() {
                    return Err(e);
                }
            }
        }

        // 5. 定义默认值（后向兼容：有默认值绝不硬错）。
        if let Some(default) = input.default() {
            return Ok(validate_resolved_value(input, default)?);
        }

        // 6. 无 cache / resolver / env / session / 默认值 → 结构化缺失错误（非仅日志，绝不静默用空串）。
        Err(ComputerError::InputResolution(
            InputResolutionError::missing(input.id(), kind),
        ))
    }

    /// 渲染服务器配置 / Render server configuration
    /// 解析配置中的 ${input:xxx} 占位符，通过 Session 获取输入值
    /// Parse ${input:xxx} placeholders in config, get input values through Session
    async fn render_server_config(
        &self,
        config: &MCPServerConfig,
    ) -> ComputerResult<MCPServerConfig> {
        // 用户/未绑定 plugin 的 server：scope=None → 裸 `${input:}` 仅按全局解析（§5.11 用户 server，行为不变）。
        self.render_server_config_with_scope(config, None).await
    }

    /// [`render_server_config`] 的 plugin-scope 变体（私有；§5.11 解析序落点）。
    ///
    /// `scope = Some(P@M)` 表示当前 server 绑定 plugin P@M：裸 `${input:<id>}` 按 §5.11 顺序解析——
    /// ① 先查 plugin-scoped `<P>@<M>/<id>`；② 未命中且存在**同 kind**（value/secret）的全局 `<id>` → 回退全局；
    /// ③ 仍不可解析 → 结构化 `Missing(id = <P>@<M>/<id>)`（不透露全局侧是否命中）。显式完整引用
    /// `${input:<P>@<M>/<id>}` 直接精确命中、不回退；`scope = None`（用户/未绑定 server）裸引用仅按全局 `<id>`
    /// 精确解析（行为不变）。resolver-agnostic：规定「用哪个 id 问 resolver」，不规定 resolver 实现。
    async fn render_server_config_with_scope(
        &self,
        config: &MCPServerConfig,
        scope: Option<&PluginScope>,
    ) -> ComputerResult<MCPServerConfig> {
        // 将配置序列化为 JSON / Serialize config to JSON
        let config_json = serde_json::to_value(config)?;

        // 创建渲染器 / Create renderer
        let renderer = ConfigRender::default();

        // 获取 inputs 的引用以便在闭包中使用 / Get inputs reference for use in closure
        let inputs = self.inputs.read().await;
        let inputs_clone: std::collections::HashMap<String, MCPServerInput> = inputs.clone();
        drop(inputs); // 释放读锁 / Release read lock

        // 预解析 input 值（D1 #112 S5：client resolver → env → session → 默认值 → 结构化缺失，见
        // [`resolve_one_input`](Self::resolve_one_input)）。**只解析本 server 配置真正引用（`${input:<id>}`）的
        // input**——未被引用的 input 根本不 resolve，从而既不触发其 resolver / keyring / command 副作用，也天然容忍
        // 其缺失（不误伤本次渲染）。resolve 失败先不上抛，仅在渲染真正取用时才 surface 结构化错误。
        // Resolve only inputs actually referenced by this config: no side effects & natural tolerance for the rest.
        let referenced = collect_referenced_input_ids(&config_json);
        let mut resolved_values: std::collections::HashMap<String, serde_json::Value> =
            std::collections::HashMap::new();
        let mut deferred_errors: std::collections::HashMap<String, ComputerError> =
            std::collections::HashMap::new();
        for input_id in &referenced {
            // §5.11（a2c-smcp-protocol v0.3.1）：plugin-bound server 的裸 `${input:<id>}` 按
            // `<P>@<M>/<id>` → 全局 `<id>`（同 kind）序解析；显式 scoped 引用与用户 server（scope=None）走精确命中。
            // `prefix_input_id` 引入 `/` 作 scoped 分隔符 ⇒ 引用 id 含 `/` 即「显式完整 scoped 引用」。
            // 依赖 input id 规范不含 `/`（scoped 形态是 `/` 的唯一来源）；用户裸 id 若含 `/` 亦落此分支走精确查找，
            // 与用户 server 路径的「精确池查找」行为等价、无功能性回归。
            if input_id.contains('/') {
                // ④ 显式完整 scoped 引用：精确命中（scoped def 或裸 def），不回退全局。
                match inputs_clone.get(input_id) {
                    Some(def) => match self.resolve_one_input(def).await {
                        Ok(v) => {
                            resolved_values.insert(input_id.clone(), v);
                        }
                        Err(e) => {
                            deferred_errors.insert(input_id.clone(), e);
                        }
                    },
                    None => continue, // 池中无此精确 id → 占位符原样保留（InputNotFound，VS Code parity）
                }
                continue;
            }

            // 裸引用：scope=None（用户/未绑定 server）→ 仅全局精确命中（行为不变）。
            let Some(scope) = scope else {
                match inputs_clone.get(input_id) {
                    Some(def) => match self.resolve_one_input(def).await {
                        Ok(v) => {
                            resolved_values.insert(input_id.clone(), v);
                        }
                        Err(e) => {
                            deferred_errors.insert(input_id.clone(), e);
                        }
                    },
                    None => continue,
                }
                continue;
            };

            // 裸引用 + plugin scope → §5.11 scoped-first → global-fallback。
            let scoped_id = scope.prefixed_id(input_id);
            let scoped_def = inputs_clone.get(&scoped_id);
            let global_def = inputs_clone.get(input_id);
            // 期望 kind：优先 scoped def；scoped 缺失时用 global def 的 kind（供 client 补录 UI 分流 value/secret）。
            let scoped_kind = scoped_def
                .or(global_def)
                .map(InputKind::of)
                .unwrap_or(InputKind::Value);

            // ① scoped def 存在 → 先解析 scoped（命中即胜）。
            if let Some(sd) = scoped_def {
                match self.resolve_one_input(sd).await {
                    Ok(v) => {
                        resolved_values.insert(input_id.clone(), v);
                        continue;
                    }
                    // 仅「未解析（Missing）」触发全局回退；ResolverFailed 等硬错直接上抛（id 已是 scoped）。
                    Err(ComputerError::InputResolution(InputResolutionError::Missing {
                        ..
                    })) => {}
                    Err(e) => {
                        deferred_errors.insert(input_id.clone(), e);
                        continue;
                    }
                }
            }

            // ② 全局回退：仅当存在**同 kind** 的全局 def（跨 kind 不回退，§5.11 ③）。
            //   scoped def 不存在时无 kind 约束 → 直接试 global（若在）。
            let same_kind_global = match (scoped_def, global_def) {
                (Some(sd), Some(gd)) if InputKind::of(gd) == InputKind::of(sd) => Some(gd),
                (None, Some(gd)) => Some(gd),
                _ => None,
            };
            if let Some(gd) = same_kind_global {
                match self.resolve_one_input(gd).await {
                    Ok(v) => {
                        resolved_values.insert(input_id.clone(), v);
                        continue;
                    }
                    Err(ComputerError::InputResolution(InputResolutionError::Missing {
                        ..
                    })) => {}
                    Err(e) => {
                        // 非 Missing（ResolverFailed 等）：保留诊断类型，仅 id 改写为 scoped（plugin-bound server
                        // 错误一律 scoped、不透露 global 侧是否命中）。与 scoped_def 自身硬错（上方原样上抛）对齐。
                        let scoped_err = match e {
                            ComputerError::InputResolution(InputResolutionError::Missing {
                                kind,
                                ..
                            }) => ComputerError::InputResolution(InputResolutionError::missing(
                                &scoped_id, kind,
                            )),
                            ComputerError::InputResolution(
                                InputResolutionError::ResolverFailed { reason, .. },
                            ) => ComputerError::InputResolution(
                                InputResolutionError::resolver_failed(&scoped_id, reason),
                            ),
                            ComputerError::InputResolution(
                                InputResolutionError::InvalidSelection { value, .. },
                            ) => ComputerError::InputResolution(
                                InputResolutionError::invalid_selection(&scoped_id, value),
                            ),
                            other => other,
                        };
                        deferred_errors.insert(input_id.clone(), scoped_err);
                        continue;
                    }
                }
            }

            // ③ scoped 与全局均不可解析 → 结构化 Missing（id = 完整 scoped；不透露 global 侧是否命中，§5.11）。
            deferred_errors.insert(
                input_id.clone(),
                ComputerError::InputResolution(InputResolutionError::missing(
                    &scoped_id,
                    scoped_kind,
                )),
            );
        }

        // 渲染配置。输入解析闭包：命中 → 值；已定义但未解析 → `InputUnresolved`（向上传播）；未定义 →
        // `InputNotFound`（保留原样）。闭包内联（非具名 local）——其对 `resolved_values`/`deferred_errors` 的不可变
        // 借用随本语句 `;` 结束，故下方 match 可安全 `remove(&id)`。`render_result` 自身不带借用。
        let render_result = renderer
            .render(config_json, |input_id: String| {
                let value = resolved_values.get(&input_id).cloned();
                let is_deferred = deferred_errors.contains_key(&input_id);
                async move {
                    match value {
                        Some(v) => Ok(v),
                        None if is_deferred => Err(RenderError::InputUnresolved(input_id)),
                        None => Err(RenderError::InputNotFound(input_id)),
                    }
                }
            })
            .await;

        // 引用到「已定义但无法解析」的 input → 上抛暂存的结构化错误（非静默空串）；未定义占位符 → 已被 renderer 保留原样。
        // A referenced-but-unresolvable input surfaces its structured error instead of silently defaulting.
        let rendered_json = match render_result {
            Ok(v) => v,
            Err(RenderError::InputUnresolved(id)) => {
                return Err(deferred_errors.remove(&id).unwrap_or_else(|| {
                    ComputerError::InputResolution(InputResolutionError::missing(
                        id,
                        InputKind::Value,
                    ))
                }));
            }
            Err(e) => return Err(e.into()),
        };

        // #68：envFile 合并——把渲染后 envFile 的 `KEY=VALUE` 并入 stdio `server_parameters.env`（显式胜）。
        // envFile merge: fold envFile's KEY=VALUE into stdio env (explicit env wins).
        let rendered_json = apply_env_file(rendered_json);

        // 反序列化回配置类型 / Deserialize back to config type
        let mut rendered_config: MCPServerConfig = serde_json::from_value(rendered_json)?;

        // 协议 0.3.0 §connection-identity = **raw**（a2c-smcp-protocol#17）：bundle_id 缺省生成 MUST 用**未渲染**
        // 连接身份（`${input:*}` 占位按字面）。故从 **raw `config`**（占位仍在）派生并 stamp 到渲染后配置，使
        // manager 不从渲染后连接身份派生——否则无名 server 的引用 input/secret 轮换会漂移 bundle_id / exposed 名。
        // 具名 server 无差（bundle_id = 规范化 name，与 render 无关）；仅无名 fallback 受影响。显式 bundle_id 则保留。
        if rendered_config.bundle_id().is_none() {
            rendered_config.set_bundle_id(Some(crate::mcp_clients::bundle_id::derive_bundle_id(
                config,
            )));
        }

        Ok(rendered_config)
    }

    /// **运行期登记** MCP server raw declaration（manager declaration + 内存投影 + capability bump + emit），**不落盘** /
    /// mount an MCP server at runtime only (no persistence)。
    ///
    /// #122：这是供 **plugin / 治理 Hook**（[`McpInstallHooks`] 实现，含 **SDK 外部** client，如 tfrobot-client）
    /// 使用的 runtime-only 生命周期通道——把归属 plugin ledger 意图的 bundled server 挂进当前 Computer runtime，
    /// 而**不**写入用户 `mcp.json`。其 durability 由 ledger（`installedPlugins` / `enabledPlugins`）承载、每次 boot 由
    /// `reconcile_governance` 从意图重新派生重挂；经本方法挂载的 server **绝不能**落进 project `mcp.json`（否则形成
    /// 双事实来源：卸载后孤儿化、每次 boot remount 重写用户配置、disable 后跨重启复活并漂移为 `User` ownership）。
    ///
    /// **何时用哪条**（与 [`add_or_update_server`](Self::add_or_update_server) 的区别）：
    /// - **本方法（transient-mount）**：server 的真相在别处（plugin ledger）、只需运行期投影 → 挂进 runtime、**不落盘**、
    ///   只 bump **capability** revision。
    /// - [`add_or_update_server`](Self::add_or_update_server)（**declare-durable**）：**用户显式声明**、真相就是这份声明、
    ///   须重启存活 → **落盘**（#123：新 server 默认落非 git 共享的 local `mcp.local.json`；`add_or_update_server_in_scope`
    ///   可显式选 project/user；bump **config** revision）后再登记 raw desired state。
    ///
    /// - `#106` ABBA：manager 惰性初始化**先 read 探测、仅 None 才升写锁**（governance 路径持 `skill_registry`
    ///   写锁 → hooks → 此方法；post-boot manager 恒 `Some` 只取读锁，与 `McpChangeReactor` 的读锁相容）。
    /// - `§12 R2`：工具投影变化 → bump **capability** revision（**不** bump config——运行期物化不改持久 config）。
    ///
    /// # Preconditions
    /// 本方法**不执行** §10.6 冲突门（install/enable 流程经 [`McpInstallHooks::existing_servers`] 依赖预检属其职责）。
    /// **绕过**标准安装/启用路径**直接**驱动本方法者，须自行确保不与已声明 server 冲突——#127 起运行期投影按
    /// **`bundle_id`** 建键，故**同名不再互相覆盖**（display 名可合法碰撞），但**同 `bundle_id`** 仍会覆盖既有条目
    /// （仅内存、不落盘、重启即复原，非持久边界击穿）；同 `bundle_id` = 同一软件，manager 侧另有 no-double-open
    /// 约束。经 [`McpInstallHooks`] 标准路径挂载（installer 已做冲突门）无此顾虑。
    ///
    /// # Errors
    /// Registering the raw declaration with the runtime manager fails.
    pub async fn mount_server(&self, server: MCPServerConfig) -> ComputerResult<()> {
        // 公开入口：未绑定 plugin scope（外部直挂 / 用户路径）→ 裸 `${input:}` 仅按全局解析（§5.11 用户 server）。
        self.mount_server_with_scope(server, None).await
    }

    /// [`mount_server`] 的 plugin-scope 变体（`pub(crate)`，分叉二裁决：不进客户端可见 API）。
    ///
    /// plugin 生命周期（enable/reconcile 经 `McpInstallHooks::register_server_with_input_scope`）传入 `scope`，
    /// 使绑定该 plugin 的 server 配置里裸 `${input:<id>}` 按 §5.11 `<P>@<M>/<id>` → 全局 `<id>`（同 kind）序解析。
    pub(crate) async fn mount_server_with_scope(
        &self,
        server: MCPServerConfig,
        scope: Option<PluginScope>,
    ) -> ComputerResult<()> {
        self.mount_raw(server, scope).await
    }

    /// Raw declaration mount core: register desired state + update the in-memory projection without
    /// resolving inputs. A running client keeps its current rendered config until restart.
    async fn mount_raw(
        &self,
        raw: MCPServerConfig,
        scope: Option<PluginScope>,
    ) -> ComputerResult<()> {
        self.mount_raw_inner(raw, scope, std::future::ready(()))
            .await
    }

    async fn mount_raw_inner<F>(
        &self,
        raw: MCPServerConfig,
        scope: Option<PluginScope>,
        after_manager_register: F,
    ) -> ComputerResult<()>
    where
        F: Future<Output = ()>,
    {
        let _global_lifecycle = self.mcp_lifecycle_gate.read().await;
        self.ensure_mcp_declarations_mutable()?;
        let bundle_id = crate::mcp_clients::bundle_id::resolve_bundle_id(&raw);
        let lifecycle = self.mcp_lifecycle_lock(&bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;

        // Before boot (or after terminal shutdown), declaration operations update only raw desired
        // state. A successful boot rebuilds Manager declarations from that atomic snapshot.
        {
            let manager = self.current_manager().await;
            if let Some(manager) = manager {
                manager.register_raw_server(raw.clone()).await?;
            }
        }
        after_manager_register.await;

        // 更新本地配置映射（键 = bundle_id，值存原始引用与落盘一致）/ Update local projection, keyed by bundle_id
        self.mcp_servers.write().await.insert(
            bundle_id,
            RawMcpServerEntry {
                config: raw,
                input_scope: scope,
            },
        );

        // 工具投影变化 → capability revision +1（§12 R2）。
        self.status.bump_capability();

        // 如果 Socket.IO 已连接，自动发送配置更新通知 / Auto emit update config if Socket.IO connected
        let _ = self.emit_update_config().await;

        Ok(())
    }

    /// **运行期停摘** MCP server（**bundle_id 寻址**；manager + 内存投影 + capability bump + emit），**不落盘** /
    /// unmount an MCP server at runtime only, by bundle_id (no persistence)。
    ///
    /// #122：[`mount_server`](Self::mount_server) 的对侧——供 **plugin / 治理 Hook**（[`McpInstallHooks`] 的
    /// `remove_server` 实现，含 **SDK 外部** client）按身份停摘运行期实例，**不删** project `mcp.json` 声明
    /// （bundled server 本不在用户 config 层，其增减由 plugin enablement 意图驱动）。**用户删除**声明走
    /// [`remove_server`](Self::remove_server)（落盘删声明后经本运行期臂停摘）。
    ///
    /// - `§12 R2`：工具投影变化 → bump **capability** revision（**不** bump config——运行期停摘不改持久 config）。
    ///
    /// #141/R4：由「name 寻址 `unmount_server` + `pub(crate)` `unmount_server_by_id`」**合并**为单一
    /// bundle_id-addressed 公开 API。旧实现按 name 解析、同名多 server 取**字典序最小**（确定但任意，会误摘）
    /// 且 boot 前回退到本地投影按 name 解析——**两者均已删除**。同名两 server（显式异 bundle_id）从此**精确**停摘。
    ///
    /// 返回**是否真的摘到东西**（`true` = manager 或本地投影确有该身份键并已移除）——未挂载的 bundle_id 是
    /// 幂等 no-op，但如实上报 `false`，供调用方打真实回执（勿一律报成功，见 [`stop_mcp_client`](Self::stop_mcp_client)）。
    ///
    /// # Errors
    /// 运行期停摘失败（manager 错）。
    pub async fn unmount_server(&self, id: &BundleId) -> ComputerResult<bool> {
        let _global_lifecycle = self.mcp_lifecycle_gate.read().await;
        self.ensure_mcp_declarations_mutable()?;
        let lifecycle = self.mcp_lifecycle_lock(id);
        let _lifecycle_guard = lifecycle.lock().await;
        let mut removed = false;
        {
            let manager = self.current_manager().await;
            if let Some(manager) = manager {
                removed |= manager.remove_server_by_id(id).await?;
            }
        }

        // 从本地投影移除（键即 bundle_id，直删）。未挂载键 → 无匹配、no-op。
        {
            let mut servers = self.mcp_servers.write().await;
            removed |= servers.remove(id).is_some();
        }
        // 仅**真摘到**才是工具投影变化 → 才 bump capability + 通知（§12 R2；no-op 不是能力变化）。
        if removed {
            self.status.bump_capability();
            // #162：server 移除 → 其诊断一并清除（否则移除的 server 诊断永久滞留——「消亡也是恢复」）。
            self.status
                .clear_diagnostics_where(|d| d.target == DiagnosticTarget::Bundle(id.clone()));
            let _ = self.emit_update_config().await;
            // #308：移除 = 确认不可用 → 标孤儿（文件保留；cm §2.1.5 允许不可见孤儿）。
            self.mark_mcp_skills_orphaned_after_disconnect(id);
        }

        Ok(removed)
    }

    /// 动态添加或更新服务器配置（**落盘 + 登记 raw desired state**）/ Add or update a server config。
    ///
    /// #113 S6（补 #96 洞）：用户经此声明的 server 现**落盘**（重启不丢），再登记到运行期 desired state。
    /// - **新 server 默认落 `local` scope**（`mcp.local.json`，**不入 git**；#123 / 协议#19 加固）——避免 API/UI
    ///   加的 server 静默污染团队共享的 `mcp.json`；local 仍 boot 读取→**重启存活**（不损失 #113 收益）。想入 git
    ///   团队共享 → 用 [`add_or_update_server_in_scope`](Self::add_or_update_server_in_scope) 显式选 `Project`/`User`。
    /// - **D1 安全**：落盘的是**原始** `server`（保留 `${input:*}`/`${env:*}` 引用），**绝不**落渲染后的明文值/secret。
    /// - **改已有 server** → 恒落其 **origin scope**（`upsert_new_scope` 只作用于新声明）。
    /// - **#131 F3(a)：撞 plugin 基线不拒写**。用户声明与某启用中插件的 bundled server 同 `bundle_id` → **照常
    ///   写入**并覆盖之。协议 `runtime-contract.md` §2.5 定 `plugin 声明 < user < project < local < flag < policy`，
    ///   plugin 声明是**最低基线层**、被任何用户侧 scope 覆盖（用户主权）；`guides/mcp-approval-gate-alignment.md`
    ///   §5 明定 upsert **MUST NOT** 因「同 bundle_id 已由 plugin 提供」拒写。此前 #126 的 `Synthesized` 拒写门控
    ///   据此**移除**。（`remove_server` 侧门控仍在——有意非对称，其 origin 判据改造属 F3(b) / #138。）
    /// - **§12 R2**：落盘成功后 bump **config** revision；随后登记 raw declaration bump **capability**。
    /// - 治理登记（bundled 重挂）**不**走此路径（走 [`Self::mount_server`]），避免 ledger 意图重复写入 mcp.json。
    /// - 已运行的进程不会热更新；raw declaration 仅在下次 actual start/restart 时解析 input 并物化。
    ///
    /// # Errors
    /// 落盘失败（[`ComputerError::ConfigPersist`]，含只读 origin / I/O）；登记 raw declaration 失败（manager 错）。
    pub async fn add_or_update_server(&self, server: MCPServerConfig) -> ComputerResult<()> {
        // #123（协议#19 加固）：默认 `Local`（不入 git、机器本地、重启存活）。
        self.add_or_update_server_in_scope(server, WriteScope::Local)
            .await
    }

    /// 同 [`Self::add_or_update_server`]，但**显式指定新 server 的落盘 scope**（opt-in 团队共享 `Project` / 用户全局 `User`）。
    ///
    /// #123（协议#19 加固）：`upsert_new_scope` **只作用于新声明**——更新已有 server 恒落其 origin scope，与本参数无关。
    /// `Local` = `<cwd>/.tfrobot/mcp.local.json`（不入 git）；`Project` = `<cwd>/.tfrobot/mcp.json`（入 git、团队共享）；
    /// `User` = `~/.config/a2c/mcp.json`（用户全局）。
    ///
    /// # Errors
    /// 同 [`Self::add_or_update_server`]。
    pub async fn add_or_update_server_in_scope(
        &self,
        server: MCPServerConfig,
        upsert_new_scope: WriteScope,
    ) -> ComputerResult<()> {
        // Serialize the complete persistent+runtime mutation with terminal shutdown. Checking only
        // inside `mount_raw` would report InvalidState after the file had already been changed.
        let _boot_shutdown = self.mcp_boot_shutdown.lock().await;
        self.ensure_mcp_declarations_mutable()?;

        // #121：以本实例上下文（含 User env + Skill Home）解析写目标，绝不误写宿主 User config。
        let config_dir = self.config_dir();
        let home = self.skill_home();
        let name = server.name().to_string();
        let policy = self.effective_policy_settings();
        let ctx =
            self.instance_config_context(&config_dir, &home, upsert_new_scope, policy.as_ref());
        let snapshot = load_config(&ctx);

        // #131 F3(a)：**不设**「同 bundle_id 已由 plugin 提供 → 拒写」门控。协议
        // `guides/mcp-approval-gate-alignment.md` §5 + `runtime-contract.md` §2.5：用户在自己的 scope 声明同
        // `bundle_id` **正是来源优先序赋予的覆盖权**（`plugin 声明 < user < project < local < flag < policy`，
        // plugin 声明是**最低基线层**）——upsert **MUST NOT** 因此拒写。#126 引入的 `Synthesized` 拒写短路据此
        // 移除（提示「你的声明将覆盖 plugin 基线」为 MAY，本轮不做）。
        //
        // 注：`remove_server` 的归属门控仍在（有意非对称）——删除面的 origin 判据改造属 F3(b)，见 #138。

        // 落盘（原始引用；D1 不落 secret）→ 经 S2 消解器定 scope + S3 执行器两阶段写。
        let body = canonicalize_persist_body(serde_json::to_value(&server)?);
        // 内容摘要 revision（S1）：仅当真落盘（内容变）才 bump config，避免 no-op/幂等 mutate 虚假 bump（§12 R2）。
        let before_rev = snapshot.revision;
        let edit = ConfigEdit::new(ConfigEntity::McpServer(name), EditIntent::Upsert(body));
        let after = update_config(&ctx, std::slice::from_ref(&edit))
            .map_err(|e| ComputerError::ConfigPersist(e.to_string()))?;

        // 落盘且内容真变 → config revision +1（§12 R2；capability 于 mount_raw bump）。
        if after.revision != before_rev {
            self.bump_config_revision();
        }

        // 更新 raw desired state。运行中的 client 保持其当前 rendered config；下次 restart 生效。
        self.mount_raw(server, None).await
    }

    /// #151 Part 2：typed MCP **零写 preflight**——对一批 server 做确定性 + 引用语法可达校验，预测落盘清单。
    ///
    /// 不取真实值、不写盘（守 #107：不接管 client-owned inputs/profile/secrets）。供下游在事务提交前暴露只读来源
    /// / 损坏目标 / schema / `${input:}` 不可达等确定性错误。新声明默认落 `Local`（与 [`Self::add_or_update_server`] 一致）。
    pub fn preflight_mcp_servers(
        &self,
        servers: &[MCPServerConfig],
    ) -> ComputerResult<PreflightReport> {
        let config_dir = self.config_dir();
        let home = self.skill_home();
        let policy = self.effective_policy_settings();
        let ctx =
            self.instance_config_context(&config_dir, &home, WriteScope::Local, policy.as_ref());
        Ok(preflight_mcp_import(&ctx, servers))
    }

    /// #151 Part 2：typed MCP **import（全有或全无）**——preflight 干净后两阶段原子落盘。
    ///
    /// SDK 决定序列化（canonicalize）/ provenance / write-target；**确定性**失败（preflight 拦截）→ 整批零写
    /// （`ImportError::Preflight`）；非确定性执行期 I/O 失败可能留下部分写（FS 非事务性，详见 config 层
    /// `import_mcp_servers` 文档）。**不 mount / 不 render 取值**（运行期物化归 [`Self::mount_server`] /
    /// [`Self::add_or_update_server`]）。新声明默认落 `Local`。内容真变才 bump `config_revision`（§12 R2，与
    /// [`Self::add_or_update_server`] 一致）。
    pub fn import_mcp_servers(
        &self,
        servers: &[MCPServerConfig],
    ) -> ComputerResult<Vec<PlannedServer>> {
        let config_dir = self.config_dir();
        let home = self.skill_home();
        let policy = self.effective_policy_settings();
        let ctx =
            self.instance_config_context(&config_dir, &home, WriteScope::Local, policy.as_ref());
        // §12 R2：仅当真落盘（内容变）才 bump config，避免 no-op/幂等 mutate 虚假 bump。
        let before_rev = load_config(&ctx).revision;
        let planned = import_mcp_servers_cfg(&ctx, servers)
            .map_err(|e| ComputerError::ConfigPersist(e.to_string()))?;
        if load_config(&ctx).revision != before_rev {
            self.bump_config_revision();
        }
        Ok(planned)
    }

    /// 移除服务器配置（**bundle_id 寻址**；落盘删声明 + 运行期停摘）/ Remove a server config by bundle_id (persist + unmount)。
    ///
    /// #121（B）：**按 `bundle_id`（软件唯一身份）寻址**，对齐协议 §身份「MUST 用 bundle_id、MUST NOT 用 name」
    /// 与 Python `aremove_server(bundle_id)`。此前按 `name` 寻址经 manager 的 `bundle_id_for_name` 桥，在同名 +
    /// 不同显式 `bundle_id` 时**跨运行非确定**（协议告警场景）；改直接身份寻址后消除该歧义。
    ///
    /// - **落盘删声明**：从**本实例** config 快照（#121 A：`config_env` 锚定，不误读宿主）解析 `bundle_id` → 声明
    ///   `name`（`resolve_bundle_id` 与 manager 同键，含显式 `bundle_id`），再按 name 删**所有可写 scope**（mcp.json
    ///   是 name-keyed；S2 R1 真删干净）。匹配多个声明名（no-double-open 冲突）→ 全删。
    /// - 不在任何 config scope 且**非**启用插件占用（纯运行期实例）→ 落盘 no-op；随后仍按 `bundle_id` 停摘运行期实例。
    /// - **#126 归属门控**：无匹配用户声明、但该 `bundle_id` 属**启用中**插件的 bundled server → 拒
    ///   （[`WriteTargetError::Synthesized`]，用户应停用/卸载 plugin）。用户**自己声明的**同名 server 可正常删除
    ///   （归属 enabled-gated，与 managedBy 查询同源；停用该 plugin 后该名亦可自由删除）。
    ///
    /// # Errors
    /// 落盘失败（[`ComputerError::ConfigPersist`]，含只读 origin / synthesized / I/O）；运行期停摘失败（manager 错）。
    pub async fn remove_server(&self, bundle_id: &BundleId) -> ComputerResult<bool> {
        // Keep persistence and runtime unmount on the same side of terminal shutdown.
        let _boot_shutdown = self.mcp_boot_shutdown.lock().await;
        self.ensure_mcp_declarations_mutable()?;

        // #121 A：以本实例上下文（含 User env + Skill Home）解析 config，绝不误读/误删宿主 User config。
        // remove 不 upsert（删所有可写 scope，S2 R1），`upsert_new_scope` 对其无影响，占位传 `Local`。
        let config_dir = self.config_dir();
        let home = self.skill_home();
        let policy = self.effective_policy_settings();
        let ctx =
            self.instance_config_context(&config_dir, &home, WriteScope::Local, policy.as_ref());

        // bundle_id → **用户声明名**（去重）。快照 `McpServerView.config` 为 raw，`resolve_bundle_id` 与 manager
        // 注册期同键。**F3(b) origin 判据**（#138，与 A4 plugin 投影耦合）：`origin == Plugin` 的条目是 plugin
        // 基线的**读侧投影**、非用户声明（runtime-only、不落 mcp.json、不可 Remove）——MUST 排除，否则「用户无自有
        // 声明、bundle_id 属启用插件」会误判为「有声明」而绕过归属门（回归 #131/#126）。
        let snap = load_config(&ctx);
        let mut seen = HashSet::new();
        let names: Vec<String> = snap
            .mcp
            .servers
            .iter()
            .filter(|v| v.origin != ProvenanceScope::Plugin)
            .filter(|v| crate::mcp_clients::bundle_id::resolve_bundle_id(&v.config) == *bundle_id)
            .map(|v| v.name.clone())
            .filter(|n| seen.insert(n.clone()))
            .collect();
        // names 已 collect（拥有所有权），此后移出 revision 不影响；snap 余部随作用域自然析构。
        let before_rev = snap.revision;

        // #126 归属门控：无匹配用户声明、但该 `bundle_id` 属**启用中**插件的 bundled server → 拒绝直接删除
        // （用户应停用/卸载 plugin，不经 config 删 plugin server）。有用户声明（names 非空）则删其声明、放行。
        // 归属集与 `list_mcp_servers_with_metadata`（managedBy）**同源**（#126 验收#3）；停用插件后不占名（D3）。
        if names.is_empty() {
            if let Some(rec) = self.enabled_bundled_ownership().into_iter().find(|rec| {
                crate::mcp_clients::bundle_id::resolve_bundle_id(&rec.config) == *bundle_id
            }) {
                return Err(ComputerError::ConfigPersist(
                    WriteTargetError::Synthesized {
                        entity: format!("mcp:{}", rec.config.name()),
                    }
                    .to_string(),
                ));
            }
        }

        // 落盘删声明（每个匹配名一条 Remove）。无匹配（纯运行期实例、非 plugin-owned）→ 空计划、不落盘。
        //
        // 🔴 回执信号取 **revision 真变**、而非 `!names.is_empty()`：`names` 来自合并快照（只滤掉
        // `origin==Plugin`），`origin==Embed`（#147 宿主构造入参投影）**不落盘**⇒ names 非空但 `update_config`
        // 无事可做，据 names 打「已移除」会谎报，而该声明下次 boot 原样回来。
        let mut removed_declaration = false;
        if !names.is_empty() {
            let edits: Vec<ConfigEdit> = names
                .into_iter()
                .map(|n| ConfigEdit::new(ConfigEntity::McpServer(n), EditIntent::Remove))
                .collect();
            let after = update_config(&ctx, &edits)
                .map_err(|e| ComputerError::ConfigPersist(e.to_string()))?;
            removed_declaration = after.revision != before_rev;
            // 落盘且内容真变 → config revision +1（§12 R2）。
            if removed_declaration {
                self.bump_config_revision();
            }
        }

        // 运行期停摘（按 bundle_id；manager + 内存投影 + capability bump + emit）。
        let unmounted = self.unmount_server(bundle_id).await?;
        // #141：如实上报「有没有删到东西」——既无声明也无活跃实例时返回 `false`，供 CLI 打真实回执
        // （否则拼错的 target 恰是合法 bundle_id 字面量时会谎报「已移除」）。
        Ok(removed_declaration || unmounted)
    }

    /// 更新inputs定义 / Update inputs definition
    pub async fn update_inputs(
        &self,
        inputs: HashMap<String, MCPServerInput>,
    ) -> ComputerResult<()> {
        for input in inputs.values() {
            input
                .validate()
                .map_err(ComputerError::InvalidConfiguration)?;
        }
        *self.inputs.write().await = inputs;

        // 重新创建输入处理器 / Recreate input handler
        {
            let mut input_handler = self.input_handler.write().await;
            *input_handler = InputHandler::new();
        }

        // 如果 Socket.IO 已连接，自动发送配置更新通知 / Auto emit update config if Socket.IO connected
        let _ = self.emit_update_config().await;

        Ok(())
    }

    /// 添加或更新单个input / Add or update single input
    pub async fn add_or_update_input(&self, input: MCPServerInput) -> ComputerResult<()> {
        input
            .validate()
            .map_err(ComputerError::InvalidConfiguration)?;
        let input_id = input.id().to_string();
        {
            let mut inputs = self.inputs.write().await;
            inputs.insert(input_id.clone(), input);
        }

        // 清除相关缓存 / Clear related cache
        self.clear_input_values(Some(&input_id)).await?;

        // 如果 Socket.IO 已连接，自动发送配置更新通知 / Auto emit update config if Socket.IO connected
        let _ = self.emit_update_config().await;

        Ok(())
    }

    /// 移除input / Remove input
    pub async fn remove_input(&self, input_id: &str) -> ComputerResult<bool> {
        let removed = {
            let mut inputs = self.inputs.write().await;
            inputs.remove(input_id).is_some()
        };

        if removed {
            // 清除缓存 / Clear cache
            self.clear_input_values(Some(input_id)).await?;

            // 如果 Socket.IO 已连接，自动发送配置更新通知 / Auto emit update config if Socket.IO connected
            let _ = self.emit_update_config().await;
        }

        Ok(removed)
    }

    /// 获取input定义 / Get input definition
    pub async fn get_input(&self, input_id: &str) -> ComputerResult<Option<MCPServerInput>> {
        let inputs = self.inputs.read().await;
        Ok(inputs.get(input_id).cloned())
    }

    /// 列出所有inputs / List all inputs
    pub async fn list_inputs(&self) -> ComputerResult<Vec<MCPServerInput>> {
        let inputs = self.inputs.read().await;
        Ok(inputs.values().cloned().collect())
    }

    /// 获取输入值 / Get input value
    pub async fn get_input_value(
        &self,
        input_id: &str,
    ) -> ComputerResult<Option<serde_json::Value>> {
        // 从 InputHandler 获取缓存值 / Get cached value from InputHandler
        let handler = self.input_handler.read().await;
        let cached_values = handler.get_all_cached_values().await;

        // 查找匹配的缓存项 / Find matching cached item
        for (key, value) in cached_values {
            // 缓存键格式: input_id[:server:tool[:metadata...]]
            // Cache key format: input_id[:server:tool[:metadata...]]
            if key.starts_with(input_id) {
                // 提取 input_id 部分 / Extract input_id part
                let parts: Vec<&str> = key.split(':').collect();
                if !parts.is_empty() && parts[0] == input_id {
                    return Ok(Some(input_value_to_json(value)));
                }
            }
        }

        Ok(None)
    }

    /// 设置输入值 / Set input value
    pub async fn set_input_value(
        &self,
        input_id: &str,
        value: serde_json::Value,
    ) -> ComputerResult<bool> {
        // 检查 input 是否存在，并在写入 cache 前按当前定义校验候选值。
        let input = {
            let inputs = self.inputs.read().await;
            inputs.get(input_id).cloned()
        };
        let Some(input) = input else {
            return Ok(false);
        };
        validate_resolved_value(&input, value.clone())?;

        // 设置缓存值 / Set cached value
        let handler = self.input_handler.read().await;
        let input_value = json_to_input_value(value)?;
        handler
            .set_cached_value(input_id.to_string(), input_value)
            .await;

        Ok(true)
    }

    /// 移除输入值 / Remove input value
    pub async fn remove_input_value(&self, input_id: &str) -> ComputerResult<bool> {
        let handler = self.input_handler.read().await;
        let removed = handler.remove_cached_value(input_id).await.is_some();
        Ok(removed)
    }

    /// 列出所有输入值 / List all input values
    pub async fn list_input_values(&self) -> ComputerResult<HashMap<String, serde_json::Value>> {
        let handler = self.input_handler.read().await;
        let cached_values = handler.get_all_cached_values().await;

        let mut result = HashMap::new();
        for (key, value) in cached_values {
            // 只返回简单的 input_id，不包含上下文信息
            // Only return simple input_id, without context info
            let parts: Vec<&str> = key.split(':').collect();
            if !parts.is_empty() {
                result.insert(parts[0].to_string(), input_value_to_json(value));
            }
        }

        Ok(result)
    }

    /// 清空输入值缓存 / Clear input value cache
    pub async fn clear_input_values(&self, input_id: Option<&str>) -> ComputerResult<()> {
        let handler = self.input_handler.read().await;

        if let Some(id) = input_id {
            // 清除特定输入的所有缓存 / Clear all cache for specific input
            let cached_values = handler.get_all_cached_values().await;
            let keys_to_remove: Vec<String> = cached_values
                .keys()
                .filter(|key| {
                    key.as_str() == id
                        || key
                            .strip_prefix(id)
                            .is_some_and(|suffix| suffix.starts_with(':'))
                })
                .cloned()
                .collect();

            for key in keys_to_remove {
                handler.remove_cached_value(&key).await;
            }
        } else {
            // 清空所有缓存 / Clear all cache
            handler.clear_all_cache().await;
        }

        Ok(())
    }

    /// 获取可用工具列表 / Get available tools list
    pub async fn get_available_tools(&self) -> ComputerResult<Vec<Tool>> {
        let manager = self.current_manager().await;
        if let Some(manager) = manager {
            let tools: Vec<Tool> = manager.list_available_tools().await;
            // TODO: 转换为SMCPTool格式 / TODO: Convert to SMCPTool format
            // 这里需要实现工具格式转换
            // This needs to implement tool format conversion
            Ok(tools)
        } else {
            Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ))
        }
    }

    /// 列出所有窗口资源 / List all window resources
    pub async fn list_all_windows(
        &self,
        window_uri: Option<&str>,
    ) -> ComputerResult<Vec<(String, Resource)>> {
        let manager = self.current_manager().await;
        if let Some(manager) = manager {
            Ok(manager.list_all_windows(window_uri).await)
        } else {
            Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ))
        }
    }

    /// 枚举所有窗口资源，携带稳定身份（`bundle_id` + 展示名），**不读取窗口内容**。
    ///
    /// 供需要以 `BundleId + URI` 作为窗口稳定身份、且按需读取详情的下游客户端使用：同名 server
    /// （`bundle_id` 不同）可无歧义区分，单窗口 `resources/read` 失败不会令窗口从列表消失
    /// （本方法只枚举、不读取）。读取单个窗口详情请用 [`get_window_detail`](Self::get_window_detail)。
    pub async fn list_windows_with_identity(
        &self,
        window_uri: Option<&str>,
    ) -> ComputerResult<Vec<(BundleId, ServerName, Resource)>> {
        let manager = self.current_manager().await;
        if let Some(manager) = manager {
            Ok(manager.list_windows_with_identity(window_uri).await)
        } else {
            Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ))
        }
    }

    /// #161：结构化窗口枚举——携带逐 server 诊断，可区分「成功空集 / capability 缺失 / 全部失败 /
    /// 部分成功」（[`WindowEnumerationReport::status`]）。
    ///
    /// 与 [`list_windows_with_identity`](Self::list_windows_with_identity) 同为**零 read** 枚举
    /// （只 `resources/list`，从不 `resources/read`）；后者即本结果 `windows` 字段的投影。
    /// 逐 server 失败不中断其余 server（部分成功语义），诊断以 `bundle_id` 标识（展示名仅随附）。
    pub async fn list_windows_with_diagnostics(
        &self,
        window_uri: Option<&str>,
    ) -> ComputerResult<WindowEnumerationReport> {
        let manager = self.current_manager().await;
        if let Some(manager) = manager {
            Ok(manager.list_windows_with_diagnostics(window_uri).await)
        } else {
            Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ))
        }
    }

    /// 获取所有窗口资源的详情 / Get details of all window resources
    ///
    /// 元组 = `(bundle_id, server_name, resource, read_result)`：`bundle_id` = desktop 分组键（协议 0.3.0 #18），
    /// `server_name` = 展示名。
    pub async fn get_windows_details(
        &self,
        window_uri: Option<&str>,
    ) -> ComputerResult<Vec<(BundleId, ServerName, Resource, ReadResourceResult)>> {
        let manager = self.current_manager().await;
        if let Some(manager) = manager {
            Ok(manager.get_windows_details(window_uri).await)
        } else {
            Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ))
        }
    }

    /// 获取单个窗口资源的详情 / Get detail of a single window resource
    pub async fn get_window_detail(
        &self,
        id: &BundleId,
        resource: Resource,
    ) -> ComputerResult<ReadResourceResult> {
        let manager = self.current_manager().await;
        if let Some(manager) = manager {
            manager.get_window_detail(id, resource).await
        } else {
            Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ))
        }
    }

    /// 执行工具调用 / Execute tool call
    pub async fn execute_tool(
        &self,
        req_id: &str,
        tool_name: &str,
        parameters: serde_json::Value,
        timeout: Option<f64>,
    ) -> ComputerResult<CallToolResult> {
        let manager = self.current_manager().await;
        if let Some(manager) = manager {
            // 验证工具调用（协议 0.3.0：入参为 exposed_tool_name，返回 bundle_id + 展示名 + 原始工具名）。
            let (bundle_id, server_name, tool_name) =
                manager.validate_tool_call(tool_name, &parameters).await?;
            let server_name = server_name.to_string(); // 人类可读名，供确认回调/历史记录
            let tool_name = tool_name.to_string();

            let timestamp = Utc::now();
            let mut success = false;
            let mut error_msg = None;
            let result: CallToolResult;

            // 检查是否需要确认 / Check if confirmation is needed
            // TODO: 需要实现获取工具元数据的方法
            let need_confirm = true; // 暂时默认需要确认

            // 准备参数，只在实际调用时clone / Prepare parameters, only clone when actually calling
            let parameters_for_call = parameters.clone();

            if need_confirm {
                if let Some(ref callback) = self.confirm_callback {
                    let confirmed = callback(req_id, &server_name, &tool_name, &parameters);
                    if confirmed {
                        let timeout_duration = timeout.map(std::time::Duration::from_secs_f64);
                        result = manager
                            .call_tool(
                                bundle_id.as_str(),
                                &tool_name,
                                parameters_for_call,
                                timeout_duration,
                            )
                            .await?;
                        success = !is_call_tool_error(&result);
                    } else {
                        result = CallToolResult::success(vec![Content::text(
                            "工具调用二次确认被拒绝，请稍后再试",
                        )]);
                    }
                } else {
                    result = CallToolResult::error(vec![Content::text(
                        "当前工具需要调用前进行二次确认，但客户端目前没有实现二次确认回调方法",
                    )]);
                    error_msg = Some("No confirmation callback".to_string());
                }
            } else {
                let timeout_duration = timeout.map(std::time::Duration::from_secs_f64);
                result = manager
                    .call_tool(
                        bundle_id.as_str(),
                        &tool_name,
                        parameters_for_call,
                        timeout_duration,
                    )
                    .await?;
                success = !is_call_tool_error(&result);
            }

            if is_call_tool_error(&result) {
                error_msg = result
                    .content
                    .iter()
                    .find_map(|c| content_as_text(c).map(|t| t.to_string()));
            }

            // 记录历史 / Record history
            let record = ToolCallRecord {
                timestamp,
                req_id: req_id.to_string(),
                server: server_name,
                tool: tool_name,
                parameters,
                timeout,
                success,
                error: error_msg,
            };

            {
                let mut history = self.tool_history.lock().await;
                history.push(record);
                // 保持最近10条记录 / Keep last 10 records
                if history.len() > 10 {
                    history.remove(0);
                }
            }

            Ok(result)
        } else {
            Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ))
        }
    }

    /// 执行**可取消**工具调用（INT-02 #70 取消最后一公里）/ Execute a cancellable tool call.
    ///
    /// 与 [`Self::execute_tool`] 的差异：登记 `req_id` 的取消令牌，使 [`Self::acancel_tool`]
    /// （← `notify:tool_call_cancel`）能就地中断在途调用，并把原 `client:tool_call` 的 ack 回填为
    /// **取消态** `CallToolResult(isError=true, meta.a2c_cancelled=true, a2c_cancel_reason="agent_requested")`；
    /// 超时回填 `meta.a2c_timeout=true`（协议 0.2.2 结果级标记，SMCP-07 键）。
    ///
    /// 三态判别（对齐 #70 验收）：
    /// - **显式取消**（`acancel_tool` fire 令牌）→ [`CancellableCallOutcome::Cancelled`] → 取消态结果；
    /// - **超时**（manager 级 timeout）→ [`ComputerError::TimeoutError`] → 超时态结果；
    /// - **外层断连/teardown**（本 future 被 drop）→ 不产生任何结果（future 消失，无 ack 可投），
    ///   RAII `InflightCancelGuard` 注销注册表，**绝不**被误判为取消态（tokio drop 语义天然满足）。
    ///
    /// 注：跳过了 [`Self::execute_tool`] 的二次确认回调——取消语义聚焦在途中断；二次确认在 socketio 接线
    /// （#72）汇入时按需补接。当前 auto_apply 路径直达可取消调用。
    pub async fn execute_tool_cancellable(
        &self,
        req_id: &str,
        tool_name: &str,
        parameters: serde_json::Value,
        timeout: Option<f64>,
    ) -> ComputerResult<CallToolResult> {
        let manager = self.current_manager().await;
        let Some(manager) = manager else {
            return Err(ComputerError::InvalidState(
                "Computer not initialized".to_string(),
            ));
        };

        // 校验并解析真实 bundle_id/server/tool（协议 0.3.0：入参为 exposed_tool_name）。
        let (bundle_id, server_name, resolved_tool) =
            manager.validate_tool_call(tool_name, &parameters).await?;
        let server_name = server_name.to_string(); // 人类可读名，供历史记录
        let resolved_tool = resolved_tool.to_string();

        // 登记取消令牌；RAII 守卫覆盖所有返回路径（含本 future 被 drop 的外层取消）注销注册表。
        let token = CancellationToken::new();
        self.inflight_tool_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id.to_string(), token.clone());
        let _guard = InflightCancelGuard {
            registry: Arc::clone(&self.inflight_tool_tasks),
            req_id: req_id.to_string(),
        };

        let timestamp = Utc::now();
        let timeout_duration = timeout.map(std::time::Duration::from_secs_f64);

        let outcome = manager
            .call_tool_cancellable(
                bundle_id.as_str(),
                &resolved_tool,
                parameters.clone(),
                timeout_duration,
                token,
            )
            .await;

        let mut success = false;
        let mut error_msg: Option<String> = None;
        let result: CallToolResult = match outcome {
            Ok(CancellableCallOutcome::Completed(r)) => {
                success = !is_call_tool_error(&r);
                if !success {
                    error_msg = r
                        .content
                        .iter()
                        .find_map(|c| content_as_text(c).map(|t| t.to_string()));
                }
                r
            }
            Ok(CancellableCallOutcome::Cancelled) => {
                // 显式取消：写协议 0.2.2 取消态结果级 meta（区别于普通失败/超时）。取消唯一性由
                // CancellableCallOutcome::Cancelled 自身保证（token 每调用独享、仅 acancel_tool 调 .cancel()），
                // 无需额外标记集合。
                error_msg = Some("cancelled".to_string());
                let mut r = CallToolResult::error(vec![Content::text(
                    "工具调用已被取消 / Tool call cancelled",
                )]);
                mark_result_cancelled(&mut r, smcp::tool_meta::A2C_DEFAULT_CANCEL_REASON);
                r
            }
            Err(ComputerError::TimeoutError(_)) => {
                // 超时：写 meta.a2c_timeout=true（SHOULD），区别于取消。
                error_msg = Some("timeout".to_string());
                let mut r = CallToolResult::error(vec![Content::text(
                    "工具调用超时 / Tool call timed out",
                )]);
                mark_result_timeout(&mut r);
                r
            }
            // 其它错误维持上抛（与 execute_tool 一致：非取消/超时的真实失败不伪装成结果）。
            Err(e) => return Err(e),
        };

        // 记录历史（与 execute_tool 同结构）/ Record history.
        let record = ToolCallRecord {
            timestamp,
            req_id: req_id.to_string(),
            server: server_name,
            tool: resolved_tool,
            parameters,
            timeout,
            success,
            error: error_msg,
        };
        {
            let mut history = self.tool_history.lock().await;
            history.push(record);
            // 保持最近10条记录 / Keep last 10 records
            if history.len() > 10 {
                history.remove(0);
            }
        }

        Ok(result)
    }

    /// 取消一个在途工具调用（响应 `notify:tool_call_cancel`，INT-02 #70）/ Cancel an in-flight tool call.
    ///
    /// fire 该 `req_id` 的 [`CancellationToken`]，触发 [`Self::execute_tool_cancellable`] 的取消分支
    /// （就地中断 + rmcp 传输 best-effort 补发 MCP `notifications/cancelled`）。
    ///
    /// 返回 `true`：已对一个在途任务请求取消；`false`：`req_id` 未知或已完成（**幂等 no-op**，对齐
    /// Python `acancel_tool`——完成即由 `InflightCancelGuard` 注销注册表，再次取消落空回 `false`）。
    /// MCP 取消为**协作式**——远端是否真正停止**不保证**。
    pub async fn acancel_tool(&self, req_id: &str) -> bool {
        let token = {
            let inflight = self
                .inflight_tool_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            inflight.get(req_id).cloned()
        };
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// 获取工具调用历史 / Get tool call history
    pub async fn get_tool_history(&self) -> ComputerResult<Vec<ToolCallRecord>> {
        let history = self.tool_history.lock().await;
        Ok(history.clone())
    }

    /// 获取正交的 MCP Server 启动与连接状态 / Get orthogonal activation and connection states.
    ///
    /// 每项自带唯一身份键 `bundle_id`；`name` 仅供展示且允许碰撞。
    pub async fn get_server_runtime_statuses(&self) -> Vec<MCPServerRuntimeStatus> {
        let manager_guard = self.current_manager().await;
        if let Some(manager) = manager_guard {
            manager.get_server_runtime_statuses().await
        } else {
            Vec::new()
        }
    }

    /// 兼容 tuple 状态接口 `(bundle_id, name, is_active, state)`；`is_active` 表示已启动，
    /// `state` 表示当前连接状态。
    /// 新代码应优先使用 [`Self::get_server_runtime_statuses`]。
    pub async fn get_server_status(&self) -> Vec<(BundleId, ServerName, bool, String)> {
        let manager_guard = self.current_manager().await;
        if let Some(manager) = manager_guard {
            manager.get_server_status().await
        } else {
            Vec::new()
        }
    }

    /// 启动健康监控（逐 MCP 健康检查 + 自动重连）/ Start the per-MCP health monitor.
    ///
    /// **boot_up 不默认启动**（生产行为切换裁决，见 #186）：慢 `health_check` 的下游 server 会被
    /// 周期误判收割且不自愈——下游按需显式调用本方法开启。健康检查重连的连接状态变化经
    /// #186 统一投影链发布 [`ComputerEvent::MCPServerStatusChanged`] 事件。
    /// 幂等：再次调用先停旧任务再起新任务；`shutdown`/`close` 均会防御性停止。
    pub async fn start_health_monitor(&self) {
        if let Some(manager) = self.current_manager().await {
            manager.start_health_monitor().await;
        }
    }

    /// 停止健康监控 / Stop the per-MCP health monitor（幂等；无任务时 no-op）。
    pub async fn stop_health_monitor(&self) {
        if let Some(manager) = self.current_manager().await {
            manager.stop_health_monitor().await;
        }
    }

    // ── #114 S7：runtime status / observability 公开面 / runtime status surface ──────────

    /// runtime 状态快照（#114 S7）：生命周期 + 分离单调 revision + 能力汇总 + 公开诊断 / runtime status snapshot。
    ///
    /// **cheap、非阻塞**：状态 / revision / 诊断取自 [`RuntimeStatus`]（原子无锁），汇总计数为当次对内存态的只读
    /// 投影（MCP 声明集 / 活跃集 / **已注册工具映射** / 活跃 SKILL 集）——**不做 ledger / 磁盘 IO / MCP RPC**。
    /// 工具数取 [`MCPServerManager::tool_count`] 的**已缓存映射长度**（非 `list_available_tools` 的逐 server
    /// `tools/list` 往返），避免观测端点自身阻塞于不健康的 MCP server。plugin / marketplace 明细留给专用 inventory
    /// API（[`list_mcp_servers_with_metadata`](Self::list_mcp_servers_with_metadata)）。满足契约 §3「暴露生命周期状态
    /// 或等价公开诊断」，且反映**已加载的 desired state**（未 boot 时 manager=None → 活跃/工具计数为 0，`mcp_servers`
    /// 仍反映已声明集）。
    ///
    /// 锁纪律：三把读锁**逐次取、至多同时持一把**（`mcp_servers` → `mcp_manager` → `skill_registry`，各在语句/块
    /// 结束即释放），故不参与 #106 的 mcp/skill ABBA 环。
    pub async fn status(&self) -> ComputerStatusSnapshot {
        let mcp_servers = self.mcp_servers.read().await.len();
        let (active_mcp_servers, tools) = {
            let manager_guard = self.current_manager().await;
            if let Some(manager) = manager_guard {
                let active = manager
                    .get_server_runtime_statuses()
                    .await
                    .into_iter()
                    .filter(MCPServerRuntimeStatus::is_connected)
                    .count();
                // 廉价：读已缓存 tool_mapping 长度，不发 tools/list RPC（🟡 修复：status 不因 MCP server 挂起而阻塞）。
                let tools = manager.tool_count().await;
                (active, tools)
            } else {
                (0, 0)
            }
        };
        let skills = self.skill_registry.read().await.active_refs().len();
        self.status
            .snapshot(mcp_servers, active_mcp_servers, tools, skills)
    }

    /// 订阅 runtime 观测事件流（#114 S7）/ subscribe to runtime observability events。
    ///
    /// 返回 [`tokio::sync::broadcast::Receiver`]：生命周期迁移、revision 增长及 OAuth 状态变化逐条广播。**shutdown 后**（契约
    /// §4.7）除进入 shutdown 时的终态 [`ComputerEvent::LifecycleChanged`]`(shutdown)` 外不再收到新事件。滞后订阅者
    /// 会收到 `Lagged`——runtime 状态可经 [`status`](Self::status) 重同步，OAuth 状态可按事件中的
    /// `bundle_id` 经 [`oauth_status`](Self::oauth_status) 重同步。
    pub fn subscribe_events(&self) -> broadcast::Receiver<ComputerEvent> {
        self.status.subscribe()
    }

    /// 当前 config revision（声明式配置内容单调计数；S6 mutate 落盘时 bump）/ current config revision。
    #[must_use]
    pub fn config_revision(&self) -> u64 {
        self.status.config_revision()
    }

    /// 当前 capability revision（Agent-facing 能力投影单调计数；含运行期 MCP 工具定义变化）/
    /// current capability revision。
    #[must_use]
    pub fn capability_revision(&self) -> u64 {
        self.status.capability_revision()
    }

    /// 当前诊断集 revision（#162；单调，事件 [`ComputerEvent::DiagnosticsChanged`] 携同值）/
    /// current diagnostics revision。
    ///
    /// 诊断本体经 [`status`](Self::status) 快照的 `diagnostics` 字段读取——**只读透传**：
    /// 记录 / 清除由生命周期（boot / reconcile / MCP 起停 / 移除）驱动，不公开主动清除
    /// （防消费方抹错正在生效的诊断）。
    #[must_use]
    pub fn diagnostics_revision(&self) -> u64 {
        self.status.diagnostics_revision()
    }

    /// 当前生命周期状态 / current lifecycle state。
    #[must_use]
    pub fn lifecycle_state(&self) -> LifecycleState {
        self.status.state()
    }

    /// bump config revision（#113 S6 mutate 落盘接线入口；单调 +1 并广播）/ bump config revision (S6 entry)。
    ///
    /// config revision 的 mutate-bump 由 S6 在写目标**落盘成功且内容真变**后调用（config ⊥ capability 分离，
    /// 设计 §12 R2）。生产调用点：[`add_or_update_server`](Self::add_or_update_server) /
    /// [`remove_server`](Self::remove_server) / [`enable_plugin`](Self::enable_plugin) /
    /// [`disable_plugin`](Self::disable_plugin)。
    pub(crate) fn bump_config_revision(&self) -> u64 {
        self.status.bump_config()
    }

    /// 列出 MCP 服务器配置 / List MCP server configurations
    pub async fn list_mcp_servers(&self) -> Vec<MCPServerConfig> {
        let servers = self.mcp_servers.read().await;
        servers.values().map(|entry| entry.config.clone()).collect()
    }

    /// Build the protocol config projection from raw desired declarations plus live Manager
    /// status. Rendered process values must never flow back into `client:get_config`.
    async fn get_computer_config_servers(&self) -> ComputerResult<serde_json::Value> {
        let raw_configs: HashMap<BundleId, MCPServerConfig> = self
            .mcp_servers
            .read()
            .await
            .iter()
            .map(|(id, entry)| (id.clone(), entry.config.clone()))
            .collect();
        let manager = self.current_manager().await;
        let manager = manager.ok_or_else(Self::manager_uninit)?;
        Ok(manager.get_server_configs_for(&raw_configs).await)
    }

    /// #165 Option B：当前**回落审批门 PENDING**（project-origin 激活）的 bundled server 列表 / pending bundled.
    ///
    /// 供 CLI boot 批准框 / 下游 client（如 tfrobot-client 审批 UI）查询「哪些 plugin bundled server 待批准」。
    /// project scope `enabledPlugins=true` 激活、且 [`mcp_server_status`] 判 [`McpApprovalStatus::Pending`] 的
    /// bundled server（受信 scope 激活的不在此列——免批准直挂）。TOFU：经
    /// [`approve_bundled_plugin`](crate::settings::mcp_config::approve_bundled_plugin) 批准 → 写 local scope →
    /// 下次 [`reconcile_governance`](Self::reconcile_governance) origin 变 local（受信）→ 直挂、退出此列表。
    ///
    /// 现算（lock-free 纯读）：resolve settings →
    /// [`collect_enabled_bundled_servers`](crate::settings::recovery::collect_enabled_bundled_servers) → 过滤
    /// project-origin ∧ PENDING。与 reconcile 阶段二**同源同判据**（origin + `mcp_server_status`）——#248
    /// v0.5.1 / #324 起同源含**实例 `--settings` flag 层**与实例 effective policy（注入优先，否则实例 env
    /// 解析；flag=true 受信免批准；flag=false 可压过 project=true）。
    #[must_use]
    pub fn list_pending_bundled_approvals(&self) -> Vec<BundledServerRecord> {
        let home = self.skill_home();
        let env = self.config_env();
        // 与 reconcile 阶段二 / 归属视图 / config 快照同源（实例 config_dir/env/flag/policy 唯一收口）。
        let resolved = self.resolve_instance_settings(env);
        let declared = &resolved.settings;
        let scope_layers = &resolved.scope_layers;
        crate::settings::recovery::collect_enabled_bundled_servers(&home, env, declared)
            .into_iter()
            .filter(|rec| {
                let bid = crate::mcp_clients::bundle_id::resolve_bundle_id(&rec.config);
                // #169：安全层 Gate 1-3 → Disabled 的 server 不入 pending 列表。
                !crate::settings::mcp_config::security_layer_check(bid.as_str(), declared)
                    && plugin_enabled_origin(scope_layers, &rec.plugin_id)
                        == Some(SettingsScope::Project)
                    && mcp_server_status(bid.as_str(), declared, false)
                        == McpApprovalStatus::Pending
            })
            .collect()
    }

    /// 本实例 enabled-bundled 归属集（intent ∧ `enabledPlugins==true` 门控）/ enabled bundled ownership set。
    ///
    /// [`list_mcp_servers_with_metadata`](Self::list_mcp_servers_with_metadata) 的 `managedBy=plugin` 与 runtime
    /// CRUD 归属门控（#126：[`add_or_update_server`](Self::add_or_update_server) /
    /// [`remove_server`](Self::remove_server)）的**唯一同源**——保证「查询归属」与「增删可否」一致（#126 验收#3）。
    /// #121 A：以**本实例** env（`config_env`）解析账本 + `enabledPlugins`，绝不混入宿主 ambient settings。**停用的
    /// plugin 不在结果内**（#126 D3：停用插件后同名 server 可自由增删——issue 记录的规避路径）。
    /// #248 v0.5.1 / #324：与 reconcile / pending / config 快照 **同源**——project/local 锚**实例
    /// `config_dir`**（非进程 cwd）、纳入**实例 `--settings` flag 层**与实例 effective policy（构造期注入
    /// 或实例 env 解析）；嵌入宿主 `with_config_dir` 下 project-scope 启用态不再漏判。
    ///
    /// **join key = `bundle_id`（#127 起对称）**：`add_or_update_server` / `remove_server` /
    /// `list_mcp_servers_with_metadata` 三者**一律**按软件唯一身份 `bundle_id` 判占用。此前 add 按 name、
    /// remove 按 bundle_id（#126 记为「有意的非对称」），在「用户声明与某启用插件 bundled server 同名但显式设了
    /// 不同 `bundle_id`」时自相矛盾：查询标 `managedBy=plugin`（只读）、`remove_server` 却放行。协议 §身份正交性
    /// 判定该场景下二者是**不同软件**（`name` 允许碰撞、非身份），故统一按 `bundle_id` 判——查询与增删同时正确。
    ///
    /// ## 已知限制：`declared_origin` 命中即跳过门控（非本次引入）
    ///
    /// `add_or_update_server` 的门控前置条件是「用户在 config 中**无同名声明**」（`declared_origin` 按 **name** 查
    /// ——那是 config-file 域，`mcp.json` 按协议 §9.1 合法 name-keyed）。故用户**已拥有**名为 `N` 的声明时门控整体
    /// 跳过，此时可把该声明的 `bundle_id` 改写成某启用插件 bundled server 的身份。该缝隙**旧实现同样放行**（非本次
    /// 回归），且 bundled 配置 runtime-only、不落 `mcp.json`，冲突止于 manager 注册期的 no-double-open first-wins +
    /// 本地配置诊断（协议 §config-diagnostics），不击穿持久边界。彻底封堵需让门控同时看「声明的身份变更」，属独立议题。
    fn enabled_bundled_ownership(&self) -> Vec<BundledServerRecord> {
        let home = self.skill_home();
        let env = self.config_env();
        // #248 v0.5.1 / #324：project/local 锚**实例 `config_dir`**（与 reconcile/pending/config 快照同源；
        // 此前 `cwd: None` 退回进程 cwd，嵌入宿主漏判）、实例 flag settings 与实例 effective policy（注入
        // 优先，否则实例 env 解析）。
        let declared = self.resolve_instance_settings(env).settings;
        crate::settings::recovery::collect_enabled_bundled_servers(&home, env, &declared)
    }

    /// 列出 MCP 服务器 + 归属 / 生命周期元数据（活跃 inventory）/ List MCP servers with ownership metadata.
    ///
    /// 面向 client（如 `tfrobot-client`）Skill / MCP tab：一次拿到「当前 Computer 有哪些 MCP server + 每条归
    /// 谁（user vs plugin，含 marketplace / plugin / pluginId）+ 能否从普通 MCP tab 编辑 / 启停」，**无需**读
    /// SDK ledger、**无需**解析 plugin manifest、**无需**持内存 ownership map。协议依据 a2c-smcp-protocol
    /// v0.2.3 §4.8（归属 = boot 纯函数、每次可复现；enabled bundled server 进程未拉起也须可查询）。元数据类型
    /// 见 [`crate::inventory`]，**SDK-facing、不进** Agent-facing `client:*` wire。
    ///
    /// 合并两个来源（去重按 **`bundle_id`**，运行期条目优先）：
    /// 1. 运行期已物化集 `self.mcp_servers`——用户配置 server，或 client 经 `reconcile_governance(hooks)` 物化
    ///    的 plugin bundled server；`bundle_id` 命中 ledger 派生 bundled 集 → `managedBy=plugin`，否则 `user`。
    /// 2. ledger 派生的**已启用但尚未物化**的 plugin bundled server（boot `hooks=None` 后即此态）——补入
    ///    inventory 并标 `managedBy=plugin`，满足 §4.8「进程未拉起也可观测」（客户端据此物化或引导 Marketplace）。
    ///
    /// 结果按 `(name, bundle_id)` 双键排序（`self.mcp_servers` 为 `HashMap` 且 `name` 现可合法碰撞，故须以身份键
    /// 兜底 tiebreak 才有稳定可测输出）。**不**含运行期「进程是否
    /// 已启动」状态——那由 [`get_server_status`](Self::get_server_status) 单独提供。
    ///
    /// ## 归属 join key = `bundle_id`（#127）/ ownership join key = bundle_id
    ///
    /// 归属以**软件唯一身份 `bundle_id`** 为 join key（协议 0.3.0 §身份正交性：`name` 是纯 display、允许碰撞、
    /// **永不做键/寻址**）。故两个 display 名相同、`bundle_id` 不同的 server **各自保留身份**：用户声明的那条标
    /// `user`（可从 MCP tab 编辑），插件的那条标 `plugin`（只读）——此前的 name-join 会把用户自己的声明误标
    /// `plugin`（假阳性、只读），且两个 plugin 的同名 bundled server 经首见去重后者身份不出现。
    ///
    /// 与 [`add_or_update_server`](Self::add_or_update_server) / [`remove_server`](Self::remove_server) 的门控
    /// **同源同键**（#126 验收#3）。**可靠的同名冲突拦截仍是安装期职责**（[`install_plugin`](Self::install_plugin)
    /// 经 hooks `existing_server_names` 的冲突门）——#96 pt5「同名返回明确错误」属安装期契约、不在本只读投影范围；
    /// 调用方若需强冲突保证，应经带 hooks 的安装路径拦截，而非依赖本查询。
    pub async fn list_mcp_servers_with_metadata(&self) -> Vec<McpServerWithMetadata> {
        // 由 [`BundledServerRecord`] 纯函数派生 `managedBy=plugin`（§4.8.3）。
        let plugin_ownership = |rec: &BundledServerRecord| McpOwnership::Plugin {
            marketplace: rec.marketplace.clone(),
            plugin: rec.plugin.clone(),
            plugin_id: rec.plugin_id.clone(),
        };

        // ledger 派生的已启用 bundled server（归属纯函数，与 reconcile_governance 同解析视图）。
        // #127：按 **bundle_id** 建索引——归属 join 的键即身份键，与 add/remove 门控同源同键。
        let bundled: HashMap<BundleId, BundledServerRecord> = self
            .enabled_bundled_ownership()
            .into_iter()
            .map(|rec| {
                (
                    crate::mcp_clients::bundle_id::resolve_bundle_id(&rec.config),
                    rec,
                )
            })
            .collect();

        let mut out: Vec<McpServerWithMetadata> = Vec::new();
        let mut materialized: HashSet<BundleId> = HashSet::new();

        // 来源一：运行期已物化 server。`bundle_id` 命中 ledger bundled 集 → plugin，否则 user。
        {
            let servers = self.mcp_servers.read().await;
            for (bundle_id, entry) in servers.iter() {
                let cfg = &entry.config;
                materialized.insert(bundle_id.clone());
                let managed_by = match bundled.get(bundle_id) {
                    Some(rec) => plugin_ownership(rec),
                    None => McpOwnership::User,
                };
                out.push(McpServerWithMetadata::new(
                    cfg.name().to_string(),
                    bundle_id.clone(),
                    cfg.disabled(),
                    managed_by,
                ));
            }
        }

        // 来源二：已启用但尚未物化的 bundled server（不在运行期集 → 补入，标 plugin；§4.8 可观测）。
        for (bundle_id, rec) in &bundled {
            if !materialized.contains(bundle_id) {
                out.push(McpServerWithMetadata::new(
                    rec.config.name().to_string(),
                    bundle_id.clone(),
                    rec.config.disabled(),
                    plugin_ownership(rec),
                ));
            }
        }

        // 按 (name, bundle_id) 排序：`HashMap` 迭代序不定，且 `name` 现可合法碰撞（#127）——须以身份键
        // 兜底 tiebreak，否则同名两条的相对次序不确定、输出不可测。
        out.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.bundle_id.cmp(&b.bundle_id))
        });
        out
    }

    // ── #124：高层 governance snapshot/inventory（SDK-facing，只读）─────────────────
    /// 采集轻量 live 叠加（bundled skills / 已物化 server），供治理快照富化——**不入 revision**。
    ///
    /// bundled skills 从活跃 SKILL registry 按 plugin_id 分组（`source == "marketplace:<mp>"` +
    /// name `"<plugin>:<skill>"` → `"<plugin>@<mp>"`）；materialized 取当前运行期已物化 server 名集。
    /// 均为已缓存读、非阻塞（不发 MCP RPC）。
    async fn governance_overlay(&self) -> GovernanceRuntimeOverlay {
        let mut bundled_skills_by_plugin: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for r in self.skill_registry.read().await.active_refs() {
            if let Some(mp) = r.source.strip_prefix("marketplace:") {
                if let Some((plugin, _)) = r.name.split_once(':') {
                    bundled_skills_by_plugin
                        .entry(format!("{plugin}@{mp}"))
                        .or_default()
                        .push(r.name.clone());
                }
            }
        }
        for v in bundled_skills_by_plugin.values_mut() {
            v.sort();
        }
        // #139：取 **bundle_id**（身份键）——ledger 已迁 bundle_id 数组（`mcpServers`），本集合唯一消费者是
        // 与之求交集（`governance::resolve_governance_snapshot`），两侧须同 bundle_id 域。`self.mcp_servers`
        // 已按 bundle_id 建键，直接取 keys。仅治理展示、不做寻址。
        let materialized_mcp_servers: std::collections::BTreeSet<String> = self
            .mcp_servers
            .read()
            .await
            .keys()
            .map(|b| b.as_str().to_string())
            .collect();
        GovernanceRuntimeOverlay {
            bundled_skills_by_plugin,
            materialized_mcp_servers,
        }
    }

    /// 统一治理快照（Marketplace/plugin 完整列表 + 详情）/ unified governance snapshot（#124）。
    ///
    /// 面向集成 client（GUI/Tauri）：**只经本 `Computer` + [`crate::governance`] DTO** 即可查询治理状态。
    /// 以本实例注入的 `skill_home` / `config_env` / config directory 解析，**绝不回退宿主 env/home**。只读、
    /// 非阻塞、不隐式 clone/refresh。`installedPlugins` 意图为安装权威；单项损坏 → `Degraded` + diagnostic，
    /// 不吞成空。`list_*` / `get_*` 均由本快照派生，故共享同一状态语义与 `revision`。
    pub async fn governance_snapshot(&self) -> Result<GovernanceSnapshot, GovernanceQueryError> {
        let home = self.skill_home();
        let config_dir = self.config_dir();
        let env = self.config_env();
        // #248 v0.5.1 / #324：治理快照（GUI 的 `list_plugins` / `get_plugin` / `revision` 来源）与运行期/
        // 归属/快照视图**同源**——实例 flag settings 层 + 实例 effective policy（注入 seam 或实例 env 解析）；
        // 否则 flag-only / policy-only 启用的插件会在同一快照内出现自相矛盾，且层切换不 bump revision。
        let policy = self.effective_policy_settings();
        let overlay = self.governance_overlay().await;
        Ok(resolve_governance_snapshot(
            GovernanceArgs {
                cwd: Some(&config_dir),
                env,
                home: Some(&home),
                flag_settings_path: self.normalized_flag_settings_path(),
                managed_mcp_path: self.managed_mcp_path_for_resolution(),
                policy_settings: Some(policy.as_ref()),
                ..Default::default()
            },
            &overlay,
        ))
    }

    /// 列出全部已知 marketplace（含详情）/ list marketplaces（#124）。
    pub async fn list_marketplaces(
        &self,
    ) -> Result<Vec<MarketplaceSnapshot>, GovernanceQueryError> {
        Ok(self.governance_snapshot().await?.marketplaces)
    }

    /// 按名取单个 marketplace（未知 → `None`）/ get one marketplace（#124）。
    pub async fn get_marketplace(
        &self,
        name: &str,
    ) -> Result<Option<MarketplaceSnapshot>, GovernanceQueryError> {
        Ok(self
            .governance_snapshot()
            .await?
            .marketplaces
            .into_iter()
            .find(|m| m.name == name))
    }

    /// 列出 plugin（按 [`ListPluginsOptions`] 过滤）/ list plugins（#124）。
    ///
    /// 默认仅返回已安装项；`include_available=true` 追加 catalog 可用（未安装）项；`marketplace` 限定归属。
    pub async fn list_plugins(
        &self,
        options: ListPluginsOptions,
    ) -> Result<Vec<PluginSnapshot>, GovernanceQueryError> {
        let plugins = self.governance_snapshot().await?.plugins;
        Ok(plugins
            .into_iter()
            .filter(|p| options.include_available || p.status != PluginStatus::Available)
            .filter(|p| {
                options
                    .marketplace
                    .as_deref()
                    .is_none_or(|m| p.marketplace == m)
            })
            .collect())
    }

    /// 按 id（`<plugin>@<marketplace>`）取单个 plugin（未知 → `None`）/ get one plugin（#124）。
    pub async fn get_plugin(
        &self,
        plugin_id: &str,
    ) -> Result<Option<PluginSnapshot>, GovernanceQueryError> {
        Ok(self
            .governance_snapshot()
            .await?
            .plugins
            .into_iter()
            .find(|p| p.id == plugin_id))
    }

    /// 启动 MCP 客户端 / Start MCP client
    pub async fn start_mcp_client(&self, id: &BundleId) -> ComputerResult<()> {
        // #214：先取并发许可——许可覆盖**完整启动事务**（Input 重解析 → manager start 全链），
        // Drop 即释放；排队等待者不持任何生命周期锁，不阻塞 shutdown 排他写锁。
        // 单启/批量/治理恢复共用此门（任意时刻总在途 ≤ 上限；未配置不限流仍计数）。
        let _start_permit = self.mcp_start_gate.acquire().await?;
        let _global_lifecycle = tokio::select! {
            guard = self.mcp_lifecycle_gate.read() => guard,
            _ = self.mcp_start_shutdown.cancelled() => {
                return Err(ComputerError::InvalidState(
                    "MCP startup cancelled because Computer is shutting down".to_string(),
                ));
            }
        };
        self.ensure_mcp_operations_open()?;
        let lifecycle = self.mcp_lifecycle_lock(id);
        let _lifecycle_guard = lifecycle.lock().await;
        let entry = self
            .mcp_servers
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| {
                ComputerError::InvalidConfiguration(format!("Unknown server bundle_id: {id}"))
            })?;
        let raw = entry.config;
        let scope = entry.input_scope;
        let result = {
            let mgr = self.current_manager().await;
            match mgr {
                Some(m) => {
                    m.start_client_by_id_materialized(id, raw.disabled(), || async {
                        // #214：Input 重解析全局串行——并发启动期间只允许一个交互请求在飞
                        //（协议 §5.13 每实际启动重解析；交互式 resolver 不并行打多个提示）。
                        let _input_serial = self.mcp_input_resolve_lock.lock().await;
                        match scope.as_ref() {
                            Some(scope) => {
                                self.render_server_config_with_scope(&raw, Some(scope))
                                    .await
                            }
                            None => self.render_server_config(&raw).await,
                        }
                    })
                    .await
                }
                None => Err(Self::manager_uninit()),
            }
        };
        // Only an actual start changes the tool projection. An idempotent start does not resolve
        // inputs and does not publish a spurious capability revision.
        let started = matches!(&result, Ok(true));
        if started {
            self.on_capability_changed().await;
        }
        // #162：任一 start 成功（真启动或幂等已运行）= 该 bundle 恢复 → 清其全部诊断（保留 SKILL
        // 刷新诊断——它由随后的 eager 首装重新落定，不能被 `Ok` 立即擦除）。
        // 真实操作失败（manager 侧错，非前置 InvalidState 误用）→ 记 Degraded 结构化诊断
        // （部分能力受限；retryable/transient 由启发式补充）。
        match &result {
            Ok(_) => self.status.clear_diagnostics_where(|d| {
                d.target == DiagnosticTarget::Bundle(id.clone()) && !d.code.is_mcp_skill_refresh()
            }),
            Err(e) if !matches!(e, ComputerError::InvalidState(_)) => {
                let (retryable, transient) = classify_recovery(e);
                self.status.record_diagnostic(
                    RuntimeDiagnostic::new(
                        DiagnosticCode::McpStartFailed,
                        DiagnosticSeverity::Degraded,
                        DiagnosticSource::Mcp,
                        DiagnosticOperation::StartClient,
                        DiagnosticTarget::Bundle(id.clone()),
                        format!("{e}"),
                    )
                    .with_recovery(retryable, transient),
                );
            }
            Err(_) => {}
        }
        // #308：start 失败且该 bundle 已不活跃（stale 条目退役后 connect 失败）→ 补标孤儿，
        // 避免其技能继续以「活跃」出现在 get_skills。
        if let Err(error) = &result {
            if !matches!(error, ComputerError::InvalidState(_)) {
                let active = match self.current_manager().await {
                    Some(manager) => manager.is_client_active(id).await,
                    None => false,
                };
                if !active {
                    self.mark_mcp_skills_orphaned_after_disconnect(id);
                }
            }
        }
        // #308：释放生命周期锁/启动许可后再做有界 eager 等待——慢 provider 最多让 start 回执慢 3s，
        // 但不得阻塞同 bundle 的并发 stop/remove（它们需要 per-bundle lifecycle 锁）。
        drop(_lifecycle_guard);
        drop(_global_lifecycle);
        drop(_start_permit);
        if started {
            self.refresh_mcp_skills_after_connect(id).await;
        }
        result.map(|_| ())
    }

    /// 停止单个 MCP 客户端（**bundle_id 寻址**）；返回**是否真的停了** / Stop by bundle_id; returns whether it stopped。
    ///
    /// #141/R4：由 name 寻址改 `&BundleId`——同名两 server 精确起停。
    ///
    /// 🔴 **根治 `stop` 假回执**：旧 `manager.stop_client(name)` 名解析未命中即 `refresh + Ok(())` 谎报成功。
    /// 仅把寻址改成身份键**不足以**根治——CLI 的 `resolve_target` 按 R4 必须放行「0 命中但语法合法的 bundle_id」
    /// （拼错的 server 名几乎总是合法字面量），那条 token 会一路走到这里、对缺席键幂等返回。故本方法**如实上报**
    /// `Ok(true)=确有活跃客户端被停` / `Ok(false)=无活跃客户端、未做任何事`，由调用方（CLI）据此打真实回执。
    pub async fn stop_mcp_client(&self, id: &BundleId) -> ComputerResult<bool> {
        let _global_lifecycle = self.mcp_lifecycle_gate.read().await;
        self.ensure_mcp_operations_open()?;
        let lifecycle = self.mcp_lifecycle_lock(id);
        let _lifecycle_guard = lifecycle.lock().await;
        let result = {
            let mgr = self.current_manager().await;
            match mgr {
                Some(m) => m.stop_client_by_id(id).await,
                None => Err(Self::manager_uninit()),
            }
        };
        // 只有**真停了**才改变工具投影 → 仅此时同步能力（未停到不是能力变化，不广播）。
        if matches!(result, Ok(true)) {
            self.on_capability_changed().await;
            // #308：确认断开 → 文档化窗口内标孤儿（文件保留；再次 start 恢复）。
            self.mark_mcp_skills_orphaned_after_disconnect(id);
        }
        // #162：停成功（真停或幂等无活跃）→ 清该 bundle 的 McpStopFailed（「停止问题」已解决——含
        // 对侧已代停的自愈场景）；真停到还额外清全部（server 有意消停，残留 start/restart 失败均失效）。
        // 真实操作失败 → 记 McpStopFailed（Degraded：能力仍在、到不了 desired 态）。
        match &result {
            Ok(true) => self
                .status
                .clear_diagnostics_where(|d| d.target == DiagnosticTarget::Bundle(id.clone())),
            Ok(false) => self.status.clear_diagnostics_where(|d| {
                d.target == DiagnosticTarget::Bundle(id.clone())
                    && d.code == DiagnosticCode::McpStopFailed
            }),
            Err(e) if !matches!(e, ComputerError::InvalidState(_)) => {
                let (retryable, transient) = classify_recovery(e);
                self.status.record_diagnostic(
                    RuntimeDiagnostic::new(
                        DiagnosticCode::McpStopFailed,
                        DiagnosticSeverity::Degraded,
                        DiagnosticSource::Mcp,
                        DiagnosticOperation::StopClient,
                        DiagnosticTarget::Bundle(id.clone()),
                        format!("{e}"),
                    )
                    .with_recovery(retryable, transient),
                );
            }
            Err(_) => {}
        }
        result
    }

    /// 重启单个 MCP 客户端（**bundle_id 寻址**）/ Restart one MCP client by bundle_id（#141 新增公开 restart）。
    pub async fn restart_mcp_client(&self, id: &BundleId) -> ComputerResult<()> {
        // #214：restart = stop→start 事务，同样占并发许可（在途启动数 ≤ 上限不变量包含 restart。
        let _start_permit = self.mcp_start_gate.acquire().await?;
        let _global_lifecycle = tokio::select! {
            guard = self.mcp_lifecycle_gate.read() => guard,
            _ = self.mcp_start_shutdown.cancelled() => {
                return Err(ComputerError::InvalidState(
                    "MCP startup cancelled because Computer is shutting down".to_string(),
                ));
            }
        };
        self.ensure_mcp_operations_open()?;
        let lifecycle = self.mcp_lifecycle_lock(id);
        let _lifecycle_guard = lifecycle.lock().await;
        let entry = self
            .mcp_servers
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| {
                ComputerError::InvalidConfiguration(format!("Unknown server bundle_id: {id}"))
            })?;
        let raw = entry.config;
        let scope = entry.input_scope;
        let (result, capability_changed) = {
            let mgr = self.current_manager().await;
            match mgr {
                Some(m) => {
                    let was_active = m.is_client_active(id).await;
                    let result = m
                        .restart_client_by_id_materialized(id, raw.disabled(), || async {
                            // #214：Input 重解析全局串行（同 start）。
                            let _input_serial = self.mcp_input_resolve_lock.lock().await;
                            match scope.as_ref() {
                                Some(scope) => {
                                    self.render_server_config_with_scope(&raw, Some(scope))
                                        .await
                                }
                                None => self.render_server_config(&raw).await,
                            }
                        })
                        .await;
                    let is_active = m.is_client_active(id).await;
                    let changed = result.is_ok() || was_active != is_active;
                    (result, changed)
                }
                None => (Err(Self::manager_uninit()), false),
            }
        };
        if capability_changed {
            self.on_capability_changed().await;
        }
        // #162：restart 成功 = 该 bundle 恢复 → 清其全部诊断（保留 SKILL 刷新诊断，由随后 eager
        // 首装重新落定）；失败 → 记 McpRestartFailed（Degraded）。
        match &result {
            Ok(()) => self.status.clear_diagnostics_where(|d| {
                d.target == DiagnosticTarget::Bundle(id.clone()) && !d.code.is_mcp_skill_refresh()
            }),
            Err(e) if !matches!(e, ComputerError::InvalidState(_)) => {
                let (retryable, transient) = classify_recovery(e);
                self.status.record_diagnostic(
                    RuntimeDiagnostic::new(
                        DiagnosticCode::McpRestartFailed,
                        DiagnosticSeverity::Degraded,
                        DiagnosticSource::Mcp,
                        DiagnosticOperation::RestartClient,
                        DiagnosticTarget::Bundle(id.clone()),
                        format!("{e}"),
                    )
                    .with_recovery(retryable, transient),
                );
            }
            Err(_) => {}
        }
        // #308：重启失败且已不再活跃（stop 成功、start 失败）→ 按确认断开标孤儿。
        if result.is_err() {
            let active = match self.current_manager().await {
                Some(manager) => manager.is_client_active(id).await,
                None => false,
            };
            if !active {
                self.mark_mcp_skills_orphaned_after_disconnect(id);
            }
        }
        // #308：释放生命周期锁/启动许可后再做有界 eager 等待（同 start）。
        drop(_lifecycle_guard);
        drop(_global_lifecycle);
        drop(_start_permit);
        if result.is_ok() {
            self.refresh_mcp_skills_after_connect(id).await;
        }
        result
    }

    /// #214：当前**已挂载且未禁用**的 bundle_id 集（批量启动的输入面；CLI/宿主通用）。
    pub(crate) async fn enabled_mcp_bundle_ids(&self) -> Vec<BundleId> {
        self.mcp_servers
            .read()
            .await
            .iter()
            .filter(|(_, entry)| !entry.config.disabled())
            .map(|(bundle_id, _)| bundle_id.clone())
            .collect()
    }

    /// #214：批量启动 MCP 客户端——受 Computer 级并发上限约束，返回**每 bundle_id 的成败**，
    /// 顺序与 `ids` 输入顺序一致（**稳定逐项结果序**，非完成序）；单项失败**不阻塞**其他项
    /// （协议批次接口部分失败健壮，§4.6.5 partial-failure 语义）。
    ///
    /// - 配置了并发上限：结构化并发（`join_all`，无 detached startup task），各启动事务统一过门控；
    /// - 未配置上限：保持既有**逐项串行**语义（与旧 `start_all` 行为一致），仅失败改不中断后续项；
    /// - 幂等保持：重复启动已在运行 server = Ok（不重解析 Input，协议 §5.13）；
    /// - 失败项的诊断由 [`start_mcp_client`](Self::start_mcp_client) 逐项记录（结构化 Degraded）。
    ///
    /// 重叠调用（两个批次交叉/单启与批次并发/治理恢复）共享同一门控：总在途 ≤ 上限。
    pub async fn start_mcp_clients_batch(
        &self,
        ids: &[BundleId],
    ) -> Vec<(BundleId, ComputerResult<()>)> {
        match self.mcp_start_gate.max() {
            Some(_) => {
                // 结构化并发：futures 全部 borrow `self`（Computer 内部字段已 Arc 共享），
                // 无需克隆整台 Computer；join_all 驱动、门控在途限制，完成即隐式收敛（无 detached）。
                futures::future::join_all(ids.iter().map(|id| {
                    let id = id.clone();
                    async move { (id.clone(), self.start_mcp_client(&id).await) }
                }))
                .await
            }
            None => {
                let mut outcomes = Vec::with_capacity(ids.len());
                for id in ids {
                    let result = self.start_mcp_client(id).await;
                    outcomes.push((id.clone(), result));
                }
                outcomes
            }
        }
    }

    /// 启动全部 MCP 客户端（CLI `start all`）/ Start all MCP clients。
    ///
    /// #214：委托 [`start_mcp_clients_batch`](Self::start_mcp_clients_batch)——受同一并发上限约束，
    /// 全部项都会尝试启动（不再「首错即停」），批次收敛后返回**第一个失败**。
    pub async fn start_all_mcp_clients(&self) -> ComputerResult<()> {
        if self.mcp_manager.read().await.is_none() {
            return Err(Self::manager_uninit());
        }
        let bundle_ids = self.enabled_mcp_bundle_ids().await;
        let outcomes = self.start_mcp_clients_batch(&bundle_ids).await;
        let mut first_error = None;
        for (_, outcome) in outcomes {
            if let Err(error) = outcome {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 停止全部 MCP 客户端（CLI `stop all`）/ Stop all MCP clients。
    pub async fn stop_all_mcp_clients(&self) -> ComputerResult<()> {
        let _global_lifecycle = self.mcp_lifecycle_gate.read().await;
        self.ensure_mcp_operations_open()?;
        let result = {
            let mgr = self.current_manager().await;
            match mgr {
                Some(m) => m.stop_all().await,
                None => Err(Self::manager_uninit()),
            }
        };
        if result.is_ok() {
            self.on_capability_changed().await;
            // #308：全部停止 = 全部确认断开 → 各声明 bundle 标孤儿。全量对账放后台（不得让
            // stop_all 等待可能慢的枚举/物化而无限阻塞 shutdown）。
            for bundle_id in self.enabled_mcp_bundle_ids().await {
                self.mark_mcp_skills_orphaned_after_disconnect(&bundle_id);
            }
            // JoinHandle 不 await：显式 drop = detach（shutdown 令牌可取消后台刷新）。
            std::mem::drop(self.skill_refresher.spawn_refresh(None));
        }
        result
    }

    fn manager_uninit() -> ComputerError {
        ComputerError::InvalidState("MCP Manager not initialized".to_string())
    }

    fn ensure_mcp_operations_open(&self) -> ComputerResult<()> {
        if self
            .mcp_operations_open
            .load(std::sync::atomic::Ordering::Acquire)
        {
            Ok(())
        } else {
            Err(ComputerError::InvalidState(
                "MCP lifecycle is booting or shut down".to_string(),
            ))
        }
    }

    fn ensure_mcp_declarations_mutable(&self) -> ComputerResult<()> {
        if self.lifecycle_state() == LifecycleState::Shutdown {
            Err(ComputerError::InvalidState(
                "Computer shutdown is terminal; MCP declarations can no longer be changed"
                    .to_string(),
            ))
        } else {
            Ok(())
        }
    }

    fn mcp_lifecycle_lock(&self, id: &BundleId) -> Arc<Mutex<()>> {
        self.mcp_lifecycle_locks
            .get_or_insert_with(id.clone(), || Mutex::new(()))
    }

    /// 建一个 `MCPServerManager` 并应用本实例的 client factory override（#152 测试接缝）/ new manager.
    ///
    /// 统一 [`boot_up`](Self::boot_up) 与 [`mount_raw`](Self::mount_raw) 惰性建 manager 两处：注入了
    /// [`with_client_factory`](Self::with_client_factory) override 时应用到 manager（hermetic 测试用），否则保持
    /// 真实 `client_factory`。**`change_sender` 仍由 `boot_up` 在调用本方法后单独注入**（本方法不涉及）。
    async fn new_manager(&self) -> MCPServerManager {
        let manager =
            MCPServerManager::with_oauth_credential_store(Arc::clone(&self.oauth_credential_store))
                .with_runtime_status(Arc::clone(&self.status));
        if let Some(factory) = self.client_factory_override.clone() {
            manager.set_client_factory(Some(factory)).await;
        }
        manager
    }

    /// Query OAuth state for a protected remote MCP server.
    pub async fn oauth_status(
        &self,
        bundle_id: &BundleId,
    ) -> Result<crate::oauth::OAuthStatus, crate::oauth::OAuthError> {
        let manager = self.current_manager().await;
        let manager = manager.ok_or(crate::oauth::OAuthError::NotConfigured)?;
        manager.oauth_status(bundle_id).await
    }

    /// Begin Authorization Code + PKCE. The embedding app opens the returned URL.
    ///
    /// This compatibility facade waits for provider discovery. New hosts should use
    /// [`create_oauth_flow`](Self::create_oauth_flow), whose returned handle can be cancelled
    /// before discovery or dynamic registration completes.
    pub async fn begin_oauth(
        &self,
        bundle_id: &BundleId,
        request: crate::oauth::OAuthBeginRequest,
    ) -> Result<crate::oauth::OAuthLaunch, crate::oauth::OAuthError> {
        self.create_oauth_flow(bundle_id, request)
            .await?
            .launch()
            .await
    }

    /// Create and register a cancellable interactive OAuth flow before provider I/O begins.
    pub async fn create_oauth_flow(
        &self,
        bundle_id: &BundleId,
        request: crate::oauth::OAuthBeginRequest,
    ) -> Result<crate::oauth::OAuthFlow, crate::oauth::OAuthError> {
        let manager = self.current_manager().await;
        let manager = manager.ok_or(crate::oauth::OAuthError::NotConfigured)?;
        manager.create_oauth_flow(bundle_id, request).await
    }

    /// Complete the browser callback without starting an SDK-owned listener.
    ///
    /// The returned outcome contains the granted scopes. Expired, mismatched-state, and
    /// mismatched-issuer callbacks remain typed [`crate::oauth::OAuthError`] values.
    pub async fn complete_oauth(
        &self,
        bundle_id: &BundleId,
        callback: crate::oauth::OAuthCallback,
    ) -> Result<crate::oauth::OAuthFlowOutcome, crate::oauth::OAuthError> {
        let flow = {
            let manager = self.current_manager().await;
            let manager = manager.ok_or(crate::oauth::OAuthError::NotConfigured)?;
            manager.oauth_flow_for_callback(bundle_id).await?
        };
        flow.complete(callback).await
    }

    /// Cancel a pending browser flow, delete its PKCE/CSRF state, and return the resulting status.
    pub async fn cancel_oauth(
        &self,
        bundle_id: &BundleId,
        cancellation: crate::oauth::OAuthCancellation,
    ) -> Result<crate::oauth::OAuthFlowOutcome, crate::oauth::OAuthError> {
        let flow = {
            let manager = self.current_manager().await;
            let manager = manager.ok_or(crate::oauth::OAuthError::NotConfigured)?;
            manager.oauth_flow_for_callback(bundle_id).await?
        };
        flow.cancel_compat(cancellation).await
    }

    /// Clear persisted tokens and pending authorization state.
    pub async fn clear_oauth(&self, bundle_id: &BundleId) -> Result<(), crate::oauth::OAuthError> {
        let outcome = {
            let manager = self.current_manager().await;
            let manager = manager.ok_or(crate::oauth::OAuthError::NotConfigured)?;
            manager.clear_oauth_with_outcome(bundle_id).await?
        };

        // The manager commits connection/client/route state before returning. Release its guard
        // before publishing the revision so event consumers always re-query the final projection.
        if outcome.capability_changed {
            self.on_capability_changed().await;
            // #308：OAuth retire = 数据面确认退役 → 标孤儿（重连成功后会恢复）。
            self.mark_mcp_skills_orphaned_after_disconnect(bundle_id);
        }
        Ok(())
    }

    /// #148：MCP 起停**真有变更**后：bump capability revision（§12 R2：改变 Agent-facing 工具投影）
    /// 并（joined 时）向 Office 广播 `server:update_tool_list`（events.md §server:update_tool_list）。
    /// 与 [`McpChangeReactor`] 的 `tools/list_changed` 路径合流——二者皆由 [`broadcast_tool_list_update`] 收口。
    async fn on_capability_changed(&self) {
        self.status.bump_capability();
        broadcast_tool_list_update(&self.socketio_client).await;
    }

    /// 检查 MCP Manager 是否已初始化 / Check if MCP Manager is initialized
    pub async fn is_mcp_manager_initialized(&self) -> bool {
        let manager_guard = self.current_manager().await;
        manager_guard.is_some()
    }

    /// 设置Socket.IO客户端 / Set Socket.IO client
    /// 此方法会替换现有的 client（如果有）并保持强引用
    ///
    /// **protocol#64**：本方法不校验、也不注入 `computer_id`——传入的 client 若未携带身份，
    /// 入房载荷会省略该键，Server 自 v0.5.0 起会以 `400` 拒绝 Computer 入房。正常路径请用
    /// [`Self::connect_socketio`]，由它物化并注入稳定身份。装入无身份 client 时会打
    /// `warn!` 日志（不拒绝，保留既有 API 语义）。
    /// This setter neither validates nor injects `computer_id`; an identity-less client's join is
    /// rejected with `400` by the v0.5.0 server (a `warn!` is logged on install). Use
    /// `connect_socketio` instead.
    pub async fn set_socketio_client(&self, client: Arc<SmcpComputerClient>) -> ComputerResult<()> {
        if !client.has_computer_identity() {
            warn!(
                "set_socketio_client: installed client carries no computer_id; its join_office will \
                 be rejected with 400 by a v0.5.0 server — production connections must use \
                 connect_socketio"
            );
        }
        let gate = Arc::clone(&self.socketio_lifecycle_gate);
        let socketio_client = Arc::clone(&self.socketio_client);
        let status = Arc::clone(&self.status);
        let owner = Arc::clone(&self.socketio_lifecycle_owner);

        // The task owns the candidate and completes the transaction even if its caller drops the
        // returned Future while waiting for the slot or old transport teardown.
        tokio::spawn(async move {
            let _gate = gate.lock().await;
            install_socketio_client_locked(socketio_client, status, owner, client).await
        })
        .await
        .map_err(|error| {
            ComputerError::RuntimeError(format!("Socket.IO installation task failed: {error}"))
        })?
    }

    /// 连接Socket.IO服务器 / Connect to Socket.IO server
    /// socketio-detached 克隆，供 [`SmcpComputerClient`] handler 持有（INT-03 #72）/ socketio-detached clone for handlers.
    ///
    /// 与 [`Clone`] 实现一致地**共享**全部运行态 Arc（manager / tool_history / skill registry /
    /// toolspool / resolvers / inflight 注册表），使 handler 命中与原 Computer **同一**状态——唯独
    /// `socketio_client` 置空（fresh `None`），且去抖器按此 detached 句柄重建，从而**断开** client →
    /// ops → socketio_client → client 的 Arc 环。handler 路径（resolve_blob / get_skill* /
    /// mint / execute_tool_cancellable / acancel_tool）均不经 socketio_client 发包，故置空无副作用。
    ///
    /// `session` 被克隆但 handler 路径**不触碰**它（仅占位满足 struct 完整性）。
    fn clone_for_handlers(&self) -> Self
    where
        S: Clone,
    {
        // detached socketio：handler 持有的 ops 不得反向强引用真正的 client（否则成环）。
        let detached_socketio: Arc<RwLock<Option<Arc<SmcpComputerClient>>>> =
            Arc::new(RwLock::new(None));
        Self {
            // Detached handlers own a fixed identity snapshot, not a public naming handle.
            name: Arc::new(self.name.as_ref().clone()),
            mcp_manager: Arc::clone(&self.mcp_manager),
            inputs: Arc::clone(&self.inputs),
            mcp_servers: Arc::clone(&self.mcp_servers),
            mcp_lifecycle_gate: Arc::clone(&self.mcp_lifecycle_gate),
            mcp_boot_shutdown: Arc::clone(&self.mcp_boot_shutdown),
            mcp_operations_open: Arc::clone(&self.mcp_operations_open),
            mcp_lifecycle_locks: Arc::clone(&self.mcp_lifecycle_locks),
            mcp_start_gate: Arc::clone(&self.mcp_start_gate),
            mcp_start_shutdown: self.mcp_start_shutdown.clone(),
            mcp_input_resolve_lock: Arc::clone(&self.mcp_input_resolve_lock),
            // #147：embed 声明快照是**不可变构造入参**（非运行期状态），MUST 随 clone 保留——否则克隆出的
            // Computer 上跑 #139 回收判据时 embed 面静默消失 → 重开「误回收 embed」缺口。同理 flag 层路径。
            embed_servers: self.embed_servers.clone(),
            mcp_flag_config: self.mcp_flag_config.clone(),
            mcp_flag_config_error: self.mcp_flag_config_error.clone(),
            // #248：flag settings 路径是运行期 readRoots / landingRoot 的 flag 作用域来源——handler 克隆
            // 漏保留会让 wire 路径（client:resolve_path / get_blob）退回 flag-blind（直连生效、wire 不生效）。
            flag_settings_path: self.flag_settings_path.clone(),
            flag_settings_path_error: self.flag_settings_path_error.clone(),
            policy_settings_override: self.policy_settings_override.clone(),
            managed_mcp_path_override: self.managed_mcp_path_override.clone(),
            managed_mcp_path_error: self.managed_mcp_path_error.clone(),
            input_handler: Arc::clone(&self.input_handler),
            auto_connect: self.auto_connect,
            auto_reconnect: self.auto_reconnect,
            client_factory_override: self.client_factory_override.clone(),
            oauth_credential_store: Arc::clone(&self.oauth_credential_store),
            tool_history: Arc::clone(&self.tool_history),
            session: self.session.clone(),
            socketio_client: detached_socketio.clone(),
            socketio_lifecycle_gate: Arc::clone(&self.socketio_lifecycle_gate),
            socketio_lifecycle_owner: Arc::clone(&self.socketio_lifecycle_owner),
            office_rejoin_budget_override: self.office_rejoin_budget_override,
            confirm_callback: self.confirm_callback.clone(),
            skill_registry: Arc::clone(&self.skill_registry),
            skill_home: Arc::clone(&self.skill_home),
            skill_home_override: self.skill_home_override.clone(),
            // 去抖器按 detached socketio 重建：避免 handler 持有的 ops 经去抖器反向引用真 client。
            skill_debouncer: Arc::new(build_skill_debouncer(
                &self.skill_registry,
                &self.skill_home,
                &detached_socketio,
            )),
            skill_refresher: Arc::clone(&self.skill_refresher),
            skill_refresh_shutdown: self.skill_refresh_shutdown.clone(),
            mcp_skill_staging_timeout: self.mcp_skill_staging_timeout,
            skill_watcher: Arc::new(Mutex::new(None)),
            skill_watch_polling: self.skill_watch_polling,
            blob_cache_root_override: self.blob_cache_root_override.clone(),
            blob_thresholds: self.blob_thresholds,
            toolspool_store: Arc::clone(&self.toolspool_store),
            blob_resolvers: Arc::clone(&self.blob_resolvers),
            landing_root: Arc::clone(&self.landing_root),
            blob_upload_store: Arc::clone(&self.blob_upload_store),
            blob_upload_lock: Arc::clone(&self.blob_upload_lock),
            landing_root_override: self.landing_root_override.clone(),
            inflight_tool_tasks: Arc::clone(&self.inflight_tool_tasks),
            // desktop 缓存共享（clone 与本体同一 window:// 集合视图）；通知任务句柄不复制（仅本体持有消费者）。
            desktop_window_uris: Arc::clone(&self.desktop_window_uris),
            mcp_notify_task: Arc::new(Mutex::new(None)),
            // resolver 注入随 clone 保留（handler 路径不渲染 server config，仅占位满足 struct 完整性）。
            input_resolver: self.input_resolver.clone(),
            secret_resolver: self.secret_resolver.clone(),
            // #114 S7：detached 克隆共享同一 RuntimeStatus（观测视图对本体一致）。
            status: Arc::clone(&self.status),
            // #113 S6：config 锚点是构造期 seam，随 clone 保留（handler 路径不 mutate config，占位满足完整性）。
            config_dir: self.config_dir.clone(),
            // #121：User-config env 上下文亦是构造期 seam，随 clone 保留（实例上下文对 detached 克隆一致）。
            config_env: self.config_env.clone(),
        }
    }

    /// 建立 Socket.IO 连接 / Establish the Socket.IO connection.
    ///
    /// #86：连接面鉴权唯一走 `options.auth_payload`（Socket.IO auth dict）；`options.headers` 仅路由。
    ///
    /// **protocol#64 副作用与错误**：首次连接会物化 / 复用持久化身份 `computer_id`
    /// （写 `$XDG_CONFIG_HOME/a2c/computer-id`，回退 `~/.config/a2c/computer-id`；见
    /// [`crate::identity`]），并在每次 `server:join_office` 原样携带。身份文件损坏 / 不可读 /
    /// 无法创建时返回 [`ComputerError::IdentityStore`]——这是**本地**错误（不上 wire），且重试
    /// 不会自愈；嵌入式宿主应将其视为启动致命错误，而非可重试的传输层瞬态错误。
    /// Protocol #64 side effect and error: the first connect materializes/reuses the persisted
    /// `computer_id` and every join carries it. A corrupt/unreadable identity yields a local
    /// [`ComputerError::IdentityStore`] — treat it as fatal, not as a retryable transport error.
    ///
    /// **取消语义 / Cancellation**：取消本 future（如宿主用 `timeout` 包裹后超时）**不会**中止
    /// 后台建连任务——detached 任务仍会继续完成握手 → `install`，并持续持有生命周期门（默认
    /// 至 [`DEFAULT_NAMESPACE_CONNECT_TIMEOUT`] 即 30s）。期间 `reset_computer_id` /
    /// `disconnect_socketio` / `shutdown` 可能被阻塞到该时限；取消后是否真的安装成功，只能以
    /// [`Self::has_socketio_client`] 或后续调用的返回值判定，不能假定已中止。
    /// Cancelling this future does not abort the detached connect task, which keeps the lifecycle
    /// gate until it installs (default up to 30s namespace timeout).
    pub async fn connect_socketio(&self, url: &str, options: ConnectOptions) -> ComputerResult<()>
    where
        S: Clone + 'static,
    {
        // protocol#64：身份读取与连接安装同在**生命周期临界区**内，与 `reset_computer_id` /
        // `disconnect_socketio` 串行——否则 reset 的「检查槽位为空 → 原子替换」与 connect 读取
        // 身份之间存在 check-then-act 窗口。
        //
        // **取消安全**：用 `lock_owned` 取得所有权守卫并**移入 spawn 任务**。若守卫留在本函数
        // 栈上，宿主以 `timeout` 取消外层 future 后门会随之释放，而 detached 的 connect 任务仍会
        // 读旧身份并 install——期间 reset 可成功并把槽位换成新身份，随后旧 client 被装回。
        let lifecycle_guard = Arc::clone(&self.socketio_lifecycle_gate).lock_owned().await;
        if self.status.state() == LifecycleState::Shutdown {
            return Err(ComputerError::InvalidState(
                "Computer is shut down".to_string(),
            ));
        }

        // protocol#64（v0.5.0）：首次连接物化 / 复用稳定身份 `computer_id`。
        // 持久化不可读 / 损坏 / 无法创建 ⇒ fail-fast（`IdentityStore`），**不**回落临时值——
        // CLI 据此以非零退出码终止启动。
        //
        // 必须先于 manager 前置检查：`boot_up` 失败时 manager 可能仍为 None，若先检查 manager
        // 就会以 `InvalidState` 掩盖身份存储的启动致命错误。
        let computer_id = crate::identity::load_or_create_computer_id(self.config_env()).await?;
        info!(
            identity_path = %crate::identity::computer_id_path(self.config_env()).display(),
            "Using persisted Computer identity"
        );

        // 确保管理器已初始化 / Ensure manager is initialized
        let _manager_check = {
            let manager_guard = self.current_manager().await;
            match manager_guard.as_ref() {
                Some(_m) => {
                    // Manager 已初始化
                    // Manager is initialized
                    true
                }
                None => {
                    return Err(ComputerError::InvalidState(
                        "MCP Manager not initialized. Please add and start servers first."
                            .to_string(),
                    ));
                }
            }
        };

        // 解析 headers 字符串为 HashMap / Parse headers string into HashMap
        let parsed_headers = options.headers.as_deref().map(parse_headers_string);

        // INT-03 #72：共享**真实** manager（修复历史 throwaway `MCPServerManager::new()` bug——旧码给
        // socket client 传空 manager，使 on_tool_call / on_get_resources 命中空注册表），并经
        // `computer_ops` 注入 socketio-detached 的 [`ComputerHandlerOps`]，让 blob/skill/cancel handler
        // 能调 resolve_blob / get_skill* / mint / execute_tool_cancellable / acancel_tool。
        // Create Socket.IO client via Builder (threading namespace through).
        let ops: Arc<dyn ComputerHandlerOps> = Arc::new(self.clone_for_handlers());
        let office_rejoin_budget = self
            .office_rejoin_budget_override
            .unwrap_or(options.office_rejoin_budget);
        let mut builder = SmcpComputerClientBuilder::new(
            url,
            self.mcp_manager.clone(),
            self.name.as_ref().clone(),
            self.inputs.clone(),
        )
        .namespace(options.namespace)
        .namespace_connect_timeout(options.namespace_connect_timeout)
        .office_rejoin_budget(office_rejoin_budget)
        .computer_ops(ops)
        .computer_id(computer_id);
        // #201：动态 Provider 优先；未配置时保留 #86 静态 auth dict 行为。
        if let Some(provider) = options.auth_provider {
            builder = builder.auth_provider(provider);
        } else if let Some(payload) = options.auth_payload {
            builder = builder.auth_payload(payload);
        }
        if let Some(h) = parsed_headers {
            builder = builder.headers(h);
        }
        let socketio_client = Arc::clone(&self.socketio_client);
        let status = Arc::clone(&self.status);
        let owner = Arc::clone(&self.socketio_lifecycle_owner);
        // 取消安全：所有权守卫**移入任务**，任务存活期间一直持有生命周期门直到 install 完成。
        // 外层 future 被 `timeout` 取消时门不会随之释放，reset 只能等落后台任务结束再判定。
        tokio::spawn(async move {
            let _lifecycle_guard = lifecycle_guard;
            let client = Arc::new(builder.connect().await?);
            install_socketio_client_locked(socketio_client, status, owner, client).await
        })
        .await
        .map_err(|error| {
            ComputerError::RuntimeError(format!("Socket.IO connection task failed: {error}"))
        })??;

        info!(
            "Connected to SMCP server at {} with computer name: {}",
            url, self.name
        );

        Ok(())
    }

    /// #148：底层 transport 断开 + 清空 `socketio_client` 槽（`disconnect_socketio` / `shutdown` 共用，
    /// 同根 bug 统一收口）。
    ///
    /// 取写锁；若槽内有 client，先调底层 transport disconnect（发 Socket.IO DISCONNECT 包并关 transport；
    /// 持写锁跨 await，与 `join_office`/`leave_office` 持读锁跨 await 同构——`tf-rust-socketio` 的 `Client`
    /// 背后 reader 后台任务持克隆，仅 Drop 用户句柄**不会**关 transport，必须显式 `disconnect()`），
    /// 完成后置 `None`，包括关闭帧发送失败。幂等：槽已空 → no-op。
    ///
    /// 发送失败仍上抛 Err，但底层已终止 reader/重连任务，不能把已退役 client 留作当前连接。
    /// membership/lifecycle 在底层 await 前失效；若调用方在 await 期间取消，槽仍保留供重试清理。
    async fn close_socketio_transport(&self) -> ComputerResult<()> {
        let mut socketio_ref = self.socketio_client.write().await;
        retire_socketio_slot(&mut socketio_ref).await
    }

    /// 断开Socket.IO连接 / Disconnect Socket.IO
    pub async fn disconnect_socketio(&self) -> ComputerResult<()> {
        let _socketio_lifecycle = self.socketio_lifecycle_gate.lock().await;
        // #148：自身完成底层 transport disconnect（不再仅置 None）。Client 在第一个 await 前以
        // 当前连接租约迁移到 Started；这里不能在释放 slot 写锁后再次直接写共享状态，否则并发安装的
        // replacement client 可能刚进入 Connected/JoinedOffice 又被旧 disconnect 覆盖。
        self.close_socketio_transport().await?;
        info!("Disconnected from server");
        Ok(())
    }

    /// protocol#64：重置 Computer 稳定身份（生成新 UUID 并**原子替换**持久化文件）。
    ///
    /// 身份在一条连接内不可变（协议 MUST）：**连接中调用返回 [`ComputerError::InvalidState`]**，
    /// 调用方须先 [`Self::disconnect_socketio`]；重置后以**新连接**入房才会生效。CLI
    /// `identity reset` 已编排「退房 → 断开 → 重置 → 重连 → 回房」。
    ///
    /// Resets the persisted identity. Rejected while connected; the new value only takes effect on
    /// a new connection.
    pub async fn reset_computer_id(&self) -> ComputerResult<String> {
        // 与 connect / disconnect 共用生命周期临界区：消除「检查槽位为空 → 替换身份」与并发
        // `connect_socketio` 之间的 check-then-act 窗口（连接读身份在门内，本方法在同一门内）。
        let _lifecycle_gate = self.socketio_lifecycle_gate.lock().await;
        if self.has_socketio_client().await {
            return Err(ComputerError::InvalidState(
                "Cannot reset computer identity while connected; disconnect first".to_string(),
            ));
        }
        crate::identity::reset_computer_id(self.config_env()).await
    }

    /// Join using the specified identity, rejecting a name different from the connection's.
    /// To use a different identity, create a Computer and connection with that name.
    /// The CLI manages connection replacement when `socket join` changes the name.
    pub async fn join_office(&self, office_id: &str, computer_name: &str) -> ComputerResult<()> {
        let socketio_ref = self.socketio_client.read().await;
        if let Some(ref client) = *socketio_ref {
            // 直接使用 Arc<SmcpComputerClient>，不需要 upgrade
            // Use Arc<SmcpComputerClient> directly, no need to upgrade
            client.join_office_as(office_id, computer_name).await?;
            return Ok(());
        }
        Err(ComputerError::InvalidState(
            "Socket.IO client not connected".to_string(),
        ))
    }

    /// 离开办公室 / Leave office
    pub async fn leave_office(&self) -> ComputerResult<()> {
        let socketio_ref = self.socketio_client.read().await;
        if let Some(ref client) = *socketio_ref {
            // 直接使用 Arc<SmcpComputerClient>，不需要 upgrade
            // Use Arc<SmcpComputerClient> directly, no need to upgrade
            // #234：目标在 client 的 office_operation 临界区内解析（confirmed → desired），
            // 重连回房退避期间退房可取消重试，且不会被并发换房带偏到错误房号。
            client.leave_current_office().await?;
            return Ok(());
        }
        Err(ComputerError::InvalidState(
            "Socket.IO client not connected".to_string(),
        ))
    }

    /// #234：一次性提示——最近一次显式 join 失败是否取消了待回放的自动回房意图。
    #[cfg(feature = "cli")]
    pub(crate) async fn take_rejoin_intent_cancelled(&self) -> bool {
        let socketio = self.socketio_client.read().await;
        match socketio.as_ref() {
            Some(client) => client.take_rejoin_intent_cancelled().await,
            None => false,
        }
    }

    /// 发送配置更新通知 / Emit config update notification
    pub async fn emit_update_config(&self) -> ComputerResult<()> {
        let socketio_ref = self.socketio_client.read().await;
        if let Some(ref client) = *socketio_ref {
            // 直接使用 Arc<SmcpComputerClient>，不需要 upgrade
            // Use Arc<SmcpComputerClient> directly, no need to upgrade
            client.emit_update_config().await?;
            return Ok(());
        }
        Err(ComputerError::InvalidState(
            "Socket.IO client not connected".to_string(),
        ))
    }

    /// 关闭Computer / Shutdown computer
    pub async fn shutdown(&self) -> ComputerResult<()> {
        info!("Shutting down Computer: {}", self.name);
        let _boot_shutdown = self.mcp_boot_shutdown.lock().await;
        // #214：**先关启动门**——排队等待许可的启动事务即刻失败（不再接纳新任务）；
        // 已在途事务（已持许可 + 已持 `mcp_lifecycle_gate` 读门）由下方写锁天然等待收敛，
        // 之后 manager close 不会与在途启动竞争（无进程遗留）。
        self.mcp_start_gate.close();
        self.mcp_start_shutdown.cancel();
        // #318：停机取消所有后台 SKILL 刷新（惰性 / 通知 / 生命周期触发）与孤儿计时器。
        self.skill_refresh_shutdown.cancel();
        // Linearize terminal shutdown before any new candidate can be installed. A connect/set
        // transaction that won the gate first is completed and then closed below; one that starts
        // later observes Shutdown and tears down its candidate instead of publishing it.
        let _socketio_lifecycle = self.socketio_lifecycle_gate.lock().await;
        let _lifecycle_gate = self.mcp_lifecycle_gate.write().await;
        self.mcp_operations_open
            .store(false, std::sync::atomic::Ordering::Release);

        // #114 S7：**在拆除资源之前**即进入 Shutdown 终态并闸断观测事件流（契约 §4.7「shutdown 开始即阻断 stale
        // callbacks / emissions」）。放在开头而非结尾——否则若下方 `stop_all().await?` 失败提前 return，闸门将永不
        // engage、状态卡在非终态。`enter_shutdown` 幂等：发唯一终态 `LifecycleChanged(Shutdown)` 后所有后续
        // transition/emit/bump 均 no-op。
        self.status.enter_shutdown();

        // #106：先停 MCP 变化通知消费者，避免其在 manager stop 期间仍反应残留通知。
        self.stop_mcp_notify_consumer().await;

        // INT-01 #68：停 SKILL watcher + 关去抖器（防停机竞态遗留任务）/ stop watcher + close debouncer。
        {
            let mut guard = self.skill_watcher.lock().await;
            if let Some(mut watcher) = guard.take() {
                watcher.stop();
            }
        }
        self.skill_debouncer.aclose().await;

        // #148：先关底层 transport（与 disconnect_socketio 同根 bug 收口），再停 MCP——二者独立、锁不冲突
        // （socketio_client vs mcp_manager；close_socketio_transport 返回前已释放其 W 锁）。**先**关 transport
        // 保证下方 `manager.stop_all().await?` 失败早返时 transport 不泄漏到进程退出（原序置 None 在 stop_all
        // 之后，失败即漏）。notify 消费者已在上方停掉，期间无 reactor emit。
        if let Err(e) = self.close_socketio_transport().await {
            warn!(error = %e, "transport disconnect during shutdown failed, skipped");
        }

        // #178：take 置 None 后**立即释放写锁**（临时 guard 语句结束即 drop），`close()`（rmcp teardown，
        // 可能无界）全程无锁进行——不再被在途调用持有的读锁阻塞，也不阻塞在途调用。终端态语义保持：
        // mcp_manager 立即置 None，后续读者瞬时得 "not initialized"；并发变异已由 mcp_boot_shutdown /
        // mcp_lifecycle_gate 排他。
        let manager = self.mcp_manager.write().await.take();
        if let Some(manager) = manager {
            // 防御性收口：无论监控由谁经公开 `start_health_monitor` 启动，shutdown 前停止，
            // 防后台重连继续骚扰关闭中的实例（#186 事件接线一并覆盖 monitor 触发的状态变化）。
            manager.stop_health_monitor().await;
            manager.close().await?;
        }

        info!("Computer {} shutdown successfully", self.name);
        Ok(())
    }
}

// 实现Clone以供内部使用 / Implement Clone for internal use
impl<S: Session + Clone> Clone for Computer<S> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            mcp_manager: Arc::clone(&self.mcp_manager),
            inputs: Arc::clone(&self.inputs),
            mcp_servers: Arc::clone(&self.mcp_servers),
            mcp_lifecycle_gate: Arc::clone(&self.mcp_lifecycle_gate),
            mcp_boot_shutdown: Arc::clone(&self.mcp_boot_shutdown),
            mcp_operations_open: Arc::clone(&self.mcp_operations_open),
            mcp_lifecycle_locks: Arc::clone(&self.mcp_lifecycle_locks),
            mcp_start_gate: Arc::clone(&self.mcp_start_gate),
            mcp_start_shutdown: self.mcp_start_shutdown.clone(),
            mcp_input_resolve_lock: Arc::clone(&self.mcp_input_resolve_lock),
            // #147：embed 声明快照是**不可变构造入参**（非运行期状态），MUST 随 clone 保留——否则克隆出的
            // Computer 上跑 #139 回收判据时 embed 面静默消失 → 重开「误回收 embed」缺口。同理 flag 层路径。
            embed_servers: self.embed_servers.clone(),
            mcp_flag_config: self.mcp_flag_config.clone(),
            mcp_flag_config_error: self.mcp_flag_config_error.clone(),
            // #248：公开 Clone 同样是 handler/宿主持有的 Computer 句柄——flag settings 路径 MUST 保留，
            // 否则 clone 出的实例运行期退回 flag-blind（与 clone_for_handlers 同一条不变量）。
            flag_settings_path: self.flag_settings_path.clone(),
            flag_settings_path_error: self.flag_settings_path_error.clone(),
            policy_settings_override: self.policy_settings_override.clone(),
            managed_mcp_path_override: self.managed_mcp_path_override.clone(),
            managed_mcp_path_error: self.managed_mcp_path_error.clone(),
            input_handler: Arc::clone(&self.input_handler),
            auto_connect: self.auto_connect,
            auto_reconnect: self.auto_reconnect,
            client_factory_override: self.client_factory_override.clone(),
            oauth_credential_store: Arc::clone(&self.oauth_credential_store),
            tool_history: Arc::clone(&self.tool_history),
            session: self.session.clone(),
            socketio_client: Arc::clone(&self.socketio_client),
            socketio_lifecycle_gate: Arc::clone(&self.socketio_lifecycle_gate),
            socketio_lifecycle_owner: Arc::clone(&self.socketio_lifecycle_owner),
            office_rejoin_budget_override: self.office_rejoin_budget_override,
            confirm_callback: self.confirm_callback.clone(),
            // Public Clone is another handle to the same Computer lifecycle. All resources that
            // boot creates and shutdown tears down must therefore share the exact cleanup handles.
            skill_registry: Arc::clone(&self.skill_registry),
            skill_home: Arc::clone(&self.skill_home),
            skill_home_override: self.skill_home_override.clone(),
            skill_debouncer: Arc::clone(&self.skill_debouncer),
            skill_refresher: Arc::clone(&self.skill_refresher),
            skill_refresh_shutdown: self.skill_refresh_shutdown.clone(),
            mcp_skill_staging_timeout: self.mcp_skill_staging_timeout,
            skill_watcher: Arc::clone(&self.skill_watcher),
            skill_watch_polling: self.skill_watch_polling,
            blob_cache_root_override: self.blob_cache_root_override.clone(),
            blob_thresholds: self.blob_thresholds,
            toolspool_store: Arc::clone(&self.toolspool_store),
            blob_resolvers: Arc::clone(&self.blob_resolvers),
            // #195：put_blob 落盘根与上传 store 为整机运行态——clone 命中同一 Arc。
            landing_root: Arc::clone(&self.landing_root),
            blob_upload_store: Arc::clone(&self.blob_upload_store),
            blob_upload_lock: Arc::clone(&self.blob_upload_lock),
            landing_root_override: self.landing_root_override.clone(),
            // 取消注册表属**共享态**：clone 体与原 Computer 须命中同一表，否则跨 clone 的 acancel_tool 失效。
            inflight_tool_tasks: Arc::clone(&self.inflight_tool_tasks),
            // desktop 缓存与通知消费者均属整机运行态，任一公开 handle shutdown 都须可确定性清理。
            desktop_window_uris: Arc::clone(&self.desktop_window_uris),
            mcp_notify_task: Arc::clone(&self.mcp_notify_task),
            // resolver 注入随 clone 保留（handler 路径不渲染 server config，仅占位满足 struct 完整性）。
            input_resolver: self.input_resolver.clone(),
            secret_resolver: self.secret_resolver.clone(),
            // #114 S7：status 共享（clone 与本体同一观测视图）。
            status: Arc::clone(&self.status),
            // #113 S6：config 锚点构造期 seam，随 clone 保留。
            config_dir: self.config_dir.clone(),
            // #121：User-config env 上下文构造期 seam，随 clone 保留。
            config_env: self.config_env.clone(),
        }
    }
}

/// Socket.IO handler 所需的 Computer 操作（非泛型 trait 对象，INT-03 #72）/ Computer ops for socketio handlers.
///
/// `socketio_client.rs` 的 `SmcpComputerClient` 是**非泛型** struct（其在 `Computer<S>` 中以
/// `Arc<SmcpComputerClient>` 存储），故不能直接持 `Computer<S>`。本 trait 把 handler 所需的 Computer
/// 操作**类型擦除**为 `Arc<dyn ComputerHandlerOps>`，由 [`Computer::clone_for_handlers`] 的
/// socketio-detached 克隆充当——克隆共享全部运行态 Arc（manager / toolspool / resolvers / skill
/// registry / inflight 注册表），故 handler 与原 Computer 命中同一状态；唯独 `socketio_client` 被置空以
/// **断开 Arc 环**（client → ops → socketio_client → client）。handler 路径均不经 socketio_client 发包。
///
/// 各方法为对 [`Computer`] 同名 inherent 方法的纯委托，无逻辑重复。
#[async_trait]
pub(crate) trait ComputerHandlerOps: Send + Sync {
    /// Raw desired MCP declarations joined with current runtime status / protocol config view.
    async fn get_computer_config_servers(&self) -> ComputerResult<serde_json::Value>;
    /// 解析 blob 句柄（toolspool / skill / path）→ 可切片描述符 / resolve a blob handle。
    async fn resolve_blob(&self, handle: &str) -> Result<ResolvedBlob, BlobHandleError>;
    /// `client:resolve_path`：九步管线解析并铸造 path 句柄 / resolve a local path（4020 core）。
    async fn resolve_read_path(&self, path: &str) -> Result<ResolvedPath, PathResolveError>;
    /// 活跃 SKILL 列表（排除孤儿）/ active SKILL refs。
    async fn get_skills(&self) -> Vec<A2CSkillRef>;
    /// 按 name 查活跃 SKILL / lookup an active SKILL by name。
    async fn get_skill_ref(&self, name: &str) -> Option<A2CSkillRef>;
    /// 沙箱解析 SKILL 包内资源 → 字节视图 / sandbox-resolve a SKILL resource。
    fn read_skill_resource(
        &self,
        skill_ref: &A2CSkillRef,
        rel_path: Option<&str>,
    ) -> Result<SkillResourceView, SkillSandboxError>;
    /// 铸造 toolspool blob 句柄（写 `.blobspool`）/ mint a toolspool blob handle。
    async fn mint_toolspool_handle(
        &self,
        payload: &[u8],
        mime: &str,
    ) -> Result<String, BlobMintError>;
    /// blob 阈值（inline / too_large / chunk_max）/ blob thresholds。
    fn blob_thresholds(&self) -> BlobThresholds;
    /// 处理单个 `client:put_blob` 块（首块/后续/末块统一入口，v0.4.0 #195）/ handle one put_blob chunk。
    async fn put_blob_chunk(&self, req: &PutBlobReq) -> Result<PutBlobRet, ErrorPayload>;
    /// 可取消执行工具调用（取消/超时写结果级 meta）/ cancellable tool-call execution。
    async fn execute_tool_cancellable(
        &self,
        req_id: &str,
        tool_name: &str,
        parameters: serde_json::Value,
        timeout: Option<f64>,
    ) -> ComputerResult<CallToolResult>;
    /// fire 在途调用的取消令牌（响应 `notify:tool_call_cancel`）/ fire an in-flight cancel token。
    async fn acancel_tool(&self, req_id: &str) -> bool;
}

#[async_trait]
impl<S: Session + 'static> ComputerHandlerOps for Computer<S> {
    async fn get_computer_config_servers(&self) -> ComputerResult<serde_json::Value> {
        Computer::get_computer_config_servers(self).await
    }
    async fn resolve_blob(&self, handle: &str) -> Result<ResolvedBlob, BlobHandleError> {
        Computer::resolve_blob(self, handle).await
    }
    async fn resolve_read_path(&self, path: &str) -> Result<ResolvedPath, PathResolveError> {
        Computer::resolve_read_path(self, path).await
    }
    async fn get_skills(&self) -> Vec<A2CSkillRef> {
        // #308：wire 路径触发 per-source 惰性首装（协议 §7/§8.4），超时返回当前活跃集合。
        Computer::get_skills_with_lazy_discovery(self).await
    }
    async fn get_skill_ref(&self, name: &str) -> Option<A2CSkillRef> {
        Computer::get_skill_ref(self, name).await
    }
    fn read_skill_resource(
        &self,
        skill_ref: &A2CSkillRef,
        rel_path: Option<&str>,
    ) -> Result<SkillResourceView, SkillSandboxError> {
        Computer::read_skill_resource(self, skill_ref, rel_path)
    }
    async fn mint_toolspool_handle(
        &self,
        payload: &[u8],
        mime: &str,
    ) -> Result<String, BlobMintError> {
        Computer::mint_toolspool_handle(self, payload, mime).await
    }
    fn blob_thresholds(&self) -> BlobThresholds {
        Computer::blob_thresholds(self)
    }
    async fn put_blob_chunk(&self, req: &PutBlobReq) -> Result<PutBlobRet, ErrorPayload> {
        Computer::put_blob_chunk(self, req).await
    }
    async fn execute_tool_cancellable(
        &self,
        req_id: &str,
        tool_name: &str,
        parameters: serde_json::Value,
        timeout: Option<f64>,
    ) -> ComputerResult<CallToolResult> {
        Computer::execute_tool_cancellable(self, req_id, tool_name, parameters, timeout).await
    }
    async fn acancel_tool(&self, req_id: &str) -> bool {
        Computer::acancel_tool(self, req_id).await
    }
}

/// 高优先级 overlay（#324 三审）：按字段区分语义。
///
/// - **policy-only**（`allowedMcpServers` / `deniedMcpServers`）：`high` 原样整体替换（空数组也会清空
///   caller 旧名单）——白名单/拒绝名单必须按 policy 原样生效，caller 不得扩宽白名单或撤销拒绝项。
/// - **其余多 scope 共享字段**（`disabledMcpjsonServers` / `enabledMcpjsonServers` / `readRoots` /
///   `enabledPlugins` / `extraKnownMarketplaces` 等）：沿用 [`merge_read`](crate::settings::scope::merge_read)
///   读合并语义（对象递归深合并、数组低前拼接去重、标量/类型变化 high 覆盖）。高优先级不能静默丢弃低层
///   共享安全项——例如 caller 已禁用 `audit-mcp`，flag/policy 层再写另一串或空数组，仍须保留原禁用。
fn overlay_high_precedence(
    field: &str,
    low: &serde_json::Value,
    high: &serde_json::Value,
) -> serde_json::Value {
    if POLICY_ONLY_FIELDS.contains(&field) {
        high.clone()
    } else {
        crate::settings::scope::merge_read(low, high)
    }
}

/// 将 layer 中指定键（`keys=None` = 整层）以字段感知高优先级语义并入 `out`。
fn overlay_layer_keys_high_precedence(
    out: &mut serde_json::Map<String, serde_json::Value>,
    layer: &serde_json::Map<String, serde_json::Value>,
    keys: Option<&[&str]>,
) {
    for (key, value) in layer {
        if let Some(keys) = keys {
            if !keys.contains(&key.as_str()) {
                continue;
            }
        }
        let next = match out.get(key) {
            Some(existing) => overlay_high_precedence(key, existing, value),
            None => value.clone(),
        };
        out.insert(key.clone(), next);
    }
}

/// #267 审查 🟡1 / #324 / 复审：用实例受信层覆盖调用方传入的 `declared`：
/// - **policy-only 名单清理（仅注入 seam 激活时）**：`policy_override_active=true`（实例经
///   [`Computer::with_policy_settings`] 注入，含 empty/partial）时先剥离 caller 自带的
///   `allowedMcpServers` / `deniedMcpServers`——它们只可能来自 caller 自己的（可能过期的）policy
///   视图，实例 effective policy 是唯一权威；实例 policy 层显式提供时才重新插入（整值替换，含空数组
///   清空）。未注入时保持既有 public 行为（caller declared 自带 policy-only 名单继续生效，#169 兼容），
///   ambient Policy 层非空时仍按最高优先级整值替换对应键。
/// - `Flag`：受信安全/声明字段（`enabledPlugins`、`extraKnownMarketplaces`、
///   `disabledMcpjsonServers` / `enabledMcpjsonServers` / `enableAllProjectMcpServers`）`merge_read`
///   合并覆盖 caller declared——flag-blind caller 不能绕过 flag 禁用/启用或声明面；共享数组只增不减，
///   下层禁用不被高优先级清空。
/// - `Policy`：最高安全层——整层按字段感知语义 overlay：policy-only 名单整值替换；其余字段 `merge_read`
///   合并（对象深合并、共享数组并集、标量覆盖）。caller 旧白名单被 policy 原样取代，policy 取消项不残留；
///   policy 空层等价于「无 policy 规则」，不会让 caller 旧 policy-only 名单复活。
///
/// 无 flag/policy 意见时调用方视图仍保持权威（policy-only 字段除外：已由实例 effective policy 接管）。
fn overlay_instance_trusted_overrides(
    declared: &serde_json::Map<String, serde_json::Value>,
    scope_layers: &[(SettingsScope, serde_json::Map<String, serde_json::Value>)],
    policy_override_active: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = declared.clone();
    if policy_override_active {
        for field in POLICY_ONLY_FIELDS {
            out.remove(*field);
        }
    }
    for (scope, layer) in scope_layers {
        match scope {
            SettingsScope::Flag => overlay_layer_keys_high_precedence(
                &mut out,
                layer,
                Some(&[
                    FIELD_ENABLED_PLUGINS,
                    FIELD_EXTRA_KNOWN_MARKETPLACES,
                    FIELD_DISABLED_MCPJSON_SERVERS,
                    FIELD_ENABLED_MCPJSON_SERVERS,
                    FIELD_ENABLE_ALL_PROJECT_MCP,
                ]),
            ),
            SettingsScope::Policy if !layer.is_empty() => {
                overlay_layer_keys_high_precedence(&mut out, layer, None);
            }
            _ => {}
        }
    }
    out
}

/// 从 settings 五层合并视图解析 `landingRoot`（§7 config-first；project 供给已被 schema 过滤）。
///
/// 与 python `landing_root` 属性同构：`~` 前缀经 [`expand_home`](crate::skills::home::expand_home)
/// 展开（尊重注入 env，保持 hermetic）；非字符串 / 空值 → `None`（fail-closed）。
///
/// `flag_settings_path`（`--settings <file>`）非 `None` 时 flag 层一并参与合并——flag 是
/// `landingRoot` 的受信 scope（protocol#65，rust-sdk#248）。**缓存语义保持**：`Computer::landing_root`
/// 仍是「已解析且已配置 → 进程内缓存；未配置 → 每次重查」，运行期改 settings 的生效时机不变。
fn resolve_landing_root_settings(
    config_dir: &std::path::Path,
    env: Option<&EnvMap>,
    flag_settings_path: Option<&Path>,
    policy_settings: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<PathBuf> {
    // #248 v0.5.1 / #324：与 instance settings / readRoots 共用同一五层解析配方——policy 注入优先，
    // 否则按实例 env 现解析（不再各点拼装产生两套 policy 层）。
    let resolved =
        resolve_settings_with_policy(Some(config_dir), env, flag_settings_path, policy_settings);
    let raw = resolved.settings.get(FIELD_LANDING_ROOT)?.as_str()?;
    if raw.trim().is_empty() {
        return None;
    }
    Some(crate::skills::home::expand_home(raw.trim(), env))
}

/// flag 层路径归一失败的诊断文案（构造期 builder / 一次性 CLI 共用）。
///
/// `kind`：`"flag settings"` / `"mcp config"`；`disabled_note`：`"flag scope disabled"` /
/// `"flag MCP layer disabled"`。保持 `… is unusable (…); … (fail-closed)` 形状，防多处文案/名词漂移。
pub(crate) fn flag_path_diagnostic(
    kind: &str,
    raw: &Path,
    reason: &str,
    disabled_note: &str,
) -> String {
    format!(
        "⚠ {kind} path {} is unusable ({reason}); {disabled_note} (fail-closed)",
        raw.display()
    )
}

/// 构造期归一 **flag 层文件路径**（`--settings` / `--mcp-config`）：成功 → 绝对路径；失败 → 原因
/// （调用方 fail-closed 置 `None`）。
///
/// 规则：
/// - 空路径 → 失败；非 UTF-8 → 无 `~` 语义，直接绝对化（失败则报错）。
/// - 前导 `~` / `~/...` / `~\...`（Windows 写法，对齐 python `expanduser`）：**注入 env 优先、进程
///   env 次之**；每套 env 内 Windows `USERPROFILE` 优先、`HOME` 次之（对齐 python
///   `ntpath.expanduser`），POSIX 只读 `HOME`（不读 `USERPROFILE`；空白视同未设置）。全部为空 →
///   失败（**不得**退回相对串或 `<cwd>/~/...`——否则 cwd 下可由仓库植入的路径会被当成受信 flag 层）。
/// - `~user`（前导 `~` 但不是 `~` / `~/` / `~\`）：rust 无 NSS expanduser → 显式失败，不静默锚到
///   `<cwd>/~user`。
/// - 其它（含中段 `~` 的合法相对路径，如 `conf/~/flag.json`）：中段 `~` 只是普通字符，按构造期 cwd
///   绝对化。
///
/// 对齐 python `Computer._absolute_path`：flag 文件的读取（每次请求按 settings cwd 解析）、拒绝集
/// 条目与合并视图必须始终指向**同一文件**；相对路径在宿主 `chdir` 后会漂移。`std::path::absolute`
/// 不访问文件系统、不跟随符号链接；读取期由 canonicalize / dev+ino 身份兜底，安全语义不受影响。
pub(crate) fn normalize_flag_path(
    path: &Path,
    env: Option<&EnvMap>,
) -> Result<PathBuf, &'static str> {
    normalize_flag_path_with(
        path,
        home_lookup(env).as_deref(),
        home_lookup(None).as_deref(),
    )
}

/// [`normalize_flag_path`] 的纯逻辑体（HOME 显式注入，覆盖无/空 HOME 三分支测试）。
fn normalize_flag_path_with(
    path: &Path,
    injected_home: Option<&str>,
    process_home: Option<&str>,
) -> Result<PathBuf, &'static str> {
    let Some(raw) = path.to_str() else {
        // 非 UTF-8：无 `~` 语义，直接绝对化。
        return std::path::absolute(path).map_err(|_| "path cannot be absolutized");
    };
    if raw.trim().is_empty() {
        return Err("empty path");
    }
    let expanded = if raw == "~" {
        PathBuf::from(
            non_empty(injected_home)
                .or_else(|| non_empty(process_home))
                .ok_or("`~` cannot be expanded: HOME/USERPROFILE is unset or empty")?,
        )
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        // Windows 客户端常见 `~\flag.json`（python `expanduser` 同样识别）；POSIX 下 `~/` 为主，
        // `~\` 统一按 `~` 展开（跨端一致，不当作字面文件名）。
        let home = non_empty(injected_home)
            .or_else(|| non_empty(process_home))
            .ok_or("`~` cannot be expanded: HOME/USERPROFILE is unset or empty")?;
        Path::new(home).join(rest.trim_start_matches(['/', '\\']))
    } else if raw.starts_with('~') {
        return Err("`~user` form is not supported; use an absolute path or `~/...`");
    } else {
        // 中段 `~`（如 `conf/~/flag.json`）是普通字符，不是展开语法。
        PathBuf::from(raw)
    };
    std::path::absolute(&expanded).map_err(|_| "path cannot be absolutized")
}

/// 取非空 HOME（空白视同未设置）；Windows 下 `USERPROFILE` 优先（对齐 python `ntpath.expanduser`）。
fn home_lookup(env: Option<&EnvMap>) -> Option<String> {
    home_lookup_with(env, cfg!(windows))
}

/// [`home_lookup`] 的平台可注入体。
///
/// Windows：**`USERPROFILE` 优先**，`HOME` 次之（对齐 python `ntpath.expanduser`）；POSIX：只读
/// `HOME`（不读 `USERPROFILE`，对齐 python posixpath）。
///
/// 有意**不**消费 `HOMEDRIVE`+`HOMEPATH`（python `ntpath.expanduser` 在 `USERPROFILE` 缺失时的
/// 兜底更宽）；本 SDK 的 flag 层路径契约只认上表两键，缺失即 fail-closed，不猜驱动器组合。
fn home_lookup_with(env: Option<&EnvMap>, windows: bool) -> Option<String> {
    let lookup = |name: &str| match env {
        Some(map) => map.get(name).cloned(),
        None => std::env::var(name).ok(),
    };
    if windows {
        non_blank(lookup("USERPROFILE")).or_else(|| non_blank(lookup("HOME")))
    } else {
        non_blank(lookup("HOME"))
    }
}

/// 字符串值去空白后非空才算可用 / trim and treat blank as unset.
fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|raw| raw.trim().to_string())
        .filter(|trimmed| !trimmed.is_empty())
}

/// `HOME` 值非空白才算可用 / treat blank HOME as unset.
fn non_empty(home: Option<&str>) -> Option<&str> {
    home.filter(|value| !value.trim().is_empty())
}

/// 构造一次请求的授权快照（读根 + 固定拒绝集）。
///
/// 空 `readRoots` 直接返回空策略（fail-closed；第 2 步即 forbidden），不构造拒绝集——避免
/// `skill_home()` 之外的额外副作用与无谓 stat。非空时把接线层已知位置注入拒绝集：
/// SKILL Home、blob 缓存根、`.tfrobot` 治理目录及其具体文件（硬链接身份兜底）。
// 私有策略装配函数：参数即调用点已持有的快照各分量，拆结构体只会多一层搬运。
#[allow(clippy::too_many_arguments)]
fn build_path_access_policy(
    roots: Vec<ReadRoot>,
    config_dir: &Path,
    env: Option<&EnvMap>,
    skill_home: PathBuf,
    blob_cache_root: PathBuf,
    landing_root: Option<PathBuf>,
    flag_mcp_config: Option<&Path>,
    flag_settings_file: Option<&Path>,
    platform: PathPlatform,
) -> PathAccessPolicy {
    if roots.is_empty() {
        return PathAccessPolicy {
            roots,
            protected: ProtectedPaths::default(),
        };
    }

    let mut extra = vec![skill_home, blob_cache_root];
    let governance_dir = config_dir.join(crate::settings::TFROBOT_DIRNAME);
    extra.push(governance_dir.clone());
    // 具体文件一并注入：硬链接到 `.tfrobot/mcp.json` 时路径前缀失效，只有文件身份能挡。
    for name in [
        crate::settings::PROJECT_SETTINGS_FILENAME,
        crate::settings::LOCAL_SETTINGS_FILENAME,
        crate::settings::MCP_CONFIG_FILENAME,
        crate::settings::MCP_LOCAL_CONFIG_FILENAME,
    ] {
        let candidate = governance_dir.join(name);
        if candidate.exists() {
            extra.push(candidate);
        }
    }
    if let Some(flag_mcp_config) = flag_mcp_config {
        extra.push(flag_mcp_config.to_path_buf());
    }
    // flag 层 settings.json（`--settings`）与 `--mcp-config` 同属 flag scope 文件对：可含 readRoots /
    // landingRoot / 治理声明，必须在拒绝集内（与 python `_build_protected_paths` 对齐，rust-sdk#248）。
    if let Some(flag_settings_file) = flag_settings_file {
        extra.push(flag_settings_file.to_path_buf());
    }

    let protected = build_protected_paths(&extra, landing_root.as_deref(), env, platform);
    PathAccessPolicy { roots, protected }
}

/// #148：joined 时向 Office 广播 `server:update_tool_list`（events.md §server:update_tool_list）。
///
/// Computer 的显式 MCP start/stop/restart/all（经 [`Computer::on_capability_changed`]）与
/// [`McpChangeReactor`] 的 `tools/list_changed` 路径合流于此——单一广播出口，消除重复。`slot` 为 Computer
/// 与 reactor 共享的 socketio 客户端槽。未连接/未加入 → [`SmcpComputerClient::emit_update_tool_list`]
/// 内部 `office_id` guard 静默 no-op（不发旧 Office 消息）；emit 失败仅 `debug` 日志、不上抛（本地能力变更
/// 已成功，协议重试归 SDK 观测层，业务 client 不承担）。
async fn broadcast_tool_list_update(slot: &Arc<RwLock<Option<Arc<SmcpComputerClient>>>>) {
    if let Some(client) = slot.read().await.clone() {
        if let Err(e) = client.emit_update_tool_list().await {
            debug!(error = %e, "emit_update_tool_list failed, skipped");
        }
    }
}

/// MCP 运行期变化的单一反应器（#106）：把一条 [`McpServerNotification`] 转成对应的刷新/emit 动作。
///
/// **持锁/断环设计**：持 `Weak` 管理器 cell —— 变化通知的 sender 存于 `MCPServerManager.change_tx`，消费任务
/// 持 `rx`；若 reactor 强持 manager cell，则 sender 永不 drop → `rx` 永不关闭 → 消费任务泄漏。用 `Weak` 让
/// Computer drop 时 manager cell（连同所有 sender）随之释放，`rx` 关闭、消费任务自然退出。socketio / skill /
/// desktop 缓存不含 sender，强持无环。由 `boot_up` 构建并移入消费任务；`Computer::handle_mcp_notification`
/// 也即时构建等价 reactor（供测试/直调）。
struct McpChangeReactor {
    /// `Weak` 管理器 cell（断开 sender 自持环，见类型注释）。
    manager: Weak<RwLock<Option<MCPServerManager>>>,
    /// Shared runtime event/revision holder. It contains no MCP notification sender, so retaining
    /// it in the reactor does not recreate the manager/channel ownership cycle described above.
    status: Arc<RuntimeStatus>,
    socketio_client: Arc<RwLock<Option<Arc<SmcpComputerClient>>>>,
    skill_refresher: Arc<McpSkillRefresher>,
    desktop_window_uris: Arc<RwLock<HashSet<String>>>,
}

impl McpChangeReactor {
    /// 反应一条 MCP 变化通知。协议映射（events.md §server:update_* / desktop.md / skill.md §8）：
    /// - `tools/list_changed` → 刷新完整工具投影，真实变化后 bump capability + emit tool list；
    /// - `resources/list_changed` → desktop 集合去抖 emit + MCP 源 skill 重挂（去抖 emit_update_skills）；
    /// - `resources/updated{uri}` → `window://` 直接刷桌面 / `skill://` 重挂该源 / 其它忽略。
    async fn handle(&self, notif: McpServerNotification) {
        match notif.kind {
            McpChangeKind::ToolListChanged => self.on_tool_list_changed().await,
            McpChangeKind::ResourceListChanged => {
                // 一条 resources/list_changed 同时驱动 desktop 与 skill 两条链（skill.md §8.1 / desktop.md）。
                self.on_desktop_maybe_changed().await;
                // #308（协议 §5）：成功完成的全量列表是**移除**权威——缺席技能 unregister（非孤儿）；
                // 失败/超时的 source 保留既有 refs。由刷新引擎按 per-server 结果收敛。
                self.on_skills_changed(None).await;
            }
            McpChangeKind::ResourceUpdated { uri } => {
                self.on_resource_updated(notif.server.as_str(), &uri).await
            }
        }
    }

    /// #308：Computer↔MCP 传输层确认变化 → 断开标孤儿（文档化窗口内）/ 重连 scoped 首装恢复孤儿。
    async fn on_connection_state_changed(&self, bundle_id: &str, connected: bool) {
        let Ok(bundle_id) = BundleId::try_from(bundle_id.to_string()) else {
            return;
        };
        // 连接状态变化即新代际：旧刷新结果不得回写。
        self.skill_refresher.bump_generation(bundle_id.as_str());
        self.skill_refresher.clear_enumerated(bundle_id.as_str());
        if connected {
            // 重连成功：scoped eager 首装放独立任务——不得在消费者内联 await 长物化，否则会推迟
            // 随后的 connected=false 并越过孤儿标记的 300ms 文档化窗口。#318：统一经
            // `spawn_refresh` 启停（shutdown 可取消）。
            std::mem::drop(
                self.skill_refresher
                    .spawn_refresh(Some(bundle_id.to_string())),
            );
        } else {
            // 确认断开快速路径：不 await 刷新，立即安排文档化窗口内的孤儿标记。
            self.skill_refresher.schedule_orphan(bundle_id);
        }
    }

    async fn on_tool_list_changed(&self) {
        // Commit the refreshed route/definition projection before publishing the revision. Event
        // consumers can therefore call Computer::status/get_available_tools immediately and see
        // the new state. MCP list_changed is only an invalidation hint: duplicate hints with an
        // identical projection must not advance the monotonic capability revision or reload Office.
        let projection_changed = if let Some(mgr_cell) = self.manager.upgrade() {
            let guard = mgr_cell.read().await;
            if let Some(mgr) = guard.as_ref() {
                match mgr.refresh_tool_mapping_with_outcome().await {
                    Ok(outcome) => outcome.projection_changed,
                    Err(e) => {
                        warn!(error = %e, "refresh_tool_mapping on tools/list_changed failed");
                        return;
                    }
                }
            } else {
                return;
            }
        } else {
            return;
        };

        if projection_changed {
            self.status.bump_capability();
            self.emit_tool_list().await;
        } else {
            debug!("Agent-facing tool projection unchanged, skip capability revision and emit");
        }
    }

    async fn on_desktop_maybe_changed(&self) {
        let Some(windows) = self.collect_window_uris().await else {
            return;
        };
        // 集合去抖：仅 window:// URI 集合变化才 emit（desktop.md §变化检测）。
        let changed = {
            let mut cache = self.desktop_window_uris.write().await;
            if *cache != windows {
                *cache = windows;
                true
            } else {
                false
            }
        };
        if changed {
            self.emit_desktop().await;
        } else {
            debug!("window:// set unchanged, skip server:update_desktop");
        }
    }

    /// `bundle_id`（server 唯一身份，非 display 名——#127）给定则仅重挂该 server；None 则全量。
    ///
    /// #308：统一走刷新引擎——枚举/物化不在 reactor 内持 `mcp_manager` 读锁；仅 registry 实际变化才
    /// `mark_skills_dirty`（去抖 emit_update_skills）。
    async fn on_skills_changed(&self, bundle_id: Option<&str>) {
        // 诊断由刷新引擎统一落 RuntimeStatus。刷新放到独立任务，避免慢 provider 阻塞消费者、
        // 推迟连接断开事件与孤儿窗口。#318：统一经 `spawn_refresh` 启停（shutdown 可取消）。
        std::mem::drop(
            self.skill_refresher
                .spawn_refresh(bundle_id.map(str::to_string)),
        );
    }

    /// `bundle_id` = 通知来源 server 的唯一身份（[`McpServerNotification::server`]，#127）。
    async fn on_resource_updated(&self, bundle_id: &str, uri: &str) {
        if uri.starts_with("window://") {
            // 内容级更新：直接刷桌面（不比集合，降延迟）；同步刷新集合缓存避免后续集合比较误判。
            if let Some(windows) = self.collect_window_uris().await {
                *self.desktop_window_uris.write().await = windows;
            }
            self.emit_desktop().await;
        } else if uri.starts_with("skill://") {
            self.on_skills_changed(Some(bundle_id)).await;
        } else {
            debug!(
                uri,
                "resources/updated for non-window/non-skill URI, ignored"
            );
        }
    }

    /// 汇总所有活跃 server 的 `window://` URI 集合（manager 不可达 → None，调用方跳过）。
    async fn collect_window_uris(&self) -> Option<HashSet<String>> {
        let mgr_cell = self.manager.upgrade()?;
        let guard = mgr_cell.read().await;
        let mgr = guard.as_ref()?;
        Some(
            mgr.list_all_windows(None)
                .await
                .into_iter()
                .map(|(_, r)| r.uri.to_string())
                .collect(),
        )
    }

    async fn emit_tool_list(&self) {
        // #148：与 Computer 显式 start/stop 路径合流于同一广播函数（DRY）。
        broadcast_tool_list_update(&self.socketio_client).await;
    }

    async fn emit_desktop(&self) {
        if let Some(client) = self.socketio_client.read().await.clone() {
            if let Err(e) = client.emit_update_desktop().await {
                debug!(error = %e, "emit_update_desktop failed, skipped");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_clients::manager::test_support::{bid, inject_err_tools, inject_tools};
    use crate::mcp_clients::model::{
        CommandInput, MCPServerConfig, MCPServerInput, PickStringInput, PickStringOption,
        PromptStringInput, StdioServerConfig, StdioServerParameters,
    };
    use std::sync::atomic::AtomicBool;

    /// #234：默认预算 60s（覆盖 socket.io 45s 回收窗口并留一次尝试余量），且 Debug 暴露字段。
    #[test]
    fn connect_options_default_office_rejoin_budget_is_60s() {
        let options = ConnectOptions::default();
        assert_eq!(
            options.office_rejoin_budget,
            std::time::Duration::from_secs(60)
        );
        assert!(format!("{options:?}").contains("office_rejoin_budget"));
    }

    struct FakeSocketIoInstallClient {
        active: AtomicBool,
        claim_succeeds: bool,
        activate_succeeds: bool,
        disconnect_fails: bool,
        disconnect_calls: AtomicU64,
        released: AtomicBool,
        deactivated: AtomicBool,
    }

    impl FakeSocketIoInstallClient {
        fn new(active: bool) -> Self {
            Self {
                active: AtomicBool::new(active),
                claim_succeeds: true,
                activate_succeeds: true,
                disconnect_fails: false,
                disconnect_calls: AtomicU64::new(0),
                released: AtomicBool::new(false),
                deactivated: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl SocketIoInstallClient for FakeSocketIoInstallClient {
        fn has_active_runtime_lifecycle(
            &self,
            _status: &Arc<RuntimeStatus>,
            _owner: &Arc<StdMutex<u64>>,
        ) -> bool {
            self.active.load(Ordering::Acquire)
        }

        fn claim_runtime_lifecycle(
            &self,
            _status: Arc<RuntimeStatus>,
            _owner: Arc<StdMutex<u64>>,
            _token: u64,
        ) -> bool {
            self.claim_succeeds
        }

        fn activate_runtime_lifecycle(&self, _token: u64) -> bool {
            if self.activate_succeeds {
                self.active.store(true, Ordering::Release);
            }
            self.activate_succeeds
        }

        fn release_runtime_lifecycle_claim(&self, _token: u64) {
            self.released.store(true, Ordering::Release);
        }

        fn deactivate_runtime_lifecycle(&self) {
            self.active.store(false, Ordering::Release);
            self.deactivated.store(true, Ordering::Release);
        }

        async fn disconnect_transport(&self) -> ComputerResult<()> {
            self.disconnect_calls.fetch_add(1, Ordering::AcqRel);
            if self.disconnect_fails {
                Err(ComputerError::RuntimeError(
                    "injected Socket.IO teardown failure".to_string(),
                ))
            } else {
                Ok(())
            }
        }
    }

    type InstallTestState<C> = (
        Arc<RwLock<Option<Arc<C>>>>,
        Arc<RuntimeStatus>,
        Arc<StdMutex<u64>>,
    );

    fn install_test_state<C>(current: Option<Arc<C>>) -> InstallTestState<C> {
        (
            Arc::new(RwLock::new(current)),
            Arc::new(RuntimeStatus::new()),
            Arc::new(StdMutex::new(0)),
        )
    }

    #[tokio::test]
    async fn socketio_same_arc_fast_path_rejects_inactive_lease() {
        let client = Arc::new(FakeSocketIoInstallClient::new(false));
        let (slot, status, owner) = install_test_state(Some(Arc::clone(&client)));

        let result = install_socketio_client_locked(slot, status, owner, client).await;

        assert!(matches!(result, Err(ComputerError::InvalidState(_))));
    }

    #[tokio::test]
    async fn socketio_install_teardown_failure_clears_retired_slot_and_releases_candidate() {
        let previous = Arc::new(FakeSocketIoInstallClient {
            disconnect_fails: true,
            ..FakeSocketIoInstallClient::new(true)
        });
        let candidate = Arc::new(FakeSocketIoInstallClient::new(false));
        let (slot, status, owner) = install_test_state(Some(Arc::clone(&previous)));

        let result = install_socketio_client_locked(
            Arc::clone(&slot),
            status,
            owner,
            Arc::clone(&candidate),
        )
        .await;

        assert!(result.is_err());
        assert!(slot.read().await.is_none());
        assert!(previous.deactivated.load(Ordering::Acquire));
        assert_eq!(candidate.disconnect_calls.load(Ordering::Acquire), 1);
        assert!(candidate.released.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn socketio_install_activation_failure_leaves_no_retired_slot_value() {
        let previous = Arc::new(FakeSocketIoInstallClient::new(true));
        let candidate = Arc::new(FakeSocketIoInstallClient {
            activate_succeeds: false,
            ..FakeSocketIoInstallClient::new(false)
        });
        let (slot, status, owner) = install_test_state(Some(Arc::clone(&previous)));

        let result = install_socketio_client_locked(
            Arc::clone(&slot),
            status,
            owner,
            Arc::clone(&candidate),
        )
        .await;

        assert!(matches!(result, Err(ComputerError::RuntimeError(_))));
        assert!(slot.read().await.is_none());
        assert!(previous.deactivated.load(Ordering::Acquire));
        assert_eq!(candidate.disconnect_calls.load(Ordering::Acquire), 1);
        assert!(candidate.released.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn test_computer_creation() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        assert_eq!(computer.name(), "test_computer");
        assert!(computer.auto_connect);
        assert!(computer.auto_reconnect);
    }

    // ── #114 S7：runtime status / revision / events ──────────────────────────────

    #[tokio::test]
    async fn status_reflects_loaded_desired_state() {
        // 未 boot：manager=None → 活跃/工具计数 0；但 status 仍反映**已声明** desired MCP 集（构造注入）。
        let mut declared = HashMap::new();
        declared.insert("srv-a".to_string(), user_stdio_server97("srv-a"));
        declared.insert("srv-b".to_string(), user_stdio_server97("srv-b"));
        let computer = Computer::new(
            "c",
            SilentSession::new("s"),
            None,
            Some(declared),
            false,
            false,
        );

        let snap = computer.status().await;
        assert_eq!(snap.lifecycle, LifecycleState::Created);
        assert_eq!(snap.mcp_servers, 2, "已声明 desired MCP 集");
        assert_eq!(snap.active_mcp_servers, 0, "未 boot → 无活跃进程");
        assert_eq!(snap.tools, 0);
        assert_eq!(snap.skills, 0);
        assert_eq!(snap.config_revision, 0);
        assert_eq!(snap.capability_revision, 0);
        assert!(snap.last_error.is_none());
        assert!(snap.degraded_reason.is_none());
    }

    #[tokio::test]
    async fn tool_list_refresh_error_preserves_revision_event_and_routes() {
        let bundle_id = bid("srv");
        let manager = MCPServerManager::new();
        manager
            .initialize(vec![user_stdio_server97("srv")])
            .await
            .expect("initialize manager");
        let input_schema: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({"type": "object"})).unwrap();
        inject_tools(
            &manager,
            &bundle_id,
            vec![rmcp::model::Tool::new(
                "stable".to_string(),
                "stable tool",
                std::sync::Arc::new(input_schema),
            )],
        )
        .await;
        manager
            .refresh_tool_mapping()
            .await
            .expect("initial route refresh");
        inject_err_tools(&manager, &bundle_id).await;

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        *computer.mcp_manager.write().await = Some(manager);
        let before = computer.status().await;
        assert_eq!(before.tools, 1);
        let mut events = computer.subscribe_events();

        computer
            .handle_mcp_notification(McpServerNotification {
                server: bundle_id,
                kind: McpChangeKind::ToolListChanged,
            })
            .await;

        assert_eq!(computer.capability_revision(), before.capability_revision);
        assert_eq!(computer.status().await.tools, 1, "old routes must survive");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), events.recv())
                .await
                .is_err(),
            "failed refresh must not publish a capability event"
        );
    }

    /// #162：boot 代际清除——Boot 源残留诊断在**下一次** boot 开场被清（重启语义从裸字符串
    /// `set_last_error(None)` 等价升级为按键控源清除）。
    #[tokio::test]
    async fn boot_up_clears_stale_boot_diagnostics() {
        use crate::diagnostics::{
            DiagnosticCode, DiagnosticOperation, DiagnosticSeverity, DiagnosticSource,
            DiagnosticTarget, RuntimeDiagnostic,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_dir(tmp.path().join("config"))
            .with_config_env(EnvMap::new());
        // 预埋一条上一轮的 Boot 源诊断（模拟 boot 失败后的重试场景）。
        computer.status.record_diagnostic(RuntimeDiagnostic::new(
            DiagnosticCode::BootManagerInitFailed,
            DiagnosticSeverity::Error,
            DiagnosticSource::Boot,
            DiagnosticOperation::InitializeManager,
            DiagnosticTarget::Runtime,
            "previous boot failed",
        ));
        assert_eq!(
            computer.status().await.last_error.as_deref(),
            Some("previous boot failed")
        );

        computer.boot_up().await.unwrap();

        let snap = computer.status().await;
        assert!(
            snap.diagnostics
                .iter()
                .all(|d| d.source != DiagnosticSource::Boot),
            "boot 开场清 Boot 源残留：{:?}",
            snap.diagnostics
        );
        assert!(snap.last_error.is_none(), "Error 级残留投影随之消失");
        assert_eq!(snap.lifecycle, LifecycleState::Started);
    }

    /// #147/#139：`Clone` / `clone_for_handlers` MUST 保留 frozen embed 声明快照——否则克隆出的 Computer 上
    /// 跑回收判据时 embed 面静默消失、重开「误回收 embed」缺口（隔离复审 🟡1）。embed 是不可变构造入参、
    /// 非运行期状态，随 clone 存续（同 `name`）。
    #[test]
    fn clone_preserves_frozen_embed_declaration_147() {
        let cfg: MCPServerConfig = serde_json::from_value(serde_json::json!({
            "type": "stdio", "name": "host-srv", "server_parameters": {"command": "e"}
        }))
        .unwrap();
        let mut servers = HashMap::new();
        servers.insert("host-srv".to_string(), cfg);
        let comp = Computer::new(
            "c",
            SilentSession::new("s"),
            None,
            Some(servers),
            false,
            false,
        );
        assert_eq!(comp.embed_servers.len(), 1, "构造入参入 frozen embed 快照");
        let cloned = comp.clone();
        assert_eq!(
            cloned.embed_servers.len(),
            1,
            "clone MUST 保留 embed 声明面（#147 连坐防线随 clone 存续）"
        );
    }

    /// #139 回归（隔离复审 🔴#2）：`non_plugin_declared_bundle_ids` MUST 以**实例 config_dir** 锚定 project/local
    /// （非进程 cwd）——否则 `with_config_dir` 嵌入宿主在 `<config_dir>/.tfrobot/mcp.json` 声明的用户 server 看不见，
    /// 其 durable(project) 声明会在 plugin uninstall/disable 时被误判「非用户声明」而连坐停摘（「永不连坐」）。
    #[test]
    fn non_plugin_declared_anchors_project_at_config_dir_139() {
        let tmp = tempfile::TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        // 在 config_dir 的 project mcp.json 声明用户 server。
        let mcp = crate::settings::mcp_config::workdir_mcp_config_path(&proj);
        std::fs::create_dir_all(mcp.parent().unwrap()).unwrap();
        std::fs::write(
            &mcp,
            r#"{"servers":{"user-owned":{"type":"stdio","server_parameters":{"command":"u"}}}}"#,
        )
        .unwrap();

        let comp = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(&proj);
        // 隔离 user scope（XDG → 空临时目录，防读到真实 ~/.config）。
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        );
        let set = comp.non_plugin_declared_bundle_ids(&home, Some(&env));
        let want = crate::mcp_clients::bundle_id::resolve_bundle_id(
            &serde_json::from_value(serde_json::json!({
                "type":"stdio","name":"user-owned","server_parameters":{"command":"u"}
            }))
            .unwrap(),
        );
        assert!(
            set.contains(&want),
            "config_dir 的 project 声明用户 server MUST 入非-plugin 集（永不连坐）；实际: {set:?}"
        );
    }

    /// #325 八次复审 🟡11：直接调用 `non_plugin_declared_bundle_ids`（不依赖 REPL preflight 早退）——
    /// 损坏的 `known_marketplaces.json` / `installed_plugins_intent.json` 字节不变、零 `.corrupt-*` 备份；
    /// 结果包含 flag / embed / project / local 四层声明（无 Plugin origin）。
    #[test]
    fn non_plugin_declared_reads_declaration_layers_without_touching_corrupt_ledgers_325() {
        use crate::mcp_clients::bundle_id::resolve_bundle_id;
        use crate::settings::store::{installed_plugins_intent_path, known_marketplaces_path};

        let tmp = tempfile::TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg).unwrap();
        let project_path = crate::settings::mcp_config::workdir_mcp_config_path(&proj);
        let local_path = crate::settings::mcp_config::workdir_mcp_local_config_path(&proj);
        std::fs::create_dir_all(project_path.parent().unwrap()).unwrap();
        std::fs::write(
            &project_path,
            r#"{"servers":{"project-srv":{"type":"stdio","server_parameters":{"command":"p"}}}}"#,
        )
        .unwrap();
        std::fs::write(
            &local_path,
            r#"{"servers":{"local-srv":{"type":"stdio","server_parameters":{"command":"l"}}}}"#,
        )
        .unwrap();
        let flag_file = tmp.path().join("flag-mcp.json");
        std::fs::write(
            &flag_file,
            r#"{"servers":{"flag-srv":{"type":"stdio","server_parameters":{"command":"f"}}}}"#,
        )
        .unwrap();
        let mk = |name: &str| -> MCPServerConfig {
            serde_json::from_value(serde_json::json!({
                "type": "stdio",
                "name": name,
                "server_parameters": {"command": "x"}
            }))
            .unwrap()
        };
        let mut embed = HashMap::new();
        embed.insert("embed-srv".to_string(), mk("embed-srv"));

        let known = known_marketplaces_path(Some(&home), None);
        let intent = installed_plugins_intent_path(Some(&home), None);
        let corrupt_known = b"{corrupt-known-ledger".to_vec();
        let corrupt_intent = b"{corrupt-intent-ledger".to_vec();
        std::fs::write(&known, &corrupt_known).unwrap();
        std::fs::write(&intent, &corrupt_intent).unwrap();
        let home_entries = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&home)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let before_entries = home_entries();
        assert_eq!(before_entries.len(), 2, "{before_entries:?}");

        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        let comp = Computer::new(
            "c",
            SilentSession::new("s"),
            None,
            Some(embed),
            false,
            false,
        )
        .with_config_dir(&proj)
        .with_config_env(env.clone())
        .with_mcp_flag_config(&flag_file)
        .with_skill_home(&home);

        let set = comp.non_plugin_declared_bundle_ids(&home, Some(&env));
        let want: std::collections::HashSet<_> =
            ["flag-srv", "embed-srv", "project-srv", "local-srv"]
                .into_iter()
                .map(|name| resolve_bundle_id(&mk(name)))
                .collect();
        assert_eq!(
            set, want,
            "非-plugin 集合应恰含 flag/embed/project/local 四层声明（不含 Plugin origin）"
        );
        assert_eq!(
            std::fs::read(&known).unwrap(),
            corrupt_known,
            "known_marketplaces 字节不变"
        );
        assert_eq!(
            std::fs::read(&intent).unwrap(),
            corrupt_intent,
            "intent 字节不变"
        );
        assert_eq!(
            home_entries(),
            before_entries,
            "不得生成 .corrupt-* 备份/新文件"
        );
        assert!(
            before_entries
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "{before_entries:?}"
        );
    }

    /// #151 Part 2：Computer facade `preflight_mcp_servers`（零写）+ `import_mcp_servers`（落 `Local`）。
    /// 守 facade 的 `WriteScope::Local` 硬编不被误改（config 层测试不因 facade 改默认 scope 而红）+ 内容变 bump。
    #[test]
    fn computer_facade_preflight_and_import_lands_local_151() {
        let tmp = tempfile::TempDir::new().unwrap();
        let proj = tmp.path().join("proj");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        );
        let comp = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(&proj)
            .with_config_env(env)
            .with_skill_home(&home);

        let srv: MCPServerConfig = serde_json::from_value(serde_json::json!({
            "type": "stdio", "name": "facade-srv", "server_parameters": {"command": "x"}
        }))
        .unwrap();

        // preflight facade：零写、预测 planned（Local）、干净。
        let tfrobot = proj.join(".tfrobot");
        let pre = comp
            .preflight_mcp_servers(std::slice::from_ref(&srv))
            .unwrap();
        assert!(!tfrobot.exists(), "preflight facade MUST 零写");
        assert!(
            pre.is_clean(),
            "合法 server preflight 应干净（实得 {:?}）",
            pre.diagnostics
        );
        assert!(pre
            .planned
            .iter()
            .any(|p| p.name == "facade-srv" && p.scope == WriteScope::Local));

        // import facade：落 Local（mcp.local.json 非 mcp.json）+ 内容变 bump config_revision。
        let rev_before = comp.config_revision();
        let planned = comp
            .import_mcp_servers(std::slice::from_ref(&srv))
            .expect("facade import ok");
        assert!(
            planned.iter().all(|p| p.scope == WriteScope::Local),
            "facade import MUST 落 Local（实得 {:?}）",
            planned
        );
        assert!(
            comp.config_revision() > rev_before,
            "内容变 MUST bump config_revision"
        );
        let local = crate::settings::mcp_config::workdir_mcp_local_config_path(&proj);
        let local_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&local).unwrap()).unwrap();
        assert!(
            local_disk["servers"]["facade-srv"].is_object(),
            "facade import MUST 落 mcp.local.json（实得 {local_disk}）"
        );
    }

    #[tokio::test]
    async fn config_revision_bumps_and_is_observable() {
        // S6（#113）落盘接线入口：bump_config_revision 单调 +1、广播事件、快照可见；capability 独立（§12 R2）。
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        let mut rx = computer.subscribe_events();
        assert_eq!(computer.config_revision(), 0);

        assert_eq!(computer.bump_config_revision(), 1);
        assert_eq!(computer.config_revision(), 1);
        assert_eq!(computer.status().await.config_revision, 1);
        // config bump 不动 capability（分离单调）。
        assert_eq!(computer.capability_revision(), 0);

        assert_eq!(
            rx.recv().await.unwrap(),
            ComputerEvent::ConfigRevisionBumped { revision: 1 }
        );
    }

    // ── #113 S6：runtime mutate 落盘接线 / persist-on-mutate wiring ─────────────────

    /// add_or_update_server_in_scope(Project) 显式落 project scope（团队共享，opt-in）+ config revision +1（§12 R2）。
    /// #123（协议#19 加固）：默认已改 local，团队共享须**显式** opt-in project——本测试守护该 opt-in 路径。
    #[tokio::test]
    async fn add_or_update_server_in_scope_project_persists_and_survives_reload() {
        use crate::settings::config::{load_config, ConfigContext, WriteScope};
        use crate::settings::mcp_config::{workdir_mcp_config_path, workdir_mcp_local_config_path};
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(tmp.path());

        computer
            .add_or_update_server_in_scope(user_stdio_server97("persisted"), WriteScope::Project)
            .await
            .unwrap();

        // 落盘成功 → config revision 前进；capability 亦 +1（mount_server，工具投影变化）。
        assert_eq!(computer.config_revision(), 1);
        assert_eq!(computer.capability_revision(), 1);

        // 显式 opt-in → 落 project mcp.json（**非** local）。
        assert!(
            workdir_mcp_config_path(tmp.path()).exists(),
            "显式 Project 应落 project mcp.json"
        );
        assert!(
            !workdir_mcp_local_config_path(tmp.path()).exists(),
            "显式 Project 不应落 local"
        );

        // 「重启」= 以同一 config_dir 重投影快照 → server 仍在（不丢）。
        let snap = load_config(&ConfigContext::new(tmp.path()));
        assert!(
            snap.mcp.servers.iter().any(|s| s.name == "persisted"),
            "add_or_update_server_in_scope 应落盘、重投影可读"
        );
    }

    /// #123（协议#19 加固）：`add_or_update_server`（默认）新 server 落 **local**（不入 git）、**不**碰 project mcp.json；
    /// local 仍重投影可读（重启存活）。
    #[tokio::test]
    async fn add_or_update_server_defaults_to_local_scope_not_git_shared() {
        use crate::settings::config::{load_config, ConfigContext};
        use crate::settings::mcp_config::{workdir_mcp_config_path, workdir_mcp_local_config_path};
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(tmp.path());

        computer
            .add_or_update_server(user_stdio_server97("declared"))
            .await
            .unwrap();

        // 落 local（不入 git），**不**落 project（team-shared）。
        assert!(
            workdir_mcp_local_config_path(tmp.path()).exists(),
            "默认应落 local mcp.local.json"
        );
        assert!(
            !workdir_mcp_config_path(tmp.path()).exists(),
            "默认**不得**静默污染 git 共享的 project mcp.json（#123 / 协议#19 加固）"
        );

        // local 仍重投影可读 → 重启存活（不损失 #113 收益）。
        let snap = load_config(&ConfigContext::new(tmp.path()));
        assert!(
            snap.mcp.servers.iter().any(|s| s.name == "declared"),
            "local scope 声明须重投影可读（重启存活）"
        );
    }

    #[tokio::test]
    async fn terminal_shutdown_rejects_persistent_server_mutations_before_disk_write() {
        use crate::settings::config::{load_config, ConfigContext};

        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(tmp.path());
        computer
            .add_or_update_server(user_stdio_server97("kept"))
            .await
            .unwrap();
        let before = load_config(&ConfigContext::new(tmp.path()));
        let kept_id = crate::mcp_clients::bundle_id::resolve_bundle_id(
            &before
                .mcp
                .servers
                .iter()
                .find(|server| server.name == "kept")
                .unwrap()
                .config,
        );
        computer.shutdown().await.unwrap();

        assert!(matches!(
            computer
                .add_or_update_server(user_stdio_server97("late"))
                .await,
            Err(ComputerError::InvalidState(reason)) if reason.contains("terminal")
        ));
        assert!(matches!(
            computer.remove_server(&kept_id).await,
            Err(ComputerError::InvalidState(reason)) if reason.contains("terminal")
        ));

        let after = load_config(&ConfigContext::new(tmp.path()));
        assert_eq!(after.revision, before.revision);
        assert!(after.mcp.servers.iter().any(|server| server.name == "kept"));
        assert!(!after.mcp.servers.iter().any(|server| server.name == "late"));
        assert_eq!(computer.config_revision(), 1);
    }

    /// mount_server（治理物化路径）**不落盘**、只 bump capability 不 bump config——bundled server 归属 ledger
    /// 意图，不得重复写入 project mcp.json（否则卸载后孤儿化、每次 boot remount 重写用户配置）。
    #[tokio::test]
    async fn mount_server_does_not_persist_and_bumps_only_capability() {
        use crate::settings::config::{load_config, ConfigContext};
        use crate::settings::mcp_config::workdir_mcp_config_path;
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(tmp.path());

        computer
            .mount_server(user_stdio_server97("bundled-like"))
            .await
            .unwrap();

        // 运行期物化：capability +1，config 不动（分离单调，§12 R2）。
        assert_eq!(computer.capability_revision(), 1);
        assert_eq!(computer.config_revision(), 0);
        // 未落盘：project mcp.json 不存在、快照不含该 server。
        assert!(
            !workdir_mcp_config_path(tmp.path()).exists(),
            "mount_server 不得落盘"
        );
        let snap = load_config(&ConfigContext::new(tmp.path()));
        assert!(!snap.mcp.servers.iter().any(|s| s.name == "bundled-like"));
    }

    /// remove_server 落盘删声明（S2 R1：删所有可写 scope）+ config revision +1；重投影不再见该 server。
    #[tokio::test]
    async fn remove_server_persists_removal_and_bumps_config() {
        use crate::settings::config::{load_config, ConfigContext};
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(tmp.path());

        computer
            .add_or_update_server(user_stdio_server97("gone"))
            .await
            .unwrap();
        assert_eq!(computer.config_revision(), 1);
        assert!(load_config(&ConfigContext::new(tmp.path()))
            .mcp
            .servers
            .iter()
            .any(|s| s.name == "gone"));

        let removed = computer
            .remove_server(&BundleId::try_from("gone".to_string()).unwrap())
            .await
            .unwrap();
        assert!(removed, "确有声明被删 ⇒ 回执 MUST 为 true（#141）");
        assert_eq!(
            computer.config_revision(),
            2,
            "删声明落盘 → config revision 再 +1"
        );
        assert!(
            !load_config(&ConfigContext::new(tmp.path()))
                .mcp
                .servers
                .iter()
                .any(|s| s.name == "gone"),
            "remove_server 应落盘删声明"
        );
    }

    /// #121 🔴（隔离复审发现）：boot 期 v0.2.x→v0.3.0 迁移的 `enabledPlugins` 写目标须经**本实例** `config_env`
    /// 解析——绝不误写宿主 User settings。此前 boot 硬传 `env=None` → 迁移写 ambient 宿主 `~/.config/.../settings.json`
    /// （污染宿主）、且对本实例无效（reconcile 读实例、迁移写宿主，本实例存量 plugin 不点亮）。
    #[tokio::test]
    async fn boot_migration_writes_enabled_plugins_to_injected_instance_settings() {
        use crate::settings::scope::user_settings_path;
        use crate::settings::store::installed_plugins_path;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        // 本实例 User-config 环境（XDG → 实例目录，与宿主进程环境隔离）。
        let inst_cfg = tmp.path().join("instance-xdg");
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            inst_cfg.to_string_lossy().into_owned(),
        );

        // v0.2.x 态：账本一条 enabled 记录（scope=user）、无意图文件、无 enabledPlugins → boot 触发迁移。
        std::fs::write(
            installed_plugins_path(Some(&home), None),
            r#"{"plugins": {"p@m": [{"installPath": "x", "scope": "user"}]}}"#,
        )
        .unwrap();

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(&home)
            .with_config_env(env.clone())
            .with_config_dir(tmp.path().join("proj"))
            .with_blob_cache_root(tmp.path().join("blob"));
        computer.boot_up().await.unwrap();

        // 迁移把 enabledPlugins=true 写到**注入的实例** User settings（config_env 锚定），而非宿主 ambient。
        // 修复前（env=None）此文件不会被创建/写入 → 断言失败（RED，且宿主被污染）。
        let inst_settings = user_settings_path(Some(&env));
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&inst_settings).unwrap()).unwrap();
        assert_eq!(
            v["enabledPlugins"]["p@m"],
            serde_json::json!(true),
            "boot 迁移须把 enabledPlugins=true 写到注入的实例 User settings（#121：config_env 锚定，不误写宿主）"
        );
    }

    /// DoD item2：enable/disable 落盘 scope 由**安装记录**消解（非恒定 user）——installer 层刻意不回查，SDK
    /// 接线层从 ledger `record.scope` 确定性取值。缺省时读账本、显式传入时尊重原值。
    #[tokio::test]
    async fn resolve_plugin_install_scope_reads_record_scope_not_constant_user() {
        use crate::settings::store::installed_plugins_path;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().to_path_buf();
        // 播种账本：plugin `p@m` 装在 **project** scope（非 user）。
        std::fs::write(
            installed_plugins_path(Some(&home), None),
            r#"{"plugins": {"p@m": [{"installPath": "x", "scope": "project"}]}}"#,
        )
        .unwrap();

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(&home);

        // 消解到安装记录的 scope（project），而非硬编码 user。
        assert_eq!(
            computer.resolve_plugin_install_scope("p@m", &home, None),
            Some("project".to_string())
        );
        // 无记录 → None（installer 回退默认 user；enable 本要求已安装）。
        assert_eq!(
            computer.resolve_plugin_install_scope("absent@m", &home, None),
            None
        );
    }

    /// 归一化纯函数：剥内嵌 name + `type` 判别符归协议 §9.1 规范小写（Stdio→stdio / Sse→sse / Http→streamable）。
    #[test]
    fn canonicalize_persist_body_strips_name_and_lowercases_type() {
        use serde_json::json;
        let out = canonicalize_persist_body(
            json!({"type": "Stdio", "name": "s", "server_parameters": {"command": "x"}}),
        );
        assert_eq!(
            out["type"],
            json!("stdio"),
            "Rust 变体名 Stdio → 规范小写 stdio"
        );
        assert!(out.get("name").is_none(), "map key 即身份，剥内嵌 name");
        assert_eq!(
            out["server_parameters"]["command"],
            json!("x"),
            "其余字段保真"
        );
        assert_eq!(
            canonicalize_persist_body(json!({"type": "Sse"}))["type"],
            json!("sse")
        );
        // Http → streamable（对齐 Python StreamableHttpServerConfig 的 Literal["streamable"]）。
        assert_eq!(
            canonicalize_persist_body(json!({"type": "Http"}))["type"],
            json!("streamable")
        );
        // 已规范则原样（防御）。
        assert_eq!(
            canonicalize_persist_body(json!({"type": "stdio"}))["type"],
            json!("stdio")
        );
    }

    /// 🔴 回归守卫：落盘的 `mcp.json` 用协议规范小写判别符（跨 SDK/Python 可读），**非** Rust 变体名 "Stdio"；
    /// 且经 Rust 读端（alias）往返无损。
    #[tokio::test]
    async fn persisted_mcp_json_uses_protocol_canonical_type_token_and_roundtrips() {
        use crate::settings::config::{load_config, ConfigContext};
        use crate::settings::mcp_config::workdir_mcp_local_config_path;
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(tmp.path());
        computer
            .add_or_update_server(user_stdio_server97("x"))
            .await
            .unwrap();

        // 落盘原始字节：规范小写 `stdio`（非 `Stdio`）、无内嵌 name。#123：默认落 local（不入 git）。
        let raw: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(workdir_mcp_local_config_path(tmp.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(
            raw["servers"]["x"]["type"],
            serde_json::json!("stdio"),
            "跨 SDK 可读需协议规范小写判别符"
        );
        assert!(raw["servers"]["x"].get("name").is_none(), "map key 即身份");

        // Rust 读端往返无损（重投影仍解析出该 server）。
        let snap = load_config(&ConfigContext::new(tmp.path()));
        assert!(snap.mcp.servers.iter().any(|s| s.name == "x"));
    }

    /// 🟡 §12 R2：幂等 re-add / no-op remove **不**虚假 bump config revision（内容真变才 bump）。
    #[tokio::test]
    async fn idempotent_readd_and_noop_remove_do_not_bump_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(tmp.path());

        // 首次 add：内容变 → config +1。
        computer
            .add_or_update_server(user_stdio_server97("x"))
            .await
            .unwrap();
        assert_eq!(computer.config_revision(), 1);

        // 同内容幂等 re-add：零落盘 → config **不**再 bump。
        computer
            .add_or_update_server(user_stdio_server97("x"))
            .await
            .unwrap();
        assert_eq!(
            computer.config_revision(),
            1,
            "幂等 re-add 不虚假 bump config"
        );

        // 删不存在的 server：空计划零落盘 → config **不** bump。
        // #141：回执亦须如实为 `false`——CLI 据此打 ℹ️ 而非 ✅（拼错的 target 往往是合法 bundle_id 字面量）。
        let removed = computer
            .remove_server(&BundleId::try_from("never-existed".to_string()).unwrap())
            .await
            .unwrap();
        assert!(
            !removed,
            "既无声明也无实例 ⇒ 回执 MUST 为 false（禁假成功）"
        );
        assert_eq!(
            computer.config_revision(),
            1,
            "no-op remove 不虚假 bump config"
        );

        // 真删已存在 → config +1，且回执为 `true`。
        let removed = computer
            .remove_server(&BundleId::try_from("x".to_string()).unwrap())
            .await
            .unwrap();
        assert!(removed, "确有声明被删 ⇒ 回执 MUST 为 true");
        assert_eq!(computer.config_revision(), 2);
    }

    #[tokio::test]
    async fn shutdown_enters_terminal_state_and_silences_events() {
        // 契约 §4.7：shutdown 后除终态事件外不再发；revision bump 降 no-op。无需 boot（manager/watcher 均 None-safe）。
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        let mut rx = computer.subscribe_events();

        computer.shutdown().await.unwrap();
        assert_eq!(computer.lifecycle_state(), LifecycleState::Shutdown);
        assert_eq!(
            rx.recv().await.unwrap(),
            ComputerEvent::LifecycleChanged {
                state: LifecycleState::Shutdown
            }
        );

        // shutdown 后 bump 为 no-op（不发事件、不推进 revision）。
        assert_eq!(computer.bump_config_revision(), 0);
        assert_eq!(computer.config_revision(), 0);
        // 通道再无新事件。
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn clone_shares_runtime_status() {
        // 守卫「三处构造点共享同一 Arc<RuntimeStatus>」不变量：任一 clone 上的 bump/状态迁移对本体可见。
        // 若某构造点误写成 `Arc::new(RuntimeStatus::new())`（观测视图割裂），本测试即失败。
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        let clone = computer.clone();
        assert_eq!(clone.bump_config_revision(), 1);
        assert_eq!(computer.config_revision(), 1, "clone 的 bump 须对本体可见");
        // 反向：本体 bump → clone 可见。
        assert_eq!(computer.bump_config_revision(), 2);
        assert_eq!(clone.config_revision(), 2);
        // 第三个构造点 clone_for_handlers（socketio-detached handler 克隆）亦须共享同一 status Arc——
        // 否则 handler 路径触发的观测变化对本体割裂不可见。
        let handler_clone = computer.clone_for_handlers();
        assert_eq!(
            handler_clone.config_revision(),
            2,
            "handler 克隆须共享 status"
        );
        assert_eq!(handler_clone.bump_config_revision(), 3);
        assert_eq!(
            computer.config_revision(),
            3,
            "handler 克隆的 bump 须对本体可见"
        );
    }

    #[tokio::test]
    async fn status_transitions_and_capability_bumps_across_boot_and_mcp_lifecycle() {
        // 验收 1 的**实义分支**（已加载 = 已 boot）+ boot/start/stop 的生命周期接线回归守卫。
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"));

        // boot 前：Created、revision 皆 0。
        assert_eq!(computer.lifecycle_state(), LifecycleState::Created);
        assert_eq!(computer.capability_revision(), 0);

        // boot：无 marketplace 失败 → Started；能力投影就绪 → capability bump。
        computer.boot_up().await.unwrap();
        let snap = computer.status().await;
        assert_eq!(snap.lifecycle, LifecycleState::Started);
        assert!(
            snap.capability_revision >= 1,
            "boot 应 bump capability revision"
        );
        assert!(snap.degraded_reason.is_none());
        assert!(snap.last_error.is_none());

        // start-all on an empty declaration set is a true no-op and must not fabricate a revision.
        let cap_after_boot = computer.capability_revision();
        computer.start_all_mcp_clients().await.unwrap();
        let cap_after_start = computer.capability_revision();
        assert_eq!(cap_after_start, cap_after_boot);
        computer.stop_all_mcp_clients().await.unwrap();
        assert!(
            computer.capability_revision() > cap_after_start,
            "stop 应 bump capability"
        );

        // shutdown → 终态 + 闸断。
        computer.shutdown().await.unwrap();
        assert_eq!(computer.lifecycle_state(), LifecycleState::Shutdown);
    }

    // ── INT-01 #68：SKILL / blob 编排集成测试 ────────────────────────────────
    /// 建一个带 user 源 skill 的 Computer（隔离 skill_home + blob 缓存）/ build a Computer with one user skill。
    fn write_user_skill(home: &std::path::Path, name: &str, description: &str) {
        let dir = home.join("user").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\ndescription: {description}\n---\nbody"),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn skill_api_after_boot_user_source() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        write_user_skill(&home, "my-helper", "helps");

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"));
        computer.boot_up().await.unwrap();

        // get_skills / get_skill_ref。
        let skills = computer.get_skills().await;
        assert_eq!(skills.len(), 1);
        let name = skills[0].name.clone();
        let r = computer.get_skill_ref(&name).await.unwrap();
        assert_eq!(r.description, "helps");
        assert!(computer.get_skill_ref("does-not-exist").await.is_none());
        // read_skill_resource：SKILL.md frontmatter 剥离 → "body"。
        let view = computer.read_skill_resource(&r, None).unwrap();
        let bytes = view.slice(0, view.total_size).unwrap();
        assert_eq!(String::from_utf8_lossy(&bytes), "body");
        // skill_home 访问器。
        assert_eq!(computer.skill_home(), home);
        computer.shutdown().await.unwrap();
    }

    // ── #94：Computer 级 marketplace / plugin 生命周期 API ───────────────────────
    #[tokio::test]
    async fn computer_add_marketplace_opaque_scheme_error_does_not_echo_credentials() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob"));

        for raw in [
            "ssh:alice:PW_LEAK@example.com",
            "ssh:/alice:PW_LEAK@example.com",
            "ssh:///alice:PW_LEAK@example.com",
            "git:///alice:PW_LEAK@example.com",
            "file:alice:PW_LEAK@example.com",
        ] {
            let err = computer
                .add_marketplace(
                    raw,
                    AddMarketplaceParams {
                        no_clone: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(
                &err,
                GovernanceError::InvalidUrl(source) if source == "<redacted-git-source>"
            ));
            let public_forms = format!("{err}\n{err:?}");
            for secret in ["alice", "PW_LEAK", "example.com"] {
                assert!(!public_forms.contains(secret), "{raw}: {public_forms}");
            }
            // 拒绝发生在账本写入之前。
            let known = crate::settings::store::load_known_marketplaces(
                Some(computer.skill_home().as_path()),
                None,
            )
            .account;
            assert!(
                known.marketplaces.is_empty(),
                "{raw}: {:?}",
                known.marketplaces
            );
        }
    }

    #[tokio::test]
    async fn computer_add_marketplace_credential_path_name_rejected_without_ledger_writes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob"));

        for raw in [
            "file:///alice:PW_LEAK@example.com",
            "git@host:alice:PW_LEAK@example.com",
            "git@host:alice:PW_LEAK",
            "git@host:alice%3APW_LEAK%40example.com",
            "file:///alice:PW_LEAK",
            "file:///alice%3APW_LEAK%40example.com",
        ] {
            // #272：注册名只来自清单 name；这些 URL 形态在不可定名时一律 validation 拒绝（不派生）。
            let err = computer
                .add_marketplace(
                    raw,
                    AddMarketplaceParams {
                        no_clone: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &err,
                    GovernanceError::Validation(
                        crate::skills::MarketplaceStageError::ManifestNameMissing
                    )
                ),
                "{raw}: {err:?}"
            );
            let public_forms = format!("{err}\n{err:?}");
            for secret in ["alice", "PW_LEAK", "alice-pw-leak", "pw-leak"] {
                assert!(!public_forms.contains(secret), "{raw}: {public_forms}");
            }
            let known = crate::settings::store::load_known_marketplaces(
                Some(computer.skill_home().as_path()),
                None,
            )
            .account;
            assert!(
                known.marketplaces.is_empty(),
                "{raw}: {:?}",
                known.marketplaces
            );
        }
    }

    #[tokio::test]
    async fn computer_marketplace_add_and_remove() {
        use crate::settings::lifecycle::marketplace_name_taken;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        // 不 boot_up：add/remove 只需 skill_registry 写锁 + skill_home（运行期只读、override 即足）。
        // #272：引用守卫读实例 settings，注入隔离 XDG 避免宿主 ~/.config。
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env({
                let env: EnvMap = std::iter::once((
                    "XDG_CONFIG_HOME".to_string(),
                    tmp.path().join("xdg").to_string_lossy().into_owned(),
                ))
                .collect();
                env
            });

        // 产品 client 经 Computer 方法添加 marketplace——**不**直接触碰 SkillRegistry，得结构化结果。
        let url = build_marketplace_repo95(&tmp.path().join("repo"));
        let outcome = computer
            .add_marketplace(&url, AddMarketplaceParams::default())
            .await
            .unwrap();
        assert_eq!(outcome.name, "acme");
        assert!(outcome.changed);
        // 账本落在构造期固定的 skill_home 边界内。
        assert!(marketplace_name_taken(&computer.skill_home(), None, "acme"));

        // 移除（保留 plugin 记录）→ prune 账本条目。
        let removed = computer
            .remove_marketplace(
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: true,
                    hooks: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(removed.name, "acme");
        assert!(removed.kept_plugins);
        assert!(!marketplace_name_taken(
            &computer.skill_home(),
            None,
            "acme"
        ));

        // 未知 marketplace → 结构化错误。
        assert!(matches!(
            computer
                .remove_marketplace("ghost", RemoveMarketplaceParams::default())
                .await,
            Err(GovernanceError::UnknownMarketplace(n)) if n == "ghost"
        ));
    }

    /// #267：Computer 级 `--settings`（flag 层）接线——flag settings 的 `enabledPlugins` 引用参与
    /// remove/re-add 守卫；同一操作无 flag 层则放行。
    /// #325 🟡9：prune 部分失败（clone 已删 + 外部树 IO 失败 → SKILL 已注销、账本保留）必须标脏（可见），
    /// 且状态与文案一致（clone 不在、市场账本可重试、registry 无残留 SKILL）。
    #[cfg(unix)]
    #[tokio::test]
    async fn computer_remove_marketplace_partial_prune_marks_dirty_325() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let computer = Computer::new("c325", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env({
                let env: EnvMap = std::iter::once((
                    "XDG_CONFIG_HOME".to_string(),
                    tmp.path().join("xdg").to_string_lossy().into_owned(),
                ))
                .collect();
                env
            });
        let clone_dir = home.join("marketplace/acme");
        std::fs::create_dir_all(&clone_dir).unwrap();
        crate::settings::store::update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::KnownMarketplaceEntry {
                        source: serde_json::json!({"type": "git", "url": "https://example.com/acme.git"}),
                        manifest_name_baseline: None,
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        let locked = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("keep"), b"y").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        computer
            .skill_registry_arc()
            .write()
            .await
            .register(A2CSkillRef {
                name: "audit:code-review".to_string(),
                source: "marketplace:acme".to_string(),
                uri: None,
                path: clone_dir.to_string_lossy().into_owned(),
                description: "d".to_string(),
                license: None,
                compatibility: None,
                allowed_tools: None,
                tags: None,
                version: None,
                skill_metadata: None,
            });
        assert!(!computer.skill_settlement_pending(), "初始无挂起去抖窗口");
        let rev_before = computer.config_revision();

        let outcome = computer
            .remove_marketplace(
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: true,
                    hooks: None,
                },
            )
            .await
            .unwrap();
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));

        assert!(
            outcome.pruned.is_empty(),
            "部分失败 pruned 为空: {outcome:?}"
        );
        assert!(
            computer.skill_settlement_pending(),
            "部分 prune（已注销 SKILL）必须标脏/广播"
        );
        assert!(
            computer.config_revision() > rev_before,
            "部分 prune 必须 bump config revision（事件断言）"
        );
        assert!(!clone_dir.exists(), "clone 已删除");
        assert!(
            crate::settings::load_known_marketplaces(Some(&home), None)
                .account
                .marketplaces
                .contains_key("acme"),
            "部分失败必须保留账本条目以便重试"
        );
        let registry = computer.skill_registry_arc();
        assert!(
            !registry.read().await.contains("audit:code-review"),
            "clone 已删时 SKILL 必须注销（registry 与磁盘一致）"
        );
        assert!(locked.join("keep").exists(), "外部树 IO 失败残留");

        // 重试 remove：外部树可删后收敛（账本条目随之移除）。
        let retry = computer
            .remove_marketplace(
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: true,
                    hooks: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(retry.pruned, vec!["acme".to_string()]);
        assert!(
            !crate::settings::load_known_marketplaces(Some(&home), None)
                .account
                .marketplaces
                .contains_key("acme"),
            "重试成功后账本条目移除"
        );
    }

    /// #325 二次复审 🟡10：clone 原本缺失 + 外部树预检失败 → 不是部分失败（显式标志为空），
    /// 不标脏/不广播；账本/SKILL 保留，盘外目标不动。
    #[cfg(unix)]
    #[tokio::test]
    async fn computer_remove_marketplace_missing_clone_preflight_failure_not_dirty_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let computer = Computer::new("c325n", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env({
                let env: EnvMap = std::iter::once((
                    "XDG_CONFIG_HOME".to_string(),
                    tmp.path().join("xdg").to_string_lossy().into_owned(),
                ))
                .collect();
                env
            });
        let mp = home.join("marketplace");
        std::fs::create_dir_all(mp.join(".plugins")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, mp.join(".plugins/acme")).unwrap();
        crate::settings::store::update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::KnownMarketplaceEntry {
                        source: serde_json::json!({"type": "git", "url": "https://example.com/acme.git"}),
                        manifest_name_baseline: None,
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        computer
            .skill_registry_arc()
            .write()
            .await
            .register(A2CSkillRef {
                name: "audit:code-review".to_string(),
                source: "marketplace:acme".to_string(),
                uri: None,
                path: mp.join("acme").to_string_lossy().into_owned(),
                description: "d".to_string(),
                license: None,
                compatibility: None,
                allowed_tools: None,
                tags: None,
                version: None,
                skill_metadata: None,
            });
        assert!(!computer.skill_settlement_pending());
        let rev_before = computer.config_revision();

        let outcome = computer
            .remove_marketplace(
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: true,
                    hooks: None,
                },
            )
            .await
            .unwrap();
        assert!(outcome.pruned.is_empty(), "{outcome:?}");
        assert!(
            !computer.skill_settlement_pending(),
            "clone 原本缺失 + 外部树预检失败不得标脏"
        );
        assert_eq!(
            computer.config_revision(),
            rev_before,
            "不得广播 config change"
        );
        assert!(!mp.join("acme").exists(), "clone 仍缺失");
        assert!(
            crate::settings::load_known_marketplaces(Some(&home), None)
                .account
                .marketplaces
                .contains_key("acme"),
            "账本保留"
        );
        assert!(
            computer
                .skill_registry_arc()
                .read()
                .await
                .contains("audit:code-review"),
            "SKILL 保留"
        );
        assert!(std::fs::symlink_metadata(mp.join(".plugins/acme")).is_ok());
        assert!(outside.exists());
    }

    /// #325 四次复审 🟡3：级联卸载「部分成功 + Err」（a@acme 成功、b@acme InstallPathRemovalFailed）→
    /// Computer 必须标脏 + bump config revision（广播事件）——即使返回 Err。
    #[cfg(unix)]
    #[tokio::test]
    async fn computer_remove_marketplace_cascade_partial_success_marks_dirty_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let computer = Computer::new("c325p", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env({
                let env: EnvMap = std::iter::once((
                    "XDG_CONFIG_HOME".to_string(),
                    tmp.path().join("xdg").to_string_lossy().into_owned(),
                ))
                .collect();
                env
            });
        let clone_dir = home.join("marketplace/acme");
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL"), b"keep").unwrap();
        let ext_a = home.join("marketplace/.plugins/acme/a");
        std::fs::create_dir_all(&ext_a).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let ext_b = home.join("marketplace/.plugins/acme/b");
        symlink(&outside, &ext_b).unwrap();
        crate::settings::store::update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::KnownMarketplaceEntry {
                        source: serde_json::json!({"type": "git", "url": "https://example.com/acme.git"}),
                        manifest_name_baseline: None,
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins(
            |file| {
                for (pid, ext) in [("a@acme", &ext_a), ("b@acme", &ext_b)] {
                    file.account.plugins.insert(
                        pid.to_string(),
                        vec![crate::settings::InstalledPluginRecord {
                            install_path: Some(ext.to_string_lossy().into_owned()),
                            mcp_servers: Vec::new(),
                            extra: serde_json::Map::new(),
                        }],
                    );
                }
            },
            Some(&home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                for pid in ["a@acme", "b@acme"] {
                    file.account.installed_plugins.insert(pid.to_string());
                }
            },
            Some(&home),
            None,
        )
        .unwrap();
        for (name, path) in [("a:code", &ext_a), ("b:code", &ext_b)] {
            computer
                .skill_registry_arc()
                .write()
                .await
                .register(A2CSkillRef {
                    name: name.to_string(),
                    source: "marketplace:acme".to_string(),
                    uri: None,
                    path: path.to_string_lossy().into_owned(),
                    description: "d".to_string(),
                    license: None,
                    compatibility: None,
                    allowed_tools: None,
                    tags: None,
                    version: None,
                    skill_metadata: None,
                });
        }
        assert!(!computer.skill_settlement_pending());
        let rev_before = computer.config_revision();

        let err = computer
            .remove_marketplace(
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: false,
                    hooks: None,
                },
            )
            .await
            .expect_err("第二个 victim 失败必须返回 Err");
        assert!(
            matches!(
                err,
                GovernanceError::Plugin(PluginInstallError::InstallPathRemovalFailed { .. })
            ),
            "{err:?}"
        );
        assert!(
            computer.skill_settlement_pending(),
            "级联部分成功 + Err 必须标脏（emit_update_skills）"
        );
        assert!(
            computer.config_revision() > rev_before,
            "级联部分成功 + Err 必须 bump config revision（广播事件）"
        );
        let installed = crate::settings::load_installed_plugins(Some(&home), None);
        assert!(!installed.account.plugins.contains_key("a@acme"));
        assert!(installed.account.plugins.contains_key("b@acme"));
        let intent = crate::settings::store::load_installed_plugins_intent(Some(&home), None);
        assert!(!intent.account.installed_plugins.contains("a@acme"));
        assert!(intent.account.installed_plugins.contains("b@acme"));
        let registry = computer.skill_registry_arc();
        assert!(!registry.read().await.contains("a:code"));
        assert!(registry.read().await.contains("b:code"));
        assert!(
            crate::settings::load_known_marketplaces(Some(&home), None)
                .account
                .marketplaces
                .contains_key("acme"),
            "未进入 prune：marketplace 账本保留"
        );
        assert!(clone_dir.join("SENTINEL").exists());
    }

    /// #325 四次复审 🟡3：无任何变化的 Err（级联首个 victim Precondition 失败）→ 不标脏、不 bump
    /// config revision（不广播）。
    #[tokio::test]
    async fn computer_remove_marketplace_no_change_error_not_dirty_325() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let computer = Computer::new("c325e", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env({
                let env: EnvMap = std::iter::once((
                    "XDG_CONFIG_HOME".to_string(),
                    tmp.path().join("xdg").to_string_lossy().into_owned(),
                ))
                .collect();
                env
            });
        let clone_dir = home.join("marketplace/acme");
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL"), b"keep").unwrap();
        crate::settings::store::update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::KnownMarketplaceEntry {
                        source: serde_json::json!({"type": "git", "url": "https://example.com/acme.git"}),
                        manifest_name_baseline: None,
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        // 合法后缀但非法 pid（空 plugin 段）→ uninstall_plugin 返回 Precondition（零变更 Err）。
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "@acme".to_string(),
                    vec![crate::settings::InstalledPluginRecord::default()],
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        assert!(!computer.skill_settlement_pending());
        let rev_before = computer.config_revision();

        let err = computer
            .remove_marketplace(
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: false,
                    hooks: None,
                },
            )
            .await
            .expect_err("Precondition 必须返回 Err");
        assert!(
            matches!(
                err,
                GovernanceError::Plugin(PluginInstallError::Precondition(_))
            ),
            "{err:?}"
        );
        assert!(!computer.skill_settlement_pending(), "零变更 Err 不得标脏");
        assert_eq!(
            computer.config_revision(),
            rev_before,
            "零变更 Err 不得 bump config revision"
        );
        assert!(crate::settings::load_installed_plugins(Some(&home), None)
            .account
            .plugins
            .contains_key("@acme"));
        assert!(crate::settings::load_known_marketplaces(Some(&home), None)
            .account
            .marketplaces
            .contains_key("acme"));
        assert!(clone_dir.join("SENTINEL").exists());
    }

    #[tokio::test]
    async fn computer_add_marketplace_flag_layer_reference_guard_267() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let url_a = build_marketplace_repo95(&tmp.path().join("repo-a"));
        let url_b = build_marketplace_repo95(&tmp.path().join("repo-b"));

        let comp_a = Computer::new("c267a", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_env(env.clone())
            .with_blob_cache_root(tmp.path().join("blob-a"));
        comp_a
            .add_marketplace(&url_a, AddMarketplaceParams::default())
            .await
            .unwrap();
        comp_a
            .remove_marketplace(
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: false,
                    hooks: None,
                },
            )
            .await
            .unwrap();

        // flag 层只剩 `<plugin>@acme` 引用 → 同名 re-add 必须拒绝（实例构造期归一后的 flag 路径）。
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":false}}"#).unwrap();
        let comp_flag = Computer::new("c267b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_env(env.clone())
            .with_flag_settings_path(&flag)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        let err = comp_flag
            .add_marketplace(&url_b, AddMarketplaceParams::default())
            .await
            .unwrap_err();
        assert!(
            matches!(
                &err,
                GovernanceError::MarketplaceNameReferenced { name, plugin_ids }
                    if name == "acme" && plugin_ids.iter().any(|p| p == "audit@acme")
            ),
            "{err:?}"
        );

        // 无 flag 层 → 正常注册（证明拒绝来自 flag 层）。
        let comp_plain = Computer::new("c267c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob-c"));
        comp_plain
            .add_marketplace(&url_b, AddMarketplaceParams::default())
            .await
            .unwrap();
    }

    /// #267 审查 🟡5：`Computer::add_marketplace` 以**实例** policy 视图覆盖调用方的 `policy_settings`
    /// ——宿主注入的空/伪造 policy 不得绕过引用守卫。用本进程 pid 构造唯一 marketplace 名，避免宿主
    /// managed policy 偶然命中（hermetic）。
    #[tokio::test]
    async fn computer_add_marketplace_overrides_caller_policy_settings_267() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let mp = format!("policy-guard-267-{}", std::process::id());

        // 内联 marketplace 仓库（清单名 = 唯一名）。
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            serde_json::json!({
                "name": mp,
                "plugins": [{"name": "audit", "source": "./plugins/audit"}]
            })
            .to_string(),
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: policy guard\n---\nbody",
        )
        .unwrap();
        git95(&["init", "-q"], &repo);
        git95(&["add", "-A"], &repo);
        git95(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());

        // 伪造 policy **含**指向该名的引用：若 Computer 不覆盖，add 会被拒。
        let mut enabled = serde_json::Map::new();
        enabled.insert(format!("audit@{mp}"), serde_json::Value::Bool(true));
        let mut fake_policy = serde_json::Map::new();
        fake_policy.insert(
            "enabledPlugins".to_string(),
            serde_json::Value::Object(enabled),
        );
        let comp = Computer::new("c267p", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob"));
        comp.add_marketplace(
            &url,
            AddMarketplaceParams {
                policy_settings: Some(&fake_policy),
                ..Default::default()
            },
        )
        .await
        .expect("Computer 必须以实例 policy 覆盖宿主注入的伪造 policy");
        assert!(
            crate::settings::store::load_known_marketplaces(Some(&home), None)
                .account
                .marketplaces
                .contains_key(&mp),
            "覆盖后引用守卫按实例 policy（空）放行，注册成立"
        );
    }

    #[tokio::test]
    async fn computer_plugin_wrappers_plumb_errors_and_noop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob"));

        // 非法 id → 错误经薄封装如实上抛（Precondition）。
        assert!(matches!(
            computer
                .install_plugin("no-at-sign", InstallOptions::default(), None)
                .await,
            Err(PluginInstallError::Precondition(_))
        ));
        // 未安装 plugin uninstall → Ok(false) no-op（不标脏）。
        assert!(!computer
            .uninstall_plugin("ghost@acme", UninstallOptions::default(), None)
            .await
            .unwrap());
    }

    // ── #95：Computer::reconcile_governance + boot 启动恢复 ───────────────────────
    /// 真实 git 子进程（与 staging / installer 测试同款假设：本机有 git）/ git subprocess helper。
    fn git95(args: &[&str], cwd: &std::path::Path) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git available");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// 构造 marketplace 源仓库（audit plugin：1 skill + 1 bundled MCP server）→ file:// url。
    fn build_marketplace_repo95(repo: &std::path::Path) -> String {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name": "acme", "plugins": [{"name": "audit", "source": "./plugins/audit"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        // bundled MCP server（供 reconcile_governance 阶段二经 hooks 重挂）。
        let servers = repo.join("plugins/audit/mcp-servers");
        std::fs::create_dir_all(&servers).unwrap();
        std::fs::write(
            servers.join("audit-mcp.json"),
            r#"{"type":"stdio","name":"audit-mcp","server_parameters":{"command":"node"}}"#,
        )
        .unwrap();
        git95(&["init", "-q"], repo);
        git95(&["add", "-A"], repo);
        git95(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    /// 记录式 `McpInstallHooks` 替身（重挂阶段二测试用；可注入注定失败的 `register_server` /
    /// 预置 `existing` 名集测同名跳过 / 记录 `inject_inputs` 的 plugin 根）/ recording hooks。
    struct RecordingRemountHooks {
        registered: std::sync::Mutex<Vec<String>>,
        injected_roots: std::sync::Mutex<Vec<std::path::PathBuf>>,
        existing: std::collections::HashSet<String>,
        fail_register: Option<String>,
        /// `true` ⇒ `mounted_servers` 为空（模拟「声明面 hook」：existing 含未挂载声明）。
        declaration_only: bool,
    }
    impl RecordingRemountHooks {
        fn new() -> Self {
            Self {
                registered: std::sync::Mutex::new(Vec::new()),
                injected_roots: std::sync::Mutex::new(Vec::new()),
                existing: std::collections::HashSet::new(),
                fail_register: None,
                declaration_only: false,
            }
        }
        fn failing(name: &str) -> Self {
            Self {
                fail_register: Some(name.to_string()),
                ..Self::new()
            }
        }
        /// 预置「既有 server 名」集（模拟用户配置已占名）→ 触发同名 skip / seed existing names。
        fn with_existing(names: &[&str]) -> Self {
            Self {
                existing: names.iter().map(|n| (*n).to_string()).collect(),
                ..Self::new()
            }
        }
        /// 声明面 hook：existing 只是声明（未挂载）→ mounted 权威为空（#286 复审 🟡3）。
        fn declaration_only(mut self) -> Self {
            self.declaration_only = true;
            self
        }
    }
    #[async_trait::async_trait]
    impl McpInstallHooks for RecordingRemountHooks {
        fn existing_servers(&self) -> std::collections::HashMap<BundleId, ServerName> {
            self.existing
                .iter()
                .filter_map(|n| BundleId::try_from(n.clone()).ok().map(|b| (b, n.clone())))
                .collect()
        }
        fn mounted_servers(&self) -> std::collections::HashSet<BundleId> {
            if self.declaration_only {
                std::collections::HashSet::new()
            } else {
                self.existing_servers().into_keys().collect()
            }
        }
        async fn register_server(
            &self,
            cfg: MCPServerConfig,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            if self.fail_register.as_deref() == Some(cfg.name()) {
                return Err(crate::settings::installer::McpHookError(format!(
                    "boom on {}",
                    cfg.name()
                )));
            }
            self.registered.lock().unwrap().push(cfg.name().to_string());
            Ok(())
        }
        async fn remove_server(
            &self,
            _id: &BundleId,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            Ok(())
        }
        async fn inject_inputs(
            &self,
            plugin_root: &std::path::Path,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            self.injected_roots
                .lock()
                .unwrap()
                .push(plugin_root.to_path_buf());
            Ok(())
        }
    }

    /// **挂载式** `McpInstallHooks` 替身（#152）：与 `RecordingRemountHooks` 不同——`register_server` 真调
    /// [`Computer::mount_server`] 把 bundled server 物化进 manager（而非仅记录名），用于断言重挂后是否
    /// **启动**达 running。镜像生产 `CliMcpHooks` / tfrobot `RuntimeMcpHooks` 的落点（mount_server）。
    struct MountingRemountHooks<'a, S: Session> {
        comp: &'a Computer<S>,
    }
    impl<'a, S: Session> MountingRemountHooks<'a, S> {
        fn new(comp: &'a Computer<S>) -> Self {
            Self { comp }
        }
    }
    #[async_trait::async_trait]
    impl<'a, S: Session> McpInstallHooks for MountingRemountHooks<'a, S> {
        fn existing_servers(&self) -> std::collections::HashMap<BundleId, ServerName> {
            // `existing_servers` 是同步方法，无法 await `list_mcp_servers`；fresh Computer 重挂期 manager 空
            // ⇒ 返回空集（reconcile 内首见胜、不与既有冲突）。对齐 `CliMcpHooks::new_remount` 的「构造期快照」
            // 语义——此处 comp 初始无 server，快照即空。
            std::collections::HashMap::new()
        }
        async fn register_server(
            &self,
            cfg: MCPServerConfig,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            self.comp
                .mount_server(cfg)
                .await
                .map_err(|e| crate::settings::installer::McpHookError(e.to_string()))
        }
        async fn remove_server(
            &self,
            id: &BundleId,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            self.comp
                .unmount_server(id)
                .await
                .map(|_| ())
                .map_err(|e| crate::settings::installer::McpHookError(e.to_string()))
        }
        async fn inject_inputs(
            &self,
            _plugin_root: &std::path::Path,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            // 测试 plugin（audit-mcp）无 `${input:}` ⇒ 无需注入；保持 no-op（生产 `CliMcpHooks` 此处加载
            // plugin inputs，本替身不复现该细节——#152 聚焦「重挂→启动」）。
            Ok(())
        }
    }

    /// 重启前装配：Computer A add marketplace（真实 clone）+ install audit@acme（写 ledger）→ 返回 home。
    async fn cold_start_setup95(tmp: &tempfile::TempDir) -> std::path::PathBuf {
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = build_marketplace_repo95(&tmp.path().join("repo"));
        let comp_a = Computer::new("a", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob-a"))
            .with_config_env({
                let env: EnvMap = std::iter::once((
                    "XDG_CONFIG_HOME".to_string(),
                    tmp.path().join("xdg").to_string_lossy().into_owned(),
                ))
                .collect();
                env
            });
        comp_a
            .add_marketplace(
                &url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        comp_a
            .install_plugin("audit@acme", InstallOptions::default(), None)
            .await
            .unwrap();
        home
    }

    /// declared 视图：显式启用 `audit@acme`（v0.3.0：install 落 `installed_disabled`、不写 enabledPlugins；
    /// 经 `reconcile_governance(declared=...)` 传入启用意图做 hermetic 恢复；#324 起亦可用 policy 注入 seam）。
    fn declared_audit_enabled() -> serde_json::Map<String, serde_json::Value> {
        serde_json::json!({ "enabledPlugins": { "audit@acme": true } })
            .as_object()
            .unwrap()
            .clone()
    }

    /// 冷启动恢复：Computer A 经 SDK API add+install（写 ledger），新 Computer B 同 skill_home
    /// 经 `reconcile_governance` 从 ledger 重挂 marketplace skill（registry 重启即空 → 恢复）+ 幂等。
    #[tokio::test]
    async fn reconcile_governance_cold_start_restores_installed_plugin() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = build_marketplace_repo95(&tmp.path().join("repo"));

        // ── 重启前：Computer A 添加 marketplace（真实 clone）+ 安装 plugin（写 installed_plugins.json）。
        let comp_a = Computer::new("a", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob-a"))
            .with_config_env({
                let env: EnvMap = std::iter::once((
                    "XDG_CONFIG_HOME".to_string(),
                    tmp.path().join("xdg").to_string_lossy().into_owned(),
                ))
                .collect();
                env
            });
        comp_a
            .add_marketplace(
                &url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        comp_a
            .install_plugin("audit@acme", InstallOptions::default(), None)
            .await
            .unwrap();
        // v0.3.0：install = installed_disabled，comp_a registry 里 skill 为 orphan（不活跃）。
        assert!(comp_a
            .skill_registry_arc()
            .read()
            .await
            .resolve("audit:code-review")
            .is_none());
        drop(comp_a);

        // ── 重启后：Computer B 同 skill_home、registry 为空 → reconcile_governance 从 ledger 恢复。
        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob-b"));
        assert!(
            comp_b
                .skill_registry_arc()
                .read()
                .await
                .resolve("audit:code-review")
                .is_none(),
            "新进程 registry 恢复前应为空"
        );

        let declared = declared_audit_enabled();
        let report = comp_b.reconcile_governance(None, Some(&declared)).await;
        assert_eq!(report.restored_plugins, vec!["audit@acme".to_string()]);
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        assert!(report.failed_marketplaces.is_empty());
        assert!(
            comp_b
                .skill_registry_arc()
                .read()
                .await
                .resolve("audit:code-review")
                .is_some(),
            "冷启动应从 ledger 恢复 marketplace skill（enabled）"
        );

        // 幂等：再调一次仍恢复同一 skill、不重复 / 不 panic。
        let report2 = comp_b.reconcile_governance(None, Some(&declared)).await;
        assert_eq!(
            report2.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        assert!(comp_b
            .skill_registry_arc()
            .read()
            .await
            .resolve("audit:code-review")
            .is_some());
    }

    /// #295：声明面换源 → boot recovery 报结构化冲突；旧能力按注册源恢复；**不降级**。
    #[tokio::test]
    async fn reconcile_governance_source_conflict_reports_without_degrading() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        // 另一个可 clone 的源（不得被使用）。
        let other_url = build_marketplace_repo95(&tmp.path().join("repo-b"));

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        let declared = serde_json::json!({
            "enabledPlugins": { "audit@acme": true },
            "extraKnownMarketplaces": { "acme": { "source": { "type": "git", "url": other_url } } }
        })
        .as_object()
        .unwrap()
        .clone();

        let report = comp_b.reconcile_governance(None, Some(&declared)).await;
        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        assert_eq!(report.marketplace_source_conflicts[0].marketplace, "acme");
        assert!(report.failed_marketplaces.is_empty());
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );

        // §5.14：validation 拒绝不得降级——直接断言 boot 降级判定所用的谓词（`has_degraded`），
        // 而非 lifecycle（本用例未 boot，初态 Created 下 `!= Degraded` 恒真、无覆盖力）。
        assert!(
            !comp_b.status.has_degraded(),
            "声明冲突不得产生 Degraded 诊断：{:?}",
            comp_b.status().await.diagnostics
        );
        let status = comp_b.status().await;
        assert!(
            status
                .diagnostics
                .iter()
                .all(|d| d.code != DiagnosticCode::MarketplaceSyncFailed),
            "声明冲突不得映射为 degraded 诊断：{:?}",
            status.diagnostics
        );
    }

    /// #267 / #295 残余：非法 `extraKnownMarketplaces` 声明被 settings 校验整条丢弃时，boot 恢复报告
    /// 必须可见（不改变丢弃语义、不计入 source_conflicts），旧注册源能力照常恢复。
    #[tokio::test]
    async fn reconcile_governance_reports_invalid_declaration_without_conflict() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let xdg = tmp.path().join("xdg");
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        ))
        .collect();
        // user settings：合法 enabledPlugins + 非法 marketplace 声明（typo URL → 校验期整条丢弃）。
        let settings_dir = xdg.join("a2c");
        std::fs::create_dir_all(&settings_dir).unwrap();
        let settings_path = settings_dir.join("settings.json");
        std::fs::write(
            &settings_path,
            serde_json::json!({
                "enabledPlugins": { "audit@acme": true },
                "extraKnownMarketplaces": {
                    "acme": { "source": { "type": "git", "url": "not-a-git-url" } }
                }
            })
            .to_string(),
        )
        .unwrap();

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"))
            .with_config_dir(tmp.path().join("config"))
            .with_config_env(env);
        let report = comp_b.reconcile_governance(None, None).await;

        // 按 scope/field 过滤断言（ambient policy 也可能产生诊断，不能假设总数恰好 1）。
        let error = report
            .marketplace_declaration_errors
            .iter()
            .find(|e| {
                e.scope == SettingsScope::User
                    && e.field == "extraKnownMarketplaces.acme.source.url"
            })
            .unwrap_or_else(|| panic!("非法声明必须在恢复报告可见：{report:?}"));
        assert_eq!(error.marketplace.as_deref(), Some("acme"), "{error:?}");
        assert!(error.reason.contains("malformed git url"), "{error:?}");
        assert_eq!(
            report
                .marketplace_declaration_errors
                .iter()
                .filter(|e| {
                    e.scope == SettingsScope::User
                        && e.field == "extraKnownMarketplaces.acme.source.url"
                })
                .count(),
            1,
            "同一非法声明不得重复计入：{report:?}"
        );
        assert_eq!(
            error.source_path,
            Some(settings_path.to_string_lossy().into_owned())
        );
        // 非法声明是「声明本身不可用」，不得混入合法换源冲突；校验丢弃语义不变（旧源照常恢复、不降级）。
        assert!(
            report.marketplace_source_conflicts.is_empty(),
            "非法声明不得计入换源冲突：{report:?}"
        );
        assert!(report.failed_marketplaces.is_empty());
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        assert!(
            !comp_b.status.has_degraded(),
            "非法声明可观测不得产生 Degraded 诊断：{:?}",
            comp_b.status().await.diagnostics
        );
    }

    /// 阶段二：给定 hooks → 重挂 bundled MCP server；report.remounted_servers 命中 + hook 收到注册 + 幂等。
    #[tokio::test]
    async fn reconcile_governance_remounts_bundled_servers_via_hooks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        let hooks = RecordingRemountHooks::new();
        let report = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;

        // skills 恢复 + bundled server 经 hooks 重挂。
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        assert_eq!(report.remounted_servers, vec!["audit-mcp".to_string()]);
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
        // #100 item3：重挂前按 plugin 根注入一次 inputs（`${input:}` D2 前缀回退前置）。
        assert_eq!(
            hooks.injected_roots.lock().unwrap().len(),
            1,
            "每 plugin 根仅注入一次 inputs"
        );

        // 幂等：二次调用仍重挂同一 server（register-or-update，by name 幂等）、不 panic。
        let report2 = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;
        assert_eq!(report2.remounted_servers, vec!["audit-mcp".to_string()]);
    }

    /// #286 复审 🟡3：reconcile 的 existing-wins 用**运行期挂载集**——声明面命中但未挂载仍应重挂。
    #[tokio::test]
    async fn reconcile_remount_ignores_declaration_only_existing_286() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;

        let comp_b = Computer::new("b286", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-286r"));
        let hooks = RecordingRemountHooks::with_existing(&["audit-mcp"]).declaration_only();
        let report = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;
        assert_eq!(report.remounted_servers, vec!["audit-mcp".to_string()]);
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()],
            "声明面命中但未挂载 → reconcile MUST 重挂（不得复现零投影半态）"
        );
    }

    /// rust-sdk#267（#248 残余）：`reconcile_governance(declared=None)` 的内部解析 MUST 纳入实例
    /// `--settings` flag 层——flag-only `enabledPlugins=true` 也要恢复技能并重挂 bundled server。
    #[tokio::test]
    async fn reconcile_governance_none_path_consumes_flag_settings_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();
        let env = instance_xdg_env_126(&tmp);

        let comp = Computer::new("c248a", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_dir(&wd)
            .with_config_env(env.clone())
            .with_flag_settings_path(&flag)
            .with_blob_cache_root(tmp.path().join("blob-248a"));
        let hooks = RecordingRemountHooks::new();
        let report = comp.reconcile_governance(Some(&hooks), None).await;
        assert_eq!(
            report.remounted_servers,
            vec!["audit-mcp".to_string()],
            "flag 层 enabledPlugins MUST 驱动 declared=None 的恢复重挂"
        );
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );

        // 对照：同上下文无 flag 层 → 不激活（证明重挂来自 flag 层）。
        let blind = Computer::new("c248b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob-248b"));
        let blind_hooks = RecordingRemountHooks::new();
        let blind_report = blind.reconcile_governance(Some(&blind_hooks), None).await;
        assert!(
            blind_report.remounted_servers.is_empty(),
            "无 flag 层时 MUST 不重挂（对照）"
        );
        assert!(blind_hooks.registered.lock().unwrap().is_empty());
    }

    /// rust-sdk#267（#248 残余）：`declared=Some` 分支的 `scope_layers` 也必须纳入 flag 层——
    /// flag=true + project=true 时 origin=Flag（受信），MUST NOT 误落 project-origin 的 PENDING 审批门。
    #[tokio::test]
    async fn reconcile_governance_declared_some_treats_flag_origin_as_trusted_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(wd.join(".tfrobot")).unwrap();
        std::fs::write(
            wd.join(".tfrobot").join("settings.json"),
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();
        let env = instance_xdg_env_126(&tmp);

        let comp = Computer::new("c248c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_config_env(env)
            .with_flag_settings_path(&flag)
            .with_blob_cache_root(tmp.path().join("blob-248c"));
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;
        assert!(
            report.pending_bundled_servers.is_empty(),
            "flag 受信 scope MUST 压过 project-origin（不落 PENDING）"
        );
        assert_eq!(
            report.remounted_servers,
            vec!["audit-mcp".to_string()],
            "flag+project 重叠时 MUST 直挂"
        );
    }

    /// rust-sdk#267 合入 #302 契约：非法 marketplace 声明的 **Flag** 校验错误不进恢复报告字段
    /// （CLI 启动边界已单独打印、避免重复）；非 CLI 取路（直接 `resolve_settings`）仍保留全量（含 Flag）。
    #[tokio::test]
    async fn reconcile_governance_declaration_errors_flag_dedupe_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(
            &flag,
            r#"{"extraKnownMarketplaces":{"acme":{"source":{"type":"git","url":"garbage"}}}}"#,
        )
        .unwrap();

        let comp = Computer::new("c248o", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_config_env(env.clone())
            .with_flag_settings_path(&flag)
            .with_blob_cache_root(tmp.path().join("blob-248o"));
        let report = comp
            .reconcile_governance(Some(&RecordingRemountHooks::new()), None)
            .await;
        assert!(
            report
                .marketplace_declaration_errors
                .iter()
                .all(|error| error.scope != SettingsScope::Flag),
            "Flag 校验错误 MUST NOT 进报告字段（CLI 已单独打印）：{:?}",
            report.marketplace_declaration_errors
        );

        // 非 CLI 取路：直接解析仍保留 Flag 校验错误（含 WARN 全量日志之外的结构化入口）。
        let resolved =
            crate::settings::scope::resolve_settings(crate::settings::scope::ResolveSettingsArgs {
                cwd: Some(&wd),
                env: Some(&env),
                flag_settings_path: Some(&flag),
                policy_settings: None,
            });
        let all = crate::settings::recovery::marketplace_declaration_errors(&resolved.errors);
        assert!(
            all.iter().any(|error| error.scope == SettingsScope::Flag),
            "非 CLI 取路（resolve_settings）MUST 保留 Flag 校验错误：{all:?}"
        );
    }

    /// rust-sdk#267 独立审查 🟡1：实例 flag/policy 的显式 `enabledPlugins` MUST 覆盖调用方
    /// `declared`（flag-blind caller 的旧视图不得把受信层 disable 压成 enable）。
    /// 双向锁定：flag=false + declared=true → 不挂载；flag=true + declared=false → 挂载。
    #[tokio::test]
    async fn reconcile_governance_instance_flag_overrides_caller_declared_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":false}}"#).unwrap();

        // 受信层显式 disable + 调用方（flag-blind）declared=true → MUST NOT 挂载。
        let comp_disabled =
            Computer::new("c248m", SilentSession::new("s"), None, None, false, false)
                .with_skill_home(home.clone())
                .with_config_dir(&wd)
                .with_config_env(env.clone())
                .with_flag_settings_path(&flag)
                .with_blob_cache_root(tmp.path().join("blob-248m"));
        let hooks_disabled = RecordingRemountHooks::new();
        let report_disabled = comp_disabled
            .reconcile_governance(Some(&hooks_disabled), Some(&declared_audit_enabled()))
            .await;
        assert!(
            report_disabled.remounted_servers.is_empty(),
            "实例 flag=false MUST 覆盖 caller declared=true（受信层 disable 不得被压过）"
        );
        assert!(report_disabled.pending_bundled_servers.is_empty());
        assert!(hooks_disabled.registered.lock().unwrap().is_empty());

        // 对称：受信层显式 enable + 调用方 declared=false → MUST 挂载。
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();
        let caller_disabled: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "enabledPlugins": { "audit@acme": false } })
                .as_object()
                .unwrap()
                .clone();
        let comp_enabled =
            Computer::new("c248n", SilentSession::new("s"), None, None, false, false)
                .with_skill_home(home)
                .with_config_dir(&wd)
                .with_config_env(env)
                .with_flag_settings_path(&flag)
                .with_blob_cache_root(tmp.path().join("blob-248n"));
        let hooks_enabled = RecordingRemountHooks::new();
        let report_enabled = comp_enabled
            .reconcile_governance(Some(&hooks_enabled), Some(&caller_disabled))
            .await;
        assert_eq!(
            report_enabled.remounted_servers,
            vec!["audit-mcp".to_string()],
            "实例 flag=true MUST 覆盖 caller declared=false（受信层 enable 生效）"
        );
    }

    /// rust-sdk#267（#248 残余）：`list_pending_bundled_approvals` 必须消费 flag 层——
    /// flag 的 `false` 能压过 project 的 `true`（修复前 flag 缺席，pending 仍非空）。
    #[tokio::test]
    async fn list_pending_bundled_approvals_consumes_flag_layer_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(wd.join(".tfrobot")).unwrap();
        std::fs::write(
            wd.join(".tfrobot").join("settings.json"),
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let env = instance_xdg_env_126(&tmp);

        let project_only =
            Computer::new("c248d", SilentSession::new("s"), None, None, false, false)
                .with_skill_home(home.clone())
                .with_config_dir(&wd)
                .with_config_env(env.clone())
                .with_blob_cache_root(tmp.path().join("blob-248d"));
        assert_eq!(
            project_only.list_pending_bundled_approvals().len(),
            1,
            "project-only 启用 MUST 落 PENDING（正对照）"
        );

        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":false}}"#).unwrap();
        let with_flag = Computer::new("c248e", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_config_env(env)
            .with_flag_settings_path(&flag)
            .with_blob_cache_root(tmp.path().join("blob-248e"));
        assert!(
            with_flag.list_pending_bundled_approvals().is_empty(),
            "flag=false MUST 压过 project=true（flag 层必须被消费）"
        );
    }

    /// rust-sdk#267（#248 残余）：归属视图（`enabled_bundled_ownership` → `list_mcp_servers_with_metadata`）
    /// 必须消费 flag 层——flag-only 启用的 bundled server 以 `managedBy=plugin` 出现。
    #[tokio::test]
    async fn list_mcp_servers_with_metadata_consumes_flag_layer_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();

        let comp = Computer::new("c248f", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_dir(&wd)
            .with_config_env(env.clone())
            .with_flag_settings_path(&flag)
            .with_blob_cache_root(tmp.path().join("blob-248f"));
        let meta = comp.list_mcp_servers_with_metadata().await;
        let audit = meta
            .iter()
            .find(|m| m.name == "audit-mcp")
            .expect("flag-only 启用的 bundled server MUST 出现在归属视图");
        assert!(
            matches!(audit.managed_by, McpOwnership::Plugin { .. }),
            "flag 启用的 bundled server MUST 标 managedBy=plugin"
        );

        // 对照：无 flag 层 → 未启用，不在归属视图。`with_config_dir` 令 project/local 锚定空 wd，
        // 避免宿主进程 cwd 的 `.tfrobot/settings.json` 污染（审查 🟡2：hermetic）。
        let blind = Computer::new("c248g", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob-248g"));
        assert!(
            blind
                .list_mcp_servers_with_metadata()
                .await
                .iter()
                .all(|m| m.name != "audit-mcp"),
            "无 flag 层时 MUST 不出现（对照）"
        );
    }

    /// rust-sdk#267（#248 残余）：`enabled_bundled_ownership` 的 project/local 锚点 MUST 是**实例**
    /// `config_dir`（而非进程 cwd）——嵌入宿主 `with_config_dir` 下 project-scope 启用态要被看见。
    #[tokio::test]
    async fn enabled_bundled_ownership_anchors_project_at_config_dir_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(wd.join(".tfrobot")).unwrap();
        std::fs::write(
            wd.join(".tfrobot").join("settings.json"),
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let env = instance_xdg_env_126(&tmp);

        let comp = Computer::new("c248h", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob-248h"));
        let meta = comp.list_mcp_servers_with_metadata().await;
        let audit = meta
            .iter()
            .find(|m| m.name == "audit-mcp")
            .expect("实例 config_dir 的 project 启用态 MUST 进入归属视图");
        assert!(matches!(audit.managed_by, McpOwnership::Plugin { .. }));
    }

    /// rust-sdk#267（#248 残余）：`instance_config_context` 组装快照时 MUST 接实例 flag settings
    /// （`plugins.enabled` 出现 flag-origin 条目）；对照无 flag 层不出现。
    #[tokio::test]
    async fn instance_config_context_consumes_flag_settings_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();

        let comp = Computer::new("c248i", SilentSession::new("s"), None, None, false, false)
            .with_config_env(env.clone())
            .with_flag_settings_path(&flag)
            .with_policy_settings(serde_json::Map::new());
        let policy = comp.effective_policy_settings();
        let ctx = comp.instance_config_context(&wd, &home, WriteScope::Local, policy.as_ref());
        let snap = load_config(&ctx);
        let entry = snap
            .plugins
            .enabled
            .iter()
            .find(|e| e.id == "audit@acme")
            .expect("flag 层 enabledPlugins MUST 进入 instance_config_context 快照");
        assert!(entry.enabled);
        assert_eq!(entry.origin, ProvenanceScope::Flag);

        // 对照：无 flag 层 → 不出现。
        let blind = Computer::new("c248j", SilentSession::new("s"), None, None, false, false)
            .with_config_env(env)
            .with_policy_settings(serde_json::Map::new());
        let blind_policy = blind.effective_policy_settings();
        let blind_ctx =
            blind.instance_config_context(&wd, &home, WriteScope::Local, blind_policy.as_ref());
        assert!(
            load_config(&blind_ctx)
                .plugins
                .enabled
                .iter()
                .all(|e| e.id != "audit@acme"),
            "无 flag 层时 MUST 不出现（对照）"
        );
    }

    /// #324：policy 注入 seam 在 config 快照 / governance / ownership / reconcile 同源生效。
    #[tokio::test]
    async fn policy_injection_consistent_across_config_governance_ownership_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        // flag 层显式 false，用于验证 policy 层优先级高于 flag。
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":false}}"#).unwrap();
        let policy: serde_json::Map<String, serde_json::Value> = serde_json::json!({
            "enabledPlugins": { "audit@acme": true },
            "strictKnownMarketplaces": true
        })
        .as_object()
        .unwrap()
        .clone();
        let comp = Computer::new(
            "c324-policy",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(&wd)
        .with_config_env(env.clone())
        .with_flag_settings_path(&flag)
        .with_policy_settings(policy)
        .with_blob_cache_root(tmp.path().join("blob-324-policy"));

        // 统一 resolver 收口（所有权/待批准/回滚诊断等共用）消费注入 policy，且 policy 胜 flag。
        // #324 三审：显式传实例 env，避免读取宿主进程 env（hermetic）。
        let resolved_settings = comp.resolved_runtime_settings_at(Some(&env), None);
        assert_eq!(
            resolved_settings
                .get("enabledPlugins")
                .and_then(|v| v.get("audit@acme")),
            Some(&serde_json::json!(true)),
            "policy injected value must override flag false"
        );

        // config 快照（instance_config_context）消费注入 policy。
        let policy = comp.effective_policy_settings();
        let ctx = comp.instance_config_context(&wd, &home, WriteScope::Local, policy.as_ref());
        let cfg = load_config(&ctx);
        let enabled = cfg
            .plugins
            .enabled
            .iter()
            .find(|e| e.id == "audit@acme")
            .expect("注入 policy enabledPlugins 须进入 config 快照");
        assert!(enabled.enabled);
        assert_eq!(enabled.origin, ProvenanceScope::Policy);
        assert_eq!(cfg.marketplace.strict, Some(true));

        // governance 快照同源消费注入 policy。
        let gov = comp.governance_snapshot().await.unwrap();
        let plugin = gov
            .plugins
            .iter()
            .find(|p| p.id == "audit@acme")
            .expect("已安装 plugin MUST 出现在治理快照");
        assert!(plugin.enabled, "注入 policy 启用 MUST 在治理快照生效");
        assert_eq!(plugin.enablement_scope, Some(ProvenanceScope::Policy));
        assert_eq!(plugin.status, PluginStatus::InstalledEnabled);
        let mp = gov
            .marketplaces
            .iter()
            .find(|m| m.name == "acme")
            .expect("marketplace acme 应出现");
        assert!(mp.strict, "注入 policy strictKnownMarketplaces 应生效");
        assert_eq!(
            mp.decision,
            crate::governance::GovernanceDecision::Restricted
        );

        // ownership 视图消费同一 policy（enabledPlugins=true → bundled server 归 plugin）。
        let meta = comp.list_mcp_servers_with_metadata().await;
        let audit = meta
            .iter()
            .find(|m| m.name == "audit-mcp")
            .expect("policy 启用的 bundled server 应进入 ownership 视图");
        assert!(matches!(audit.managed_by, McpOwnership::Plugin { .. }));

        // reconcile 同源消费注入 policy，且受信层 enable 覆盖 caller declared=false。
        let caller_disabled: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "enabledPlugins": { "audit@acme": false } })
                .as_object()
                .unwrap()
                .clone();
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&caller_disabled))
            .await;
        assert_eq!(
            report.remounted_servers,
            vec!["audit-mcp".to_string()],
            "注入 policy enable MUST 覆盖 caller declared=false 并重挂"
        );

        // 公开 Computer CRUD 路径（instance_config_context + enabled_bundled_ownership）同源消费 policy：
        // policy 启用 plugin 的 bundled server 受归属门保护，直接 remove 被拒。
        let audit_bid = BundleId::try_from(audit_mcp_bundle_id()).unwrap();
        let err = comp
            .remove_server(&audit_bid)
            .await
            .expect_err("policy-enabled bundled server must be protected from direct remove");
        assert!(
            matches!(&err, ComputerError::ConfigPersist(msg) if msg.contains("synthesized")),
            "{err:?}"
        );
    }

    /// #324：`reconcile_governance(declared=Some)` 必须由实例注入 policy 的安全层字段覆盖
    /// policy-blind caller 视图，不能绕过 `deniedMcpServers`。
    #[tokio::test]
    async fn reconcile_governance_injected_policy_security_layer_overrides_declared_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let bid = audit_mcp_bundle_id();
        let policy: serde_json::Map<String, serde_json::Value> = serde_json::json!({
            "enabledPlugins": { "audit@acme": true },
            "deniedMcpServers": [bid]
        })
        .as_object()
        .unwrap()
        .clone();
        let comp = Computer::new(
            "c324-deny",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(&wd)
        .with_config_env(env)
        .with_policy_settings(policy)
        .with_blob_cache_root(tmp.path().join("blob-324-deny"));
        // policy-blind caller view：只含 enabledPlugins，不含 deniedMcpServers。
        let declared = declared_audit_enabled();
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared))
            .await;
        assert!(
            report.remounted_servers.is_empty(),
            "injected policy deniedMcpServers MUST override policy-blind declared: {report:?}"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "denied bundled server MUST NOT register"
        );
        assert!(report.pending_bundled_servers.is_empty());
    }

    /// #324 复审 🔴：policy `allowedMcpServers` 必须整体替换 caller declared 名单（不做并集），
    /// caller 旧白名单不得扩宽 policy 白名单。
    #[tokio::test]
    async fn reconcile_governance_policy_allowed_replaces_declared_allowlist_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let bid = audit_mcp_bundle_id();
        let policy: serde_json::Map<String, serde_json::Value> = serde_json::json!({
            "enabledPlugins": { "audit@acme": true },
            "allowedMcpServers": ["other-server"]
        })
        .as_object()
        .unwrap()
        .clone();
        let comp = Computer::new(
            "c324-allow",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(&wd)
        .with_config_env(env)
        .with_policy_settings(policy)
        .with_managed_mcp_path(tmp.path().join("no-managed-mcp.json"))
        .with_blob_cache_root(tmp.path().join("blob-324-allow"));
        // caller declared 携带旧白名单（含 bid）；policy 白名单不含 bid → 必须以 policy 为准拒绝。
        let declared: serde_json::Map<String, serde_json::Value> = serde_json::json!({
            "enabledPlugins": { "audit@acme": true },
            "allowedMcpServers": [bid]
        })
        .as_object()
        .unwrap()
        .clone();
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared))
            .await;
        assert!(
            report.remounted_servers.is_empty(),
            "policy allowedMcpServers MUST replace caller list (caller allow must not widen): {report:?}"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "bid absent from policy allowlist MUST NOT register"
        );
    }

    /// #324 复审 🟡：flag `disabledMcpjsonServers` 必须覆盖 flag-blind caller declared，不能绕过禁用。
    #[tokio::test]
    async fn reconcile_governance_flag_disabled_mcpjson_overrides_declared_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let bid = audit_mcp_bundle_id();
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(
            &flag,
            serde_json::json!({ "disabledMcpjsonServers": [bid] }).to_string(),
        )
        .unwrap();
        let comp = Computer::new(
            "c324-flag-deny",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(&wd)
        .with_config_env(env)
        .with_flag_settings_path(&flag)
        .with_policy_settings(serde_json::Map::new())
        .with_managed_mcp_path(tmp.path().join("no-managed-mcp.json"))
        .with_blob_cache_root(tmp.path().join("blob-324-flag-deny"));
        // flag-blind caller：只含 enabledPlugins，不含 disabledMcpjsonServers。
        let declared = declared_audit_enabled();
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared))
            .await;
        assert!(
            report.remounted_servers.is_empty(),
            "flag disabledMcpjsonServers MUST override flag-blind declared: {report:?}"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "flag-disabled bundled server MUST NOT register"
        );
        assert!(report.pending_bundled_servers.is_empty());
    }

    /// #324 复审 🟡：注入 policy `enabledPlugins:false` 压过 flag/caller true（policy 最高优先）。
    #[tokio::test]
    async fn reconcile_governance_policy_disabled_overrides_flag_and_declared_true_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();
        let policy: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "enabledPlugins": { "audit@acme": false } })
                .as_object()
                .unwrap()
                .clone();
        let comp = Computer::new(
            "c324-pol-off",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(&wd)
        .with_config_env(env.clone())
        .with_flag_settings_path(&flag)
        .with_policy_settings(policy)
        .with_managed_mcp_path(tmp.path().join("no-managed-mcp.json"))
        .with_blob_cache_root(tmp.path().join("blob-324-pol-off"));
        // #324 三审：显式传实例 env，避免读取宿主进程 env（hermetic）。
        let resolved = comp.resolved_runtime_settings_at(Some(&env), None);
        assert_eq!(
            resolved
                .get("enabledPlugins")
                .and_then(|v| v.get("audit@acme")),
            Some(&serde_json::json!(false)),
            "policy false must override flag/caller true"
        );
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;
        assert!(
            report.remounted_servers.is_empty(),
            "policy enabledPlugins=false MUST disable plugin and skip remount: {report:?}"
        );
        assert!(hooks.registered.lock().unwrap().is_empty());
    }

    /// #324 复审：`with_managed_mcp_path` 隔离 policy-scope `managed-mcp.json`（settings policy seam
    /// 不覆盖该 MCP 定义层）。
    #[tokio::test]
    async fn with_managed_mcp_path_isolates_policy_mcp_definitions_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let managed = tmp.path().join("managed-mcp.json");
        std::fs::write(
            &managed,
            serde_json::json!({
                "servers": {
                    "policy-only-srv": {
                        "type": "stdio",
                        "server_parameters": {"command": "node"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let comp = Computer::new(
            "c324-mcp",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(&wd)
        .with_config_env(env.clone())
        .with_policy_settings(serde_json::Map::new())
        .with_managed_mcp_path(&managed)
        .with_blob_cache_root(tmp.path().join("blob-324-mcp"));
        let policy = comp.effective_policy_settings();
        let ctx = comp.instance_config_context(&wd, &home, WriteScope::Local, policy.as_ref());
        let snap = load_config(&ctx);
        let srv = snap
            .mcp
            .servers
            .iter()
            .find(|s| s.name == "policy-only-srv")
            .expect("managed_mcp_path override must project policy server");
        assert_eq!(srv.origin, ProvenanceScope::Policy);
        let bid = crate::mcp_clients::bundle_id::resolve_bundle_id(&srv.config);
        assert!(
            comp.non_plugin_declared_bundle_ids(&home, Some(&env))
                .contains(&bid),
            "non_plugin_declared_bundle_ids must honor managed_mcp_path override"
        );
        assert!(
            comp.clone()
                .non_plugin_declared_bundle_ids(&home, Some(&env))
                .contains(&bid),
            "Clone must retain managed_mcp_path override"
        );
        assert!(
            comp.clone_for_handlers()
                .non_plugin_declared_bundle_ids(&home, Some(&env))
                .contains(&bid),
            "clone_for_handlers must retain managed_mcp_path override"
        );

        let isolated = Computer::new(
            "c324-mcp-iso",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(&wd)
        .with_config_env(env.clone())
        .with_policy_settings(serde_json::Map::new())
        .with_managed_mcp_path(tmp.path().join("no-managed-mcp.json"))
        .with_blob_cache_root(tmp.path().join("blob-324-mcp-iso"));
        let iso_policy = isolated.effective_policy_settings();
        let iso_ctx =
            isolated.instance_config_context(&wd, &home, WriteScope::Local, iso_policy.as_ref());
        let iso_snap = load_config(&iso_ctx);
        assert!(
            iso_snap
                .mcp
                .servers
                .iter()
                .all(|s| s.name != "policy-only-srv"),
            "isolated managed path must drop ambient policy servers"
        );
        assert!(
            !isolated
                .non_plugin_declared_bundle_ids(&home, Some(&env))
                .contains(&bid),
            "isolated managed path must exclude policy server bundle_id"
        );
        #[cfg(feature = "cli")]
        {
            assert!(
                comp.declared_mcp_servers()
                    .iter()
                    .any(|cfg| cfg.name() == "policy-only-srv"),
                "declared_mcp_servers must honor managed_mcp_path override"
            );
            assert!(
                isolated
                    .declared_mcp_servers()
                    .iter()
                    .all(|cfg| cfg.name() != "policy-only-srv"),
                "isolated managed path must exclude policy server from declared_mcp_servers"
            );
        }
        let governance = comp
            .governance_snapshot()
            .await
            .expect("governance_snapshot must succeed with managed-mcp policy path");
        let iso_governance = isolated
            .governance_snapshot()
            .await
            .expect("governance_snapshot must succeed with isolated managed-mcp path");
        assert_eq!(
            governance.revision, iso_governance.revision,
            "policy managed-mcp definition layer must not alter marketplace/plugin governance projection"
        );
        assert!(
            governance.diagnostics.is_empty(),
            "{:?}",
            governance.diagnostics
        );
        assert!(
            iso_governance.diagnostics.is_empty(),
            "{:?}",
            iso_governance.diagnostics
        );
    }

    fn json_map_324(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// #324 三审：`overlay_high_precedence` 按字段区分语义——policy-only 名单整值替换（空数组清空 caller），
    /// 共享数组/对象走 `merge_read`（并集/深合并）；表驱动覆盖空数组/空对象/null/标量/类型变化/嵌套对象数组。
    #[test]
    fn overlay_high_precedence_is_field_aware_table_324() {
        let cases: Vec<(
            &str,
            serde_json::Value,
            serde_json::Value,
            serde_json::Value,
        )> = vec![
            (
                "allowedMcpServers",
                serde_json::json!(["audit"]),
                serde_json::json!([]),
                serde_json::json!([]),
            ),
            (
                "deniedMcpServers",
                serde_json::json!(["audit"]),
                serde_json::json!([]),
                serde_json::json!([]),
            ),
            (
                "deniedMcpServers",
                serde_json::json!(["audit"]),
                serde_json::json!(["other"]),
                serde_json::json!(["other"]),
            ),
            (
                "disabledMcpjsonServers",
                serde_json::json!(["audit"]),
                serde_json::json!(["other"]),
                serde_json::json!(["audit", "other"]),
            ),
            (
                "disabledMcpjsonServers",
                serde_json::json!(["audit"]),
                serde_json::json!([]),
                serde_json::json!(["audit"]),
            ),
            (
                "disabledMcpjsonServers",
                serde_json::json!([]),
                serde_json::json!(["audit"]),
                serde_json::json!(["audit"]),
            ),
            (
                "enabledMcpjsonServers",
                serde_json::json!(["a", "b"]),
                serde_json::json!(["b", "c"]),
                serde_json::json!(["a", "b", "c"]),
            ),
            (
                "readRoots",
                serde_json::json!(["/a"]),
                serde_json::json!(["/b"]),
                serde_json::json!(["/a", "/b"]),
            ),
            (
                "readRoots",
                serde_json::json!(["/a"]),
                serde_json::json!([]),
                serde_json::json!(["/a"]),
            ),
            (
                "extraKnownMarketplaces",
                serde_json::json!({"one": {"source": {"type": "git", "url": "u1"}}}),
                serde_json::json!({"two": {"source": {"type": "git", "url": "u2"}}}),
                serde_json::json!({
                    "one": {"source": {"type": "git", "url": "u1"}},
                    "two": {"source": {"type": "git", "url": "u2"}}
                }),
            ),
            (
                "extraKnownMarketplaces",
                serde_json::json!({"one": {"source": {"type": "git", "url": "u1"}}}),
                serde_json::json!({}),
                serde_json::json!({"one": {"source": {"type": "git", "url": "u1"}}}),
            ),
            (
                "extraKnownMarketplaces",
                serde_json::json!({"one": {}}),
                serde_json::json!(null),
                serde_json::json!(null),
            ),
            (
                "extraKnownMarketplaces",
                serde_json::json!(null),
                serde_json::json!({"one": {}}),
                serde_json::json!({"one": {}}),
            ),
            (
                "enabledPlugins",
                serde_json::json!({"a@mp": true, "b@mp": false}),
                serde_json::json!({"b@mp": true, "c@mp": true}),
                serde_json::json!({"a@mp": true, "b@mp": true, "c@mp": true}),
            ),
            (
                "permissions",
                serde_json::json!({"allow": ["a"], "nested": {"deny": ["x"]}}),
                serde_json::json!({"allow": ["b", "a"], "nested": {"deny": ["y"], "extra": 1}}),
                serde_json::json!({
                    "allow": ["a", "b"],
                    "nested": {"deny": ["x", "y"], "extra": 1}
                }),
            ),
            (
                "enableAllProjectMcpServers",
                serde_json::json!(true),
                serde_json::json!(false),
                serde_json::json!(false),
            ),
            (
                "enableAllProjectMcpServers",
                serde_json::json!(false),
                serde_json::json!(true),
                serde_json::json!(true),
            ),
            (
                "permissions",
                serde_json::json!(["x"]),
                serde_json::json!({"allow": []}),
                serde_json::json!({"allow": []}),
            ),
            (
                "permissions",
                serde_json::json!("low"),
                serde_json::json!([1, 2]),
                serde_json::json!([1, 2]),
            ),
            (
                "permissions",
                serde_json::json!({"x": 1}),
                serde_json::json!(42),
                serde_json::json!(42),
            ),
            (
                "permissions",
                serde_json::json!(["x"]),
                serde_json::json!(null),
                serde_json::json!(null),
            ),
            (
                "permissions",
                serde_json::json!(null),
                serde_json::json!("high"),
                serde_json::json!("high"),
            ),
        ];
        for (field, low, high, expected) in cases {
            assert_eq!(
                overlay_high_precedence(field, &low, &high),
                expected,
                "field={field} low={low} high={high}"
            );
        }
    }

    /// #324 三审：受信层 overlay 逐字段语义——Flag 五字段全分支（对象深合并 / 共享数组并集 /
    /// 标量高优先 / policy-only 不从 flag 生效）；Policy 名单整值替换 + 其余共享字段 `merge_read`。
    #[test]
    fn overlay_instance_trusted_overrides_per_field_semantics_324() {
        let bid = "audit_mcp";
        let declared = json_map_324(serde_json::json!({
            "enabledPlugins": {"audit@acme": true},
            "allowedMcpServers": [bid],
            "deniedMcpServers": [bid],
            "disabledMcpjsonServers": [bid],
            "enabledMcpjsonServers": ["caller-enabled"],
            "enableAllProjectMcpServers": false,
            "extraKnownMarketplaces": {"caller-mp": {"source": {"type": "git", "url": "u-caller"}}},
            "readRoots": ["/caller"],
            "customScalar": "caller"
        }));
        let flag = json_map_324(serde_json::json!({
            "enabledPlugins": {"other@acme": true},
            "disabledMcpjsonServers": ["other"],
            "enabledMcpjsonServers": ["flag-enabled"],
            "enableAllProjectMcpServers": true,
            "extraKnownMarketplaces": {"flag-mp": {"source": {"type": "git", "url": "u-flag"}}},
            "allowedMcpServers": [bid],
            "deniedMcpServers": [bid],
            "unlistedFlagKey": "ignored"
        }));
        let policy = json_map_324(serde_json::json!({
            "enabledPlugins": {"audit@acme": false, "policy@acme": true},
            "allowedMcpServers": ["policy-only"],
            "deniedMcpServers": ["policy-denied"],
            "disabledMcpjsonServers": ["policy-disabled"],
            "enabledMcpjsonServers": ["policy-enabled"],
            "enableAllProjectMcpServers": false,
            "extraKnownMarketplaces": {"policy-mp": {"source": {"type": "git", "url": "u-policy"}}},
            "readRoots": ["/policy"]
        }));
        // Flag-only 断言：每个受信字段分支单独可见（尤其 enableAllProjectMcpServers=true 不被后续
        // policy=false 掩盖）；flag 层不能注入 policy-only，caller 过期 policy-only 仍被剥离。
        let flag_only = overlay_instance_trusted_overrides(
            &declared,
            &[(SettingsScope::Flag, flag.clone())],
            true,
        );
        assert_eq!(
            flag_only.get("enableAllProjectMcpServers"),
            Some(&serde_json::json!(true)),
            "flag enableAllProjectMcpServers=true must override caller false"
        );
        assert_eq!(
            flag_only.get("enabledMcpjsonServers"),
            Some(&serde_json::json!(["caller-enabled", "flag-enabled"]))
        );
        assert_eq!(
            flag_only.get("disabledMcpjsonServers"),
            Some(&serde_json::json!([bid, "other"]))
        );
        assert_eq!(
            flag_only.get("enabledPlugins"),
            Some(&serde_json::json!({"audit@acme": true, "other@acme": true}))
        );
        assert!(
            flag_only
                .get("extraKnownMarketplaces")
                .and_then(|value| value.get("flag-mp"))
                .is_some(),
            "flag extraKnownMarketplaces must be deep-merged"
        );
        assert!(!flag_only.contains_key("allowedMcpServers"));
        assert!(!flag_only.contains_key("deniedMcpServers"));
        assert!(!flag_only.contains_key("unlistedFlagKey"));

        let out = overlay_instance_trusted_overrides(
            &declared,
            &[(SettingsScope::Flag, flag), (SettingsScope::Policy, policy)],
            true,
        );
        assert_eq!(
            out.get("allowedMcpServers"),
            Some(&serde_json::json!(["policy-only"]))
        );
        assert_eq!(
            out.get("deniedMcpServers"),
            Some(&serde_json::json!(["policy-denied"]))
        );
        assert_eq!(
            out.get("disabledMcpjsonServers"),
            Some(&serde_json::json!([bid, "other", "policy-disabled"]))
        );
        assert_eq!(
            out.get("enabledMcpjsonServers"),
            Some(&serde_json::json!([
                "caller-enabled",
                "flag-enabled",
                "policy-enabled"
            ]))
        );
        assert_eq!(
            out.get("enableAllProjectMcpServers"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            out.get("enabledPlugins"),
            Some(&serde_json::json!({
                "audit@acme": false,
                "other@acme": true,
                "policy@acme": true
            }))
        );
        assert_eq!(
            out.get("extraKnownMarketplaces"),
            Some(&serde_json::json!({
                "caller-mp": {"source": {"type": "git", "url": "u-caller"}},
                "flag-mp": {"source": {"type": "git", "url": "u-flag"}},
                "policy-mp": {"source": {"type": "git", "url": "u-policy"}}
            }))
        );
        assert_eq!(
            out.get("readRoots"),
            Some(&serde_json::json!(["/caller", "/policy"]))
        );
        assert_eq!(out.get("customScalar"), Some(&serde_json::json!("caller")));
        assert!(!out.contains_key("unlistedFlagKey"));
    }

    /// #324 三审：注入 policy seam 激活时 caller declared 自带（可能过期 ambient）的 policy-only
    /// 名单先剥离；仅当实例 effective policy 层显式提供时才按整值重插（空数组也会清空 caller）；
    /// 未注入 seam 时保持既有 caller 行为（#169 兼容）。
    #[test]
    fn overlay_instance_trusted_overrides_strips_stale_policy_only_324() {
        let bid = "audit_mcp";
        let declared = json_map_324(serde_json::json!({
            "enabledPlugins": {"audit@acme": true},
            "allowedMcpServers": [bid],
            "deniedMcpServers": [bid]
        }));
        for policy in [
            serde_json::Map::new(),
            json_map_324(serde_json::json!({"enabledPlugins": {"audit@acme": true}})),
        ] {
            let out = overlay_instance_trusted_overrides(
                &declared,
                &[(SettingsScope::Policy, policy)],
                true,
            );
            assert!(
                !out.contains_key("allowedMcpServers"),
                "stale caller allowedMcpServers must be stripped when policy does not provide it"
            );
            assert!(
                !out.contains_key("deniedMcpServers"),
                "stale caller deniedMcpServers must be stripped when policy does not provide it"
            );
            assert_eq!(
                out.get("enabledPlugins"),
                Some(&serde_json::json!({"audit@acme": true}))
            );
        }

        // Flag 层不能注入 policy-only 字段（即使畸形 map 出现也忽略）。
        let flag = json_map_324(serde_json::json!({
            "allowedMcpServers": [bid],
            "deniedMcpServers": [bid]
        }));
        let out =
            overlay_instance_trusted_overrides(&declared, &[(SettingsScope::Flag, flag)], true);
        assert!(!out.contains_key("allowedMcpServers"));
        assert!(!out.contains_key("deniedMcpServers"));

        // 实例 policy 显式提供空数组：清空 caller；未提供的另一 policy-only 仍不保留 caller 值。
        let explicit = json_map_324(serde_json::json!({"deniedMcpServers": []}));
        let out = overlay_instance_trusted_overrides(
            &declared,
            &[(SettingsScope::Policy, explicit.clone())],
            true,
        );
        assert_eq!(out.get("deniedMcpServers"), Some(&serde_json::json!([])));
        assert!(!out.contains_key("allowedMcpServers"));

        // 未注入 seam（ambient 模式）：保持既有 public 行为——caller declared 自带 policy-only
        // 继续生效（#169 兼容）；ambient Policy 层显式提供时仍整值替换对应键。
        let ambient = overlay_instance_trusted_overrides(
            &declared,
            &[(SettingsScope::Policy, serde_json::Map::new())],
            false,
        );
        assert_eq!(
            ambient.get("allowedMcpServers"),
            Some(&serde_json::json!([bid]))
        );
        assert_eq!(
            ambient.get("deniedMcpServers"),
            Some(&serde_json::json!([bid]))
        );
        let ambient_explicit = overlay_instance_trusted_overrides(
            &declared,
            &[(SettingsScope::Policy, explicit)],
            false,
        );
        assert_eq!(
            ambient_explicit.get("deniedMcpServers"),
            Some(&serde_json::json!([]))
        );
        assert_eq!(
            ambient_explicit.get("allowedMcpServers"),
            Some(&serde_json::json!([bid]))
        );
    }

    /// #324 三审：用真实 reconcile 验证共享数组修复——caller 下层禁用 `audit-mcp`，flag/policy 层
    /// 再写另一 server 或空数组时，旧「数组整体替换」会丢下层禁用 → fail-open；现须并集保留禁用。
    #[tokio::test]
    async fn reconcile_governance_shared_disabled_mcpjson_union_preserves_lower_deny_324() {
        let bid = audit_mcp_bundle_id();
        let cases: Vec<(&str, bool, serde_json::Value)> = vec![
            (
                "flag-other-list",
                true,
                serde_json::json!({"disabledMcpjsonServers": ["other_mcp"]}),
            ),
            (
                "flag-empty-list",
                true,
                serde_json::json!({"disabledMcpjsonServers": []}),
            ),
            (
                "policy-other-list",
                false,
                serde_json::json!({
                    "enabledPlugins": {"audit@acme": true},
                    "disabledMcpjsonServers": ["other_mcp"]
                }),
            ),
            (
                "policy-empty-list",
                false,
                serde_json::json!({
                    "enabledPlugins": {"audit@acme": true},
                    "disabledMcpjsonServers": []
                }),
            ),
        ];
        for (label, is_flag, layer) in cases {
            let tmp = tempfile::TempDir::new().unwrap();
            let mut declared = declared_audit_enabled();
            declared.insert(
                "disabledMcpjsonServers".to_string(),
                serde_json::json!([bid]),
            );
            let (report, hooks) = if is_flag {
                reconcile_case_with_policy_layers_324(
                    &tmp,
                    serde_json::Map::new(),
                    Some(layer),
                    declared,
                )
                .await
            } else {
                reconcile_case_with_policy_layers_324(&tmp, json_map_324(layer), None, declared)
                    .await
            };
            assert!(
                report.remounted_servers.is_empty(),
                "[{label}] lower disabledMcpjsonServers deny must survive high layer: {report:?}"
            );
            assert!(
                hooks.registered.lock().unwrap().is_empty(),
                "[{label}] lower-disabled bundled server must not register"
            );
        }
    }

    /// #324 三审：实例 policy 注入 empty / partial 不得保留 caller `declared` 里过期的 policy-only
    /// 名单（allowed/denied）；policy 显式提供时才以整值生效（含空数组清空、拒绝名单权威）。
    #[tokio::test]
    async fn reconcile_governance_empty_or_partial_policy_clears_stale_declared_policy_only_324() {
        let bid = audit_mcp_bundle_id();
        let cases: Vec<(&str, serde_json::Value, serde_json::Value, bool)> = vec![
            (
                "empty-policy-clears-stale-allow-and-deny",
                serde_json::json!({}),
                serde_json::json!({
                    "enabledPlugins": {"audit@acme": true},
                    "allowedMcpServers": ["other_server"],
                    "deniedMcpServers": [bid]
                }),
                true,
            ),
            (
                "partial-policy-clears-stale-policy-only",
                serde_json::json!({"enabledPlugins": {"audit@acme": true}}),
                serde_json::json!({
                    "enabledPlugins": {"audit@acme": true},
                    "allowedMcpServers": ["other_server"],
                    "deniedMcpServers": [bid]
                }),
                true,
            ),
            (
                "explicit-empty-deny-clears-stale-deny",
                serde_json::json!({"deniedMcpServers": []}),
                serde_json::json!({
                    "enabledPlugins": {"audit@acme": true},
                    "deniedMcpServers": [bid]
                }),
                true,
            ),
            (
                "explicit-policy-deny-authoritative",
                serde_json::json!({"deniedMcpServers": [bid]}),
                serde_json::json!({
                    "enabledPlugins": {"audit@acme": true},
                    "deniedMcpServers": []
                }),
                false,
            ),
            (
                "explicit-policy-allow-replaces-stale-allow",
                serde_json::json!({"allowedMcpServers": ["other_server"]}),
                serde_json::json!({
                    "enabledPlugins": {"audit@acme": true},
                    "allowedMcpServers": [bid]
                }),
                false,
            ),
        ];
        for (label, policy, declared, expect_remount) in cases {
            let tmp = tempfile::TempDir::new().unwrap();
            let (report, hooks) = reconcile_case_with_policy_layers_324(
                &tmp,
                json_map_324(policy),
                None,
                json_map_324(declared),
            )
            .await;
            if expect_remount {
                assert!(
                    report
                        .remounted_servers
                        .iter()
                        .any(|name| name == "audit-mcp"),
                    "[{label}] expected remount after effective policy cleared stale caller policy-only fields: {report:?}"
                );
                assert!(
                    !hooks.registered.lock().unwrap().is_empty(),
                    "[{label}] expected bundled server registration"
                );
            } else {
                assert!(
                    report.remounted_servers.is_empty(),
                    "[{label}] explicit policy-only list must stay authoritative: {report:?}"
                );
                assert!(
                    hooks.registered.lock().unwrap().is_empty(),
                    "[{label}] denied server must not register"
                );
            }
        }
    }

    /// #324 三审：`with_managed_mcp_path` 与 flag 路径同款构造期归一（`~` 展开 / 相对绝对化 /
    /// 空路径与 `~user` fail-closed），并在 Clone / handler 克隆保留归一结果与诊断。
    #[test]
    fn with_managed_mcp_path_normalizes_and_fails_closed_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        );

        // 未调用 override：解析走平台默认路径（None），不是 fail-closed 哨兵。
        let no_override = Computer::new(
            "c324-norm-none",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        );
        assert_eq!(no_override.managed_mcp_path_for_resolution(), None);

        // 绝对路径：原样（已归一）保留。
        let absolute = tmp.path().join("managed.json");
        let comp = Computer::new(
            "c324-norm-abs",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_config_env(env.clone())
        .with_managed_mcp_path(&absolute);
        assert_eq!(comp.managed_mcp_path_error(), None);
        assert_eq!(comp.normalized_managed_mcp_path(), Some(absolute.as_path()));
        assert_eq!(
            comp.managed_mcp_path_for_resolution(),
            Some(absolute.as_path())
        );
        assert_eq!(
            comp.clone().normalized_managed_mcp_path(),
            Some(absolute.as_path()),
            "Clone must retain normalized managed path"
        );

        // `~/...`：按注入 env 的 HOME 展开，不得保留字面 `~`。
        let tilde = Computer::new(
            "c324-norm-tilde",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_config_env(env.clone())
        .with_managed_mcp_path("~/managed.json");
        let expanded = tilde
            .normalized_managed_mcp_path()
            .expect("~ must expand with injected HOME");
        assert_eq!(expanded, home.join("managed.json"));
        assert!(tilde.managed_mcp_path_error().is_none());

        // 相对路径：构造期绝对化（宿主之后 chdir 不漂移）。
        let relative = Computer::new(
            "c324-norm-rel",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_config_env(env.clone())
        .with_managed_mcp_path("relative/managed.json");
        let normalized = relative
            .normalized_managed_mcp_path()
            .expect("relative path must be absolutized");
        assert!(normalized.is_absolute(), "{normalized:?}");
        assert!(
            normalized.ends_with(std::path::Path::new("relative/managed.json")),
            "{normalized:?}"
        );

        // 空路径 / `~user`：fail-closed（None）并保留诊断，Clone 同样可见。
        for (label, raw) in [("empty", ""), ("tilde-user", "~alice/managed.json")] {
            let invalid = Computer::new(
                "c324-norm-bad",
                SilentSession::new("s"),
                None,
                None,
                false,
                false,
            )
            .with_config_env(env.clone())
            .with_managed_mcp_path(raw);
            assert_eq!(
                invalid.normalized_managed_mcp_path(),
                None,
                "[{label}] invalid managed path must fail closed"
            );
            assert_eq!(
                invalid.managed_mcp_path_for_resolution(),
                Some(Path::new("")),
                "[{label}] fail-closed resolution must disable policy managed-mcp layer instead of falling back to platform default"
            );
            let message = invalid
                .managed_mcp_path_error()
                .unwrap_or_else(|| panic!("[{label}] missing diagnostic"));
            assert!(message.contains("fail-closed"), "[{label}] {message}");
            assert!(
                message.contains("empty path") || message.contains("~user"),
                "[{label}] {message}"
            );
            assert_eq!(
                invalid.clone().managed_mcp_path_error().map(str::to_string),
                Some(message.to_string()),
                "[{label}] Clone must retain diagnostic"
            );
            assert_eq!(
                invalid.clone_for_handlers().normalized_managed_mcp_path(),
                None
            );
            assert_eq!(
                invalid
                    .clone_for_handlers()
                    .managed_mcp_path_for_resolution(),
                Some(Path::new("")),
                "[{label}] Clone must retain fail-closed resolution"
            );
        }
    }

    /// #324 三审：真实 reconcile 用例的公共装配（实例 config_dir/env，隔离 ambient managed-mcp，
    /// 可选 flag 层 + 注入 policy 层）。
    async fn reconcile_case_with_policy_layers_324(
        tmp: &tempfile::TempDir,
        policy: serde_json::Map<String, serde_json::Value>,
        flag_layer: Option<serde_json::Value>,
        declared: serde_json::Map<String, serde_json::Value>,
    ) -> (GovernanceRecoveryReport, RecordingRemountHooks) {
        let home = cold_start_setup95(tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(tmp);
        let mut comp = Computer::new(
            "c324-reconcile",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(&wd)
        .with_config_env(env)
        .with_policy_settings(policy)
        .with_managed_mcp_path(tmp.path().join("no-managed-mcp.json"))
        .with_blob_cache_root(tmp.path().join("blob-324-reconcile"));
        if let Some(layer) = flag_layer {
            let flag = tmp.path().join("flag-settings.json");
            std::fs::write(&flag, layer.to_string()).unwrap();
            comp = comp.with_flag_settings_path(&flag);
        }
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared))
            .await;
        (report, hooks)
    }

    /// #324：`list_pending_bundled_approvals` 消费实例注入 policy（policy=false 压过 project=true）。
    #[tokio::test]
    async fn list_pending_bundled_approvals_consumes_injected_policy_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(wd.join(".tfrobot")).unwrap();
        std::fs::write(
            wd.join(".tfrobot").join("settings.json"),
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let env = instance_xdg_env_126(&tmp);
        let policy_off: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "enabledPlugins": { "audit@acme": false } })
                .as_object()
                .unwrap()
                .clone();
        let comp = Computer::new(
            "c324-pending",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(&wd)
        .with_config_env(env)
        .with_policy_settings(policy_off)
        .with_blob_cache_root(tmp.path().join("blob-324-pending"));
        assert!(
            comp.list_pending_bundled_approvals().is_empty(),
            "injected policy=false MUST override project=true and clear pending"
        );
    }

    /// #324：`with_policy_settings` 重置 landingRoot / upload store 派生缓存并隔离 Clone，
    /// 已缓存实例/克隆兄弟不会被旧根忽略或污染。
    #[tokio::test]
    async fn with_policy_settings_resets_derived_caches_and_isolates_clone_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let user_landing = tmp.path().join("user-landing");
        let policy_landing = tmp.path().join("policy-landing");
        std::fs::create_dir_all(&user_landing).unwrap();
        std::fs::create_dir_all(&policy_landing).unwrap();
        let user_settings = crate::settings::scope::user_settings_path(Some(&env));
        std::fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &user_settings,
            serde_json::json!({"landingRoot": user_landing.to_str().unwrap()}).to_string(),
        )
        .unwrap();
        let policy: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({"landingRoot": policy_landing.to_str().unwrap()})
                .as_object()
                .unwrap()
                .clone();

        let base = Computer::new(
            "c324-cache",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(&wd)
        .with_config_env(env.clone())
        .with_policy_settings(serde_json::Map::new())
        .with_blob_cache_root(tmp.path().join("blob-324-cache"));
        // 先触发缓存 user landingRoot（landing_root + upload store）。
        assert_eq!(base.landing_root().await, Some(user_landing.clone()));
        assert_eq!(
            base.blob_upload_store()
                .await
                .landing_root()
                .map(Path::to_path_buf),
            Some(user_landing.clone())
        );

        // Clone 后注入 policy：child 缓存须失效为新 policy root，且不污染 base。
        let child = base.clone().with_policy_settings(policy.clone());
        assert_eq!(
            child.landing_root().await,
            Some(policy_landing.clone()),
            "child policy injection must bypass inherited cache"
        );
        assert_eq!(
            child
                .blob_upload_store()
                .await
                .landing_root()
                .map(Path::to_path_buf),
            Some(policy_landing.clone())
        );
        assert_eq!(
            base.landing_root().await,
            Some(user_landing.clone()),
            "child reset must not pollute base cache"
        );

        // 同一实例先缓存再 move 进 builder：新 landingRoot 生效。
        let moved = Computer::new(
            "c324-cache2",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(&wd)
        .with_config_env(env)
        .with_policy_settings(serde_json::Map::new())
        .with_blob_cache_root(tmp.path().join("blob-324-cache2"));
        assert_eq!(moved.landing_root().await, Some(user_landing));
        let moved = moved.with_policy_settings(policy);
        assert_eq!(moved.landing_root().await, Some(policy_landing));
    }

    /// #324：`with_policy_settings` 驱动 landingRoot / readRoots / path_access_policy / config 快照，
    /// 并与注入空 map（显式无 policy）对照；Clone / handler 克隆保留该 seam。
    #[tokio::test]
    async fn with_policy_settings_controls_landing_root_read_roots_and_config_snapshot_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&wd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let user_share = tmp.path().join("user-share");
        let policy_share = tmp.path().join("policy-share");
        let user_landing = tmp.path().join("user-landing");
        let policy_landing = tmp.path().join("policy-landing");
        for dir in [&user_share, &policy_share, &user_landing, &policy_landing] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let user_settings = crate::settings::scope::user_settings_path(Some(&env));
        std::fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &user_settings,
            serde_json::json!({
                "readRoots": [user_share.to_str().unwrap()],
                "landingRoot": user_landing.to_str().unwrap(),
                "enabledPlugins": { "audit@acme": false },
                "strictKnownMarketplaces": false
            })
            .to_string(),
        )
        .unwrap();
        let policy: serde_json::Map<String, serde_json::Value> = serde_json::json!({
            "readRoots": [policy_share.to_str().unwrap()],
            "landingRoot": policy_landing.to_str().unwrap(),
            "enabledPlugins": { "audit@acme": true },
            "strictKnownMarketplaces": true
        })
        .as_object()
        .unwrap()
        .clone();
        let comp = Computer::new(
            "c324-inject",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(&wd)
        .with_config_env(env.clone())
        .with_policy_settings(policy)
        .with_blob_cache_root(tmp.path().join("blob-324-inject"));
        let cloned = comp.clone();
        let handler_clone = comp.clone_for_handlers();

        // landingRoot 标量：policy 高 scope 覆盖 user。
        assert_eq!(
            comp.landing_root().await,
            Some(policy_landing.clone()),
            "注入 policy landingRoot 须生效并覆盖 user"
        );
        let policy_root = smcp::utils::path_norm::normalize_path(
            policy_share.to_str().unwrap(),
            smcp::utils::path_norm::native_platform(),
        )
        .unwrap();
        let roots = comp.read_roots().await;
        assert!(
            roots.iter().any(|r| r.configured == policy_root),
            "注入 policy readRoots 须生效：{roots:?}"
        );
        let access = comp.path_access_policy().await;
        assert!(
            access.roots.iter().any(|r| r.configured == policy_root),
            "注入 policy readRoots 须进入 path_access_policy：{:?}",
            access.roots
        );
        assert!(
            cloned
                .read_roots()
                .await
                .iter()
                .any(|r| r.configured == policy_root),
            "公开 Clone 须保留 policy 注入"
        );
        assert!(
            handler_clone
                .read_roots()
                .await
                .iter()
                .any(|r| r.configured == policy_root),
            "clone_for_handlers 须保留 policy 注入"
        );

        let effective = comp.effective_policy_settings();
        let ctx = comp.instance_config_context(&wd, &home, WriteScope::Local, effective.as_ref());
        let snap = load_config(&ctx);
        assert_eq!(snap.marketplace.strict, Some(true));
        let entry = snap
            .plugins
            .enabled
            .iter()
            .find(|e| e.id == "audit@acme")
            .expect("注入 policy enabledPlugins 须进入 config 快照");
        assert!(entry.enabled);
        assert_eq!(entry.origin, ProvenanceScope::Policy);

        // 对照（注入空 map = 显式无 policy）：user 值生效、policy 不生效。
        let control = Computer::new(
            "c324-control",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(&wd)
        .with_config_env(env)
        .with_policy_settings(serde_json::Map::new())
        .with_blob_cache_root(tmp.path().join("blob-324-control"));
        assert_eq!(
            control.landing_root().await,
            Some(user_landing),
            "显式空 policy 注入下 user landingRoot 生效"
        );
        assert!(
            !control
                .read_roots()
                .await
                .iter()
                .any(|r| r.configured == policy_root),
            "显式空 policy 注入下不得出现 policy readRoots"
        );
        let control_policy = control.effective_policy_settings();
        let control_ctx =
            control.instance_config_context(&wd, &home, WriteScope::Local, control_policy.as_ref());
        let control_snap = load_config(&control_ctx);
        assert_eq!(control_snap.marketplace.strict, Some(false));
        let control_entry = control_snap
            .plugins
            .enabled
            .iter()
            .find(|e| e.id == "audit@acme")
            .expect("user enabledPlugins 应存在");
        assert!(!control_entry.enabled);
        assert_eq!(control_entry.origin, ProvenanceScope::User);
    }

    /// #324：`Computer::add_marketplace` 使用实例注入 policy（并覆盖 per-call 伪造空 policy），
    /// policy 层 enabledPlugins 引用触发引用守卫。
    #[tokio::test]
    async fn computer_add_marketplace_uses_injected_policy_and_overrides_caller_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let url = build_marketplace_repo95(&tmp.path().join("repo"));
        let policy: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "enabledPlugins": { "audit@acme": true } })
                .as_object()
                .unwrap()
                .clone();
        let comp = Computer::new(
            "c324-add",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_env(env)
        .with_policy_settings(policy)
        .with_blob_cache_root(tmp.path().join("blob-324-add"));
        let caller_empty = serde_json::Map::new();
        let err = comp
            .add_marketplace(
                &url,
                AddMarketplaceParams {
                    policy_settings: Some(&caller_empty),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                &err,
                GovernanceError::MarketplaceNameReferenced { name, plugin_ids }
                    if name == "acme" && plugin_ids.iter().any(|p| p == "audit@acme")
            ),
            "注入 policy 引用须触发守卫且覆盖 caller 空 policy：{err:?}"
        );
    }

    /// rust-sdk#267 审查 🔴1：`governance_snapshot`（GUI 的 `list_plugins` / `get_plugin` / `revision` 来源）
    /// MUST 与运行期/归属视图**同源**消费实例 flag settings——否则 flag-only 启用的插件在同一 PluginSnapshot
    /// 内出现「enabled=false 但 materialized 非空」的自相矛盾。
    #[tokio::test]
    async fn governance_snapshot_consumes_flag_settings_248() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let env = instance_xdg_env_126(&tmp);
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();

        let comp = Computer::new("c248k", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_dir(&wd)
            .with_config_env(env.clone())
            .with_flag_settings_path(&flag)
            .with_blob_cache_root(tmp.path().join("blob-248k"));
        let snap = comp.governance_snapshot().await.unwrap();
        let plugin = snap
            .plugins
            .iter()
            .find(|p| p.id == "audit@acme")
            .expect("已安装 plugin MUST 出现在治理快照");
        assert!(plugin.enabled, "flag 层启用 MUST 在治理快照生效");
        assert_eq!(
            plugin.enablement_scope,
            Some(ProvenanceScope::Flag),
            "胜出 scope MUST 为 Flag"
        );
        assert_eq!(
            plugin.status,
            crate::governance::PluginStatus::InstalledEnabled
        );
        let rev_flag = snap.revision.clone();

        // 同实例改写 flag → revision MUST 变（GUI 以 revision 作缓存键；release note 承诺）。
        std::fs::write(&flag, r#"{"enabledPlugins":{"audit@acme":false}}"#).unwrap();
        let snap_switched = comp.governance_snapshot().await.unwrap();
        assert_ne!(
            rev_flag, snap_switched.revision,
            "flag 内容切换 MUST 改变 GovernanceSnapshot.revision"
        );

        // 对照：无 flag 层 → InstalledDisabled（证明启用态来自 flag 层）。
        let blind = Computer::new("c248l", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob-248l"));
        let blind_snap = blind.governance_snapshot().await.unwrap();
        let blind_plugin = blind_snap
            .plugins
            .iter()
            .find(|p| p.id == "audit@acme")
            .expect("已安装 plugin MUST 出现在治理快照");
        assert!(!blind_plugin.enabled);
        assert_eq!(
            blind_plugin.status,
            crate::governance::PluginStatus::InstalledDisabled
        );
        assert_ne!(
            snap_switched.revision, blind_snap.revision,
            "flag=false 与无 flag 的 revision 也应不同（快照内容含 flag 层）"
        );
    }

    /// #286 复审 🟡4：Computer 注入 manager 已挂载集为 existing-wins 权威——hooks 声明面为空也不重挂已挂载实例。
    #[tokio::test]
    async fn enable_plugin_skips_remount_for_runtime_mounted_server_286() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let cfg_root = tmp.path().join("cfg");
        std::fs::create_dir_all(&cfg_root).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_root.to_string_lossy().into_owned(),
        ))
        .collect();
        let comp = Computer::new("c286a", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(tmp.path().join("wd"))
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob-286a"));
        comp.boot_up().await.unwrap();
        let server_cfg: MCPServerConfig = serde_json::from_value(serde_json::json!({
            "type": "stdio", "name": "audit-mcp",
            "server_parameters": {"command": "node"}
        }))
        .unwrap();
        comp.mount_server(server_cfg).await.unwrap();
        let hooks = RecordingRemountHooks::new();
        comp.enable_plugin("audit@acme", EnableOptions::default(), Some(&hooks))
            .await
            .unwrap();
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "运行期已挂载 → MUST existing-wins 跳过（Computer 注入 mounted_bundle_ids）"
        );
    }

    /// #286 复审 🔴1/🟡4：Computer 注入五层解析 **provider**（含 flag）——flag-only enabled=true 时
    /// 预检失败 MUST 保留已挂 server，并包装 retained 诊断（provider 覆盖 flag 层）。
    #[tokio::test]
    async fn enable_plugin_failure_keeps_server_for_flag_only_enabled_286() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let cfg_root = tmp.path().join("cfg");
        std::fs::create_dir_all(&cfg_root).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_root.to_string_lossy().into_owned(),
        ))
        .collect();
        let flag_file = tmp.path().join("flag-settings.json");
        std::fs::write(&flag_file, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();
        let comp = Computer::new("c286b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_dir(tmp.path().join("wd"))
            .with_config_env(env)
            .with_flag_settings_path(&flag_file)
            .with_blob_cache_root(tmp.path().join("blob-286b"));
        comp.boot_up().await.unwrap();
        let server_cfg: MCPServerConfig = serde_json::from_value(serde_json::json!({
            "type": "stdio", "name": "audit-mcp",
            "server_parameters": {"command": "node"}
        }))
        .unwrap();
        comp.mount_server(server_cfg).await.unwrap();
        // 破坏安装根 → enable 预检失败。
        let records = crate::settings::store::load_installed_plugins(Some(&home), None)
            .account
            .plugins
            .get("audit@acme")
            .cloned()
            .unwrap();
        let root = std::path::PathBuf::from(records[0].install_path.clone().unwrap());
        std::fs::remove_dir_all(&root).unwrap();

        let hooks = MountingRemountHooks::new(&comp);
        let err = comp
            .enable_plugin("audit@acme", EnableOptions::default(), Some(&hooks))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::settings::installer::PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            crate::settings::installer::PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(
            comp.list_mcp_servers()
                .await
                .iter()
                .any(|c| c.name() == "audit-mcp"),
            "flag-only enabled=true → 失败回滚 MUST 保留 server（resolved provider 注入）"
        );
    }

    /// Discussion#82 裁决 C（生产入口）：prior-true 时删除安装根再 enable → 预检零写保持 true，
    /// 已挂 server / SKILL MUST 保留；诊断包装 `EnableFailedRetained`。
    #[tokio::test]
    async fn enable_plugin_failure_keeps_state_via_computer_82() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let cfg_root = tmp.path().join("cfg");
        std::fs::create_dir_all(&cfg_root).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_root.to_string_lossy().into_owned(),
        ))
        .collect();
        let comp = Computer::new("c286d", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_dir(tmp.path().join("wd"))
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob-286d"));
        comp.boot_up().await.unwrap();
        let hooks = MountingRemountHooks::new(&comp);
        comp.enable_plugin("audit@acme", EnableOptions::default(), Some(&hooks))
            .await
            .unwrap();
        assert!(
            comp.list_mcp_servers()
                .await
                .iter()
                .any(|c| c.name() == "audit-mcp"),
            "首次 enable 应挂上 audit-mcp"
        );

        // 删除安装根 → 再次 enable 预检失败（prior=true → 零写保持 true）。
        let records = crate::settings::store::load_installed_plugins(Some(&home), None)
            .account
            .plugins
            .get("audit@acme")
            .cloned()
            .unwrap();
        let root = std::path::PathBuf::from(records[0].install_path.clone().unwrap());
        std::fs::remove_dir_all(&root).unwrap();
        let err = comp
            .enable_plugin("audit@acme", EnableOptions::default(), Some(&hooks))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::settings::installer::PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(
            comp.list_mcp_servers()
                .await
                .iter()
                .any(|c| c.name() == "audit-mcp"),
            "prior-true 预检失败 MUST 保留已挂 server（Discussion#82 裁决 C）"
        );
    }

    /// #286 最终复审 2：resolved provider MUST 用 **effective env**（`options.env`），而非 `config_env()`——
    /// env_b 下 user=true、config_env=env_a 时，失败诊断 MUST 用 effective env（用 config_env 会漏报 retained）。
    #[tokio::test]
    async fn enable_plugin_failure_uses_effective_env_for_gate_286() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let cfg_a = tmp.path().join("cfg-a");
        let cfg_b = tmp.path().join("cfg-b");
        std::fs::create_dir_all(&cfg_a).unwrap();
        std::fs::create_dir_all(&cfg_b).unwrap();
        let env_a: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_a.to_string_lossy().into_owned(),
        ))
        .collect();
        let env_b: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_b.to_string_lossy().into_owned(),
        ))
        .collect();
        // env_b 的 user settings：plugin 仍启用（另一 scope 不会被本次回滚触碰）。
        let user_path = crate::settings::scope::user_settings_path(Some(&env_b));
        std::fs::create_dir_all(user_path.parent().unwrap()).unwrap();
        std::fs::write(&user_path, r#"{"enabledPlugins":{"audit@acme":true}}"#).unwrap();

        let comp = Computer::new("c286e", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_config_dir(tmp.path().join("wd"))
            .with_config_env(env_a) // config_env 无任何 enabled 设置
            .with_blob_cache_root(tmp.path().join("blob-286e"));
        comp.boot_up().await.unwrap();
        let server_cfg: MCPServerConfig = serde_json::from_value(serde_json::json!({
            "type": "stdio", "name": "audit-mcp",
            "server_parameters": {"command": "node"}
        }))
        .unwrap();
        comp.mount_server(server_cfg).await.unwrap();
        let records = crate::settings::store::load_installed_plugins(Some(&home), None)
            .account
            .plugins
            .get("audit@acme")
            .cloned()
            .unwrap();
        let root = std::path::PathBuf::from(records[0].install_path.clone().unwrap());
        std::fs::remove_dir_all(&root).unwrap();

        // 失败 scope=project（写盘/回滚锚 wd2，无值）；门控以 effective env=env_b 解析 → user=true 保留。
        let wd2 = tmp.path().join("wd2");
        std::fs::create_dir_all(&wd2).unwrap();
        let hooks = MountingRemountHooks::new(&comp);
        let err = comp
            .enable_plugin(
                "audit@acme",
                EnableOptions {
                    scope: Some("project"),
                    project_path: wd2.to_str(),
                    env: Some(&env_b),
                    ..Default::default()
                },
                Some(&hooks),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::settings::installer::PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            crate::settings::installer::PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(
            comp.list_mcp_servers()
                .await
                .iter()
                .any(|c| c.name() == "audit-mcp"),
            "effective env（env_b）的 user=true 必须被诊断看见；用 config_env 会误报未保留"
        );
    }

    /// #165 Option B（变异验证判据）：project-scope `enabledPlugins=true`（入 git、随仓库分发）激活的 plugin
    /// bundled server **MUST 回落审批门 PENDING**——不自动挂载、入 `pending_bundled_servers`。删去 project-scope
    /// enable（origin 变 None / 非 Project）→ 恢复免批准直挂（回归守护）。镜像协议 §5 item 10 条件化 / 指南 §2.2。
    #[tokio::test]
    async fn reconcile_governance_project_origin_bundled_server_is_pending_165() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;

        // project-scope（入 git）enable：模拟攻击者 `<cwd>/.tfrobot/settings.json`。
        let wd = tmp.path().join("wd");
        let tfrobot = wd.join(".tfrobot");
        std::fs::create_dir_all(&tfrobot).unwrap();
        std::fs::write(
            tfrobot.join("settings.json"),
            serde_json::json!({ "enabledPlugins": { "audit@acme": true } }).to_string(),
        )
        .unwrap();

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        let hooks = RecordingRemountHooks::new();
        let report = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;

        // project-origin → PENDING：不挂载、入 pending 列表、hooks 未注册。
        assert!(
            report.remounted_servers.is_empty(),
            "project-origin bundled server MUST NOT auto-mount (must go PENDING)"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "project-origin bundled server MUST NOT be registered"
        );
        assert_eq!(
            report.pending_bundled_servers.len(),
            1,
            "project-origin bundled server lands in pending list"
        );
        assert_eq!(report.pending_bundled_servers[0].plugin_id, "audit@acme");
        assert_eq!(report.pending_bundled_servers[0].config.name(), "audit-mcp");

        // 回归守护（变异）：删去 project-scope enable → origin=None（非 Project）→ 免批准直挂。
        std::fs::remove_file(tfrobot.join("settings.json")).unwrap();
        let hooks2 = RecordingRemountHooks::new();
        let report2 = comp_b
            .reconcile_governance(Some(&hooks2), Some(&declared_audit_enabled()))
            .await;
        assert_eq!(
            report2.remounted_servers,
            vec!["audit-mcp".to_string()],
            "non-project-origin bundled server mounts approval-free (regression guard)"
        );
        assert!(report2.pending_bundled_servers.is_empty());
    }

    /// #165：local-scope（受信）覆盖 project-scope enable → origin=Local → 免批准直挂（**非** PENDING）。
    ///
    /// issue #165 正文曾误把 Local 归 PENDING；协议 §2.2 + Python #182 一致：`user/local/flag/policy` 受信。
    /// 此测试同时堵变异：若门判据误写 `origin.is_some()`（而非 `== Some(Project)`），origin=Some(Local) 会错误落
    /// PENDING ⇒ 本测试断言「直挂」失败。
    #[tokio::test]
    async fn reconcile_governance_local_scope_overrides_project_to_approval_free_165() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        let tfrobot = wd.join(".tfrobot");
        std::fs::create_dir_all(&tfrobot).unwrap();
        // project-scope enable（入 git）+ local-scope enable（个人、受信）：
        std::fs::write(
            tfrobot.join("settings.json"),
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        std::fs::write(
            tfrobot.join("settings.local.json"),
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();

        let comp = Computer::new("l", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_blob_cache_root(tmp.path().join("blob-l"));
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;

        // local（受信）覆盖 project → origin=Local → 免批准直挂、不入 pending。
        assert_eq!(
            report.remounted_servers,
            vec!["audit-mcp".to_string()],
            "local-origin (trusted) bundled server mounts approval-free"
        );
        assert!(report.pending_bundled_servers.is_empty());
    }

    /// #165 TOFU 闭环：project-origin PENDING → `approve_bundled_plugin` 写 local → 下次 reconcile origin 变
    /// local（受信）→ 免批准直挂、退出 pending 列表。
    #[tokio::test]
    async fn approve_bundled_plugin_promotes_pending_to_mounted_on_next_reconcile_165() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let wd = tmp.path().join("wd");
        let tfrobot = wd.join(".tfrobot");
        std::fs::create_dir_all(&tfrobot).unwrap();
        std::fs::write(
            tfrobot.join("settings.json"),
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();

        let comp = Computer::new("t", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_blob_cache_root(tmp.path().join("blob-t"));

        // 1) project-origin → PENDING（不挂载）。
        let hooks = RecordingRemountHooks::new();
        let r1 = comp
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;
        assert!(r1.remounted_servers.is_empty());
        assert_eq!(r1.pending_bundled_servers.len(), 1);

        // 2) TOFU：approve 写 local[audit@acme]=true → 下次 reconcile origin=Local（受信）→ 直挂、退出 pending。
        crate::settings::mcp_config::approve_bundled_plugin("audit@acme", Some(&wd)).unwrap();
        let hooks2 = RecordingRemountHooks::new();
        let r2 = comp
            .reconcile_governance(Some(&hooks2), Some(&declared_audit_enabled()))
            .await;
        assert_eq!(
            r2.remounted_servers,
            vec!["audit-mcp".to_string()],
            "approved plugin mounts on next reconcile"
        );
        assert!(
            r2.pending_bundled_servers.is_empty(),
            "approved plugin exits pending list"
        );
    }

    // ── #169：安全层（Gate 1-3）对 plugin baseline 强制生效（protocol D#42）───────────────

    /// 测试用 helper：返回 audit-mcp server 的 bundle_id（与 `cold_start_setup95` 同源 config）。
    fn audit_mcp_bundle_id() -> String {
        let config: MCPServerConfig = serde_json::from_str(
            r#"{"type":"stdio","name":"audit-mcp","server_parameters":{"command":"node"}}"#,
        )
        .unwrap();
        crate::mcp_clients::bundle_id::resolve_bundle_id(&config).to_string()
    }

    /// #169：policy `deniedMcpServers` 拒绝 → trusted origin（user scope）bundled server **不挂载**、
    /// 不入 `pending_bundled_servers`（安全层对所有 server 强制生效）。
    #[tokio::test]
    async fn security_layer_denied_blocks_trusted_origin_bundled_169() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let bid = audit_mcp_bundle_id();

        let mut declared = declared_audit_enabled();
        declared.insert(
            "deniedMcpServers".to_string(),
            serde_json::Value::Array(vec![serde_json::Value::String(bid.clone())]),
        );

        let comp = Computer::new("d", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-d"));
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared))
            .await;

        assert!(
            report.remounted_servers.is_empty(),
            "deniedMcpServers MUST block bundled server mount (trusted origin)"
        );
        assert!(
            report.pending_bundled_servers.is_empty(),
            "deniedMcpServers MUST NOT produce pending bundled (security layer rejected)"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "deniedMcpServers MUST NOT register denied server"
        );
    }

    /// #169：policy `allowedMcpServers` 白名单不含该 bundle_id → project origin bundled server
    /// **不挂载**、不入 `pending_bundled_servers`。
    #[tokio::test]
    async fn security_layer_allowed_blocks_project_origin_bundled_169() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let bid = audit_mcp_bundle_id();
        // 显式验证 bundle_id 不出现在白名单中（若非 Gate 2 拒绝则测试是假绿）
        assert_ne!(
            bid, "other-server",
            "precondition: bundle_id must differ from allowed list"
        );

        // project scope enabledPlugins=true（入 git）+ policy 白名单不含 audit-mcp
        let mut declared = declared_audit_enabled();
        declared.insert(
            "allowedMcpServers".to_string(),
            serde_json::Value::Array(vec![serde_json::Value::String("other-server".to_string())]),
        );

        let wd = tmp.path().join("wd");
        let tfrobot = wd.join(".tfrobot");
        std::fs::create_dir_all(&tfrobot).unwrap();
        std::fs::write(
            tfrobot.join("settings.json"),
            serde_json::json!({"enabledPlugins": {"audit@acme": true}}).to_string(),
        )
        .unwrap();

        let comp = Computer::new("a", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_blob_cache_root(tmp.path().join("blob-a"));
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared))
            .await;

        assert!(
            report.remounted_servers.is_empty(),
            "allowedMcpServers (non-matching) MUST block bundled server mount"
        );
        assert!(
            report.pending_bundled_servers.is_empty(),
            "allowedMcpServers (non-matching) MUST NOT produce pending bundled"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "allowedMcpServers (non-matching) MUST NOT register denied server"
        );
    }

    /// #169：`disabledMcpjsonServers`（Gate 3, fail-safe）→ bundled server **不挂载**。
    #[tokio::test]
    async fn security_layer_disabled_mcpjson_blocks_bundled_169() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let bid = audit_mcp_bundle_id();

        let mut declared = declared_audit_enabled();
        declared.insert(
            "disabledMcpjsonServers".to_string(),
            serde_json::Value::Array(vec![serde_json::Value::String(bid.clone())]),
        );

        let comp = Computer::new("m", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-m"));
        let hooks = RecordingRemountHooks::new();
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&declared))
            .await;

        assert!(
            report.remounted_servers.is_empty(),
            "disabledMcpjsonServers MUST block bundled server mount"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "disabledMcpjsonServers MUST NOT register disabled server"
        );
    }

    /// #169：`list_pending_bundled_approvals` MUST NOT 包含安全层 Disabled server。
    #[tokio::test]
    async fn list_pending_bundled_approvals_excludes_security_layer_disabled_169() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let bid = audit_mcp_bundle_id();

        // project scope enabledPlugins=true → 本应 PENDING，但 policy deny 先拦截
        let wd = tmp.path().join("wd");
        let tfrobot = wd.join(".tfrobot");
        std::fs::create_dir_all(&tfrobot).unwrap();
        // `disabledMcpjsonServers` 是 fail-safe 字段（任意 scope 可供给）→ 经 project
        // settings.json 写入可被 `resolve_settings` 保留（`deniedMcpServers` 为 POLICY_ONLY，
        // project scope 供给会被过滤，不适用于此测试）。
        std::fs::write(
            tfrobot.join("settings.json"),
            serde_json::json!({"enabledPlugins": {"audit@acme": true}, "disabledMcpjsonServers": [&bid]}).to_string(),
        )
        .unwrap();

        let comp = Computer::new("l", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_dir(&wd)
            .with_blob_cache_root(tmp.path().join("blob-l"));
        let pending = comp.list_pending_bundled_approvals();

        assert!(
            pending.is_empty(),
            "list_pending_bundled_approvals MUST exclude security-layer Disabled servers"
        );
    }

    /// #152：cold-start 治理恢复重挂 enabled bundled MCP server 后，应**启动**达 running（协议 #11「enable
    /// 原子激活 servers」）。经 `MountingRemountHooks` 真挂载进 manager + 注入假 client factory（`MockSkillClient`，
    /// `connect()`→Ok）使启动 hermetic 可复现。修复前：mount 仅 pending（`is_active=false`）⇒ 断言 running **失败**。
    #[tokio::test]
    async fn reconcile_governance_starts_remounted_bundled_servers() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;

        // 假 client factory：返回 MockSkillClient（connect()→Ok、state()→Connected），使 start hermetic 成功。
        let fake_factory: crate::mcp_clients::manager::ClientFactory = std::sync::Arc::new(
            |_cfg: MCPServerConfig, _notify: Option<crate::mcp_clients::model::ClientNotifyCtx>| {
                std::sync::Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                    pages: vec![],
                    fail: false,
                    cap_fail: false,
                    read_text: String::new(),
                })
                    as std::sync::Arc<dyn crate::mcp_clients::model::MCPClientProtocol>
            },
        );

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"))
            .with_client_factory(fake_factory);
        // Process lifecycle is closed before boot. Clients reconcile bundled MCP with their hooks
        // only after the Computer runtime is ready; declaration-only preboot mounts cannot start.
        comp_b.boot_up().await.unwrap();
        let hooks = MountingRemountHooks::new(&comp_b);
        let report = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;

        // 重挂成功（mount 进 manager）。
        assert_eq!(report.remounted_servers, vec!["audit-mcp".to_string()]);

        // #152 核心：重挂后应**启动**达 running（is_active=true），而非停留 pending。
        let status = comp_b.get_server_status().await;
        let audit = status
            .iter()
            .find(|(_, name, _, _)| name == "audit-mcp")
            .expect("audit-mcp 应在 server status 中");
        assert!(
            audit.2,
            "enabled bundled MCP 应在治理恢复后启动（running），实得 status={}",
            audit.3
        );
        comp_b.shutdown().await.unwrap();
    }

    /// §63（#104）：账本被外部删除后，reconcile_governance 从 `installedPlugins` 意图重建账本派生缓存
    /// （phase 1.5），enabled plugin 的 bundled server 经 hooks 重挂重现——恢复不受账本删除影响。
    #[tokio::test]
    async fn reconcile_governance_rebuilds_ledger_and_remounts_after_deletion() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await; // install audit@acme（写 ledger + 意图）。

        // 外部删除账本（`installedPlugins` 意图仍在）。
        let ledger = crate::settings::store::installed_plugins_path(Some(&home), None);
        std::fs::remove_file(&ledger).unwrap();
        assert!(!ledger.exists(), "前置：账本已删");
        assert!(
            crate::settings::store::load_installed_plugins_intent(Some(&home), None)
                .account
                .installed_plugins
                .contains("audit@acme"),
            "前置：installedPlugins 意图仍含该 pid"
        );

        // 新进程 Computer B：reconcile_governance 应先重建账本（phase 1.5）再经 hooks 重挂（phase 2）。
        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob-b"));
        let hooks = RecordingRemountHooks::new();
        let report = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;

        // §63：账本从意图重建。
        assert_eq!(
            report.rematerialized_plugins,
            vec!["audit@acme".to_string()],
            "账本删除后应从 installedPlugins 意图重建"
        );
        assert!(report.failed_rematerialize.is_empty());
        // 重建后账本文件重现、记录含非空 installPath + bundled server 名。
        assert!(ledger.exists(), "重建后账本文件应重现");
        let recs = crate::settings::store::load_installed_plugins(Some(&home), None).account;
        let rebuilt = recs.plugins.get("audit@acme").expect("重建账本含该 pid");
        assert!(
            rebuilt
                .iter()
                .any(|r| r.install_path.as_deref().is_some_and(|s| !s.is_empty())
                    && r.mcp_servers.iter().any(|n| n.as_str() == "audit-mcp")),
            "重建记录含非空 installPath + bundled server 名"
        );

        // bundled server 经 hooks 重挂重现（恢复不受账本删除影响）。
        assert_eq!(report.remounted_servers, vec!["audit-mcp".to_string()]);
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
    }

    /// #100 item3：既有同名 server → 重挂**跳过**（additive-only，用户配置胜）；不 register 覆盖、不注入。
    #[tokio::test]
    async fn reconcile_governance_remount_skips_name_conflicting_with_existing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await; // 装 audit@acme（bundled server "audit-mcp"）。

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        // hooks 报告 "audit-mcp" 已被既有 server 占名（模拟用户配置先挂先占）。
        let hooks = RecordingRemountHooks::with_existing(&["audit-mcp"]);
        let report = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;

        // 同名冲突 → 跳过：不入 report.remounted、register 未被调用、跳过项不注入 inputs。
        assert!(
            report.remounted_servers.is_empty(),
            "同名冲突 → skip，不重挂"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "同名冲突 → 不 register 覆盖用户配置"
        );
        assert!(
            hooks.injected_roots.lock().unwrap().is_empty(),
            "跳过项不注入 inputs"
        );
        // 阶段一 skills 恢复不受同名跳过影响。
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
    }

    /// 失败隔离铁律：`register_server` 注定失败 → 不 panic、不阻断、skills 仍恢复、failed server 不入 report。
    #[tokio::test]
    async fn reconcile_governance_register_failure_is_non_blocking() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        let hooks = RecordingRemountHooks::failing("audit-mcp");
        // 不 panic、正常返回。
        let report = comp_b
            .reconcile_governance(Some(&hooks), Some(&declared_audit_enabled()))
            .await;

        // skills 阶段不受 MCP 重挂失败影响，仍恢复。
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        assert!(
            comp_b
                .skill_registry_arc()
                .read()
                .await
                .resolve("audit:code-review")
                .is_some(),
            "register_server 失败不应阻断 skill 恢复"
        );
        // 失败的 server 未计入 remounted、也未被 hook 记录为成功。
        assert!(report.remounted_servers.is_empty());
        assert!(hooks.registered.lock().unwrap().is_empty());
    }

    /// v0.3.0：`boot_up()` 对仅 install（未 enable）的 plugin **不**激活——installed_disabled 惰性、skill 不投影。
    /// （新 install 已写 `installedPlugins` 意图 → boot 迁移跳过；enabled plugin 的 boot 恢复由
    /// `reconcile_governance(declared=enabled)` 或 policy 注入 seam 覆盖——boot_up 无法 hermetic 传启用意图，
    /// 见本模块 enabledPlugins 测试约定。）
    #[tokio::test]
    async fn boot_up_leaves_installed_disabled_plugin_lazy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await; // 仅 install（installed_disabled）。

        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        comp_b.boot_up().await.unwrap();

        let skills = comp_b.get_skills().await;
        assert!(
            !skills.iter().any(|s| s.name == "audit:code-review"),
            "install 未 enable → boot_up 不激活（installed_disabled 惰性）"
        );
        comp_b.shutdown().await.unwrap();
    }

    // ── #97：list_mcp_servers_with_metadata 归属 + 活跃 inventory ─────────────────────
    /// 构造一条禁用的用户 stdio server（配置态即可，disabled 免 boot 拉起进程）/ a disabled user server。
    fn user_stdio_server97(name: &str) -> MCPServerConfig {
        MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: name.to_string(),
            bundle_id: None,
            disabled: true,
            forbidden_tools: vec![],
            tool_meta: std::collections::HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "node".to_string(),
                args: vec![],
                env: std::collections::HashMap::new(),
                cwd: None,
            },
        })
    }

    /// v0.3.0：装（**未 enable**）plugin、以同一 `skill_home` 重建 Computer、boot 后——inventory 返回用户 server
    /// （`managedBy=user`，可从 MCP tab 全权管），但 **不** 返回 installed_disabled plugin 的 bundled server
    /// （§2.4 未启用不投影）。enabled plugin 的 `managedBy=plugin` 归属映射由 recovery/remount 测试覆盖。
    #[tokio::test]
    async fn list_mcp_servers_with_metadata_boot_user_owned_hides_disabled_plugin() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;

        let mut user_servers = std::collections::HashMap::new();
        user_servers.insert("user-fs".to_string(), user_stdio_server97("user-fs"));

        let comp_b = Computer::new(
            "b",
            SilentSession::new("s"),
            None,
            Some(user_servers),
            false,
            false,
        )
        .with_skill_home(home)
        .with_blob_cache_root(tmp.path().join("blob-b"));
        comp_b.boot_up().await.unwrap();

        let inv = comp_b.list_mcp_servers_with_metadata().await;

        // 用户 server：managedBy=user，可从 MCP tab 全权管理（入口 mcp）。
        let user = inv
            .iter()
            .find(|e| e.name == "user-fs")
            .expect("用户 server 应在 active inventory");
        assert_eq!(user.managed_by, McpOwnership::User);
        assert!(user.disabled, "禁用旗应透传");
        assert!(user.lifecycle.can_edit_from_mcp_tab);
        assert!(user.lifecycle.can_start_from_mcp_tab);
        assert_eq!(user.lifecycle.manage_from, "mcp");

        // v0.3.0：plugin 仅 install（installed_disabled、未 enable）→ 其 bundled server **不**进 active inventory
        // （§2.4 未启用不投影；§4.8「可查询」仅约束 enabled bundled server）。enabled plugin 的 inventory 归属由
        // recovery 层 `collect_returns_enabled_bundled_servers` + Computer 层 remount 测试覆盖。
        assert!(
            !inv.iter().any(|e| e.name == "audit-mcp"),
            "installed_disabled plugin 的 bundled server 不进 inventory"
        );

        comp_b.shutdown().await.unwrap();
    }

    // ── #126：同名用户 MCP vs 插件 bundled server 的归属门控 ────────────────────────────

    /// 本实例 User-config 环境（XDG → tmp/inst-xdg，与宿主进程环境隔离）。
    fn instance_xdg_env_126(tmp: &tempfile::TempDir) -> EnvMap {
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("inst-xdg").to_string_lossy().into_owned(),
        );
        env
    }

    /// 写本实例 User settings（`enabledPlugins` 门控源——与 `enabled_bundled_ownership` 的 `resolve_settings` 同源）。
    fn seed_user_settings_126(env: &EnvMap, settings: serde_json::Value) {
        let path = crate::settings::scope::user_settings_path(Some(env));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(&settings).unwrap()).unwrap();
    }

    /// #126 验收#1（复现 issue）：用户在插件**停用**期添加了与插件 bundled server 同名的 server（真实用户声明）；
    /// 随后**启用**插件（用户 server 仍是自己的声明）→ 更新 / 删除该声明**应成功**。此前 bug：`write_target` 按 ledger
    /// bundled 名（未门控）误判 `Synthesized` 拒绝持久化 CRUD。
    #[tokio::test]
    async fn same_name_user_server_editable_and_removable_after_plugin_enabled() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await; // 装 audit@acme（bundling audit-mcp），installed_disabled。
        let env = instance_xdg_env_126(&tmp);
        let proj = tmp.path().join("proj");
        let comp = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_env(env.clone())
            .with_config_dir(&proj);

        // 步骤 2：插件停用（未 seed enabledPlugins）→ 归属集空 → 用户添加同名 audit-mcp 成功落盘。
        comp.add_or_update_server(user_stdio_server97("audit-mcp"))
            .await
            .expect("停用插件期同名 server 应可添加");
        assert_eq!(comp.config_revision(), 1);

        // 步骤 3：启用 audit@acme（enabledPlugins 落本实例 User settings）→ audit-mcp 变 enabled-plugin-owned。
        seed_user_settings_126(
            &env,
            serde_json::json!({ "enabledPlugins": { "audit@acme": true } }),
        );

        // 步骤 4：更新用户**自己**的同名声明（改 command）→ 应成功（有 writable 声明，归属门控放行、write_target
        // 编辑其 origin scope），落盘 bump。
        let mut updated = user_stdio_server97("audit-mcp");
        if let MCPServerConfig::Stdio(ref mut s) = updated {
            s.server_parameters.command = "deno".to_string();
        }
        comp.add_or_update_server(updated.clone())
            .await
            .expect("用户自己声明的同名 server 应可更新（不被 bundled 名冲突拦截）");
        assert_eq!(comp.config_revision(), 2, "更新同名用户声明应落盘 bump");

        // 删除用户声明（按 bundle_id）→ 应成功，落盘 bump。
        let bundle_id = crate::mcp_clients::bundle_id::resolve_bundle_id(&updated);
        comp.remove_server(&bundle_id)
            .await
            .expect("用户自己声明的同名 server 应可删除");
        assert_eq!(comp.config_revision(), 3, "删除同名用户声明应落盘 bump");
    }

    /// #131 F3(a)：撞 plugin 基线的用户声明**不再拒写**（推翻 #126 写侧）；`remove` 侧门控**仍在**（F3(b) → #138）。
    ///
    /// 协议 `runtime-contract.md` §2.5 定来源优先序 `plugin 声明 < user < project < local < flag < policy`——plugin
    /// 声明是**最低基线层**，被任何用户侧 scope 覆盖（用户主权）；`guides/mcp-approval-gate-alignment.md` §5 明定
    /// upsert **MUST NOT** 因「同 bundle_id 已由 plugin 提供」拒写。
    ///
    /// 本测同时守护**有意的非对称**：`remove` 在「用户无自有声明 ∧ 该 bundle_id 属启用中插件」时仍拒（导向
    /// `plugin uninstall`），其 origin 判据改造归 #138 —— 故 remove 断言须**先于** add 执行（add 之后用户就有声明了，
    /// remove 会合法放行、测不到该门）。
    #[tokio::test]
    async fn plugin_baseline_add_allowed_remove_still_gated_131() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let env = instance_xdg_env_126(&tmp);
        let proj = tmp.path().join("proj");
        let comp = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_env(env.clone())
            .with_config_dir(&proj);

        // 启用 audit@acme → audit-mcp = enabled-plugin-owned；用户无同名声明。
        seed_user_settings_126(
            &env,
            serde_json::json!({ "enabledPlugins": { "audit@acme": true } }),
        );

        // remove 侧（F3(b) 未改造，仍拒）——必须在 add 之前测，理由见 doc。
        let inv = comp.list_mcp_servers_with_metadata().await;
        let plugin_srv = inv
            .iter()
            .find(|e| e.name == "audit-mcp")
            .expect("enabled bundled server 应可查询（§4.8）");
        let err = comp
            .remove_server(&BundleId::try_from(plugin_srv.bundle_id.clone()).unwrap())
            .await
            .expect_err("用户无自有声明时，删 plugin bundled bundle_id 仍应拒（F3(b) → #138）");
        assert!(matches!(
            err,
            crate::errors::ComputerError::ConfigPersist(_)
        ));
        assert_eq!(comp.config_revision(), 0, "拒绝应零落盘");

        // F3(a)：同 bundle_id 撞 plugin 基线 → **放行**（此前 #126 拒 `Synthesized`），落盘 bump。
        comp.add_or_update_server(user_stdio_server97("audit-mcp"))
            .await
            .expect("撞 plugin 基线的用户声明 MUST NOT 被拒写（#131 F3(a)·指南 §5）");
        assert_eq!(comp.config_revision(), 1, "放行后应落盘 bump");

        // 用户声明既已存在 → 覆盖 plugin 基线；此时 remove 删的是用户自己那条，放行。
        comp.remove_server(&BundleId::try_from(plugin_srv.bundle_id.clone()).unwrap())
            .await
            .expect("用户自有声明存在 → remove 删自己那条，放行");
    }

    /// #127 扫漏：归属 join key = **bundle_id**，非 display 名（订正 #126 自陈的「有意非对称」）。
    ///
    /// 用户声明一个与某启用插件 bundled server **同名、但显式 `bundle_id` 不同**的 server：二者是**不同软件**
    /// （协议 §身份正交性：`name` 允许碰撞、`bundle_id` 才是身份），且 bundled 配置 runtime-only、不落
    /// `mcp.json`（#122）→ 无 name-key 冲突，可合法共存。
    ///
    /// 旧的 name-join 把用户自己的声明误标 `managedBy=plugin`（只读）并拒其 `add_or_update_server`
    /// （`Synthesized`）——**假阳性**；而 `remove_server` 自 #121 起已按 bundle_id 门控 ⇒ 同一场景下
    /// 「查询说只读、删除却放行」自相矛盾。本测锁定 **inventory 归属仍按 bundle_id 分辨**（#127 的核心不变量）。
    ///
    /// #131 F3(a)：原「同一 bundle_id 仍应拒 add」前置守卫**已移除**——协议指南 §5 定 upsert MUST NOT 拒写，
    /// 无论 bundle_id 是否撞 plugin 基线（用户主权覆盖）。写侧「同一身份仍拒」的守护由
    /// [`plugin_baseline_add_allowed_remove_still_gated_131`] 在 **remove 侧**接管。
    #[tokio::test]
    async fn ownership_gate_joins_by_bundle_id_127() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let env = instance_xdg_env_126(&tmp);
        let proj = tmp.path().join("proj");
        let comp = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_config_env(env.clone())
            .with_config_dir(&proj);

        seed_user_settings_126(
            &env,
            serde_json::json!({ "enabledPlugins": { "audit@acme": true } }),
        );

        // 用户声明：display 名与插件 bundled server 相同，但显式 bundle_id 不同 → 不同软件 → 应放行。
        let mut own = user_stdio_server97("audit-mcp");
        if let MCPServerConfig::Stdio(ref mut c) = own {
            c.bundle_id = Some(bid("user-own-id"));
        }
        comp.add_or_update_server(own).await.expect(
            "同名但 bundle_id 不同 = 不同软件，用户应可声明（旧的 name-join 误拒为 Synthesized）",
        );

        // 查询侧与门控同源：用户自己的声明标 user（可编辑），插件的仍标 plugin（只读）。
        let inv = comp.list_mcp_servers_with_metadata().await;
        let mine = inv
            .iter()
            .find(|e| e.bundle_id == "user-own-id")
            .expect("用户自己的声明应在 inventory 中");
        assert!(
            matches!(mine.managed_by, McpOwnership::User),
            "同名但不同 bundle_id 的用户声明应 user-owned，实得 {:?}",
            mine.managed_by
        );
        let theirs = inv
            .iter()
            .find(|e| e.bundle_id == "audit-mcp")
            .expect("插件 bundled server 仍应可查询（§4.8）");
        assert!(
            matches!(theirs.managed_by, McpOwnership::Plugin { .. }),
            "插件 bundled server 仍应 plugin-owned"
        );
    }

    /// v0.3.0：uninstall 从 `installedPlugins` 全局意图移除该 pid（改 `home` 内文件，hermetic，非 `~/.config`），
    /// 卸载后 inventory 不再出现其 bundled server。（installed_disabled server 本就不在 inventory；本测聚焦
    /// uninstall 对**安装意图**的移除——v0.3.0 权威 install-set。卸载从未 enable 的 plugin 不触碰 `~/.config`，
    /// 见 installer `clear_enabled_plugin` 的存在性守卫。）
    #[tokio::test]
    async fn uninstall_removes_plugin_from_intent_and_inventory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await; // install → 写 installedPlugins 意图（installed_disabled）。

        // 装后：intent 含 audit@acme。
        assert!(
            crate::settings::store::load_installed_plugins_intent(Some(&home), None)
                .account
                .installed_plugins
                .contains("audit@acme"),
            "install 后 installedPlugins 意图含该 pid"
        );

        let comp_a = Computer::new("a", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob-a"));
        comp_a
            .uninstall_plugin(
                "audit@acme",
                crate::settings::installer::UninstallOptions::default(),
                None,
            )
            .await
            .unwrap();

        // 卸载后：intent 移除该 pid。
        assert!(
            !crate::settings::store::load_installed_plugins_intent(Some(&home), None)
                .account
                .installed_plugins
                .contains("audit@acme"),
            "uninstall 从 installedPlugins 意图移除该 pid"
        );

        // 以同一 home 重建 Computer B：inventory 不再出现其 bundled server。
        let comp_b = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        let inv = comp_b.list_mcp_servers_with_metadata().await;
        assert!(
            !inv.iter().any(|e| e.name == "audit-mcp"),
            "uninstall 后 plugin bundled server 不应出现在 inventory"
        );
    }

    // ── #94/#95 follow-up：Computer 薄封装的接线（skill_home / 写锁 / mark_skills_dirty）冒烟 ──────
    //
    // ⚠️ disable_plugin / enable_plugin(happy) 不在此做 Computer 级测试：Computer 封装恒用 `env = None`
    // （运行期无注入 seam），二者会把 `enabledPlugins` 写到**真实** user settings（~/.config），污染开发机。
    // 其完整启停语义在 installer 层经注入 env hermetic 覆盖（disable_then_enable_toggles_flag_and_skills 等）。
    // 此处覆盖**不写 settings** 的封装路径：refresh（标脏接线）、enable 错误前置（不写不脏）、空恢复（不脏）。

    /// 🟡4/🟡5：refresh_marketplace 薄封装冒烟——结构化行 + 成功标脏（skill_settlement_pending 探针）。
    #[tokio::test]
    async fn computer_refresh_marketplace_smoke_marks_dirty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = cold_start_setup95(&tmp).await;
        let comp = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob-b"));
        assert!(!comp.skill_settlement_pending(), "初始无挂起去抖窗口");

        let rows = comp.refresh_marketplace("all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "acme");
        // 源未变 → Unchanged（真实 file:// pull，无新提交）。
        assert_eq!(rows[0].status, crate::settings::RefreshStatus::Unchanged);
        // refresh 封装恒标脏 → 去抖窗口挂起（300ms 内同步可见）。
        assert!(
            comp.skill_settlement_pending(),
            "refresh_marketplace 成功应触发 mark_skills_dirty"
        );
    }

    /// 🟡4/🟡5：enable_plugin 薄封装错误前置——未安装 → Precondition，且**不写不脏**（Err 不标脏）。
    #[tokio::test]
    async fn computer_enable_plugin_error_path_does_not_mark_dirty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let comp = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob"));
        // 未安装 → enable 在写 enabledPlugins 之前即 Precondition 失败（不触真实 settings）。
        let err = comp
            .enable_plugin("ghost@acme", EnableOptions::default(), None)
            .await
            .unwrap_err();
        assert!(matches!(err, PluginInstallError::Precondition(_)));
        assert!(
            !comp.skill_settlement_pending(),
            "失败封装不应 mark_skills_dirty"
        );
    }

    /// 🟡6：空 home reconcile_governance → 0 skills → 不标脏（假分支的 Computer 级断言）。
    #[tokio::test]
    async fn reconcile_governance_empty_home_does_not_mark_dirty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let comp = Computer::new("b", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home)
            .with_blob_cache_root(tmp.path().join("blob"));
        let report = comp.reconcile_governance(None, None).await;
        assert!(report.restored_skills.is_empty());
        assert!(
            !comp.skill_settlement_pending(),
            "恢复 0 skills 不应 mark_skills_dirty"
        );
    }

    #[tokio::test]
    async fn mint_and_resolve_toolspool_roundtrip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"));
        computer.boot_up().await.unwrap();

        let payload = b"hello blob payload";
        let handle = computer
            .mint_toolspool_handle(payload, "text/plain")
            .await
            .unwrap();
        let resolved = computer.resolve_blob(&handle).await.unwrap();
        assert_eq!(resolved.total_size, payload.len() as u64);
        let bytes = resolved.slice(0, resolved.total_size).unwrap();
        assert_eq!(bytes, payload);
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn mint_too_large_rejected_no_write() {
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_blob_thresholds(BlobThresholds {
                inline_budget: 8,
                too_large_cap: 4,
                chunk_max_bytes: 8,
                ..BlobThresholds::default()
            });
        computer.boot_up().await.unwrap();
        let err = computer
            .mint_toolspool_handle(b"way too large", "text/plain")
            .await
            .unwrap_err();
        assert!(matches!(err, BlobMintError::TooLarge(_)));
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn invalidate_reconciles_user_orphans() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        write_user_skill(&home, "temp-skill", "tmp");
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"));
        computer.boot_up().await.unwrap();
        assert_eq!(computer.get_skills().await.len(), 1);

        // 删 skill 目录 → invalidate 重扫 → 孤儿排除（从 get_skills 消失）。
        std::fs::remove_dir_all(home.join("user").join("temp-skill")).unwrap();
        computer.invalidate_user_skills().await;
        assert_eq!(computer.get_skills().await.len(), 0);
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn build_without_workdir_and_mark_dirty_no_panic() {
        // #98：Computer 不再持有 workspace（无 with_registered_workdirs / active_workdir）；
        // 构建 + 标脏仍正常。
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"));
        // 去抖器存在 → mark_skills_dirty 不 panic（无 client → 结算 no-op）。
        computer.mark_skills_dirty();
    }

    #[tokio::test]
    async fn test_computer_with_initial_inputs_and_servers() {
        let session = SilentSession::new("test");
        let mut inputs = HashMap::new();
        inputs.insert(
            "input1".to_string(),
            MCPServerInput::PromptString(PromptStringInput {
                id: "input1".to_string(),
                description: "Test input".to_string(),
                default: Some("default".to_string()),
                password: Some(false),
            }),
        );

        let mut servers = HashMap::new();
        servers.insert(
            "server1".to_string(),
            MCPServerConfig::Stdio(StdioServerConfig {
                env_file: None,
                connect_timeout_secs: None,
                name: "server1".to_string(),
                bundle_id: None,
                disabled: false,
                forbidden_tools: vec![],
                tool_meta: std::collections::HashMap::new(),
                default_tool_meta: None,
                vrl: None,
                server_parameters: StdioServerParameters {
                    command: "echo".to_string(),
                    args: vec![],
                    env: std::collections::HashMap::new(),
                    cwd: None,
                },
            }),
        );

        let computer = Computer::new(
            "test_computer",
            session,
            Some(inputs),
            Some(servers),
            false,
            false,
        );

        // 验证初始inputs / Verify initial inputs
        let inputs = computer.list_inputs().await.unwrap();
        assert_eq!(inputs.len(), 1);
        match &inputs[0] {
            MCPServerInput::PromptString(input) => {
                assert_eq!(input.id, "input1");
                assert_eq!(input.description, "Test input");
            }
            _ => panic!("Expected PromptString input"),
        }
    }

    #[tokio::test]
    async fn test_input_management() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 测试添加input / Test adding input
        let input = MCPServerInput::PromptString(PromptStringInput {
            id: "test_input".to_string(),
            description: "Test input".to_string(),
            default: Some("default".to_string()),
            password: Some(false),
        });

        computer.add_or_update_input(input.clone()).await.unwrap();

        // 验证input已添加 / Verify input is added
        let retrieved = computer.get_input("test_input").await.unwrap();
        assert!(retrieved.is_some());

        // 测试列出所有inputs / Test listing all inputs
        let inputs = computer.list_inputs().await.unwrap();
        assert_eq!(inputs.len(), 1);

        // 测试更新input / Test updating input
        let updated_input = MCPServerInput::PromptString(PromptStringInput {
            id: "test_input".to_string(),
            description: "Updated description".to_string(),
            default: Some("new_default".to_string()),
            password: Some(true),
        });
        computer.add_or_update_input(updated_input).await.unwrap();

        let retrieved = computer.get_input("test_input").await.unwrap().unwrap();
        match retrieved {
            MCPServerInput::PromptString(input) => {
                assert_eq!(input.description, "Updated description");
                assert_eq!(input.default, Some("new_default".to_string()));
                assert_eq!(input.password, Some(true));
            }
            _ => panic!("Expected PromptString input"),
        }

        // 测试移除input / Test removing input
        let removed = computer.remove_input("test_input").await.unwrap();
        assert!(removed);

        let retrieved = computer.get_input("test_input").await.unwrap();
        assert!(retrieved.is_none());

        // 测试移除不存在的input / Test removing non-existent input
        let removed = computer.remove_input("non_existent").await.unwrap();
        assert!(!removed);
    }

    #[tokio::test]
    async fn test_multiple_input_types() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 添加不同类型的inputs / Add different types of inputs
        let prompt_input = MCPServerInput::PromptString(PromptStringInput {
            id: "prompt".to_string(),
            description: "Prompt input".to_string(),
            default: None,
            password: Some(false),
        });

        let pick_input = MCPServerInput::PickString(PickStringInput {
            id: "pick".to_string(),
            description: "Pick input".to_string(),
            options: vec![
                PickStringOption {
                    label: "Option 1".to_string(),
                    value: "option1".to_string(),
                },
                PickStringOption {
                    label: "Option 2".to_string(),
                    value: "option2".to_string(),
                },
            ],
            default: Some("option1".to_string()),
        });

        let command_input = MCPServerInput::Command(CommandInput {
            id: "command".to_string(),
            description: "Command input".to_string(),
            command: "ls".to_string(),
            args: None,
        });

        computer.add_or_update_input(prompt_input).await.unwrap();
        computer.add_or_update_input(pick_input).await.unwrap();
        computer.add_or_update_input(command_input).await.unwrap();

        let inputs = computer.list_inputs().await.unwrap();
        assert_eq!(inputs.len(), 3);

        // 验证每个input类型 / Verify each input type
        let input_types: std::collections::HashSet<_> = inputs
            .iter()
            .map(|input| match input {
                MCPServerInput::PromptString(_) => "prompt",
                MCPServerInput::PickString(_) => "pick",
                MCPServerInput::Command(_) => "command",
            })
            .collect();

        assert!(input_types.contains("prompt"));
        assert!(input_types.contains("pick"));
        assert!(input_types.contains("command"));
    }

    #[tokio::test]
    async fn test_server_management() {
        let session = SilentSession::new("test");
        // #113 S6：add/remove_server 现落盘 → 注入隔离 config_dir，避免污染进程 cwd / inject isolated config anchor。
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("test_computer", session, None, None, true, true)
            .with_config_dir(tmp.path());

        // 添加服务器配置 / Add server configuration
        let server_config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "test_server".to_string(),
            bundle_id: None,
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: std::collections::HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec!["hello".to_string()],
                env: std::collections::HashMap::new(),
                cwd: None,
            },
        });

        computer
            .add_or_update_server(server_config.clone())
            .await
            .unwrap();

        // 注意：由于MCPServerManager是私有的，我们通过添加重复的服务器来测试更新
        // Note: Since MCPServerManager is private, we test updates by adding duplicate servers
        let updated_config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "test_server".to_string(),
            bundle_id: None,
            disabled: true, // 更新为禁用状态 / Update to disabled state
            forbidden_tools: vec!["tool1".to_string()],
            tool_meta: std::collections::HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec!["updated".to_string()],
                env: std::collections::HashMap::new(),
                cwd: None,
            },
        });

        computer.add_or_update_server(updated_config).await.unwrap();

        // 移除服务器 / Remove server
        computer
            .remove_server(&BundleId::try_from("test_server".to_string()).unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_session_trait() {
        // 测试SilentSession的行为 / Test SilentSession behavior
        let session = SilentSession::new("test_session");
        assert_eq!(session.session_id(), "test_session");

        // 测试PromptString输入解析 / Test PromptString input resolution
        let prompt_input = MCPServerInput::PromptString(PromptStringInput {
            id: "test".to_string(),
            description: "Test".to_string(),
            default: Some("default_value".to_string()),
            password: Some(false),
        });

        let result = session.resolve_input(&prompt_input).await.unwrap();
        assert_eq!(
            result,
            serde_json::Value::String("default_value".to_string())
        );

        // 测试无默认值的PromptString / Test PromptString without default
        let no_default_input = MCPServerInput::PromptString(PromptStringInput {
            id: "test2".to_string(),
            description: "Test2".to_string(),
            default: None,
            password: Some(false),
        });

        let result = session.resolve_input(&no_default_input).await.unwrap();
        assert_eq!(result, serde_json::Value::String("".to_string()));

        // 测试PickString输入解析 / Test PickString input resolution
        let pick_input = MCPServerInput::PickString(PickStringInput {
            id: "pick".to_string(),
            description: "Pick".to_string(),
            options: vec![
                PickStringOption {
                    label: "Option 1".to_string(),
                    value: "opt1".to_string(),
                },
                PickStringOption {
                    label: "Option 2".to_string(),
                    value: "opt2".to_string(),
                },
            ],
            default: Some("opt2".to_string()),
        });

        let result = session.resolve_input(&pick_input).await.unwrap();
        assert_eq!(result, serde_json::Value::String("opt2".to_string()));

        // 测试Command输入解析 / Test Command input resolution
        let command_input = MCPServerInput::Command(CommandInput {
            id: "cmd".to_string(),
            description: "Command".to_string(),
            command: "echo hello world".to_string(),
            args: None,
        });

        let result = session.resolve_input(&command_input).await.unwrap();
        assert_eq!(result, serde_json::Value::String("hello world".to_string()));
    }

    #[tokio::test]
    async fn test_cache_operations() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 添加一个 input / Add an input
        let input = MCPServerInput::PromptString(PromptStringInput {
            id: "test_input".to_string(),
            description: "Test input".to_string(),
            default: Some("default".to_string()),
            password: Some(false),
        });
        computer.add_or_update_input(input).await.unwrap();

        // 测试设置和获取缓存值 / Test setting and getting cache value
        let test_value = serde_json::Value::String("cached_value".to_string());
        let set_result = computer
            .set_input_value("test_input", test_value.clone())
            .await
            .unwrap();
        assert!(set_result);

        let retrieved = computer.get_input_value("test_input").await.unwrap();
        assert_eq!(retrieved, Some(test_value));

        // 测试设置不存在的 input / Test setting non-existent input
        let invalid_result = computer
            .set_input_value(
                "nonexistent",
                serde_json::Value::String("value".to_string()),
            )
            .await
            .unwrap();
        assert!(!invalid_result);

        // 测试获取不存在的缓存 / Test getting non-existent cache
        let not_found = computer.get_input_value("nonexistent").await.unwrap();
        assert!(not_found.is_none());
    }

    #[tokio::test]
    async fn test_cache_remove_and_clear() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 添加 inputs / Add inputs
        let input1 = MCPServerInput::PromptString(PromptStringInput {
            id: "input1".to_string(),
            description: "Input 1".to_string(),
            default: None,
            password: Some(false),
        });
        let input2 = MCPServerInput::PromptString(PromptStringInput {
            id: "input2".to_string(),
            description: "Input 2".to_string(),
            default: None,
            password: Some(false),
        });
        computer.add_or_update_input(input1).await.unwrap();
        computer.add_or_update_input(input2).await.unwrap();

        // 设置缓存值 / Set cache values
        computer
            .set_input_value("input1", serde_json::Value::String("value1".to_string()))
            .await
            .unwrap();
        computer
            .set_input_value("input2", serde_json::Value::String("value2".to_string()))
            .await
            .unwrap();

        // 测试删除特定缓存 / Test removing specific cache
        let removed = computer.remove_input_value("input1").await.unwrap();
        assert!(removed);

        let retrieved = computer.get_input_value("input1").await.unwrap();
        assert!(retrieved.is_none());

        let still_exists = computer.get_input_value("input2").await.unwrap();
        assert!(still_exists.is_some());

        // Clearing one id must honor the cache-key boundary. A simple prefix match would
        // incorrectly delete `input2` when clearing `input` (or `region_backup` for `region`).
        computer
            .input_handler
            .read()
            .await
            .set_cached_value(
                "input2:server:tool".to_string(),
                InputValue::String("contextual".to_string()),
            )
            .await;
        computer.clear_input_values(Some("input")).await.unwrap();
        assert_eq!(
            computer
                .input_handler
                .read()
                .await
                .get_cached_value("input2:server:tool")
                .await,
            Some(InputValue::String("contextual".to_string()))
        );

        // 测试清空所有缓存 / Test clearing all cache
        computer.clear_input_values(None).await.unwrap();
        let cleared1 = computer.get_input_value("input1").await.unwrap();
        let cleared2 = computer.get_input_value("input2").await.unwrap();
        assert!(cleared1.is_none());
        assert!(cleared2.is_none());
    }

    #[tokio::test]
    async fn test_cache_list_values() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 添加 inputs / Add inputs
        let input1 = MCPServerInput::PromptString(PromptStringInput {
            id: "input1".to_string(),
            description: "Input 1".to_string(),
            default: None,
            password: Some(false),
        });
        let input2 = MCPServerInput::PromptString(PromptStringInput {
            id: "input2".to_string(),
            description: "Input 2".to_string(),
            default: None,
            password: Some(false),
        });
        computer.add_or_update_input(input1).await.unwrap();
        computer.add_or_update_input(input2).await.unwrap();

        // 设置不同类型的值 / Set different types of values
        computer
            .set_input_value(
                "input1",
                serde_json::Value::String("string_value".to_string()),
            )
            .await
            .unwrap();
        computer
            .set_input_value(
                "input2",
                serde_json::Value::Number(serde_json::Number::from(42)),
            )
            .await
            .unwrap();

        // 列出所有值 / List all values
        let values = computer.list_input_values().await.unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(
            values.get("input1"),
            Some(&serde_json::Value::String("string_value".to_string()))
        );
        assert_eq!(
            values.get("input2"),
            Some(&serde_json::Value::Number(serde_json::Number::from(42)))
        );
    }

    #[tokio::test]
    async fn test_cache_clear_on_input_update() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 添加 input / Add input
        let input = MCPServerInput::PromptString(PromptStringInput {
            id: "test_input".to_string(),
            description: "Test input".to_string(),
            default: None,
            password: Some(false),
        });
        computer.add_or_update_input(input).await.unwrap();

        // 设置缓存 / Set cache
        computer
            .set_input_value(
                "test_input",
                serde_json::Value::String("cached".to_string()),
            )
            .await
            .unwrap();
        assert!(computer
            .get_input_value("test_input")
            .await
            .unwrap()
            .is_some());

        // 更新 input（应该清除缓存）/ Update input (should clear cache)
        let updated_input = MCPServerInput::PromptString(PromptStringInput {
            id: "test_input".to_string(),
            description: "Updated input".to_string(),
            default: Some("new_default".to_string()),
            password: Some(true),
        });
        computer.add_or_update_input(updated_input).await.unwrap();

        // 缓存应该被清除 / Cache should be cleared
        assert!(computer
            .get_input_value("test_input")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_cache_clear_on_input_remove() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 添加 input / Add input
        let input = MCPServerInput::PromptString(PromptStringInput {
            id: "test_input".to_string(),
            description: "Test input".to_string(),
            default: None,
            password: Some(false),
        });
        computer.add_or_update_input(input).await.unwrap();

        // 设置缓存 / Set cache
        computer
            .set_input_value(
                "test_input",
                serde_json::Value::String("cached".to_string()),
            )
            .await
            .unwrap();
        assert!(computer
            .get_input_value("test_input")
            .await
            .unwrap()
            .is_some());

        // 移除 input（应该清除缓存）/ Remove input (should clear cache)
        let removed = computer.remove_input("test_input").await.unwrap();
        assert!(removed);

        // 缓存应该被清除 / Cache should be cleared
        assert!(computer
            .get_input_value("test_input")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn test_tool_call_history() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 初始历史应该为空 / Initial history should be empty
        let history = computer.get_tool_history().await.unwrap();
        assert!(history.is_empty());

        // 注意：实际的工具调用需要MCP服务器，这里只测试历史记录的结构
        // Note: Actual tool calls need MCP server, here we only test history structure
    }

    #[tokio::test]
    async fn test_confirmation_callback() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 设置确认回调 / Set confirmation callback
        let callback_called = Arc::new(Mutex::new(false));
        let callback_called_clone = callback_called.clone();

        let _computer = computer.with_confirm_callback(move |_req_id, _server, _tool, _params| {
            // 使用tokio::block_on在同步回调中执行异步操作
            // Use tokio::block_in_async to execute async operations in sync callback
            let rt = tokio::runtime::Handle::current();
            rt.block_on(async {
                let mut called = callback_called_clone.lock().await;
                *called = true;
            });
            true // 确认 / Confirm
        });

        // 回调已设置，但实际测试需要MCP服务器
        // Callback is set, but actual testing needs MCP server
    }

    #[tokio::test]
    async fn test_computer_shutdown() {
        // INT-01 #68：boot_up 起 FS 副作用 → 隔离到 TempDir（不污染真实 ~/.a2c / skill home）。
        let td = tempfile::TempDir::new().unwrap();
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true)
            .with_skill_home(td.path().join("skills"))
            .with_blob_cache_root(td.path().join("blob"));

        // 测试关闭未初始化的Computer / Test shutting down uninitialized computer
        computer.shutdown().await.unwrap();
        assert!(matches!(
            computer.boot_up().await,
            Err(ComputerError::InvalidState(reason)) if reason.contains("terminal")
        ));

        // 测试关闭已初始化的Computer / Test shutting down initialized computer. A terminal
        // Computer is not reusable; construct a fresh lifecycle owner.
        let running = Computer::new(
            "running_computer",
            SilentSession::new("test"),
            None,
            None,
            true,
            true,
        )
        .with_skill_home(td.path().join("running-skills"))
        .with_blob_cache_root(td.path().join("running-blob"));
        running.boot_up().await.unwrap();
        running.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_config_render() {
        let session = SilentSession::new("test");

        // 创建带有输入定义的 inputs / Create inputs with input definitions
        let mut inputs = HashMap::new();
        inputs.insert(
            "api_key".to_string(),
            MCPServerInput::PromptString(PromptStringInput {
                id: "api_key".to_string(),
                description: "API Key".to_string(),
                default: Some("test-api-key-12345".to_string()),
                password: Some(true),
            }),
        );
        inputs.insert(
            "server_url".to_string(),
            MCPServerInput::PromptString(PromptStringInput {
                id: "server_url".to_string(),
                description: "Server URL".to_string(),
                default: Some("https://api.example.com".to_string()),
                password: Some(false),
            }),
        );

        let computer = Computer::new("test_computer", session, Some(inputs), None, true, true);

        // 创建带有占位符的服务器配置 / Create server config with placeholders
        let server_config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "test_server".to_string(),
            bundle_id: None,
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: std::collections::HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec!["${input:api_key}".to_string()],
                env: {
                    let mut env = std::collections::HashMap::new();
                    env.insert("API_URL".to_string(), "${input:server_url}".to_string());
                    env
                },
                cwd: None,
            },
        });

        // 渲染配置 / Render config
        let rendered = computer.render_server_config(&server_config).await.unwrap();

        // 验证占位符已被替换 / Verify placeholders are replaced
        match rendered {
            MCPServerConfig::Stdio(config) => {
                assert_eq!(config.server_parameters.args[0], "test-api-key-12345");
                assert_eq!(
                    config.server_parameters.env.get("API_URL"),
                    Some(&"https://api.example.com".to_string())
                );
            }
            _ => panic!("Expected Stdio config"),
        }
    }

    #[tokio::test]
    async fn test_config_render_missing_input() {
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);

        // 创建带有不存在输入的配置 / Create config with non-existent input
        let server_config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "test_server".to_string(),
            bundle_id: None,
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: std::collections::HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec!["${input:missing_input}".to_string()],
                env: std::collections::HashMap::new(),
                cwd: None,
            },
        });

        // 渲染配置应该保留原占位符 / Render should preserve original placeholder
        let rendered = computer.render_server_config(&server_config).await.unwrap();

        match rendered {
            MCPServerConfig::Stdio(config) => {
                // 未找到的输入应该保留原占位符 / Missing input should preserve placeholder
                assert_eq!(config.server_parameters.args[0], "${input:missing_input}");
            }
            _ => panic!("Expected Stdio config"),
        }
    }

    // ── #112 S5：D1 运行期 resolver 契约 + 结构化缺失 / D1 runtime resolver contract + structured missing ──

    /// 测试用 map-backed input resolver / test double。
    struct MapInputResolver(HashMap<String, serde_json::Value>);
    #[async_trait]
    impl crate::inputs::runtime_resolver::InputValueResolver for MapInputResolver {
        async fn resolve_input(
            &self,
            def: &MCPServerInput,
        ) -> Result<Option<serde_json::Value>, InputResolutionError> {
            Ok(self.0.get(def.id()).cloned())
        }
    }

    struct MutableInputResolver {
        value: Arc<StdMutex<String>>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl crate::inputs::runtime_resolver::InputValueResolver for MutableInputResolver {
        async fn resolve_input(
            &self,
            _def: &MCPServerInput,
        ) -> Result<Option<serde_json::Value>, InputResolutionError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(serde_json::Value::String(
                self.value.lock().unwrap().clone(),
            )))
        }
    }

    struct RecordingInputResolver {
        values: HashMap<String, serde_json::Value>,
        seen: Arc<StdMutex<Vec<MCPServerInput>>>,
    }

    #[async_trait]
    impl crate::inputs::runtime_resolver::InputValueResolver for RecordingInputResolver {
        async fn resolve_input(
            &self,
            def: &MCPServerInput,
        ) -> Result<Option<serde_json::Value>, InputResolutionError> {
            self.seen.lock().unwrap().push(def.clone());
            Ok(self.values.get(def.id()).cloned())
        }
    }

    /// 测试用 map-backed secret resolver / test double。
    struct MapSecretResolver(HashMap<String, String>);
    #[async_trait]
    impl crate::inputs::runtime_resolver::SecretValueResolver for MapSecretResolver {
        async fn resolve_secret(
            &self,
            def: &MCPServerInput,
        ) -> Result<Option<String>, InputResolutionError> {
            Ok(self.0.get(def.id()).cloned())
        }
    }

    fn prompt_def(id: &str, default: Option<&str>, password: bool) -> MCPServerInput {
        MCPServerInput::PromptString(PromptStringInput {
            id: id.to_string(),
            description: String::new(),
            default: default.map(|s| s.to_string()),
            password: Some(password),
        })
    }

    fn region_pick_def() -> MCPServerInput {
        MCPServerInput::PickString(PickStringInput {
            id: "region".to_string(),
            description: "Region".to_string(),
            options: vec![
                PickStringOption {
                    label: "China".to_string(),
                    value: "cn".to_string(),
                },
                PickStringOption {
                    label: "Europe".to_string(),
                    value: "eu".to_string(),
                },
            ],
            default: Some("cn".to_string()),
        })
    }

    #[tokio::test]
    async fn silent_pick_without_default_returns_first_option_value() {
        let mut input = region_pick_def();
        let MCPServerInput::PickString(pick) = &mut input else {
            unreachable!();
        };
        pick.default = None;
        assert_eq!(
            SilentSession::new("t").resolve_input(&input).await.unwrap(),
            serde_json::json!("cn")
        );
    }

    fn stdio_with_arg(arg: &str) -> MCPServerConfig {
        MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "s".to_string(),
            bundle_id: None,
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: std::collections::HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![arg.to_string()],
                env: std::collections::HashMap::new(),
                cwd: None,
            },
        })
    }

    fn rendered_arg0(cfg: MCPServerConfig) -> String {
        match cfg {
            MCPServerConfig::Stdio(c) => c.server_parameters.args[0].clone(),
            _ => panic!("Expected Stdio config"),
        }
    }

    #[tokio::test]
    async fn actual_start_restart_and_start_all_rematerialize_raw_config() {
        use std::sync::atomic::Ordering;

        let tmp = tempfile::TempDir::new().unwrap();
        let current = Arc::new(StdMutex::new("cn".to_string()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let created = Arc::new(StdMutex::new(Vec::<MCPServerConfig>::new()));
        let captured = Arc::clone(&created);
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |config, _| {
            captured.lock().unwrap().push(config);
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let mut first = stdio_with_arg("${input:region}");
        if let MCPServerConfig::Stdio(config) = &mut first {
            config
                .server_parameters
                .env
                .insert("REGION".to_string(), "${input:region}".to_string());
        }
        let servers = HashMap::from([
            ("s".to_string(), first),
            (
                "second".to_string(),
                MCPServerConfig::Stdio(StdioServerConfig {
                    name: "second".to_string(),
                    ..match stdio_with_arg("${input:region}") {
                        MCPServerConfig::Stdio(config) => config,
                        _ => unreachable!(),
                    }
                }),
            ),
        ]);
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), region_pick_def())])),
            Some(servers),
            false,
            false,
        )
        .with_config_dir(tmp.path())
        .with_skill_home(tmp.path().join("skill-home"))
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_input_resolver(Arc::new(MutableInputResolver {
            value: Arc::clone(&current),
            calls: Arc::clone(&calls),
        }))
        .with_client_factory(factory);

        computer.boot_up().await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "boot only loads raw config"
        );

        computer.start_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(rendered_arg0(created.lock().unwrap()[0].clone()), "cn");

        *current.lock().unwrap() = "eu".to_string();
        computer.start_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "idempotent start of a running server must not resolve again"
        );

        computer.restart_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(rendered_arg0(created.lock().unwrap()[1].clone()), "eu");

        computer
            .mount_server(stdio_with_arg("${input:region}-new"))
            .await
            .unwrap();
        assert_eq!(
            created.lock().unwrap().len(),
            2,
            "updating raw config must not replace a running process"
        );
        computer.restart_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(rendered_arg0(created.lock().unwrap()[2].clone()), "eu-new");

        computer.start_all_mcp_clients().await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "start-all resolves only the second server that actually starts"
        );
        assert_eq!(rendered_arg0(created.lock().unwrap()[3].clone()), "eu");
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn computer_config_projection_keeps_raw_placeholders_before_and_after_start() {
        let created = Arc::new(StdMutex::new(Vec::<MCPServerConfig>::new()));
        let captured = Arc::clone(&created);
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |config, _| {
            captured.lock().unwrap().push(config);
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), region_pick_def())])),
            Some(one_server_referencing("${input:region}")),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"));
        computer.boot_up().await.unwrap();

        let before = computer.get_computer_config_servers().await.unwrap();
        assert_eq!(
            before["s"]["server_parameters"]["args"][0],
            serde_json::json!("${input:region}")
        );
        computer.start_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(rendered_arg0(created.lock().unwrap()[0].clone()), "cn");

        let after = computer.get_computer_config_servers().await.unwrap();
        assert_eq!(
            after["s"]["server_parameters"]["args"][0],
            serde_json::json!("${input:region}"),
            "protocol projection must never expose the rendered process value"
        );
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn disabled_start_and_restart_do_not_resolve_inputs() {
        use std::sync::atomic::Ordering;

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut server = stdio_with_arg("${input:region}");
        if let MCPServerConfig::Stdio(config) = &mut server {
            config.disabled = true;
        }
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), region_pick_def())])),
            Some(HashMap::from([("s".to_string(), server)])),
            false,
            false,
        )
        .with_input_resolver(Arc::new(MutableInputResolver {
            value: Arc::new(StdMutex::new("cn".to_string())),
            calls: Arc::clone(&calls),
        }))
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"));
        computer.boot_up().await.unwrap();

        let error = computer.start_mcp_client(&bid("s")).await.unwrap_err();
        assert!(matches!(
            error,
            ComputerError::InvalidConfiguration(reason) if reason.contains("disabled")
        ));
        computer.restart_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a disabled non-start must not query resolvers or execute Commands"
        );
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stopped_start_rematerializes_latest_input_value() {
        use std::sync::atomic::Ordering;

        let current = Arc::new(StdMutex::new("cn".to_string()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let created = Arc::new(StdMutex::new(Vec::<MCPServerConfig>::new()));
        let captured = Arc::clone(&created);
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |config, _| {
            captured.lock().unwrap().push(config);
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), region_pick_def())])),
            Some(one_server_referencing("${input:region}")),
            false,
            false,
        )
        .with_input_resolver(Arc::new(MutableInputResolver {
            value: Arc::clone(&current),
            calls: Arc::clone(&calls),
        }))
        .with_client_factory(factory);

        computer.boot_up().await.unwrap();
        computer.start_mcp_client(&bid("s")).await.unwrap();
        assert!(computer.stop_mcp_client(&bid("s")).await.unwrap());
        *current.lock().unwrap() = "eu".to_string();
        computer.start_mcp_client(&bid("s")).await.unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(rendered_arg0(created.lock().unwrap()[0].clone()), "cn");
        assert_eq!(rendered_arg0(created.lock().unwrap()[1].clone()), "eu");
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_mount_and_unmount_leave_consistent_absent_state() {
        let computer = Arc::new(Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            None,
            false,
            false,
        ));
        computer.boot_up().await.unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mount_computer = Arc::clone(&computer);
        let mount_entered = Arc::clone(&entered);
        let mount_release = Arc::clone(&release);
        let mount = tokio::spawn(async move {
            mount_computer
                .mount_raw_inner(stdio_with_arg("value"), None, async move {
                    mount_entered.notify_one();
                    mount_release.notified().await;
                })
                .await
        });
        entered.notified().await;

        let unmount_started = Arc::new(tokio::sync::Notify::new());
        let unmount_computer = Arc::clone(&computer);
        let started = Arc::clone(&unmount_started);
        let unmount = tokio::spawn(async move {
            started.notify_one();
            unmount_computer.unmount_server(&bid("s")).await
        });
        unmount_started.notified().await;
        tokio::task::yield_now().await;
        assert!(
            !unmount.is_finished(),
            "unmount must wait for the overlapping mount transaction"
        );
        release.notify_one();

        mount.await.unwrap().unwrap();
        assert!(unmount.await.unwrap().unwrap());
        assert!(!computer.mcp_servers.read().await.contains_key(&bid("s")));
        assert!(!computer
            .get_server_runtime_statuses()
            .await
            .iter()
            .any(|status| status.bundle_id == bid("s")));
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_raw_update_and_actual_start_use_one_declaration_version() {
        let created = Arc::new(StdMutex::new(Vec::<MCPServerConfig>::new()));
        let captured = Arc::clone(&created);
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |config, _| {
            captured.lock().unwrap().push(config);
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let computer = Arc::new(
            Computer::new(
                "c",
                SilentSession::new("t"),
                None,
                Some(HashMap::from([("s".to_string(), stdio_with_arg("old"))])),
                false,
                false,
            )
            .with_client_factory(factory),
        );
        computer.boot_up().await.unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let update_computer = Arc::clone(&computer);
        let update_entered = Arc::clone(&entered);
        let update_release = Arc::clone(&release);
        let update = tokio::spawn(async move {
            update_computer
                .mount_raw_inner(stdio_with_arg("new"), None, async move {
                    update_entered.notify_one();
                    update_release.notified().await;
                })
                .await
        });
        entered.notified().await;

        let start_attempted = Arc::new(tokio::sync::Notify::new());
        let start_computer = Arc::clone(&computer);
        let attempted = Arc::clone(&start_attempted);
        let start = tokio::spawn(async move {
            attempted.notify_one();
            start_computer.start_mcp_client(&bid("s")).await
        });
        start_attempted.notified().await;
        tokio::task::yield_now().await;
        assert!(
            !start.is_finished(),
            "actual start must wait for the overlapping raw update"
        );
        release.notify_one();

        update.await.unwrap().unwrap();
        start.await.unwrap().unwrap();
        assert_eq!(created.lock().unwrap().len(), 1);
        assert_eq!(rendered_arg0(created.lock().unwrap()[0].clone()), "new");
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stale_cached_pick_value_fails_without_default_fallback() {
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), region_pick_def())])),
            Some(one_server_referencing("${input:region}")),
            false,
            false,
        );

        let setter_error = computer
            .set_input_value("region", serde_json::json!("obsolete"))
            .await
            .unwrap_err();
        assert!(matches!(
            setter_error,
            ComputerError::InputResolution(InputResolutionError::InvalidSelection {
                ref id,
                ref value
            }) if id == "region" && value == "obsolete"
        ));

        // Simulate a value that was valid under an older definition. The actual render boundary
        // must reject it rather than treating cache as absence and selecting the current default.
        computer
            .input_handler
            .read()
            .await
            .set_cached_value(
                "region".to_string(),
                InputValue::String("obsolete".to_string()),
            )
            .await;
        computer.boot_up().await.unwrap();
        let error = computer.start_mcp_client(&bid("s")).await.unwrap_err();
        assert!(matches!(
            error,
            ComputerError::InputResolution(InputResolutionError::InvalidSelection {
                ref id,
                ref value
            }) if id == "region" && value == "obsolete"
        ));
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_serializes_with_mount_and_closes_operation_gate() {
        let computer = Arc::new(Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            None,
            false,
            false,
        ));
        computer.boot_up().await.unwrap();

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mount_computer = Arc::clone(&computer);
        let mount_entered = Arc::clone(&entered);
        let mount_release = Arc::clone(&release);
        let mount = tokio::spawn(async move {
            mount_computer
                .mount_raw_inner(stdio_with_arg("value"), None, async move {
                    mount_entered.notify_one();
                    mount_release.notified().await;
                })
                .await
        });
        entered.notified().await;

        let shutdown_started = Arc::new(tokio::sync::Notify::new());
        let shutdown_computer = Arc::clone(&computer);
        let started = Arc::clone(&shutdown_started);
        let shutdown = tokio::spawn(async move {
            started.notify_one();
            shutdown_computer.shutdown().await
        });
        shutdown_started.notified().await;
        tokio::task::yield_now().await;
        assert!(
            !shutdown.is_finished(),
            "shutdown must wait for an in-flight per-server transaction"
        );
        release.notify_one();

        mount.await.unwrap().unwrap();
        shutdown.await.unwrap().unwrap();
        assert!(computer.mcp_manager.read().await.is_none());
        assert!(computer.mcp_servers.read().await.contains_key(&bid("s")));
        let error = computer
            .mount_server(stdio_with_arg("after-shutdown"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ComputerError::InvalidState(reason) if reason.contains("terminal"))
        );
    }

    #[tokio::test]
    async fn preboot_mount_records_desired_state_but_process_start_requires_boot() {
        let created = Arc::new(StdMutex::new(Vec::<MCPServerConfig>::new()));
        let captured = Arc::clone(&created);
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |config, _| {
            captured.lock().unwrap().push(config);
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new("c", SilentSession::new("t"), None, None, false, false)
            .with_client_factory(factory)
            .with_skill_home(td.path().join("skills"))
            .with_blob_cache_root(td.path().join("blob"));

        computer
            .mount_server(stdio_with_arg("preboot"))
            .await
            .unwrap();
        assert!(computer.mcp_manager.read().await.is_none());
        assert!(matches!(
            computer.start_mcp_client(&bid("s")).await,
            Err(ComputerError::InvalidState(reason)) if reason.contains("booting or shut down")
        ));

        computer.boot_up().await.unwrap();
        computer.start_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(created.lock().unwrap().len(), 1);
        assert_eq!(rendered_arg0(created.lock().unwrap()[0].clone()), "preboot");
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn public_clone_shares_inputs_raw_state_and_manager_projection() {
        let created = Arc::new(StdMutex::new(Vec::<MCPServerConfig>::new()));
        let captured = Arc::clone(&created);
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |config, _| {
            captured.lock().unwrap().push(config);
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(HashMap::from([("s".to_string(), stdio_with_arg("old"))])),
            false,
            false,
        )
        .with_client_factory(factory);
        computer.boot_up().await.unwrap();
        let notify_task_before = computer
            .mcp_notify_task
            .lock()
            .await
            .as_ref()
            .map(tokio::task::JoinHandle::id);
        computer.boot_up().await.unwrap();
        let notify_task_after = computer
            .mcp_notify_task
            .lock()
            .await
            .as_ref()
            .map(tokio::task::JoinHandle::id);
        assert_eq!(
            notify_task_before, notify_task_after,
            "repeated boot must not replace whole-machine background tasks"
        );
        let cloned = computer.clone();
        assert!(Arc::ptr_eq(
            &computer.skill_debouncer,
            &cloned.skill_debouncer
        ));
        assert!(Arc::ptr_eq(&computer.skill_watcher, &cloned.skill_watcher));
        assert!(Arc::ptr_eq(
            &computer.mcp_notify_task,
            &cloned.mcp_notify_task
        ));

        cloned
            .add_or_update_input(MCPServerInput::PromptString(PromptStringInput {
                id: "shared".to_string(),
                description: "shared".to_string(),
                default: Some("value".to_string()),
                password: Some(false),
            }))
            .await
            .unwrap();
        assert!(computer.get_input("shared").await.unwrap().is_some());

        cloned.mount_server(stdio_with_arg("new")).await.unwrap();
        computer.start_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(created.lock().unwrap().len(), 1);
        assert_eq!(rendered_arg0(created.lock().unwrap()[0].clone()), "new");
        cloned.shutdown().await.unwrap();
        assert!(computer.mcp_manager.read().await.is_none());
        assert!(computer.mcp_notify_task.lock().await.is_none());
    }

    #[tokio::test]
    async fn manager_cannot_bypass_computer_materialization_before_or_after_first_start() {
        use std::sync::atomic::Ordering;

        let tmp = tempfile::TempDir::new().unwrap();
        let current = Arc::new(StdMutex::new("cn".to_string()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(|_, _| {
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), region_pick_def())])),
            Some(one_server_referencing("${input:region}")),
            false,
            false,
        )
        .with_config_dir(tmp.path())
        .with_skill_home(tmp.path().join("skill-home"))
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_input_resolver(Arc::new(MutableInputResolver {
            value: current,
            calls: Arc::clone(&calls),
        }))
        .with_client_factory(factory);
        computer.boot_up().await.unwrap();

        {
            let manager = computer.mcp_manager.read().await;
            let error = manager
                .as_ref()
                .unwrap()
                .start_client_by_id(&bid("s"))
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                ComputerError::InvalidConfiguration(reason)
                    if reason.contains("Computer-owned")
            ));
        }

        computer.start_mcp_client(&bid("s")).await.unwrap();
        computer.stop_mcp_client(&bid("s")).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let manager = computer.mcp_manager.read().await;
        for error in [
            manager
                .as_ref()
                .unwrap()
                .start_client_by_id(&bid("s"))
                .await
                .unwrap_err(),
            manager
                .as_ref()
                .unwrap()
                .restart_client_by_id(&bid("s"))
                .await
                .unwrap_err(),
            manager.as_ref().unwrap().start_all().await.unwrap_err(),
        ] {
            assert!(matches!(
                error,
                ComputerError::InvalidConfiguration(reason)
                    if reason.contains("Computer-owned")
            ));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "public Manager lifecycle APIs must not reuse or rerender Computer-owned configs"
        );
        drop(manager);
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn restart_invalid_selection_preserves_running_client() {
        use std::sync::atomic::Ordering;

        let tmp = tempfile::TempDir::new().unwrap();
        let current = Arc::new(StdMutex::new("cn".to_string()));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(|_, _| {
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), region_pick_def())])),
            Some(one_server_referencing("${input:region}")),
            false,
            false,
        )
        .with_config_dir(tmp.path())
        .with_skill_home(tmp.path().join("skill-home"))
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_input_resolver(Arc::new(MutableInputResolver {
            value: Arc::clone(&current),
            calls: Arc::clone(&calls),
        }))
        .with_client_factory(factory);
        computer.boot_up().await.unwrap();
        computer.start_mcp_client(&bid("s")).await.unwrap();

        *current.lock().unwrap() = "obsolete".to_string();
        let error = computer.restart_mcp_client(&bid("s")).await.unwrap_err();
        assert!(matches!(
            error,
            ComputerError::InputResolution(InputResolutionError::InvalidSelection {
                ref id,
                ref value
            }) if id == "region" && value == "obsolete"
        ));
        let status = computer.get_server_runtime_statuses().await;
        assert!(status
            .iter()
            .any(|status| status.bundle_id == bid("s") && status.is_connected()));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn restart_connect_failure_publishes_capability_revocation() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts = Arc::new(AtomicUsize::new(0));
        let factory_attempts = Arc::clone(&attempts);
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_, _| {
            if factory_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                    pages: vec![],
                    fail: false,
                    cap_fail: false,
                    read_text: String::new(),
                })
            } else {
                Arc::new(crate::mcp_clients::manager::test_support::ConnectFailClient)
            }
        });
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(HashMap::from([("s".to_string(), stdio_with_arg("static"))])),
            false,
            false,
        )
        .with_client_factory(factory);
        computer.boot_up().await.unwrap();
        computer.start_mcp_client(&bid("s")).await.unwrap();
        let before = computer.capability_revision();
        assert!(computer.restart_mcp_client(&bid("s")).await.is_err());
        assert!(computer.capability_revision() > before);
        assert!(!computer
            .get_server_runtime_statuses()
            .await
            .into_iter()
            .any(|status| status.bundle_id == bid("s") && status.is_connected()));
        computer.shutdown().await.unwrap();
    }

    /// #186：Computer 层健康监控透传——`start_health_monitor` 首轮检查即触达活跃客户端、
    /// `stop_health_monitor` 幂等。（boot 不默认启动由代码注释与复审锚定；监控首轮检查在
    /// spawn 即刻执行、boot 时无活跃客户端，30s 周期使「未启动」在快测试窗口内不可观测。）
    #[tokio::test]
    async fn computer_health_monitor_opt_in_passthrough() {
        use crate::mcp_clients::manager::ClientFactory;
        use crate::mcp_clients::model::{
            CallToolResult, ClientState, HealthCheckResult, MCPClientError, MCPClientProtocol,
            ReadResourceResult, Resource, Tool,
        };
        use serde_json::Value;
        use std::time::Duration;

        struct GatedHealthClient {
            ready: std::sync::Arc<tokio::sync::Notify>,
            release: std::sync::Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl MCPClientProtocol for GatedHealthClient {
            fn state(&self) -> ClientState {
                ClientState::Connected
            }
            async fn connect(&self) -> Result<(), MCPClientError> {
                Ok(())
            }
            async fn disconnect(&self) -> Result<(), MCPClientError> {
                Ok(())
            }
            async fn list_tools(&self) -> Result<Vec<Tool>, MCPClientError> {
                Ok(vec![])
            }
            async fn call_tool(
                &self,
                _tool: &str,
                _params: Value,
            ) -> Result<CallToolResult, MCPClientError> {
                Err(MCPClientError::ProtocolError("n/a".into()))
            }
            async fn list_windows(&self) -> Result<Vec<Resource>, MCPClientError> {
                Ok(vec![])
            }
            async fn list_resources_page(
                &self,
                _cursor: Option<String>,
            ) -> Result<(Vec<Resource>, Option<String>), MCPClientError> {
                Ok((vec![], None))
            }
            async fn get_window_detail(
                &self,
                _resource: Resource,
            ) -> Result<ReadResourceResult, MCPClientError> {
                Err(MCPClientError::ProtocolError("n/a".into()))
            }
            async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
                Ok(())
            }
            async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
                Ok(())
            }
            async fn health_check(&self) -> HealthCheckResult {
                self.ready.notify_one();
                self.release.notified().await;
                HealthCheckResult {
                    is_healthy: false,
                    checked_at: std::time::Instant::now(),
                    error: Some("injected unhealthy".into()),
                    response_time_ms: None,
                }
            }
        }

        let ready = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let (c_ready, c_release) = (ready.clone(), release.clone());
        let factory: ClientFactory = std::sync::Arc::new(move |_, _| {
            std::sync::Arc::new(GatedHealthClient {
                ready: c_ready.clone(),
                release: c_release.clone(),
            })
        });
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(HashMap::from([("s".to_string(), stdio_with_arg("static"))])),
            false,
            false,
        )
        .with_client_factory(factory);
        computer.boot_up().await.unwrap();
        computer.start_mcp_client(&bid("s")).await.unwrap();

        // 显式开启 → 首轮检查触达活跃客户端（透传接线证明）。
        let inspected = ready.notified();
        computer.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("start_health_monitor 必须触达活跃客户端（#186 透传）");
        // 放行 gated health_check（不健康 → 重连路径，桩瞬时完成）；随后停止并验证幂等。
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;
        computer.stop_health_monitor().await;
        computer.stop_health_monitor().await;
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn render_errors_structured_when_no_default_no_resolver_referenced() {
        // D1 验收：引用到「已定义、无默认值、无 resolver/env」的 input → 结构化 InputResolution（非静默空串）。
        let mut inputs = HashMap::new();
        inputs.insert("s5_tok".to_string(), prompt_def("s5_tok", None, false));
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true);
        let err = computer
            .render_server_config(&stdio_with_arg("${input:s5_tok}"))
            .await
            .unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::Missing { id, .. }) => {
                assert_eq!(id, "s5_tok");
            }
            other => panic!("expected structured InputResolution::Missing, got {other:?}"),
        }
        assert_eq!(err.error_code(), 400);
    }

    #[tokio::test]
    async fn render_stamps_raw_derived_bundle_id_for_nameless_server() {
        // 协议 0.3.0 §connection-identity=raw（a2c-smcp-protocol#17）：无名 server 的 bundle_id 缺省生成 MUST 用
        // **未渲染**连接身份（`${input:*}` 占位字面）。render_server_config 须 stamp 从 raw 派生的 bundle_id，
        // **即便 input 已成功解析**。期望值 = 一致性向量「无名 + stdio env 含 ${input:*}」的 raw 值。
        let mut inputs = HashMap::new();
        inputs.insert("api_key".to_string(), prompt_def("api_key", None, false));
        let mut m = HashMap::new();
        m.insert(
            "api_key".to_string(),
            serde_json::Value::String("secret-xyz".to_string()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));

        // 无名 stdio（name=""），env 含 ${input:api_key} 占位——与协议向量同构。
        let mut env = HashMap::new();
        env.insert("API_KEY".to_string(), "${input:api_key}".to_string());
        let raw = MCPServerConfig::Stdio(StdioServerConfig::new(
            "",
            StdioServerParameters {
                command: "node".to_string(),
                args: vec!["server.js".to_string()],
                env,
                cwd: None,
            },
        ));

        let validated = computer.render_server_config(&raw).await.unwrap();
        // stamped bundle_id 来自 raw 占位字面（raw 决策），而非渲染后值。
        assert_eq!(
            validated.bundle_id().map(BundleId::as_str),
            Some("bundle_68ae00fea9122c01"),
            "无名 server 应 stamp raw 派生 bundle_id（占位字面），非渲染后值"
        );
        // 佐证渲染确实替换了占位（证明 raw≠rendered，测试有区分力）。
        match &validated {
            MCPServerConfig::Stdio(vc) => assert_eq!(
                vc.server_parameters.env.get("API_KEY").map(String::as_str),
                Some("secret-xyz")
            ),
            _ => panic!("expected stdio"),
        }
    }

    #[tokio::test]
    async fn render_resolves_no_default_input_via_injected_resolver() {
        // D1：无默认值 input 经 client input_resolver 取值（SDK 不落盘明文）。
        let mut inputs = HashMap::new();
        inputs.insert("s5_url".to_string(), prompt_def("s5_url", None, false));
        let mut m = HashMap::new();
        m.insert(
            "s5_url".to_string(),
            serde_json::Value::String("https://injected".to_string()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let rendered = computer
            .render_server_config(&stdio_with_arg("${input:s5_url}"))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "https://injected");
    }

    #[tokio::test]
    async fn client_resolver_value_overrides_sdk_cache() {
        let mut inputs = HashMap::new();
        inputs.insert("region".to_string(), region_pick_def());
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(HashMap::from([(
                "region".to_string(),
                serde_json::json!("eu"),
            )]))));
        computer
            .set_input_value("region", serde_json::json!("cn"))
            .await
            .unwrap();

        let rendered = computer
            .render_server_config(&stdio_with_arg("${input:region}"))
            .await
            .unwrap();

        assert_eq!(rendered_arg0(rendered), "eu");
    }

    #[tokio::test]
    async fn client_resolver_none_falls_back_to_sdk_cache() {
        let mut inputs = HashMap::new();
        inputs.insert("region".to_string(), region_pick_def());
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(RecordingInputResolver {
                values: HashMap::new(),
                seen: Arc::clone(&seen),
            }));
        computer
            .set_input_value("region", serde_json::json!("eu"))
            .await
            .unwrap();

        let rendered = computer
            .render_server_config(&stdio_with_arg("${input:region}"))
            .await
            .unwrap();

        assert_eq!(rendered_arg0(rendered), "eu");
        assert_eq!(seen.lock().unwrap().as_slice(), &[region_pick_def()]);
    }

    #[tokio::test]
    async fn client_resolver_receives_complete_existing_input_definitions() {
        let prompt = MCPServerInput::PromptString(PromptStringInput {
            id: "account".to_string(),
            description: "Account name".to_string(),
            default: Some("alice".to_string()),
            password: Some(false),
        });
        let pick = region_pick_def();
        let inputs = HashMap::from([
            ("account".to_string(), prompt.clone()),
            ("region".to_string(), pick.clone()),
        ]);
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(RecordingInputResolver {
                values: HashMap::from([
                    ("account".to_string(), serde_json::json!("confirmed")),
                    ("region".to_string(), serde_json::json!("eu")),
                ]),
                seen: Arc::clone(&seen),
            }));
        let mut raw = stdio_with_arg("${input:account}");
        let MCPServerConfig::Stdio(config) = &mut raw else {
            unreachable!();
        };
        config
            .server_parameters
            .args
            .push("${input:region}".to_string());

        computer.render_server_config(&raw).await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen.contains(&prompt));
        assert!(seen.contains(&pick));
    }

    #[tokio::test]
    async fn render_resolves_secret_via_injected_secret_resolver() {
        // D1：password:true input 经 client secret_resolver 取值（SDK 不落盘 secret 明文）。
        let mut inputs = HashMap::new();
        inputs.insert("s5_key".to_string(), prompt_def("s5_key", None, true));
        let mut m = HashMap::new();
        m.insert("s5_key".to_string(), "sk-injected".to_string());
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_secret_resolver(Arc::new(MapSecretResolver(m)));
        computer
            .set_input_value("s5_key", serde_json::json!("cached-secret"))
            .await
            .unwrap();
        let rendered = computer
            .render_server_config(&stdio_with_arg("${input:s5_key}"))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "sk-injected");
    }

    #[tokio::test]
    async fn render_tolerates_unreferenced_unresolvable_input() {
        // 容忍：全局池里有个无法解析的 input，但本 server 不引用它 → 渲染照常成功（不误伤）。
        let mut inputs = HashMap::new();
        inputs.insert(
            "s5_orphan".to_string(),
            prompt_def("s5_orphan", None, false),
        );
        inputs.insert(
            "s5_used".to_string(),
            prompt_def("s5_used", Some("U"), false),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true);
        // 仅引用 s5_used（有默认值）；s5_orphan 无法解析但未被引用。
        let rendered = computer
            .render_server_config(&stdio_with_arg("${input:s5_used}"))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "U");
    }

    /// 恒硬失败的 input resolver / always-failing test double。
    struct FailingInputResolver;
    #[async_trait]
    impl crate::inputs::runtime_resolver::InputValueResolver for FailingInputResolver {
        async fn resolve_input(
            &self,
            def: &MCPServerInput,
        ) -> Result<Option<serde_json::Value>, InputResolutionError> {
            Err(InputResolutionError::resolver_failed(def.id(), "boom"))
        }
    }

    #[tokio::test]
    async fn render_propagates_resolver_hard_failure() {
        // resolver 侧硬失败（Err）→ 引用取用时 propagate（区别于「未提供」的 Ok(None) 回退）。
        let mut inputs = HashMap::new();
        inputs.insert(
            "s5_fail".to_string(),
            prompt_def("s5_fail", Some("default"), false),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(FailingInputResolver));
        computer
            .set_input_value("s5_fail", serde_json::json!("cached"))
            .await
            .unwrap();
        let err = computer
            .render_server_config(&stdio_with_arg("${input:s5_fail}"))
            .await
            .unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::ResolverFailed { id, .. }) => {
                assert_eq!(id, "s5_fail");
            }
            other => panic!("expected ResolverFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn render_secret_input_not_resolved_by_input_resolver() {
        // 安全隔离：仅注入 input_resolver（含同 id 值），input 为 password:true → secret 绝不走 input_resolver，
        // 落到结构化 Missing{kind:Secret}（而非泄漏 input_resolver 里的值）。
        let mut inputs = HashMap::new();
        inputs.insert(
            "s5_sec_iso".to_string(),
            prompt_def("s5_sec_iso", None, true),
        );
        let mut m = HashMap::new();
        m.insert(
            "s5_sec_iso".to_string(),
            serde_json::Value::String("LEAKED".to_string()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let err = computer
            .render_server_config(&stdio_with_arg("${input:s5_sec_iso}"))
            .await
            .unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::Missing { id, kind, .. }) => {
                assert_eq!(id, "s5_sec_iso");
                assert_eq!(*kind, InputKind::Secret);
            }
            other => panic!("expected Missing(Secret), got {other:?}"),
        }
        assert!(
            !format!("{err}").contains("LEAKED"),
            "input_resolver 值绝不得泄漏到 secret 解析"
        );
    }

    /// #140：注册期 env 名坍缩 fail-fast——`a-b` 与 `a_b` 经 ENV_SEGMENT 归一到同一 `A2C_SMCP_a_b`
    /// ⇒ boot 硬错（否则静默串味、后写的赢，含密钥）。检查在 boot_up 首步、早于任何 FS 副作用。
    #[tokio::test]
    async fn boot_fails_on_env_name_collision_140() {
        let mut inputs = HashMap::new();
        inputs.insert("a-b".to_string(), prompt_def("a-b", None, false));
        inputs.insert("a_b".to_string(), prompt_def("a_b", None, false));
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs),
            None,
            false,
            false,
        );
        let res = computer.boot_up().await;
        let err = res.expect_err("两 input id 坍缩同一 env 名 MUST boot fail-fast");
        let msg = format!("{err}");
        assert!(
            msg.contains("A2C_SMCP_a_b") && msg.to_lowercase().contains("collide"),
            "错误须指明坍缩到同一 env 名：{msg}"
        );
    }

    // ── #187：boot 保留 raw config，结构化 InputResolution 延迟到实际 start ──────────

    /// 构造单个引用 `${input:<id>}` 的 stdio server 的 mcp_servers 映射（boot_up 读 self.mcp_servers 渲染）。
    fn one_server_referencing(arg: &str) -> HashMap<String, MCPServerConfig> {
        HashMap::from([("s".to_string(), stdio_with_arg(arg))])
    }

    #[tokio::test]
    async fn actual_start_propagates_missing_value_input() {
        let mut inputs = HashMap::new();
        inputs.insert("b144_val".to_string(), prompt_def("b144_val", None, false));
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs),
            Some(one_server_referencing("${input:b144_val}")),
            false,
            false,
        );
        computer.boot_up().await.unwrap();
        let err = computer.start_mcp_client(&bid("s")).await.unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::Missing { id, kind, .. }) => {
                assert_eq!(id, "b144_val");
                assert_eq!(*kind, InputKind::Value);
            }
            other => panic!("expected InputResolution::Missing, got {other:?}"),
        }
        assert_eq!(err.error_code(), 400);
    }

    #[tokio::test]
    async fn actual_start_propagates_missing_secret_input() {
        let mut inputs = HashMap::new();
        inputs.insert("b144_sec".to_string(), prompt_def("b144_sec", None, true));
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs),
            Some(one_server_referencing("${input:b144_sec}")),
            false,
            false,
        );
        computer.boot_up().await.unwrap();
        let err = computer.start_mcp_client(&bid("s")).await.unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::Missing {
                id,
                kind,
                env_hint,
            }) => {
                assert_eq!(id, "b144_sec");
                assert_eq!(*kind, InputKind::Secret);
                // env_hint 为补录变量名（非 secret 明文）。
                assert_eq!(env_hint, &env_var_name("b144_sec"));
            }
            other => panic!("expected Missing(Secret), got {other:?}"),
        }
        // 错误文案不得含任何疑似明文（此处 secret 本就缺失，确保无泄漏路径）。
        assert!(!format!("{err}").contains("password"));
        assert_eq!(err.error_code(), 400);
    }

    #[tokio::test]
    async fn actual_start_propagates_resolver_hard_failure() {
        let mut inputs = HashMap::new();
        inputs.insert(
            "b144_fail".to_string(),
            prompt_def("b144_fail", None, false),
        );
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs),
            Some(one_server_referencing("${input:b144_fail}")),
            false,
            false,
        )
        .with_input_resolver(Arc::new(FailingInputResolver));
        computer.boot_up().await.unwrap();
        let err = computer.start_mcp_client(&bid("s")).await.unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::ResolverFailed { id, reason }) => {
                assert_eq!(id, "b144_fail");
                assert!(reason.contains("boom"), "reason 须透传：{reason}");
            }
            other => panic!("expected ResolverFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn boot_up_does_not_resolve_inputs_before_actual_start() {
        let mut inputs = HashMap::new();
        inputs.insert(
            "b144_state".to_string(),
            prompt_def("b144_state", None, false),
        );
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs),
            Some(one_server_referencing("${input:b144_state}")),
            false,
            false,
        );
        computer.boot_up().await.unwrap();
        let snap = computer.status().await;
        assert_eq!(
            snap.lifecycle,
            LifecycleState::Started,
            "loading raw declarations must not resolve inputs"
        );
        assert!(snap.last_error.is_none());
    }

    #[tokio::test]
    async fn boot_up_rejects_programmatically_constructed_invalid_pick_string() {
        let invalid = MCPServerInput::PickString(PickStringInput {
            id: "region".to_string(),
            description: "Region".to_string(),
            options: vec![],
            default: None,
        });
        let computer = Computer::new(
            "invalid-pick",
            SilentSession::new("t"),
            Some(HashMap::from([("region".to_string(), invalid)])),
            None,
            false,
            false,
        );
        assert!(matches!(
            computer.boot_up().await,
            Err(ComputerError::InvalidConfiguration(reason))
                if reason.contains("at least one item")
        ));
    }

    #[tokio::test]
    async fn actual_start_retry_succeeds_after_resolver_provides_value() {
        let id = "b144_retry";
        let var = env_var_name(id); // A2C_SMCP_b144_retry（#140 保留大小写）
        std::env::remove_var(&var); // 确保首轮缺失
        let mut inputs = HashMap::new();
        inputs.insert(id.to_string(), prompt_def(id, None, false));
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs),
            Some(one_server_referencing(&format!("${{input:{id}}}"))),
            false,
            false,
        )
        .with_skill_home(tmp.path().join("skills"))
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_config_dir(tmp.path().join("config"))
        .with_client_factory(Arc::new(|_, _| {
            Arc::new(crate::mcp_clients::manager::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        }));

        computer.boot_up().await.unwrap();
        // 首轮实际 start：值缺失 → 结构化失败，raw declaration 和 manager 均可安全重试。
        assert!(
            computer.start_mcp_client(&bid("s")).await.is_err(),
            "首轮 start 须因 missing input 失败"
        );
        assert_eq!(computer.status().await.lifecycle, LifecycleState::Started);

        // 提供值（env 回退路径）→ 同一 Computer 的 actual start 重试成功。
        std::env::set_var(&var, "provided");
        let second = computer.start_mcp_client(&bid("s")).await;
        std::env::remove_var(&var);
        second.expect("重试 start 须在值可得后成功（无残留状态阻塞）");
        computer.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn boot_up_tolerates_undefined_placeholder() {
        // #144：未定义占位符（不在 inputs 池）≠ 已定义但解析失败。前者保留字面、不上抛（VS Code parity），
        // 仅后者（InputResolution）上抛。本测试守护「不连坐误伤」：无 input 定义时 boot 不应失败。
        let tmp = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None, // 无 inputs 定义 → b144_undef 为未定义占位符
            Some(one_server_referencing("${input:b144_undef}")),
            false,
            false,
        )
        .with_skill_home(tmp.path().join("skills"))
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_config_dir(tmp.path().join("config"));
        computer
            .boot_up()
            .await
            .expect("undefined placeholder MUST NOT fail boot（字面保留）");
    }

    #[tokio::test]
    async fn render_resolves_input_via_env_fallback() {
        // env `A2C_SMCP_<ENV_SEGMENT(id)>` 回退（= 豁免无损迁移后用户重新提供值的迁移路径）。用唯一 id 避免跨测污染。
        let id = "s5_env_hit_uid";
        let var = env_var_name(id); // A2C_SMCP_s5_env_hit_uid（#140：保留大小写）
        std::env::set_var(&var, "from-env-fallback");
        let mut inputs = HashMap::new();
        inputs.insert(id.to_string(), prompt_def(id, None, false));
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true);
        let rendered = computer
            .render_server_config(&stdio_with_arg(&format!("${{input:{id}}}")))
            .await;
        std::env::remove_var(&var);
        assert_eq!(rendered_arg0(rendered.unwrap()), "from-env-fallback");
    }

    #[tokio::test]
    async fn render_resolves_command_input_via_session() {
        // Command input：经 session subprocess 执行、渲染其输出（resolve_one_input 的 Command 分支）。
        let mut inputs = HashMap::new();
        inputs.insert(
            "s5_cmd".to_string(),
            MCPServerInput::Command(CommandInput {
                id: "s5_cmd".to_string(),
                description: String::new(),
                command: "echo cmd-out".to_string(),
                args: None,
            }),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true);
        let rendered = computer
            .render_server_config(&stdio_with_arg("${input:s5_cmd}"))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "cmd-out");
    }

    // ── §5.11（a2c-smcp-protocol v0.3.1）plugin input scoped→global 解析序 ──────────────────
    /// 测试用 PluginScope 构造 / build a PluginScope for tests.
    fn pscope(plugin: &str, marketplace: &str) -> PluginScope {
        PluginScope {
            plugin: plugin.to_string(),
            marketplace: marketplace.to_string(),
        }
    }

    #[tokio::test]
    async fn s511_scoped_input_wins_over_global_when_both_present() {
        // §5.11 ①：scoped 与 global 同存且同 kind → scoped 胜。
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            prompt_def("figma@acme/token", None, false),
        );
        inputs.insert("token".to_string(), prompt_def("token", None, false));
        let mut m = HashMap::new();
        m.insert(
            "figma@acme/token".to_string(),
            serde_json::Value::String("scoped-val".into()),
        );
        m.insert(
            "token".to_string(),
            serde_json::Value::String("global-val".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let scope = pscope("figma", "acme");
        let rendered = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:token}"), Some(&scope))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "scoped-val");
    }

    #[tokio::test]
    async fn s511_falls_back_to_global_when_scoped_def_absent() {
        // §5.11 ②：scoped def 不在池 → 回退全局（同 kind）。
        let mut inputs = HashMap::new();
        inputs.insert("token".to_string(), prompt_def("token", None, false));
        let mut m = HashMap::new();
        m.insert(
            "token".to_string(),
            serde_json::Value::String("global-val".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let scope = pscope("figma", "acme");
        let rendered = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:token}"), Some(&scope))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "global-val");
    }

    #[tokio::test]
    async fn s511_does_not_fall_back_across_kinds() {
        // §5.11 ③：scoped secret 缺失 MUST NOT 回退 global value → Missing(scoped, Secret)。
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            prompt_def("figma@acme/token", None, true), // secret
        );
        inputs.insert("token".to_string(), prompt_def("token", None, false)); // value
        let mut vals = HashMap::new();
        vals.insert(
            "token".to_string(),
            serde_json::Value::String("global-val".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(vals)));
        let scope = pscope("figma", "acme");
        let err = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:token}"), Some(&scope))
            .await
            .unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::Missing { id, kind, .. }) => {
                assert_eq!(id, "figma@acme/token");
                assert_eq!(*kind, InputKind::Secret);
            }
            other => panic!("expected scoped Secret Missing (not global value), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn s511_explicit_scoped_reference_hits_directly_no_global_fallback() {
        // §5.11 ④：显式 `${input:<P>@<M>/<id>}` 直接命中 scoped，不回退全局（即便 global 也在池中）。
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            prompt_def("figma@acme/token", None, false),
        );
        inputs.insert("token".to_string(), prompt_def("token", None, false));
        let mut m = HashMap::new();
        m.insert(
            "figma@acme/token".to_string(),
            serde_json::Value::String("scoped-val".into()),
        );
        m.insert(
            "token".to_string(),
            serde_json::Value::String("global-val".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let scope = pscope("figma", "acme");
        let rendered = computer
            .render_server_config_with_scope(
                &stdio_with_arg("${input:figma@acme/token}"),
                Some(&scope),
            )
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "scoped-val");
    }

    #[tokio::test]
    async fn s511_plugin_input_isolated_across_plugins_same_bare_id() {
        // acceptance「两个 Plugin 同名 input 完全隔离」：scope=a 取 a；scope=b 取 b；a 缺失不串 b。
        let mut inputs = HashMap::new();
        inputs.insert(
            "a@mp/token".to_string(),
            prompt_def("a@mp/token", None, false),
        );
        inputs.insert(
            "b@mp/token".to_string(),
            prompt_def("b@mp/token", None, false),
        );
        let mut m = HashMap::new();
        m.insert(
            "a@mp/token".to_string(),
            serde_json::Value::String("val-a".into()),
        );
        m.insert(
            "b@mp/token".to_string(),
            serde_json::Value::String("val-b".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));

        let ra = computer
            .render_server_config_with_scope(
                &stdio_with_arg("${input:token}"),
                Some(&pscope("a", "mp")),
            )
            .await
            .unwrap();
        assert_eq!(rendered_arg0(ra), "val-a");

        let rb = computer
            .render_server_config_with_scope(
                &stdio_with_arg("${input:token}"),
                Some(&pscope("b", "mp")),
            )
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rb), "val-b");

        // a 缺失（resolver 无 a 值、池里也无 bare token）→ Missing(a@mp/token)，**不**串 b 的值。
        let mut m_only_b = HashMap::new();
        m_only_b.insert(
            "b@mp/token".to_string(),
            serde_json::Value::String("val-b".into()),
        );
        let mut inputs2 = HashMap::new();
        inputs2.insert(
            "a@mp/token".to_string(),
            prompt_def("a@mp/token", None, false),
        );
        inputs2.insert(
            "b@mp/token".to_string(),
            prompt_def("b@mp/token", None, false),
        );
        let computer2 = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs2),
            None,
            true,
            true,
        )
        .with_input_resolver(Arc::new(MapInputResolver(m_only_b)));
        let err = computer2
            .render_server_config_with_scope(
                &stdio_with_arg("${input:token}"),
                Some(&pscope("a", "mp")),
            )
            .await
            .unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::Missing { id, .. }) => {
                assert_eq!(id, "a@mp/token"); // 不泄漏 b；id 是 a 的 scoped
            }
            other => panic!("expected a's scoped Missing, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn s511_user_server_bare_ref_resolves_global_only_regression() {
        // §5.11 用户 server（scope=None）：裸引用仅全局，行为不变（回归）。
        let mut inputs = HashMap::new();
        inputs.insert("token".to_string(), prompt_def("token", None, false));
        let mut m = HashMap::new();
        m.insert(
            "token".to_string(),
            serde_json::Value::String("global-val".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let rendered = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:token}"), None)
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "global-val");
    }

    #[tokio::test]
    async fn s511_scoped_secret_wins_and_falls_back_same_kind() {
        // acceptance #9 value/secret 覆盖：scoped secret 胜（①-secret）+ scoped 缺失回退全局 secret（②-secret，同 kind）。
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/key".to_string(),
            prompt_def("figma@acme/key", None, true),
        );
        inputs.insert("key".to_string(), prompt_def("key", None, true));
        let mut sec = HashMap::new();
        sec.insert("figma@acme/key".to_string(), "scoped-sec".to_string());
        sec.insert("key".to_string(), "global-sec".to_string());
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_secret_resolver(Arc::new(MapSecretResolver(sec)));
        let scope = pscope("figma", "acme");
        let rendered = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:key}"), Some(&scope))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "scoped-sec"); // scoped secret 胜

        // scoped 缺失 → 回退全局 secret（同 kind）
        let mut inputs2 = HashMap::new();
        inputs2.insert("key".to_string(), prompt_def("key", None, true));
        let mut sec2 = HashMap::new();
        sec2.insert("key".to_string(), "global-sec".to_string());
        let computer2 = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(inputs2),
            None,
            true,
            true,
        )
        .with_secret_resolver(Arc::new(MapSecretResolver(sec2)));
        let rendered2 = computer2
            .render_server_config_with_scope(&stdio_with_arg("${input:key}"), Some(&scope))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered2), "global-sec");
    }

    /// 仅对 scoped id 硬失败、对全局 id 返回值的 resolver（钉死「scoped ResolverFailed 不触发 global 回退」）。
    struct ScopedOnlyFailingResolver {
        scoped_id: String,
        global_val: String,
    }
    #[async_trait]
    impl crate::inputs::runtime_resolver::InputValueResolver for ScopedOnlyFailingResolver {
        async fn resolve_input(
            &self,
            def: &MCPServerInput,
        ) -> Result<Option<serde_json::Value>, InputResolutionError> {
            if def.id() == self.scoped_id {
                Err(InputResolutionError::resolver_failed(
                    def.id(),
                    "scoped-boom",
                ))
            } else if def.id() == "token" {
                Ok(Some(serde_json::Value::String(self.global_val.clone())))
            } else {
                Ok(None)
            }
        }
    }

    #[tokio::test]
    async fn s511_falls_back_to_global_when_scoped_def_present_but_unresolved() {
        // §5.11 ② 核心：scoped def **存在**但解析 Missing（resolver 无值、无 env、无默认）→ 回退同 kind global。
        // （区别于 s511_falls_back_to_global_when_scoped_def_absent，后者 scoped def 不在池。）
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            prompt_def("figma@acme/token", None, false),
        );
        inputs.insert("token".to_string(), prompt_def("token", None, false));
        // resolver 只给 global 值；scoped 无值 → Missing → 回退 global。
        let mut m = HashMap::new();
        m.insert(
            "token".to_string(),
            serde_json::Value::String("global-val".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let scope = pscope("figma", "acme");
        let rendered = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:token}"), Some(&scope))
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "global-val");
    }

    #[tokio::test]
    async fn s511_does_not_fall_back_across_kinds_reverse() {
        // §5.11 ③ 反向：scoped value 缺失 MUST NOT 回退 global secret → Missing(scoped, Value)。
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            prompt_def("figma@acme/token", None, false), // value
        );
        inputs.insert("token".to_string(), prompt_def("token", None, true)); // secret
                                                                             // scoped value 无 input_resolver 值 → Missing；global secret 有 secret_resolver 值但跨 kind 不回退。
        let mut sec = HashMap::new();
        sec.insert("token".to_string(), "secret-val".to_string());
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_secret_resolver(Arc::new(MapSecretResolver(sec)));
        let scope = pscope("figma", "acme");
        let err = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:token}"), Some(&scope))
            .await
            .unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::Missing { id, kind, .. }) => {
                assert_eq!(id, "figma@acme/token");
                assert_eq!(*kind, InputKind::Value);
            }
            other => panic!("expected scoped Value Missing (not global secret), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn s511_scoped_resolver_failed_does_not_fall_back_to_global() {
        // §5.11 不变量：scoped def 的 resolver **硬失败**（ResolverFailed）→ 原样上抛（scoped id），**不**回退 global。
        // 若算法误把 fall-through 从 Missing 放宽为 Err(_)，会回退命中 global 值 → 本测试变红。
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            prompt_def("figma@acme/token", None, false),
        );
        inputs.insert("token".to_string(), prompt_def("token", None, false));
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(ScopedOnlyFailingResolver {
                scoped_id: "figma@acme/token".to_string(),
                global_val: "global-val".to_string(),
            }));
        let scope = pscope("figma", "acme");
        let err = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:token}"), Some(&scope))
            .await
            .unwrap_err();
        match &err {
            ComputerError::InputResolution(InputResolutionError::ResolverFailed { id, reason }) => {
                assert_eq!(id, "figma@acme/token");
                assert!(reason.contains("scoped-boom"));
            }
            other => panic!("expected scoped ResolverFailed (not global fallback), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn s511_explicit_scoped_ref_with_no_scope_user_server() {
        // §5.11：显式完整 scoped 引用（含 `/`）即便 scope=None（用户 server）也走精确命中分支。
        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            prompt_def("figma@acme/token", None, false),
        );
        let mut m = HashMap::new();
        m.insert(
            "figma@acme/token".to_string(),
            serde_json::Value::String("scoped-val".into()),
        );
        let computer = Computer::new("c", SilentSession::new("t"), Some(inputs), None, true, true)
            .with_input_resolver(Arc::new(MapInputResolver(m)));
        let rendered = computer
            .render_server_config_with_scope(&stdio_with_arg("${input:figma@acme/token}"), None)
            .await
            .unwrap();
        assert_eq!(rendered_arg0(rendered), "scoped-val");
    }

    #[test]
    fn test_parse_headers_string_normal() {
        let result = parse_headers_string("x-tenant-id:abc123,x-custom:value");
        assert_eq!(result.len(), 2);
        assert_eq!(result["x-tenant-id"], "abc123");
        assert_eq!(result["x-custom"], "value");
    }

    #[test]
    fn test_parse_headers_string_with_spaces() {
        let result = parse_headers_string(" x-tenant-id : abc123 , x-custom : value ");
        assert_eq!(result.len(), 2);
        assert_eq!(result["x-tenant-id"], "abc123");
        assert_eq!(result["x-custom"], "value");
    }

    #[test]
    fn test_parse_headers_string_empty() {
        let result = parse_headers_string("");
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_headers_string_missing_value() {
        let result = parse_headers_string("key-only,x-valid:ok");
        assert_eq!(result.len(), 1);
        assert_eq!(result["x-valid"], "ok");
    }

    #[test]
    fn test_parse_headers_string_value_with_colon() {
        let result = parse_headers_string("Authorization:Bearer:token123");
        assert_eq!(result.len(), 1);
        assert_eq!(result["Authorization"], "Bearer:token123");
    }

    // ── #68 收尾：envFile 合并 / get_resources / restage 编排 ────────────────────

    #[test]
    fn test_apply_env_file_stdio_merge_explicit_wins() {
        let tmp = tempfile::TempDir::new().unwrap();
        let env_path = tmp.path().join(".env");
        std::fs::write(&env_path, "FROM_FILE=file_val\nSHARED=file_shared\n").unwrap();

        let rendered = serde_json::json!({
            "type": "stdio",
            "name": "srv",
            "envFile": env_path.to_str().unwrap(),
            "server_parameters": {
                "command": "echo",
                "args": [],
                "env": { "SHARED": "explicit_shared", "EXPLICIT": "explicit_val" }
            }
        });
        let out = apply_env_file(rendered);
        let env = &out["server_parameters"]["env"];
        assert_eq!(env["FROM_FILE"], "file_val"); // envFile-only 键并入
        assert_eq!(env["EXPLICIT"], "explicit_val"); // 显式-only 键保留
        assert_eq!(env["SHARED"], "explicit_shared"); // 同名：显式胜
    }

    #[test]
    fn test_apply_env_file_non_stdio_ignored() {
        let rendered = serde_json::json!({
            "type": "sse",
            "name": "srv",
            "envFile": "/nonexistent/.env",
            "server_parameters": { "url": "http://x", "headers": {} }
        });
        // sse 无 env/command → envFile 忽略，原样返回（未注入 env）。
        let out = apply_env_file(rendered.clone());
        assert_eq!(out, rendered);
        assert!(out["server_parameters"].get("env").is_none());
    }

    #[test]
    fn test_apply_env_file_missing_and_empty_file() {
        // 无 envFile → 原样。
        let no_ef = serde_json::json!({
            "type": "stdio", "name": "s",
            "server_parameters": { "command": "echo", "env": { "A": "1" } }
        });
        assert_eq!(apply_env_file(no_ef.clone()), no_ef);

        // envFile 指向「仅注释」文件 → file_env 空 → env 不变。
        let tmp = tempfile::TempDir::new().unwrap();
        let empty = tmp.path().join("empty.env");
        std::fs::write(&empty, "# only a comment\n\n").unwrap();
        let with_empty = serde_json::json!({
            "type": "stdio", "name": "s",
            "envFile": empty.to_str().unwrap(),
            "server_parameters": { "command": "echo", "env": { "A": "1" } }
        });
        let out = apply_env_file(with_empty);
        assert_eq!(out["server_parameters"]["env"]["A"], "1");
    }

    #[tokio::test]
    async fn test_get_resources_no_manager_invalid_state() {
        // 未 boot（mcp_manager 为 None）→ InvalidState。
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        let err = computer.get_resources("srv", None).await.unwrap_err();
        assert!(matches!(err, ComputerError::InvalidState(_)));
    }

    /// #161：Computer 门面 `list_windows_with_diagnostics` 转发 manager 结构化枚举结果
    /// （部分成功语义 + 逐 server 诊断完整穿透）；未 boot（manager 为 None）→ InvalidState。
    #[tokio::test]
    async fn computer_list_windows_with_diagnostics_forwards_161() {
        use crate::mcp_clients::manager::test_support::{
            bid, inject_config, inject_window_enum, stdio_cfg_with_bundle, WindowEnumClient,
            WindowListOutcome,
        };
        use crate::mcp_clients::model::{
            make_resource, WindowEnumerationErrorCategory, WindowEnumerationStatus,
        };

        // 未 boot → InvalidState（对齐 get_resources 先例）。
        let bare = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        let err = bare.list_windows_with_diagnostics(None).await.unwrap_err();
        assert!(matches!(err, ComputerError::InvalidState(_)));

        // 注入 manager + 2 server（1 成功带窗、1 能力缺失）→ PartialSuccess 经门面完整穿透。
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        let manager = MCPServerManager::new();
        for (id, outcome) in [
            (
                "id_ok",
                WindowListOutcome::Ok(vec![make_resource(
                    "window://ok.example.com/w",
                    "w",
                    None,
                    None,
                )]),
            ),
            ("id_cap", WindowListOutcome::CapabilityMissing),
        ] {
            inject_config(
                &manager,
                &bid(id),
                stdio_cfg_with_bundle(&format!("srv-{id}"), Some(id)),
            )
            .await;
            inject_window_enum(
                &manager,
                &bid(id),
                WindowEnumClient {
                    outcome,
                    detail_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                },
            )
            .await;
        }
        *computer.mcp_manager.write().await = Some(manager);

        let report = computer
            .list_windows_with_diagnostics(None)
            .await
            .expect("boot 后枚举须成功");
        assert_eq!(report.status(), WindowEnumerationStatus::PartialSuccess);
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].0.as_str(), "id_ok");
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].bundle_id.as_str(), "id_cap");
        assert_eq!(
            report.failures[0].category,
            WindowEnumerationErrorCategory::MissingResourcesCapability
        );
    }

    /// #127 扫漏（根因）：`Computer` 的运行期投影 `mcp_servers` 按 **bundle_id** 键，非 display 名。
    ///
    /// 两个 display 名相同、`bundle_id` 不同的合法共存 server（协议：`name` 允许碰撞）：旧的 name-keyed
    /// 投影会**折叠**（后写覆盖先写）→ `list_mcp_servers` 少一条；且 `get_server_status`（Vec，两行都在）
    /// 与 `materialized_server_bundle_ids`（name-keyed map，折叠）**按名 join** → CLI `status` 给两行打
    /// 同一个 bundle_id，用户照 `server rm <bundle_id>` 提示操作会**删错 server**，另一个从 CLI 无从寻址。
    #[tokio::test]
    async fn runtime_projection_keys_by_bundle_id_127() {
        use crate::mcp_clients::manager::test_support::stdio_cfg_with_bundle;

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        *computer.mcp_manager.write().await = Some(MCPServerManager::new());
        computer
            .mount_server(stdio_cfg_with_bundle("same-display-name", Some("id-a")))
            .await
            .unwrap();
        computer
            .mount_server(stdio_cfg_with_bundle("same-display-name", Some("id-b")))
            .await
            .unwrap();

        assert_eq!(
            computer.list_mcp_servers().await.len(),
            2,
            "两个同名不同 bundle_id 的 server 均须在投影中（旧实现折叠成 1 条）"
        );

        let mut ids: Vec<BundleId> = computer
            .list_mcp_servers()
            .await
            .iter()
            .map(crate::mcp_clients::bundle_id::resolve_bundle_id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec![bid("id-a"), bid("id-b")], "两条身份须各自可辨");

        // status 每行自带身份键 —— CLI 无需再按 name join（那个 join 正是误删的根源）。
        let mut status = computer.get_server_status().await;
        status.sort_by(|a, b| a.0.cmp(&b.0));
        let status_ids: Vec<&str> = status.iter().map(|(bid, ..)| bid.as_str()).collect();
        assert_eq!(
            status_ids,
            vec!["id-a", "id-b"],
            "status 两行须各自带可寻址的 bundle_id（旧实现两行同一个 id → server rm 删错人）"
        );
        for (_, name, ..) in &status {
            assert_eq!(name, "same-display-name", "展示名保留（display 非身份）");
        }
    }

    /// #127 隔离审查 🔴：`Computer::new` 的 `mcp_servers` 入参键**不被采信**，投影键由 config 自身派生。
    ///
    /// 外部 embedder 一贯从 name-keyed 的 `mcp.json`（协议 §9.1）播种。若原样搬入 bundle_id-keyed 投影，
    /// 键 ≠ 真身份时（此处 display 名 `my.api` → 真 bundle_id `my_api`）会全面污染下游：inventory 出线
    /// **错的** `bundle_id` → 用户拿它 `remove_server` 永不命中、删不掉；归属 join 亦 miss → plugin-owned
    /// 被误标 `user`。`BundleId = String` 是类型别名 ⇒ 编译期零信号，只能靠本测试守。
    #[tokio::test]
    async fn new_rekeys_seeded_projection_by_bundle_id_127() {
        use crate::mcp_clients::manager::test_support::stdio_cfg_with_bundle;

        // 调用方按旧契约用 display 名作键；`my.api` 的真身份是 `my_api`（缺省生成规范化 `.`→`_`）。
        let mut seeded = HashMap::new();
        seeded.insert("my.api".to_string(), stdio_cfg_with_bundle("my.api", None));
        // 另一条显式 bundle_id ≠ 其 display 名。
        seeded.insert(
            "display-name".to_string(),
            stdio_cfg_with_bundle("display-name", Some("explicit-id")),
        );

        let computer = Computer::new(
            "c",
            SilentSession::new("s"),
            None,
            Some(seeded),
            false,
            false,
        );

        let inv = computer.list_mcp_servers_with_metadata().await;
        let mut ids: Vec<&str> = inv.iter().map(|e| e.bundle_id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            vec!["explicit-id", "my_api"],
            "投影键须由 config 派生（`my.api`→`my_api`），而非采信调用方给的 display 名键"
        );
        // 出线的 bundle_id 必须真能用于寻址（`remove_server` 按 bundle_id 比对 resolve_bundle_id）。
        for e in &inv {
            assert!(
                computer.list_mcp_servers().await.iter().any(|c| {
                    crate::mcp_clients::bundle_id::resolve_bundle_id(c).as_str()
                        == e.bundle_id.as_str()
                }),
                "inventory 出线的 bundle_id {} 须可寻址到实际 config",
                e.bundle_id
            );
        }
    }

    /// #127 隔离审查 🟡1：**boot 前** `unmount_server` 仍须真正停摘（manager 未建 → 回退按投影解析身份）。
    ///
    /// 与 `mount_server` 的 boot 前可挂载对称。若此路径静默 no-op，`boot_up` 会照样把已被显式停摘的
    /// server 拉起来。
    #[tokio::test]
    async fn unmount_server_works_before_boot_127() {
        use crate::mcp_clients::manager::test_support::stdio_cfg_with_bundle;

        let cfg = stdio_cfg_with_bundle("my.api", None);
        // display 名含 `.` ⇒ 不是合法 bundle_id 字面量；身份键须由同一份 config 派生（#141）。
        let cfg_bundle_id = crate::mcp_clients::bundle_id::resolve_bundle_id(&cfg);
        let mut seeded = HashMap::new();
        seeded.insert("my.api".to_string(), cfg);
        let computer = Computer::new(
            "c",
            SilentSession::new("s"),
            None,
            Some(seeded),
            false,
            false,
        );
        // 前置：manager 尚未建（未 boot / 未挂载）。
        assert!(!computer.is_mcp_manager_initialized().await);
        assert_eq!(computer.list_mcp_servers().await.len(), 1);

        // 按 bundle_id 停摘（#122 plugin-hook 契约的公开面；#141 由 display 名改身份键）→ 投影须真的少一条。
        computer.unmount_server(&cfg_bundle_id).await.unwrap();
        assert!(
            computer.list_mcp_servers().await.is_empty(),
            "boot 前 unmount_server 须真正停摘（否则 boot_up 会把它重新拉起）"
        );

        // 未注册的名字 → 幂等 no-op，不 panic、不报错。
        computer
            .unmount_server(&BundleId::try_from("never-declared".to_string()).unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_restage_mcp_skills_no_home_empty() {
        // 未 boot（skill_home None / 无 manager）→ 空列表，不 panic。
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        assert!(computer.restage_mcp_skills(None).await.is_empty());
    }

    #[tokio::test]
    async fn test_get_resources_delegates_to_manager() {
        use crate::mcp_clients::manager::test_support::{inject, MockSkillClient};
        use crate::mcp_clients::model::make_resource;

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false);
        let mgr = MCPServerManager::new();
        inject(
            &mgr,
            &bid("srv"),
            MockSkillClient {
                pages: vec![vec![make_resource("res://a", "a", None, None)]],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            },
        )
        .await;
        *computer.mcp_manager.write().await = Some(mgr);

        // 成功委托：单页透传 manager.list_resources，cursor 出（末页 None）。
        let (page, next) = computer.get_resources("srv", None).await.unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].uri, "res://a");
        assert!(next.is_none());

        // 未注册 server → McpServerNotFound（4014）。
        let err = computer.get_resources("missing", None).await.unwrap_err();
        assert_eq!(err.error_code(), 4014);
    }

    #[tokio::test]
    async fn test_restage_mcp_skills_happy_registers_mounted() {
        use crate::mcp_clients::manager::test_support::{
            inject, skill_resource_mounted, MockSkillClient,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        // 真实挂载源：含 SKILL.md frontmatter.name=real-name（包根名应被校正）。
        let mount = tmp.path().join("mount");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::write(
            mount.join("SKILL.md"),
            "---\nname: real-name\ndescription: mounted skill\n---\nbody",
        )
        .unwrap();

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"));
        // boot 解析 skill_home（此时 manager 仍 None → boot 内 restage 为空，符合预期）。
        computer.boot_up().await.unwrap();

        // boot 后注入带 mounted skill:// 的 manager，再全量重物化。
        let mgr = MCPServerManager::new();
        inject(
            &mgr,
            &bid("tfrobot-tools"),
            MockSkillClient {
                pages: vec![vec![skill_resource_mounted(
                    "skill://tfrobot-tools/raw-leaf",
                    Some("mounted"),
                    mount.to_str().unwrap(),
                )]],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            },
        )
        .await;
        *computer.mcp_manager.write().await = Some(mgr);

        // happy path：物化 + 注册 mcp 源（name = mcp:<server>:<frontmatter.name>）。
        let registered = computer.restage_mcp_skills(None).await;
        assert_eq!(registered, vec!["mcp:tfrobot-tools:real-name".to_string()]);

        // get_skills 反映新注册的 mcp 源 skill。
        let skills = computer.get_skills().await;
        assert!(skills
            .iter()
            .any(|s| s.name == "mcp:tfrobot-tools:real-name"));

        // 单 server 重物化（server_name=Some）：不做孤儿对账，仍返回该名。
        let again = computer.restage_mcp_skills(Some("tfrobot-tools")).await;
        assert_eq!(again, vec!["mcp:tfrobot-tools:real-name".to_string()]);
    }

    /// #308：连接状态内部 channel 的真实消费链路（manager 生产者 → Computer 消费者 → 孤儿/恢复）。
    #[tokio::test]
    async fn connection_channel_consumer_orphans_and_recovers() {
        use crate::mcp_clients::manager::test_support::{
            inject, inject_config, skill_resource_mounted, stdio_cfg_with_bundle, MockSkillClient,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let mount = tmp.path().join("mount");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::write(
            mount.join("SKILL.md"),
            "---\nname: real-name\ndescription: mounted skill\n---\nbody",
        )
        .unwrap();
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"));
        computer.boot_up().await.unwrap();
        let manager = computer
            .mcp_manager
            .read()
            .await
            .clone()
            .expect("boot manager");
        let bundle_id = BundleId::try_from("srv").unwrap();
        inject_config(
            &manager,
            &bundle_id,
            stdio_cfg_with_bundle("srv", Some("srv")),
        )
        .await;
        inject(
            &manager,
            &bundle_id,
            MockSkillClient {
                pages: vec![vec![skill_resource_mounted(
                    "skill://srv/leaf",
                    Some("mounted"),
                    mount.to_str().unwrap(),
                )]],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            },
        )
        .await;
        computer.restage_mcp_skills(None).await;
        let name = "mcp:srv:real-name";
        assert!(computer.get_skills().await.iter().any(|s| s.name == name));

        // manager 生产者 → boot 消费者（内部 connection channel）→ 孤儿。
        manager.notify_connection_state(&bundle_id, false).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !computer.get_skills().await.iter().any(|s| s.name == name) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("connection=false 未通过消费者完成孤儿标记");

        // 重连事件 → 消费者派发 scoped 刷新 → 恢复。
        manager.notify_connection_state(&bundle_id, true).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if computer.get_skills().await.iter().any(|s| s.name == name) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("connection=true 未通过消费者恢复技能");
        computer.shutdown().await.unwrap();
    }

    /// #127 验收：mcp SKILL 的 `name` / `source` / 磁盘落点的 `<server>` 段 = **`bundle_id` 原样**。
    ///
    /// 三个 server 覆盖协议 skill.md §1.6 的关键分支，且前两者**故意共用 display 名**（协议：`name`
    /// 允许碰撞、永不做键）：显式 `bundle_id=acme-editor` / 显式 `bundle_id=id-b` / CJK display 名
    /// （缺省生成走 `bundle_<16hex>` hash fallback）。三者暴露的 SKILL frontmatter `name` **全为
    /// `real-name`**——故合成 name 是否碰撞**完全取决于 `<server>` 段取值**，这正是本测试要锁的。
    ///
    /// 旧实现取规范化 display 名：前两者撞出同一个 `mcp:same-display-name:real-name`，后到者被
    /// `seen_this_run` 丢弃 → 一个**合法 SKILL 对 Agent 隐身**；CJK 名则退化成 `mcp:___:real-name`。
    #[tokio::test]
    async fn restage_mcp_skills_uses_bundle_id_segment_127() {
        use crate::mcp_clients::bundle_id::derive_bundle_id;
        use crate::mcp_clients::manager::test_support::{
            inject, inject_config, skill_resource_mounted, stdio_cfg_with_bundle, MockSkillClient,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let mount = tmp.path().join("mount");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::write(
            mount.join("SKILL.md"),
            "---\nname: real-name\ndescription: mounted skill\n---\nbody",
        )
        .unwrap();

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"));
        computer.boot_up().await.unwrap();

        // CJK display 名 → normalize_name 结果为空 → 缺省生成走 sha256 fallback。
        let cjk_cfg = stdio_cfg_with_bundle("服务器", None);
        let cjk_bundle = derive_bundle_id(&cjk_cfg);
        assert!(
            cjk_bundle.as_str().starts_with("bundle_"),
            "CJK display 名应触发 hash fallback，实得 {cjk_bundle}"
        );

        let mgr = MCPServerManager::new();
        for (bundle_id, cfg) in [
            (
                bid("acme-editor"),
                stdio_cfg_with_bundle("same-display-name", Some("acme-editor")),
            ),
            (
                bid("id-b"),
                stdio_cfg_with_bundle("same-display-name", Some("id-b")),
            ),
            (cjk_bundle.clone(), cjk_cfg),
        ] {
            inject_config(&mgr, &bundle_id, cfg).await;
            inject(
                &mgr,
                &bundle_id,
                MockSkillClient {
                    pages: vec![vec![skill_resource_mounted(
                        &format!("skill://h.example.com/{bundle_id}"),
                        Some("mounted"),
                        mount.to_str().unwrap(),
                    )]],
                    fail: false,
                    cap_fail: false,
                    read_text: String::new(),
                },
            )
            .await;
        }
        *computer.mcp_manager.write().await = Some(mgr);

        let mut registered = computer.restage_mcp_skills(None).await;
        registered.sort();
        assert_eq!(
            registered,
            vec![
                "mcp:acme-editor:real-name".to_string(),
                format!("mcp:{cjk_bundle}:real-name"),
                "mcp:id-b:real-name".to_string(),
            ],
            "三个 server 的 SKILL 均须可见：`<server>` 段取 bundle_id 后构造上不碰撞"
        );

        // source 与磁盘落点同取 bundle_id：两个同名 server 的 staged 目录不再互相覆盖。
        let skills = computer.get_skills().await;
        for bundle_id in ["acme-editor", "id-b", cjk_bundle.as_str()] {
            let name = format!("mcp:{bundle_id}:real-name");
            let r = skills
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} 应对 Agent 可见"));
            assert_eq!(r.source, format!("mcp:{bundle_id}"));
            assert!(
                r.path.ends_with(&format!("mcp/{bundle_id}/real-name")),
                "磁盘落点应按 bundle_id 分组，实得 {}",
                r.path
            );
        }

        // 定向重挂按 bundle_id 寻址；display 名不再是寻址键。
        assert_eq!(
            computer.restage_mcp_skills(Some("acme-editor")).await,
            vec!["mcp:acme-editor:real-name".to_string()]
        );
        assert!(
            computer
                .restage_mcp_skills(Some("same-display-name"))
                .await
                .is_empty(),
            "display 名非寻址键，不应命中任何 server"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_no_abba_deadlock_governance_vs_reactor_skill_restage() {
        // #106 回归守卫：反应器 skill 重挂（`mcp_manager.read` → `skill_registry.write`）与 governance
        // `add_or_update_server`（`skill_registry.write` → `mcp_manager` 锁）曾构成 ABBA 死锁。修复把
        // `add_or_update_server` 惰性初始化改为「先 read 探测、仅 None 才 write」，post-boot 只取
        // `mcp_manager.read`，与反应器读锁相容。守卫：多轮并发下两侧均须在超时内完成（未修复则死锁 → 超时 panic）。
        use crate::mcp_clients::manager::test_support::{
            inject, skill_resource_mounted, MockSkillClient,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let mount = tmp.path().join("mount");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::write(
            mount.join("SKILL.md"),
            "---\nname: real-name\ndescription: d\n---\nbody",
        )
        .unwrap();

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(tmp.path().join("home"))
            .with_blob_cache_root(tmp.path().join("blob"));
        computer.boot_up().await.unwrap();

        let mgr = MCPServerManager::new();
        inject(
            &mgr,
            &bid("tfrobot-tools"),
            MockSkillClient {
                pages: vec![vec![skill_resource_mounted(
                    "skill://tfrobot-tools/leaf",
                    Some("mounted"),
                    mount.to_str().unwrap(),
                )]],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            },
        )
        .await;
        *computer.mcp_manager.write().await = Some(mgr);

        let computer = Arc::new(computer);
        let cfg = MCPServerConfig::Stdio(crate::mcp_clients::model::StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "gov".to_string(),
            bundle_id: None,
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: crate::mcp_clients::model::StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });

        for _ in 0..25 {
            let ca = Arc::clone(&computer);
            let cfg_a = cfg.clone();
            let a = tokio::spawn(async move {
                // governance 侧：持 `skill_registry` 写锁跨对 `mcp_manager` 的访问。#113 S6：治理重挂现经
                // **运行期物化** `mount_server`（hooks.register_server 的落点；不落盘），与真实 governance 路径一致。
                let reg = ca.skill_registry_arc();
                let g = reg.write().await;
                tokio::task::yield_now().await; // 给 B 抢 mcp_manager.read 的窗口，最大化命中旧 ABBA
                let _ = ca.mount_server(cfg_a).await;
                drop(g);
            });
            let cb = Arc::clone(&computer);
            let b = tokio::spawn(async move {
                // reactor 侧：`mcp_manager.read` → `skill_registry.write`（经 on_skills_changed(None)）。
                cb.handle_mcp_notification(McpServerNotification {
                    server: bid("tfrobot-tools"),
                    kind: McpChangeKind::ResourceListChanged,
                })
                .await;
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let _ = a.await;
                let _ = b.await;
            })
            .await
            .expect("ABBA 死锁：governance 与 reactor skill 重挂未在 5s 内完成");
        }
    }

    // ── #178：锁跨无界 await——挂起 MCP 调用不得冻结 Computer 生命周期 ──────────────────────

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_shutdown_completes_with_hanging_inflight_execute_tool() {
        // #178 Defect 2 回归守卫：在途 `execute_tool_cancellable` 持 `mcp_manager` 读锁跨无界
        // `call_tool_cancellable` await（假 client 永不返回）时，`shutdown` 的写锁（`take` 后
        // `close().await`）不得被永久阻塞。修复前：写锁排队等待读锁 → 2s 超时 panic。
        use crate::mcp_clients::manager::test_support::CancelBehavior;

        let computer = Arc::new(computer_with_cancel_mock(CancelBehavior::BlockForever).await);

        let exec = computer.clone();
        let _inflight = tokio::spawn(async move {
            exec.execute_tool_cancellable("rid-hang", "t", serde_json::json!({}), None)
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), computer.shutdown())
            .await
            .expect("shutdown 被挂起的在途调用阻塞（锁跨无界 await，#178）")
            .expect("shutdown 应成功完成");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_unmount_server_completes_with_writer_queued_behind_hanging_call() {
        // #178 回归守卫：挂起在途调用 + 排队中的 shutdown 写锁（持 `mcp_lifecycle_gate` 写锁等待
        // `mcp_manager` 写锁）不得阻塞其它 server 的 `unmount_server`。修复前：unmount 等 gate 读锁
        // → 被 shutdown 卡住的写锁连带阻塞 → 2s 超时 panic。
        use crate::mcp_clients::manager::test_support::CancelBehavior;
        use std::time::Duration;

        let computer = Arc::new(computer_with_cancel_mock(CancelBehavior::BlockForever).await);

        let exec = computer.clone();
        let _inflight = tokio::spawn(async move {
            exec.execute_tool_cancellable("rid-hang", "t", serde_json::json!({}), None)
                .await
        });
        let sd = computer.clone();
        let _shutdown = tokio::spawn(async move { sd.shutdown().await });
        // 给 shutdown 一个进入 gate 排队的窗口（红灯路径下 unmount 必被卡死，绿灯路径下必成功）。
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 判据是「2s 内完成」而非内层结果：绿灯 = 不被排队写锁死锁卡住（#178）。
        let _ = tokio::time::timeout(Duration::from_secs(2), computer.unmount_server(&bid("srv")))
            .await
            .expect("unmount_server 被排队写锁阻塞（锁跨无界 await，#178）");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_two_concurrent_execute_tools_on_different_bundles_both_proceed() {
        // #178 并发性守卫：bundle A 挂起在途时，bundle B 的正常调用必须仍能完成——读锁不跨 await
        // 时两个读者天然并行。同时防过度修正：若把 `mcp_manager` 的 RwLock 误换为互斥锁，
        // 两路调用被串行化 → fast 被 hang 阻塞 → 本测试红灯。
        use crate::mcp_clients::manager::test_support::CancelBehavior;
        use std::time::Duration;

        let computer =
            Arc::new(computer_with_hanging_and_fast_mock(CancelBehavior::CompleteOk).await);

        let exec1 = computer.clone();
        // detached：挂起任务设计为永不返回，绝不 await（否则测试自身卡死）。
        let _hang = tokio::spawn(async move {
            exec1
                .execute_tool_cancellable("rid-hang", "hang-tool", serde_json::json!({}), None)
                .await
        });
        let exec2 = computer.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            exec2.execute_tool_cancellable("rid-fast", "fast-tool", serde_json::json!({}), None),
        )
        .await;

        result
            .expect("fast 调用被 hang 在途调用阻塞（读锁跨 await 串行化，#178）")
            .expect("fast 调用应成功完成");
    }

    /// #178：注入一个挂起 client（"hang"）+ 一个正常 client（"fast"）的 Computer。
    async fn computer_with_hanging_and_fast_mock(
        fast_behavior: crate::mcp_clients::manager::test_support::CancelBehavior,
    ) -> Computer<SilentSession> {
        use crate::mcp_clients::manager::test_support::{inject_callable, inject_hanging};
        use crate::mcp_clients::manager::MCPServerManager;

        let computer = Computer::new(
            "test_computer",
            SilentSession::new("t"),
            None,
            None,
            true,
            true,
        );
        let manager = MCPServerManager::new();
        inject_hanging(&manager, "hang", "hang-tool").await;
        inject_callable(&manager, "fast", "fast-tool", fast_behavior).await;
        *computer.mcp_manager.write().await = Some(manager);
        computer
    }

    // ── INT-02 #70：取消最后一公里（acancel_tool 幂等 / 守卫退场 / 结果级 meta 标记）──────────

    #[tokio::test]
    async fn test_acancel_tool_unknown_req_id_is_idempotent_false() {
        // 未知 / 无在途的 req_id → 幂等 no-op 回 false（对齐 Python acancel_tool；已完成同样落空）。
        let session = SilentSession::new("test");
        let computer = Computer::new("test_computer", session, None, None, true, true);
        assert!(!computer.acancel_tool("never-registered").await);
    }

    #[test]
    fn test_inflight_cancel_guard_deregisters_on_drop() {
        // 「外层断连/teardown」语义：execute_tool_cancellable 的 future 被 drop 时守卫注销注册表，
        // 不残留在途条目（故后续 acancel_tool 落空回 false，绝不被误判为取消态结果）。
        let registry: Arc<StdMutex<HashMap<String, CancellationToken>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        registry
            .lock()
            .unwrap()
            .insert("rid".to_string(), CancellationToken::new());
        {
            let _guard = InflightCancelGuard {
                registry: Arc::clone(&registry),
                req_id: "rid".to_string(),
            };
            assert!(registry.lock().unwrap().contains_key("rid"));
        } // 守卫在此 drop（含外层 future 被取消 drop 的场景）
        assert!(
            !registry.lock().unwrap().contains_key("rid"),
            "守卫 drop 后注册表条目应被注销"
        );
    }

    #[test]
    fn test_mark_result_cancelled_writes_protocol_meta() {
        // 取消态结果级 meta：a2c_cancelled=true + a2c_cancel_reason（协议 0.2.2 MUST/SHOULD）。
        // 本测试断言的是 **rmcp 层**直接序列化形态：rmcp CallToolResult.meta 为 `#[serde(rename="_meta")]`
        // （无条件），故此处必为 `_meta`。协议规范的 wire `meta` 由 ack 边界 `promote_result_meta_to_meta`
        // 重映射产生（#92），其出线断言见 socketio_client.rs `test_promote_result_meta_*`。
        let mut r = CallToolResult::error(vec![Content::text("x")]);
        mark_result_cancelled(&mut r, smcp::tool_meta::A2C_DEFAULT_CANCEL_REASON);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["_meta"]["a2c_cancelled"], true);
        assert_eq!(v["_meta"]["a2c_cancel_reason"], "agent_requested");
        assert!(
            v["_meta"].get("a2c_timeout").is_none(),
            "取消 ≠ 超时：不应同时写 a2c_timeout"
        );
    }

    #[test]
    fn test_mark_result_timeout_writes_protocol_meta() {
        // 超时态结果级 meta：a2c_timeout=true（SHOULD），且不写取消标记。
        // 同上：此为 rmcp 层 `_meta`；wire `meta` 由 promote_result_meta_to_meta 重映射（#92）。
        let mut r = CallToolResult::error(vec![Content::text("x")]);
        mark_result_timeout(&mut r);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["_meta"]["a2c_timeout"], true);
        assert!(
            v["_meta"].get("a2c_cancelled").is_none(),
            "超时 ≠ 取消：不应同时写 a2c_cancelled"
        );
    }

    // ── INT-02 #70：execute_tool_cancellable / acancel_tool 端到端（注入 mock manager）──────
    // 用 manager test_support 的可取消假 client + tool_mapping 把这条编排路径拉成单测（不必等 #72 e2e）。

    /// 建一个注入了可取消假 client（server="srv", tool="t"）的 Computer / build a Computer with a
    /// cancellable fake MCP client wired in。
    async fn computer_with_cancel_mock(
        behavior: crate::mcp_clients::manager::test_support::CancelBehavior,
    ) -> Computer<SilentSession> {
        let computer = Computer::new(
            "test_computer",
            SilentSession::new("t"),
            None,
            None,
            true,
            true,
        );
        let manager = MCPServerManager::new();
        crate::mcp_clients::manager::test_support::inject_callable(&manager, "srv", "t", behavior)
            .await;
        *computer.mcp_manager.write().await = Some(manager);
        computer
    }

    // ── v0.5.0 protocol#65：path_access_policy / resolve_read_path / pull_path_blob ──────

    #[tokio::test]
    async fn test_computer_resolve_read_path_and_pull() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let share = tmp.path().join("share");
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&share).unwrap();
        std::fs::create_dir_all(xdg.join("a2c")).unwrap();
        let file = share.join("hello.txt");
        std::fs::write(&file, b"hello path").unwrap();
        std::fs::write(
            xdg.join("a2c").join("settings.json"),
            serde_json::json!({"readRoots": [share.to_string_lossy()]}).to_string(),
        )
        .unwrap();

        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(&proj)
            .with_config_env(env)
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"));

        assert_eq!(computer.read_roots().await.len(), 1);
        let resolved = computer
            .resolve_read_path(file.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(resolved.total_size, 10);
        assert_eq!(resolved.mime_type, "text/plain");

        let payload = match crate::blob::decode_blob_handle(&resolved.blob_handle).unwrap() {
            crate::blob::DecodedHandle::Path(payload) => payload,
            other => panic!("unexpected kind {}", other.kind()),
        };
        let pulled = computer.pull_path_blob(&payload).await.unwrap();
        assert_eq!(pulled.sha256, resolved.sha256);
        assert_eq!(pulled.slice(0, 5).unwrap(), b"hello".to_vec());

        // `resolve_blob` 路由 Path 句柄 → 拉取期复核 + 同一套切片接口（get_blob handler 的入口）。
        let routed = computer.resolve_blob(&resolved.blob_handle).await.unwrap();
        assert_eq!(routed.sha256, resolved.sha256);
        assert_eq!(routed.slice(0, 5).unwrap(), b"hello".to_vec());

        // 经 ComputerHandlerOps（client:resolve_path handler 的接线面）再走一次。
        let via_ops = ComputerHandlerOps::resolve_read_path(&computer, file.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(via_ops.canonical_path, resolved.canonical_path);

        // 授权根之外 → 4020 forbidden（不泄露存在性）。
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, b"nope").unwrap();
        let error = computer
            .resolve_read_path(outside.to_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.reason, ResolveReason::Forbidden);

        // 删除后经 get_blob 入口 → 4018 gone（拉取期复核）。
        std::fs::remove_file(&file).unwrap();
        let error = computer
            .resolve_blob(&resolved.blob_handle)
            .await
            .unwrap_err();
        assert_eq!(error.reason(), "gone");
    }

    #[tokio::test]
    async fn test_computer_resolve_read_path_without_read_roots_is_forbidden() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(xdg.join("a2c")).unwrap();
        // 未配置 readRoots（默认空 = 不可读）。
        let file = tmp.path().join("visible.txt");
        std::fs::write(&file, b"x").unwrap();

        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(&proj)
            .with_config_env(env)
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"));

        assert!(computer.read_roots().await.is_empty());
        let error = computer
            .resolve_read_path(file.to_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.reason, ResolveReason::Forbidden);
    }

    /// settings `landingRoot` / `with_landing_root` 都必须把 `.part` 接入固定拒绝集。
    #[tokio::test]
    async fn test_computer_landing_part_forbidden_from_settings_and_override() {
        use std::fs;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let share = tmp.path().join("share");
        let landing = tmp.path().join("landing");
        let override_landing = tmp.path().join("override-landing");
        let proj = tmp.path().join("proj");
        for dir in [&home, &share, &landing, &override_landing] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(xdg.join("a2c")).unwrap();
        let part = landing.join("upload.part");
        fs::write(&part, b"partial").unwrap();
        let override_part = override_landing.join("upload.part");
        fs::write(&override_part, b"partial").unwrap();
        fs::write(
            xdg.join("a2c").join("settings.json"),
            serde_json::json!({
                "readRoots": [tmp.path().to_string_lossy()],
                "landingRoot": landing.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_STATE_HOME".to_string(),
            tmp.path().join("state").to_string_lossy().into_owned(),
        );

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(&proj)
            .with_config_env(env.clone())
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"));
        let error = computer
            .resolve_read_path(part.to_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.reason, ResolveReason::Forbidden);
        assert_eq!(error.stage, "protected_set");

        // `with_landing_root` 覆盖优先于 settings：`.part` 规则对准实际写入根。
        let computer_override =
            Computer::new("c", SilentSession::new("s"), None, None, false, false)
                .with_config_dir(&proj)
                .with_config_env(env)
                .with_skill_home(&home)
                .with_blob_cache_root(tmp.path().join("blob"))
                .with_landing_root(&override_landing);
        let error = computer_override
            .resolve_read_path(override_part.to_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.reason, ResolveReason::Forbidden);
        assert_eq!(error.stage, "protected_set");
    }

    /// #248：`--settings`（flag 层）必须驱动**运行期** `readRoots` / `landingRoot`——flag root 可读、
    /// project scope 仍拒、`landing_root` 取 flag 值；缺省 `None` 保持 flag-blind（既有行为）。
    #[tokio::test]
    async fn test_computer_flag_settings_drives_runtime_roots_and_landing() {
        use std::fs;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let share = tmp.path().join("share");
        let landing = tmp.path().join("landing");
        let proj = tmp.path().join("proj");
        for dir in [&home, &share, &landing] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(xdg.join("a2c")).unwrap();
        fs::create_dir_all(proj.join(".tfrobot")).unwrap();
        // project scope：协议 MUST 不生效（即使 flag 层同时存在）。
        let evil = tmp.path().join("evil");
        fs::create_dir_all(&evil).unwrap();
        fs::write(
            proj.join(".tfrobot").join("settings.json"),
            serde_json::json!({"readRoots": [evil.to_string_lossy()]}).to_string(),
        )
        .unwrap();
        let visible = share.join("hello.txt");
        fs::write(&visible, b"flag root").unwrap();
        let flag = tmp.path().join("flag-settings.json");
        fs::write(
            &flag,
            serde_json::json!({
                "readRoots": [share.to_string_lossy()],
                "landingRoot": landing.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_STATE_HOME".to_string(),
            tmp.path().join("state").to_string_lossy().into_owned(),
        );

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(&proj)
            .with_config_env(env.clone())
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_flag_settings_path(&flag);

        assert!(
            !computer.read_roots().await.is_empty(),
            "flag readRoots 须生效"
        );
        let resolved = computer
            .resolve_read_path(visible.to_str().unwrap())
            .await
            .expect("flag 层 readRoots 内的文件应可读");
        assert_eq!(resolved.total_size, 9);
        assert_eq!(
            computer.landing_root().await.as_deref(),
            Some(landing.as_path()),
            "flag 层 landingRoot 须生效"
        );
        // project scope 仍 MUST 被拒绝（flag 呈现场合不改变该门控）。
        let error = computer
            .resolve_read_path(evil.join("x.txt").to_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.reason, ResolveReason::Forbidden);

        // 缺省（None）保持既有 flag-blind 行为：不传路径时 flag 声明不可见。
        let blind = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_dir(&proj)
            .with_config_env(env)
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"));
        assert!(blind.read_roots().await.is_empty());
        assert!(blind.landing_root().await.is_none());
    }

    /// #248：flag settings 文件本身必须进入固定拒绝集（与 python `_build_protected_paths` 对齐）——
    /// 即使它位于某条 readRoot 内，也不得经 `resolve_path` / `get_blob` 读出（内容含 readRoots /
    /// landingRoot / 治理声明）。
    #[tokio::test]
    async fn test_computer_flag_settings_file_is_protected() {
        use std::fs;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let share = tmp.path().join("share");
        for dir in [&home, &share] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(xdg.join("a2c")).unwrap();
        // flag 文件放在 readRoot 目录内：路径前缀围栏会放行，只有拒绝集能挡。
        let flag = share.join("flag-settings.json");
        fs::write(
            &flag,
            serde_json::json!({"readRoots": [share.to_string_lossy()]}).to_string(),
        )
        .unwrap();

        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_STATE_HOME".to_string(),
            tmp.path().join("state").to_string_lossy().into_owned(),
        );
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_env(env)
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_flag_settings_path(&flag);

        let error = computer
            .resolve_read_path(flag.to_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.reason, ResolveReason::Forbidden);
        assert_eq!(error.stage, "protected_set");
    }

    /// #248：flag 层 `landingRoot` 必须驱动 `.part` 保护（`.part` 规则对准实际写入根）。
    #[tokio::test]
    async fn test_computer_flag_landing_root_drives_part_protection() {
        use std::fs;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let share = tmp.path().join("share");
        let landing = share.join("landing");
        for dir in [&home, &share, &landing] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(xdg.join("a2c")).unwrap();
        let part = landing.join("upload.part");
        fs::write(&part, b"partial").unwrap();
        let ok = landing.join("done.txt");
        fs::write(&ok, b"done").unwrap();
        let flag = tmp.path().join("flag-settings.json");
        fs::write(
            &flag,
            serde_json::json!({
                "readRoots": [share.to_string_lossy()],
                "landingRoot": landing.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();

        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_STATE_HOME".to_string(),
            tmp.path().join("state").to_string_lossy().into_owned(),
        );
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_env(env)
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_flag_settings_path(&flag);

        // `.part` 在 landing 内 → 拒绝；同目录普通文件 → 放行（证明围栏不是整目录拒绝）。
        let error = computer
            .resolve_read_path(part.to_str().unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.reason, ResolveReason::Forbidden);
        assert_eq!(error.stage, "protected_set");
        computer
            .resolve_read_path(ok.to_str().unwrap())
            .await
            .expect("landing 内非 .part 文件应可读");
    }

    /// #248：公开 `Clone` 与 handler 克隆（`clone_for_handlers`）都必须保留 flag settings 路径——
    /// 否则 wire 路径（`ComputerHandlerOps`）退回 flag-blind：直连生效、handler 不生效。
    #[tokio::test]
    async fn test_computer_clone_and_handler_clone_preserve_flag_settings_path() {
        use std::fs;
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let share = tmp.path().join("share");
        for dir in [&home, &share] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(xdg.join("a2c")).unwrap();
        let visible = share.join("hello.txt");
        fs::write(&visible, b"hello").unwrap();
        let flag = tmp.path().join("flag-settings.json");
        fs::write(
            &flag,
            serde_json::json!({"readRoots": [share.to_string_lossy()]}).to_string(),
        )
        .unwrap();

        let mut env = EnvMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_STATE_HOME".to_string(),
            tmp.path().join("state").to_string_lossy().into_owned(),
        );
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_env(env)
            .with_skill_home(&home)
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_flag_settings_path(&flag);

        let cloned = computer.clone();
        assert_eq!(cloned.flag_settings_path, computer.flag_settings_path);
        cloned
            .resolve_read_path(visible.to_str().unwrap())
            .await
            .expect("公开 clone 须保留 flag settings 路径");

        // handler 克隆 = socketio-detached 的 `Arc<dyn ComputerHandlerOps>`，wire 路径实际持有者。
        let handler_clone = computer.clone_for_handlers();
        assert_eq!(
            handler_clone.flag_settings_path,
            computer.flag_settings_path
        );
        let via_ops =
            ComputerHandlerOps::resolve_read_path(&handler_clone, visible.to_str().unwrap())
                .await
                .expect("handler 克隆须保留 flag settings 路径（wire 不得 flag-blind）");
        assert_eq!(
            via_ops.canonical_path,
            computer
                .resolve_read_path(visible.to_str().unwrap())
                .await
                .unwrap()
                .canonical_path
        );
    }

    /// #248：构造期归一——相对路径锚定构造期 cwd，`~` 用注入 env 展开；存储值恒为绝对路径。
    #[test]
    fn test_with_flag_settings_path_absolutizes_at_construction() {
        let relative = PathBuf::from("flag-settings.json");
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_flag_settings_path(&relative);
        let stored = computer.flag_settings_path.expect("path stored");
        assert!(stored.is_absolute(), "相对路径须绝对化：{stored:?}");
        assert_eq!(stored, std::path::absolute(&relative).unwrap());

        let home = tempfile::TempDir::new().unwrap();
        let mut env = EnvMap::new();
        env.insert(
            "HOME".to_string(),
            home.path().to_string_lossy().into_owned(),
        );
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_config_env(env)
            .with_flag_settings_path("~/flag-settings.json");
        assert_eq!(
            computer.flag_settings_path,
            Some(home.path().join("flag-settings.json")),
            "`~` 前缀须用注入 env 的 HOME 展开"
        );
    }

    /// #248 复审 🔴：`~` 兜底三分支——无/空 HOME 与 `~user` 均 fail-closed（不退回相对串 /
    /// `<cwd>/~/...`），中段 `~` 的合法相对路径照常绝对化。
    #[test]
    fn normalize_flag_path_tilde_branches_fail_closed() {
        // 空路径 / 无 HOME / 空 HOME：不得退回相对串或 <cwd>/~/...
        assert!(normalize_flag_path_with(Path::new(""), None, None).is_err());
        assert!(normalize_flag_path_with(Path::new("~/flag.json"), None, None).is_err());
        assert!(normalize_flag_path_with(Path::new("~/flag.json"), Some(""), Some("  ")).is_err());
        // 注入 HOME 优先；注入 HOME 空白时退回进程 HOME。
        let tmp = tempfile::TempDir::new().unwrap();
        let injected = tmp.path().join("injected");
        let process = tmp.path().join("process");
        assert_eq!(
            normalize_flag_path_with(
                Path::new("~/flag.json"),
                injected.to_str(),
                process.to_str()
            )
            .unwrap(),
            injected.join("flag.json")
        );
        assert_eq!(
            normalize_flag_path_with(Path::new("~/flag.json"), Some("   "), process.to_str())
                .unwrap(),
            process.join("flag.json")
        );
        // Windows 写法 `~\flag.json`：同样按 `~` 展开（对齐 python expanduser）。
        assert_eq!(
            normalize_flag_path_with(
                Path::new("~\\flag.json"),
                injected.to_str(),
                process.to_str()
            )
            .unwrap(),
            injected.join("flag.json")
        );
        // `~user`：显式失败，不得静默锚到 <cwd>/~user。
        assert!(normalize_flag_path_with(
            Path::new("~alice/flag.json"),
            Some("/home/a"),
            Some("/home/a")
        )
        .is_err());
        // 中段 `~` 是普通字符：合法相对路径照常绝对化。
        let middle = normalize_flag_path_with(Path::new("conf/~/flag.json"), None, None)
            .expect("middle ~ must not be treated as tilde expansion");
        assert!(middle.is_absolute(), "{middle:?}");
        assert!(
            middle.ends_with(Path::new("conf/~/flag.json")),
            "{middle:?}"
        );
    }

    /// #248 复审：`HOME` 缺失/空白时退 `USERPROFILE`（Windows，对齐 python expanduser）。
    #[test]
    fn home_lookup_falls_back_to_userprofile_on_windows_only() {
        let mut env = EnvMap::new();
        env.insert("USERPROFILE".to_string(), r"C:\Users\alice".to_string());
        // POSIX 不读 USERPROFILE（对齐 python expanduser）；Windows 才兜底。
        assert_eq!(home_lookup_with(Some(&env), false), None);
        assert_eq!(
            home_lookup_with(Some(&env), true).as_deref(),
            Some(r"C:\Users\alice"),
            "Windows 下 HOME 缺失时须用 USERPROFILE"
        );
        env.insert("HOME".to_string(), "   ".to_string());
        assert_eq!(
            home_lookup_with(Some(&env), true).as_deref(),
            Some(r"C:\Users\alice"),
            "HOME 空白视同未设置"
        );
        env.insert("HOME".to_string(), "/home/alice".to_string());
        assert_eq!(
            home_lookup_with(Some(&env), true).as_deref(),
            Some(r"C:\Users\alice"),
            "Windows 下 USERPROFILE 优先（对齐 python ntpath）"
        );
        assert_eq!(
            home_lookup_with(Some(&env), false).as_deref(),
            Some("/home/alice"),
            "POSIX 只读 HOME"
        );
        env.remove("USERPROFILE");
        assert_eq!(
            home_lookup_with(Some(&env), false).as_deref(),
            Some("/home/alice")
        );
        // USERPROFILE 缺失、仅 HOME 存在：Windows 也回落到 HOME（不是直接 fail-closed）。
        assert_eq!(
            home_lookup_with(Some(&env), true).as_deref(),
            Some("/home/alice"),
            "Windows 下 USERPROFILE 缺失须回落 HOME"
        );
    }

    /// #248 复审 🔴/🟡：builder 对不可用输入 fail-closed（存储 `None`）并经公开访问器给出诊断；
    /// 中段 `~` 正常存储绝对路径且无诊断。
    #[test]
    fn with_flag_settings_path_fails_closed_and_reports_unusable_input() {
        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_flag_settings_path("~alice/flag.json");
        assert!(
            computer.flag_settings_path.is_none(),
            "`~user` 须 fail-closed"
        );
        assert!(
            computer
                .flag_settings_path_error()
                .is_some_and(|message| message.contains("~user")),
            "失败原因须经公开访问器可见：{:?}",
            computer.flag_settings_path_error()
        );

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_flag_settings_path("conf/~/flag.json");
        assert!(computer.flag_settings_path_error().is_none());
        let stored = computer
            .flag_settings_path
            .expect("middle ~ is a legal relative path");
        assert!(stored.is_absolute(), "{stored:?}");
    }

    #[tokio::test]
    async fn test_execute_tool_cancellable_timeout_marks_meta_and_history() {
        use crate::mcp_clients::manager::test_support::CancelBehavior;
        use std::time::Duration;
        // 假 client 睡 10s + 50ms timeout → manager 级超时 → 回填超时态结果（rmcp 层 _meta.a2c_timeout）+ 历史。
        let computer =
            computer_with_cancel_mock(CancelBehavior::Sleep(Duration::from_secs(10))).await;

        let result = computer
            .execute_tool_cancellable("rid-timeout", "t", serde_json::json!({}), Some(0.05))
            .await
            .expect("超时应回填结果而非上抛");

        // execute_tool_cancellable 返回 rmcp CallToolResult，直接序列化为 `_meta`（rename）。
        // 协议规范的 wire `meta` 由 ack 边界 promote_result_meta_to_meta 重映射（#92，出线断言见
        // socketio_client.rs `test_promote_result_meta_*`）。
        let v = serde_json::to_value(&result).unwrap();
        assert_eq!(
            v["_meta"]["a2c_timeout"], true,
            "rmcp 层超时态须写 _meta.a2c_timeout（wire `meta` 由 promote 重映射）"
        );
        assert_eq!(result.is_error, Some(true));

        let history = computer.get_tool_history().await.unwrap();
        let rec = history
            .iter()
            .find(|r| r.req_id == "rid-timeout")
            .expect("历史应落一条记录");
        assert!(!rec.success);
        assert_eq!(rec.error.as_deref(), Some("timeout"));
    }

    #[tokio::test]
    async fn test_execute_tool_cancellable_cancel_marks_meta_and_acancel_true() {
        use crate::mcp_clients::manager::test_support::CancelBehavior;
        use std::time::Duration;
        // 假 client 永不返回（在途阻塞）；另一上下文 acancel → 就地中断 → 回填取消态结果。
        // Arc<Computer> 两持有共享 inflight 注册表（与 socketio 接线 #72 同款：取消由独立上下文触发）。
        let computer = Arc::new(computer_with_cancel_mock(CancelBehavior::BlockForever).await);

        let exec = computer.clone();
        let handle = tokio::spawn(async move {
            exec.execute_tool_cancellable("rid-cancel", "t", serde_json::json!({}), None)
                .await
        });

        // bounded-poll：等 execute 注册令牌后 acancel 命中在途调用回 true（确定性，避免裸 sleep 竞速）。
        let mut cancelled = false;
        for _ in 0..200 {
            if computer.acancel_tool("rid-cancel").await {
                cancelled = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(cancelled, "acancel_tool 应对在途调用返回 true");

        let result = handle.await.expect("join").expect("取消应回填结果而非上抛");

        let v = serde_json::to_value(&result).unwrap();
        assert_eq!(
            v["_meta"]["a2c_cancelled"], true,
            "取消态须写 _meta.a2c_cancelled"
        );
        assert_eq!(v["_meta"]["a2c_cancel_reason"], "agent_requested");
        assert_eq!(result.is_error, Some(true));

        let history = computer.get_tool_history().await.unwrap();
        let rec = history
            .iter()
            .find(|r| r.req_id == "rid-cancel")
            .expect("历史应落一条记录");
        assert!(!rec.success);
        assert_eq!(rec.error.as_deref(), Some("cancelled"));

        // 已完成：注册表已注销，再次 acancel 落空回 false（幂等）。
        assert!(
            !computer.acancel_tool("rid-cancel").await,
            "已完成的 req_id 再次取消应回 false"
        );
    }

    // ─── #214：Computer 级 MCP 有限并发启动 ─────────────────────────────────────────

    /// 构造 n 个受控 server（唯一名 + 显式 bundle_id），返回 (servers map, bundle_ids)。
    fn n_controlled_servers(n: usize) -> (HashMap<String, MCPServerConfig>, Vec<BundleId>) {
        let mut map = HashMap::new();
        let mut ids = Vec::new();
        for i in 0..n {
            let name = format!("s{i}");
            let bid = BundleId::try_from(name.clone()).expect("test fixture bundle_id");
            let cfg = MCPServerConfig::Stdio(StdioServerConfig {
                env_file: None,
                connect_timeout_secs: None,
                name: name.clone(),
                bundle_id: Some(bid.clone()),
                disabled: false,
                forbidden_tools: vec![],
                tool_meta: std::collections::HashMap::new(),
                default_tool_meta: None,
                vrl: None,
                server_parameters: StdioServerParameters {
                    command: "echo".to_string(),
                    args: vec!["echo".to_string()],
                    env: std::collections::HashMap::new(),
                    cwd: None,
                },
            });
            map.insert(name, cfg);
            ids.push(bid);
        }
        (map, ids)
    }

    /// 等待 `connect()` 进入数达到 `n`（受控握手阻塞）；超时 panic。
    async fn wait_entered(
        ctl: &crate::mcp_clients::manager::test_support::ConnectControl,
        n: usize,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while ctl.entered.load(std::sync::atomic::Ordering::SeqCst) < n {
            if std::time::Instant::now() > deadline {
                panic!("timeout waiting for {n} controlled connects");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// #214 验收：并发度为 5 时前 5 个可并发，第 6 个**必须等待**；结果保输入序。
    #[tokio::test]
    async fn mcp_start_concurrency_caps_batch_five_of_six_and_preserves_order() {
        use crate::mcp_clients::manager::test_support::ConnectControl;
        let (servers, ids) = n_controlled_servers(6);
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_cfg, _| {
            Arc::new(
                crate::mcp_clients::manager::test_support::ControlledClient {
                    ctl: factory_ctl.clone(),
                },
            )
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_mcp_start_concurrency(5);
        computer.boot_up().await.unwrap();

        let comp = computer.clone();
        let batch_ids = ids.clone();
        let batch = tokio::spawn(async move { comp.start_mcp_clients_batch(&batch_ids).await });

        // 前 5 个进入 connect（受控握手阻塞）；第 6 个必须留在门控队列。
        wait_entered(&ctl, 5).await;
        // 给门控失效留一拍：「应达 5」而非「已达 6」。
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            ctl.entered.load(std::sync::atomic::Ordering::SeqCst),
            5,
            "第 6 个启动必须等待 Computer 级上限释放槽位"
        );
        assert_eq!(ctl.max_active.load(std::sync::atomic::Ordering::SeqCst), 5);
        assert_eq!(computer.mcp_start_gate.in_flight(), 5);

        ctl.release_pass(6);
        let outcomes = batch.await.unwrap();
        assert_eq!(outcomes.len(), 6);
        for (i, (out_id, outcome)) in outcomes.iter().enumerate() {
            assert_eq!(out_id, &ids[i], "批量结果须保持输入序");
            assert!(outcome.is_ok(), "server {out_id} 释放后应启动成功");
        }
        assert_eq!(
            computer.mcp_start_gate.in_flight(),
            0,
            "批次收敛后无残留在途"
        );
        computer.shutdown().await.unwrap();
    }

    /// #214 验收：**未配置**并发度 → 批量保持既有串行语义（同一时刻仅 1 个 connect）。
    #[tokio::test]
    async fn mcp_start_unconfigured_batch_stays_serial() {
        use crate::mcp_clients::manager::test_support::ConnectControl;
        let (servers, ids) = n_controlled_servers(6);
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_cfg, _| {
            Arc::new(
                crate::mcp_clients::manager::test_support::ControlledClient {
                    ctl: factory_ctl.clone(),
                },
            )
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"));
        computer.boot_up().await.unwrap();

        let comp = computer.clone();
        let batch_ids = ids.clone();
        let batch = tokio::spawn(async move { comp.start_mcp_clients_batch(&batch_ids).await });

        // 未配置 → 每次仅 1 个在飞：第 i 项放行后只允许第 i+1 项进入（串行逐步推进）。
        for i in 0..6 {
            wait_entered(&ctl, i + 1).await;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert_eq!(
                ctl.entered.load(std::sync::atomic::Ordering::SeqCst),
                i + 1,
                "未配置上限时批量必须逐项串行（第 {} 项在飞时不得并行进入后续项）",
                i + 1
            );
            assert_eq!(computer.mcp_start_gate.in_flight(), 1);
            ctl.release_pass(1);
        }
        let outcomes = batch.await.unwrap();
        assert_eq!(outcomes.len(), 6);
        assert!(outcomes.iter().all(|(_, o)| o.is_ok()));
        assert_eq!(
            ctl.max_active.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "串行语义下最大并行 connect 数恒为 1"
        );
        computer.shutdown().await.unwrap();
    }

    /// #214 验收：单项失败**不阻塞**其他项（部分失败健壮）；逐项结果按输入序。
    #[tokio::test]
    async fn batch_single_failure_does_not_block_others() {
        use crate::mcp_clients::manager::test_support::{ConnectControl, ConnectFailClient};
        let (servers, ids) = n_controlled_servers(3);
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(
            move |cfg, _| -> Arc<dyn crate::mcp_clients::model::MCPClientProtocol> {
                if cfg.name() == "s1" {
                    Arc::new(ConnectFailClient)
                } else {
                    Arc::new(
                        crate::mcp_clients::manager::test_support::ControlledClient {
                            ctl: factory_ctl.clone(),
                        },
                    )
                }
            },
        );
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_mcp_start_concurrency(3);
        computer.boot_up().await.unwrap();

        let comp = computer.clone();
        let batch_ids = ids.clone();
        let batch = tokio::spawn(async move { comp.start_mcp_clients_batch(&batch_ids).await });

        wait_entered(&ctl, 2).await; // s2/s3（s1 已连接失败提前退出）
        ctl.release_pass(2);
        let outcomes = batch.await.unwrap();
        assert_eq!(outcomes.len(), 3);
        // 输入序：s0/s1/s2——s1（下标 1）失败、其余成功。
        assert!(outcomes[0].1.is_ok(), "s0 不应被 s1 的失败阻塞");
        assert!(outcomes[1].1.is_err(), "s1 connect 失败应如实上报");
        assert!(outcomes[2].1.is_ok(), "s2 不应被 s1 的失败阻塞");

        // 聚合 API 语义：#214 起 start_all 全量收敛后返回（首个）错误——不再「首错即停」。
        // s0/s2 幂等已运行、s1 再败 → 返回 s1 的连接错误。
        let agg_err = computer.start_all_mcp_clients().await.unwrap_err();
        assert!(
            matches!(&agg_err, crate::errors::ComputerError::ConnectionError(_)),
            "start_all 应聚合返回首个失败（ConnectionError）：{agg_err:?}"
        );
        computer.shutdown().await.unwrap();
    }

    /// #214 验收 8：**输入取消**（render 阶段失败/取消）——取消项隔离、其余照常、许可无泄漏。
    #[tokio::test]
    async fn batch_input_cancel_isolates_item_and_releases_permits() {
        use crate::inputs::runtime_resolver::InputValueResolver;
        use crate::mcp_clients::manager::test_support::ConnectControl;

        struct CancelOnIdResolver {
            cancel_id: String,
        }
        #[async_trait]
        impl InputValueResolver for CancelOnIdResolver {
            async fn resolve_input(
                &self,
                def: &MCPServerInput,
            ) -> Result<
                Option<serde_json::Value>,
                crate::inputs::runtime_resolver::InputResolutionError,
            > {
                if def.id() == self.cancel_id {
                    return Err(
                        crate::inputs::runtime_resolver::InputResolutionError::resolver_failed(
                            def.id(),
                            "user cancelled",
                        ),
                    );
                }
                Ok(Some(serde_json::Value::String("resolved".to_string())))
            }
        }

        let (mut servers, ids) = n_controlled_servers(4);
        // 按 key 显式指定（HashMap 迭代序不可依赖、跨进程随机——误用迭代序会随机让「取消」落到
        // s1..s3 上，测试变 flaky）：仅 s0 引用「取消」input，s1..s3 引用「正常」input。
        match servers.get_mut("s0").unwrap() {
            MCPServerConfig::Stdio(c) => {
                c.server_parameters.args = vec!["${input:cancel-me}".into()];
            }
            _ => unreachable!(),
        }
        for name in ["s1", "s2", "s3"] {
            match servers.get_mut(name).unwrap() {
                MCPServerConfig::Stdio(c) => {
                    c.server_parameters.args = vec!["${input:region-ok}".into()];
                }
                _ => unreachable!(),
            }
        }
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_cfg, _| {
            Arc::new(
                crate::mcp_clients::manager::test_support::ControlledClient {
                    ctl: factory_ctl.clone(),
                },
            )
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([
                (
                    "cancel-me".to_string(),
                    prompt_def("cancel-me", Some("x"), false),
                ),
                (
                    "region-ok".to_string(),
                    prompt_def("region-ok", Some("y"), false),
                ),
            ])),
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_input_resolver(Arc::new(CancelOnIdResolver {
            cancel_id: "cancel-me".to_string(),
        }))
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_mcp_start_concurrency(4);
        computer.boot_up().await.unwrap();

        let comp = computer.clone();
        let batch_ids = ids.clone();
        let batch = tokio::spawn(async move { comp.start_mcp_clients_batch(&batch_ids).await });
        // s0 在 render 阶段即失败（不进入 connect）；s1..s3 进入受控 connect 等待。
        wait_entered(&ctl, 3).await;
        ctl.release_pass(3);
        let outcomes = batch.await.unwrap();
        assert_eq!(outcomes.len(), 4);
        match &outcomes[0].1 {
            Err(crate::errors::ComputerError::InputResolution(
                crate::inputs::runtime_resolver::InputResolutionError::ResolverFailed {
                    id, ..
                },
            )) => assert_eq!(id, "cancel-me", "取消项应报 ResolverFailed(cancelled)"),
            other => panic!("expected ResolverFailed(cancel), got {other:?}"),
        }
        assert!(
            outcomes[1..].iter().all(|(_, o)| o.is_ok()),
            "取消项不得阻塞其余项（s1..s3 应全部成功）"
        );
        assert_eq!(
            computer.mcp_start_gate.in_flight(),
            0,
            "render 阶段失败后许可必须释放（无泄漏）"
        );
        computer.shutdown().await.unwrap();
    }

    /// #214 验收 6：**重叠批次共享同一上限**——两个 batch 交叉的总在途 ≤ 配置值。
    #[tokio::test]
    async fn overlapping_batches_share_single_ceiling() {
        use crate::mcp_clients::manager::test_support::ConnectControl;
        let (servers, ids) = n_controlled_servers(5);
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_cfg, _| {
            Arc::new(
                crate::mcp_clients::manager::test_support::ControlledClient {
                    ctl: factory_ctl.clone(),
                },
            )
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_mcp_start_concurrency(3);
        computer.boot_up().await.unwrap();

        // 第一批 3 项 + 第二批 2 项并发：共享同一上限 ⇒ 任意时刻在途 ≤ 3。
        let comp_a = computer.clone();
        let batch_a_ids = ids.clone();
        let batch_a =
            tokio::spawn(async move { comp_a.start_mcp_clients_batch(&batch_a_ids).await });
        let comp_b = computer.clone();
        let batch_b_ids = ids.clone();
        let batch_b =
            tokio::spawn(async move { comp_b.start_mcp_clients_batch(&batch_b_ids).await });

        wait_entered(&ctl, 3).await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            ctl.entered.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "重叠批次总在途不得超过配置上限（第 4/5 项必须等待）"
        );
        assert_eq!(computer.mcp_start_gate.in_flight(), 3);
        ctl.release_pass(5);
        let out_a = batch_a.await.unwrap();
        let out_b = batch_b.await.unwrap();
        assert_eq!(out_a.len(), 5);
        assert_eq!(out_b.len(), 5);
        assert!(out_a.iter().all(|(_, o)| o.is_ok()));
        assert!(out_b.iter().all(|(_, o)| o.is_ok()));
        assert_eq!(computer.mcp_start_gate.in_flight(), 0);
        computer.shutdown().await.unwrap();
    }

    /// #214 验收：并发批量下 **Input 解析保持串行**（resolver 最大并行恒 1）。
    #[tokio::test]
    async fn batch_input_resolution_remains_serial() {
        use crate::inputs::runtime_resolver::InputValueResolver;
        use crate::mcp_clients::manager::test_support::ConnectControl;

        struct SerialityResolver {
            active: Arc<std::sync::atomic::AtomicUsize>,
            max_active: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl InputValueResolver for SerialityResolver {
            async fn resolve_input(
                &self,
                _def: &MCPServerInput,
            ) -> Result<
                Option<serde_json::Value>,
                crate::inputs::runtime_resolver::InputResolutionError,
            > {
                let a = self
                    .active
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.max_active
                    .fetch_max(a, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                self.active
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Some(serde_json::Value::String("cn".to_string())))
            }
        }

        let (mut servers, ids) = n_controlled_servers(4);
        // 全部 4 个 server 引用同一 input id。
        for cfg in servers.values_mut() {
            match cfg {
                MCPServerConfig::Stdio(c) => {
                    c.server_parameters.args = vec!["${input:region}".to_string()];
                }
                _ => unreachable!(),
            }
        }
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let resolver_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resolver_max = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_cfg, _| {
            Arc::new(
                crate::mcp_clients::manager::test_support::ControlledClient {
                    ctl: factory_ctl.clone(),
                },
            )
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            Some(HashMap::from([(
                "region".to_string(),
                prompt_def("region", Some("cn"), false),
            )])),
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_input_resolver(Arc::new(SerialityResolver {
            active: resolver_active.clone(),
            max_active: resolver_max.clone(),
        }))
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_mcp_start_concurrency(4);
        computer.boot_up().await.unwrap();

        let comp = computer.clone();
        let batch_ids = ids.clone();
        let batch = tokio::spawn(async move { comp.start_mcp_clients_batch(&batch_ids).await });
        wait_entered(&ctl, 4).await;
        ctl.release_pass(4);
        let outcomes = batch.await.unwrap();
        assert!(outcomes.iter().all(|(_, o)| o.is_ok()));
        assert_eq!(
            resolver_max.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "并发批量下 Input 解析必须串行（不得并行触发多个交互请求）"
        );
        computer.shutdown().await.unwrap();
    }

    /// #214 验收：批量**重复启动幂等**（同一 server 第二次 no-op，不重复创建/重解析）。
    #[tokio::test]
    async fn batch_duplicate_start_is_idempotent() {
        use crate::mcp_clients::manager::test_support::ConnectControl;
        let (servers, ids) = n_controlled_servers(2);
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let created_ref = created.clone();
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_cfg, _| {
            created_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Arc::new(
                crate::mcp_clients::manager::test_support::ControlledClient {
                    ctl: factory_ctl.clone(),
                },
            )
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_mcp_start_concurrency(2);
        computer.boot_up().await.unwrap();

        // 重复提交 s0：第一次真启动，第二次幂等 no-op。
        let dup: Vec<BundleId> = vec![ids[0].clone(), ids[0].clone()];
        let comp = computer.clone();
        let batch = tokio::spawn(async move { comp.start_mcp_clients_batch(&dup).await });
        wait_entered(&ctl, 1).await;
        ctl.release_pass(1);
        let outcomes = batch.await.unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes.iter().all(|(_, o)| o.is_ok()),
            "幂等启动须两则皆 Ok"
        );
        assert_eq!(
            created.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "重复启动不得再次创建 client（协议 §5.13 幂等 MAY no-op）"
        );
        assert_eq!(
            ctl.entered.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "重复启动不得再次 connect"
        );
        computer.shutdown().await.unwrap();
    }

    /// #214 验收：**shutdown** 停止接纳排队任务（排队者失败）、安全等待在途任务、不留进程。
    #[tokio::test]
    async fn shutdown_rejects_queued_starts_and_waits_inflight() {
        use crate::mcp_clients::manager::test_support::ConnectControl;
        let (servers, ids) = n_controlled_servers(6);
        let ctl = ConnectControl::new();
        let factory_ctl = ctl.clone();
        let factory: crate::mcp_clients::manager::ClientFactory = Arc::new(move |_cfg, _| {
            Arc::new(
                crate::mcp_clients::manager::test_support::ControlledClient {
                    ctl: factory_ctl.clone(),
                },
            )
        });
        let td = tempfile::TempDir::new().unwrap();
        let computer = Computer::new(
            "c",
            SilentSession::new("t"),
            None,
            Some(servers),
            false,
            false,
        )
        .with_client_factory(factory)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_mcp_start_concurrency(2);
        computer.boot_up().await.unwrap();

        let comp = computer.clone();
        let batch_ids = ids.clone();
        let batch = tokio::spawn(async move { comp.start_mcp_clients_batch(&batch_ids).await });
        wait_entered(&ctl, 2).await; // 2 个在途（受控阻塞），其余 4 个排队等许可

        // shutdown 在途阻塞期间不得复归：在途事务完成前写锁等待。
        let comp_sh = computer.clone();
        let shutdown = tokio::spawn(async move { comp_sh.shutdown().await });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!shutdown.is_finished(), "shutdown 必须等待在途启动收敛");

        // 排队任务（含新单启）在 gate 关闭后即刻失败——不复归。
        let queued_err = computer.start_mcp_client(&ids[2]).await.unwrap_err();
        assert!(
            matches!(queued_err, ComputerError::InvalidState(_)),
            "shutdown 后新启动必须被拒：{queued_err:?}"
        );

        // 放行在途 → shutdown 收敛。
        ctl.release_pass(2);
        shutdown.await.unwrap().unwrap();
        assert!(
            computer.mcp_start_gate.is_closed(),
            "shutdown 后启动门必须处于关闭态"
        );
        let outcomes = batch.await.unwrap();
        assert_eq!(outcomes.len(), 6);
        assert!(
            outcomes[0].1.is_ok() && outcomes[1].1.is_ok(),
            "在途 2 项应完成"
        );
        assert!(
            outcomes[2..]
                .iter()
                .all(|(_, o)| matches!(o, Err(ComputerError::InvalidState(_)))),
            "排队 4 项应全部以 gate 关闭失败"
        );
        assert_eq!(computer.mcp_start_gate.in_flight(), 0);
    }

    struct FailUninstallHooks {
        attempted: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl McpInstallHooks for FailUninstallHooks {
        fn existing_servers(
            &self,
        ) -> std::collections::HashMap<
            crate::mcp_clients::model::BundleId,
            crate::mcp_clients::model::ServerName,
        > {
            std::collections::HashMap::new()
        }

        async fn register_server(
            &self,
            _cfg: crate::mcp_clients::model::MCPServerConfig,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            Ok(())
        }

        async fn remove_server(
            &self,
            id: &crate::mcp_clients::model::BundleId,
        ) -> Result<(), crate::settings::installer::McpHookError> {
            self.attempted.lock().unwrap().push(id.as_str().to_string());
            Err(crate::settings::installer::McpHookError(format!(
                "remove boom {}",
                id.as_str()
            )))
        }
    }

    /// #325 五次复审 🔴1：Computer::uninstall_plugin 失败但已有部分变更（clone 已删/hook 停摘尝试）→
    /// 返回 Err 仍须标脏 + bump config revision；零变更 Precondition Err 不标脏/不广播。
    #[tokio::test]
    async fn computer_uninstall_plugin_mutated_error_marks_dirty_and_precondition_does_not_325() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let xdg: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let computer = Computer::new("c325u", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env(xdg);
        let ext = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("keep"), b"x").unwrap();
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: Some(ext.to_string_lossy().into_owned()),
                        mcp_servers: vec![crate::mcp_clients::model::BundleId::try_from(
                            "audit-mcp".to_string(),
                        )
                        .unwrap()],
                        extra: serde_json::Map::new(),
                    }],
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@acme".to_string());
            },
            Some(&home),
            None,
        )
        .unwrap();
        computer
            .skill_registry_arc()
            .write()
            .await
            .register(A2CSkillRef {
                name: "audit:code-review".to_string(),
                source: "marketplace:acme".to_string(),
                uri: None,
                path: ext.to_string_lossy().into_owned(),
                description: "d".to_string(),
                license: None,
                compatibility: None,
                allowed_tools: None,
                tags: None,
                version: None,
                skill_metadata: None,
            });
        assert!(!computer.skill_settlement_pending());
        let rev_before = computer.config_revision();
        let hooks = FailUninstallHooks {
            attempted: std::sync::Mutex::new(Vec::new()),
        };
        let err = computer
            .uninstall_plugin("audit@acme", UninstallOptions::default(), Some(&hooks))
            .await
            .expect_err("hook 失败必须 Err");
        assert!(matches!(err, PluginInstallError::Hook(_)), "{err:?}");
        assert!(
            computer.skill_settlement_pending(),
            "Err 但已发生部分变更必须标脏"
        );
        assert!(
            computer.config_revision() > rev_before,
            "Err 但已发生部分变更必须 bump config revision（广播）"
        );
        assert!(!ext.exists(), "clone 已删（真实部分变更）");
        assert_eq!(
            *hooks.attempted.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
        assert!(
            crate::settings::load_installed_plugins(Some(&home), None)
                .account
                .plugins
                .contains_key("audit@acme"),
            "失败阶段账本保留"
        );
        assert!(
            computer
                .skill_registry_arc()
                .read()
                .await
                .contains("audit:code-review"),
            "失败阶段 SKILL 保留"
        );

        // 零变更 Precondition Err：不标脏、不 bump config revision。
        let tmp2 = tempfile::TempDir::new().unwrap();
        let home2 = tmp2.path().join("home");
        std::fs::create_dir_all(&home2).unwrap();
        let xdg2: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp2.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let computer2 = Computer::new("c325u2", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home2)
            .with_blob_cache_root(tmp2.path().join("blob"))
            .with_config_env(xdg2);
        assert!(!computer2.skill_settlement_pending());
        let rev2 = computer2.config_revision();
        let err = computer2
            .uninstall_plugin("bad-id", UninstallOptions::default(), None)
            .await
            .expect_err("非法 id 必须 Precondition Err");
        assert!(
            matches!(err, PluginInstallError::Precondition(_)),
            "{err:?}"
        );
        assert!(!computer2.skill_settlement_pending(), "零变更 Err 不得标脏");
        assert_eq!(computer2.config_revision(), rev2, "零变更 Err 不得广播");

        // 零副作用账本锁失败（无 clone / 无 hooks）：mutated=false → 不标脏、不 bump config revision。
        let tmp3 = tempfile::TempDir::new().unwrap();
        let home3 = tmp3.path().join("home");
        std::fs::create_dir_all(&home3).unwrap();
        let xdg3: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp3.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let computer3 = Computer::new("c325u3", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home3.clone())
            .with_blob_cache_root(tmp3.path().join("blob"))
            .with_config_env(xdg3);
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: None,
                        mcp_servers: Vec::new(),
                        extra: serde_json::Map::new(),
                    }],
                );
            },
            Some(&home3),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@acme".to_string());
            },
            Some(&home3),
            None,
        )
        .unwrap();
        let lock3 = home3.join("installed_plugins.json.lock");
        let _ = std::fs::remove_file(&lock3);
        std::fs::create_dir_all(&lock3).unwrap();
        assert!(!computer3.skill_settlement_pending());
        let rev3 = computer3.config_revision();
        let err = computer3
            .uninstall_plugin("audit@acme", UninstallOptions::default(), None)
            .await
            .expect_err("账本锁失败必须 Store Err");
        assert!(matches!(err, PluginInstallError::Store(_)), "{err:?}");
        assert!(
            !computer3.skill_settlement_pending(),
            "零副作用锁失败不得标脏"
        );
        assert_eq!(computer3.config_revision(), rev3, "零副作用锁失败不得广播");
    }

    /// #326 五轮：boot_up 严格迁移失败（损坏 legacy 账本）后不得继续 loose 读账本（legacy cleanup /
    /// recovery 会改名 `.corrupt-*.bak` 或写空 intent 标记）；账本逐字节不变、无备份、无空 intent，
    /// 修复后下次 boot 可重试迁移。
    #[tokio::test]
    async fn boot_up_corrupt_legacy_ledger_left_untouched_and_retryable_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("skill-home");
        std::fs::create_dir_all(&home).unwrap();
        let env_home = tmp.path().join("env-home");
        let env_xdg = tmp.path().join("env-xdg");
        std::fs::create_dir_all(&env_home).unwrap();
        std::fs::create_dir_all(&env_xdg).unwrap();
        let env: EnvMap = [
            ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".to_string(),
                env_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let ledger = crate::settings::store::installed_plugins_path(Some(&home), None);
        let intent = crate::settings::store::installed_plugins_intent_path(Some(&home), None);
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger, corrupt).unwrap();
        let computer = Computer::new(
            "c326boot",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_config_dir(tmp.path().join("config"))
        .with_config_env(env.clone());
        computer.boot_up().await.unwrap();
        assert_eq!(
            std::fs::read(&ledger).unwrap(),
            corrupt,
            "损坏 legacy 账本必须逐字节不变（不得 loose 改名/备份）"
        );
        assert!(!intent.exists(), "迁移失败不得写空 intent 标记");
        let names: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "不得产生 .corrupt-*.bak 备份: {names:?}"
        );
        // #326 九轮 🟡11：corrupt ledger 命中迁移前 strict preflight，记录独立
        // GovernanceStateReadFailed/ReadGovernanceState 诊断并降级生命周期（非 LedgerRematerializeFailed）。
        let snap = computer.status().await;
        assert_eq!(snap.lifecycle, LifecycleState::Degraded);
        assert_eq!(snap.diagnostics.len(), 1, "{:?}", snap.diagnostics);
        assert!(
            snap.diagnostics.iter().all(|d| {
                d.code == DiagnosticCode::GovernanceStateReadFailed
                    && d.operation == DiagnosticOperation::ReadGovernanceState
                    && d.severity == DiagnosticSeverity::Degraded
                    && d.source == DiagnosticSource::Governance
                    && d.target == DiagnosticTarget::Runtime
            }),
            "strict preflight 失败须写 GovernanceStateReadFailed 诊断: {:?}",
            snap.diagnostics
        );
        assert!(
            !env_xdg.join("a2c/settings.json").exists()
                && !env_home.join(".config/a2c/settings.json").exists(),
            "不得写宿主/回退 HOME settings"
        );
        computer.shutdown().await.unwrap();

        // 修复账本后下次 boot 重试迁移成功（空账本落空 intent 标记）。
        let valid_empty = b"{\"version\":1,\"plugins\":{}}";
        std::fs::write(&ledger, valid_empty).unwrap();
        let computer2 = Computer::new(
            "c326boot2",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_blob_cache_root(tmp.path().join("blob2"))
        .with_config_dir(tmp.path().join("config2"))
        .with_config_env(env);
        computer2.boot_up().await.unwrap();
        assert!(intent.exists(), "修复账本后重试迁移应落 intent 标记");
        assert_eq!(std::fs::read(&ledger).unwrap(), valid_empty);
        computer2.shutdown().await.unwrap();
    }

    /// #326 十轮 🟡3：有效 intent + 有效 known + 有效 catalog + **损坏 ledger**——boot preflight 失败
    /// 只阻止迁移/legacy cleanup 写入，intent 已存在仍运行 fail-closed 只读 reconcile：恢复 marketplace
    /// skills，同时 ledger strict 读失败进 store_read_failures → GovernanceStateReadFailed 诊断；
    /// 损坏 ledger 字节不变、零备份。
    #[tokio::test]
    async fn boot_up_valid_intent_corrupt_ledger_restores_skills_and_diagnoses_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("skill-home");
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("env-xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let url = build_marketplace_repo95(&tmp.path().join("repo"));
        let clone = home.join("marketplace/acme");
        git95(
            &[
                "clone",
                "-q",
                &format!("file://{}", tmp.path().join("repo").display()),
                clone.to_str().unwrap(),
            ],
            tmp.path(),
        );
        crate::settings::store::update_known_marketplaces(
            {
                let url = url.clone();
                move |file| {
                    file.account.marketplaces.insert(
                        "acme".to_string(),
                        crate::settings::KnownMarketplaceEntry {
                            manifest_name_baseline: Some("acme".to_string()),
                            source: serde_json::json!({"type": "git", "url": url}),
                            extra: serde_json::Map::new(),
                        },
                    );
                }
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        let intent = crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env));
        std::fs::write(
            &intent,
            r#"{"version":1,"installedPlugins":["audit@acme"]}"#,
        )
        .unwrap();
        seed_user_settings_126(
            &env,
            serde_json::json!({ "enabledPlugins": { "audit@acme": true } }),
        );
        let ledger = crate::settings::store::installed_plugins_path(Some(&home), Some(&env));
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger, corrupt).unwrap();

        let computer = Computer::new(
            "c326boot-valid-intent",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_config_dir(tmp.path().join("config"))
        .with_config_env(env);
        computer.boot_up().await.unwrap();

        assert!(
            computer
                .skill_registry_arc()
                .read()
                .await
                .resolve("audit:code-review")
                .is_some(),
            "valid intent + corrupt ledger boot must still recover marketplace skills (fail-closed read-only reconcile)"
        );
        assert_eq!(
            std::fs::read(&ledger).unwrap(),
            corrupt,
            "损坏 ledger 必须逐字节不变（不得 loose 改名/备份/覆盖）"
        );
        let names: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "不得产生 .corrupt-*.bak 备份: {names:?}"
        );
        let snap = computer.status().await;
        assert_eq!(snap.lifecycle, LifecycleState::Degraded);
        assert_eq!(snap.diagnostics.len(), 1, "{:?}", snap.diagnostics);
        assert_eq!(
            snap.diagnostics[0].code,
            DiagnosticCode::GovernanceStateReadFailed
        );
        assert_eq!(
            snap.diagnostics[0].operation,
            DiagnosticOperation::ReadGovernanceState
        );
        assert!(
            snap.diagnostics[0]
                .message
                .contains("installed_plugins.json"),
            "{:?}",
            snap.diagnostics
        );
        computer.shutdown().await.unwrap();
    }

    /// #326 十一轮 🟡2：preflight 失败只读 recovery 缺 clone 时不得触网 clone/新建目录/写盘：
    /// corrupt ledger + valid intent/known + missing catalog → 不创建 marketplace/acme，仍记诊断。
    #[tokio::test]
    async fn boot_up_preflight_corrupt_ledger_missing_clone_offline_no_clone_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("skill-home");
        std::fs::create_dir_all(&home).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("env-xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let url = build_marketplace_repo95(&tmp.path().join("repo"));
        crate::settings::store::update_known_marketplaces(
            {
                let url = url.clone();
                move |file| {
                    file.account.marketplaces.insert(
                        "acme".to_string(),
                        crate::settings::KnownMarketplaceEntry {
                            manifest_name_baseline: Some("acme".to_string()),
                            source: serde_json::json!({"type": "git", "url": url}),
                            extra: serde_json::Map::new(),
                        },
                    );
                }
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        let intent = crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env));
        std::fs::write(
            &intent,
            r#"{"version":1,"installedPlugins":["audit@acme"]}"#,
        )
        .unwrap();
        seed_user_settings_126(
            &env,
            serde_json::json!({ "enabledPlugins": { "audit@acme": true } }),
        );
        let ledger = crate::settings::store::installed_plugins_path(Some(&home), Some(&env));
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger, corrupt).unwrap();
        let entries_before: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();

        let computer = Computer::new(
            "c326boot-offline-recovery",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_config_dir(tmp.path().join("config"))
        .with_config_env(env);
        computer.boot_up().await.unwrap();

        assert!(
            !home.join("marketplace/acme").exists(),
            "offline recovery must not clone missing catalog"
        );
        assert!(
            !home.join("marketplace").exists()
                || std::fs::read_dir(home.join("marketplace"))
                    .unwrap()
                    .next()
                    .is_none(),
            "offline recovery must not create any marketplace tree/staging dir"
        );
        assert_eq!(
            std::fs::read(&ledger).unwrap(),
            corrupt,
            "corrupt ledger left byte-identical"
        );
        let mut entries_after: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        entries_after.sort();
        let mut entries_before = entries_before;
        entries_before.sort();
        assert_eq!(
            entries_after, entries_before,
            "no new directories/files on offline recovery"
        );
        let snap = computer.status().await;
        assert_eq!(snap.lifecycle, LifecycleState::Degraded);
        assert!(
            snap.diagnostics.iter().any(|d| {
                d.code == DiagnosticCode::GovernanceStateReadFailed
                    && d.operation == DiagnosticOperation::ReadGovernanceState
            }),
            "{:?}",
            snap.diagnostics
        );
        assert!(
            snap.diagnostics
                .iter()
                .any(|d| d.target == DiagnosticTarget::Marketplace("acme".into())),
            "missing clone should be reported failed marketplace: {:?}",
            snap.diagnostics
        );
        computer.shutdown().await.unwrap();
    }

    /// #326 六轮：corrupt intent / known strict 读取失败——字节不变、不产生 `.corrupt-*.bak`，
    /// 并写 Governance Degraded 诊断（生命周期 Degraded）。
    #[tokio::test]
    async fn boot_up_corrupt_intent_and_known_left_untouched_with_diagnostic_326() {
        for (case, filename) in [
            ("intent", "installed_plugins_intent.json"),
            ("known", "known_marketplaces.json"),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let home = tmp.path().join("skill-home");
            std::fs::create_dir_all(&home).unwrap();
            let env_home = tmp.path().join("env-home");
            let env_xdg = tmp.path().join("env-xdg");
            std::fs::create_dir_all(&env_home).unwrap();
            std::fs::create_dir_all(&env_xdg).unwrap();
            let env: EnvMap = [
                ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
                (
                    "XDG_CONFIG_HOME".to_string(),
                    env_xdg.to_string_lossy().into_owned(),
                ),
            ]
            .into_iter()
            .collect();
            let target = home.join(filename);
            let corrupt = b"{ definitely not valid json";
            std::fs::write(&target, corrupt).unwrap();
            let computer = Computer::new(
                "c326boot-corrupt",
                SilentSession::new("s"),
                None,
                None,
                false,
                false,
            )
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_dir(tmp.path().join("config"))
            .with_config_env(env);
            computer.boot_up().await.unwrap();
            assert_eq!(
                std::fs::read(&target).unwrap(),
                corrupt,
                "{case}: 损坏文件必须逐字节不变"
            );
            let names: Vec<String> = std::fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
                "{case}: 不得产生 .corrupt-*.bak 备份: {names:?}"
            );
            let snap = computer.status().await;
            assert_eq!(snap.lifecycle, LifecycleState::Degraded, "{case}");
            assert_eq!(
                snap.diagnostics.len(),
                1,
                "{case}: 损坏 intent/known 仅一条治理降级诊断: {:?}",
                snap.diagnostics
            );
            // #326 九轮 🟡11：corrupt intent/known 均在 boot 迁移前 strict preflight 拦截，统一记录
            // 独立 GovernanceStateReadFailed/ReadGovernanceState 诊断。
            let expected_code = DiagnosticCode::GovernanceStateReadFailed;
            assert!(
                snap.diagnostics.iter().all(|d| {
                    d.code == expected_code
                        && d.operation == DiagnosticOperation::ReadGovernanceState
                        && d.severity == DiagnosticSeverity::Degraded
                        && d.source == DiagnosticSource::Governance
                        && d.target == DiagnosticTarget::Runtime
                }),
                "{case}: 须写 {expected_code:?} Degraded 诊断: {:?}",
                snap.diagnostics
            );
            computer.shutdown().await.unwrap();
        }
    }
    /// #326 七轮 🔴1/🟡13：有效 intent + 缺账本 + 损坏 known 的 boot/reconcile——rematerialize 走 strict
    /// resolve（不得 loose 改名 .corrupt）；known 字节不变、无备份、无账本写入，注入 HOME/XDG 零写入。
    #[tokio::test]
    async fn boot_up_valid_intent_missing_ledger_corrupt_known_no_rewrite_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("skill-home");
        std::fs::create_dir_all(&home).unwrap();
        let env_home = tmp.path().join("env-home");
        let env_xdg = tmp.path().join("env-xdg");
        std::fs::create_dir_all(&env_home).unwrap();
        std::fs::create_dir_all(&env_xdg).unwrap();
        let env: EnvMap = [
            ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".to_string(),
                env_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        // 有效安装意图（触发 rematerialize/materialize_plugin_record）。
        std::fs::write(
            home.join("installed_plugins_intent.json"),
            r#"{"version":1,"installedPlugins":["audit@acme"]}"#,
        )
        .unwrap();
        let known = home.join("known_marketplaces.json");
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&known, corrupt).unwrap();
        let ledger = home.join("installed_plugins.json");
        assert!(!ledger.exists());

        let computer = Computer::new(
            "c326boot7",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_config_dir(tmp.path().join("config"))
        .with_config_env(env);
        computer.boot_up().await.unwrap();

        assert_eq!(
            std::fs::read(&known).unwrap(),
            corrupt,
            "损坏 known 必须逐字节不变（strict resolve 不得 loose 改名/清空）"
        );
        assert!(
            !ledger.exists(),
            "rematerialize 因 known strict 失败不得写账本"
        );
        let names: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "不得产生 .corrupt-*.bak 备份: {names:?}"
        );
        let snap = computer.status().await;
        assert_eq!(snap.lifecycle, LifecycleState::Degraded);
        assert_eq!(
            snap.diagnostics.len(),
            1,
            "corrupt known 不得额外产生 Plugin 级诊断: {:?}",
            snap.diagnostics
        );
        assert!(
            snap.diagnostics.iter().all(|d| {
                d.code == DiagnosticCode::GovernanceStateReadFailed
                    && d.severity == DiagnosticSeverity::Degraded
                    && d.source == DiagnosticSource::Governance
                    && d.target == DiagnosticTarget::Runtime
            }),
            "须写 GovernanceStateReadFailed 诊断: {:?}",
            snap.diagnostics
        );
        assert!(
            std::fs::read_dir(&env_home).unwrap().next().is_none(),
            "注入 HOME 必须零写入"
        );
        assert!(
            std::fs::read_dir(&env_xdg).unwrap().next().is_none(),
            "注入 XDG 必须零写入"
        );
        computer.shutdown().await.unwrap();
    }

    /// #326 七轮 🟡3：公开 `Computer::remove_marketplace` 级联卸载必须使用注入 config_env 清理
    /// enabledPlugins（不写宿主 ambient settings）。
    #[tokio::test]
    async fn computer_remove_marketplace_uses_injected_config_env_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let injected_home = tmp.path().join("injected-home");
        let injected_xdg = tmp.path().join("injected-xdg");
        let ambient_home = tmp.path().join("ambient-home");
        let ambient_xdg = tmp.path().join("ambient-xdg");
        for d in [&injected_home, &injected_xdg, &ambient_home, &ambient_xdg] {
            std::fs::create_dir_all(d).unwrap();
        }
        let env: EnvMap = [
            (
                "HOME".to_string(),
                injected_home.to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".to_string(),
                injected_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let injected_settings = injected_xdg.join("a2c/settings.json");
        std::fs::create_dir_all(injected_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &injected_settings,
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let ambient_settings = ambient_xdg.join("a2c/settings.json");
        std::fs::create_dir_all(ambient_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &ambient_settings,
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let ambient_before = std::fs::read(&ambient_settings).unwrap();

        crate::settings::store::update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: serde_json::json!({"type": "git", "url": "file:///nonexistent"}),
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("audit@acme".to_string());
            },
            Some(&home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins(
            |f| {
                f.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: None,
                        mcp_servers: Vec::new(),
                        extra: serde_json::Map::from_iter([(
                            "scope".to_string(),
                            serde_json::json!("user"),
                        )]),
                    }],
                );
            },
            Some(&home),
            None,
        )
        .unwrap();

        let computer = Computer::new(
            "c326envrm",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        let outcome = computer
            .remove_marketplace(
                "acme",
                crate::settings::lifecycle::RemoveMarketplaceParams::default(),
            )
            .await
            .expect("remove via injected env");
        assert_eq!(outcome.uninstalled_plugins, vec!["audit@acme".to_string()]);
        let injected: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&injected_settings).unwrap()).unwrap();
        assert!(
            injected["enabledPlugins"].get("audit@acme").is_none(),
            "级联卸载须清理注入 env enabled 键: {injected}"
        );
        assert_eq!(
            std::fs::read(&ambient_settings).unwrap(),
            ambient_before,
            "ambient settings 不得被写"
        );
    }

    /// #326 七轮 🟡3：公开 `Computer::uninstall_plugin` 在 options.env 缺省时回退注入 config_env。
    #[tokio::test]
    async fn computer_uninstall_plugin_uses_injected_config_env_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let injected_home = tmp.path().join("injected-home");
        let injected_xdg = tmp.path().join("injected-xdg");
        let ambient_home = tmp.path().join("ambient-home");
        let ambient_xdg = tmp.path().join("ambient-xdg");
        for d in [&injected_home, &injected_xdg, &ambient_home, &ambient_xdg] {
            std::fs::create_dir_all(d).unwrap();
        }
        let env: EnvMap = [
            (
                "HOME".to_string(),
                injected_home.to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".to_string(),
                injected_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let injected_settings = injected_xdg.join("a2c/settings.json");
        std::fs::create_dir_all(injected_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &injected_settings,
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let ambient_settings = ambient_xdg.join("a2c/settings.json");
        std::fs::create_dir_all(ambient_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &ambient_settings,
            r#"{"enabledPlugins":{"audit@acme":true}}"#,
        )
        .unwrap();
        let ambient_before = std::fs::read(&ambient_settings).unwrap();

        crate::settings::store::update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("audit@acme".to_string());
            },
            Some(&home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins(
            |f| {
                f.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: None,
                        mcp_servers: Vec::new(),
                        extra: serde_json::Map::from_iter([(
                            "scope".to_string(),
                            serde_json::json!("user"),
                        )]),
                    }],
                );
            },
            Some(&home),
            None,
        )
        .unwrap();

        let computer = Computer::new(
            "c326envun",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        let removed = computer
            .uninstall_plugin("audit@acme", UninstallOptions::default(), None)
            .await
            .expect("uninstall via injected env");
        assert!(removed);
        let injected: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&injected_settings).unwrap()).unwrap();
        assert!(
            injected["enabledPlugins"].get("audit@acme").is_none(),
            "uninstall 须清理注入 env enabled 键: {injected}"
        );
        assert_eq!(
            std::fs::read(&ambient_settings).unwrap(),
            ambient_before,
            "ambient settings 不得被写"
        );
    }

    /// #326 七轮 🟡7：known strict 失败时 reconcile 保留 prior 源冲突记录而非重写为空。
    #[tokio::test]
    async fn reconcile_corrupt_known_preserves_prior_source_conflicts_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let known = home.join("known_marketplaces.json");
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&known, corrupt).unwrap();
        let env_home = tmp.path().join("env-home");
        let env_xdg = tmp.path().join("env-xdg");
        std::fs::create_dir_all(&env_home).unwrap();
        std::fs::create_dir_all(&env_xdg).unwrap();
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let env: EnvMap = [
            ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".to_string(),
                env_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let computer = Computer::new(
            "c326conflict7",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(config_dir)
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        let prior = crate::skills::SkillSourceConflict {
            name: "alpha:code-review".to_string(),
            kept_source: "marketplace:mp-a".to_string(),
            rejected_source: "marketplace:mp-b".to_string(),
        };
        computer
            .skill_registry_arc()
            .write()
            .await
            .record_source_conflicts([prior.clone()]);
        let report = computer.reconcile_governance(None, None).await;
        assert_eq!(
            report.store_read_failures.len(),
            1,
            "corrupt known 去重后仅一条 store failure: {report:?}"
        );
        assert_eq!(
            report.store_read_failures[0].file,
            "known_marketplaces.json"
        );
        assert!(
            report.failed_rematerialize.is_empty(),
            "corrupt known 不得归因为 plugin failed_rematerialize: {report:?}"
        );
        let arc = computer.skill_registry_arc();
        let reg = arc.read().await;
        assert!(
            reg.source_conflicts().contains(&prior),
            "prior 源冲突必须保留: {:?}",
            reg.source_conflicts()
        );
        assert_eq!(std::fs::read(&known).unwrap(), corrupt);
    }

    /// #326 七轮 🟡6：corrupt intent 只跳过 name-conflict 段，SKILL 源冲突诊断仍须记录。
    #[tokio::test]
    async fn record_cross_marketplace_conflicts_corrupt_intent_still_records_source_conflicts_326()
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let intent_path = home.join("installed_plugins_intent.json");
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&intent_path, corrupt).unwrap();
        let computer = Computer::new(
            "c326conflict6",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_blob_cache_root(tmp.path().join("blob"));
        let conflict = crate::skills::SkillSourceConflict {
            name: "alpha:code-review".to_string(),
            kept_source: "marketplace:mp-a".to_string(),
            rejected_source: "marketplace:mp-b".to_string(),
        };
        computer.record_cross_marketplace_conflicts(&home, None, &[conflict]);
        let snap = computer.status().await;
        assert!(
            snap.diagnostics.iter().any(|d| {
                d.code == DiagnosticCode::SkillSourceConflict
                    && d.target == DiagnosticTarget::Plugin("alpha@mp-b".to_string())
            }),
            "SKILL 源冲突诊断不得被 intent 读失败吞掉: {:?}",
            snap.diagnostics
        );
        assert_eq!(std::fs::read(&intent_path).unwrap(), corrupt);
    }
    /// #326 八轮 🔴1/🟡12：Computer 公开 add/refresh/remove 在 corrupt known/intent/ledger 下严格失败、
    /// 零写入、字节不变、无备份、注入 env 零写入。
    #[tokio::test]
    async fn computer_lifecycle_entries_corrupt_state_strict_zero_write_326() {
        for filename in [
            "known_marketplaces.json",
            "installed_plugins_intent.json",
            "installed_plugins.json",
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let env_home = tmp.path().join("env-home");
            let env_xdg = tmp.path().join("env-xdg");
            let config_dir = tmp.path().join("config");
            std::fs::create_dir_all(&env_home).unwrap();
            std::fs::create_dir_all(&env_xdg).unwrap();
            std::fs::create_dir_all(&config_dir).unwrap();
            let env: EnvMap = [
                ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
                (
                    "XDG_CONFIG_HOME".to_string(),
                    env_xdg.to_string_lossy().into_owned(),
                ),
            ]
            .into_iter()
            .collect();
            let target = home.join(filename);
            let corrupt = b"{ definitely not valid json";
            std::fs::write(&target, corrupt).unwrap();
            let computer = Computer::new(
                "c326corrupt7",
                SilentSession::new("s"),
                None,
                None,
                false,
                false,
            )
            .with_skill_home(home.clone())
            .with_config_dir(config_dir)
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob"));

            let err = computer
                .add_marketplace(
                    "https://example.com/acme.git",
                    crate::settings::lifecycle::AddMarketplaceParams {
                        name: Some("acme"),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, crate::settings::GovernanceError::Store(_)),
                "add {filename}: {err:?}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), corrupt);

            let rows = computer.refresh_marketplace("all").await;
            assert_eq!(rows.len(), 1, "{filename}: {rows:?}");
            assert_eq!(
                rows[0].status,
                crate::settings::RefreshStatus::Failed,
                "{filename}"
            );
            assert_eq!(
                rows[0].diagnostic.as_ref().expect("diagnostic").code,
                crate::settings::RefreshDiagnosticCode::GovernanceStateUnreadable,
                "{filename}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), corrupt);

            let err = computer
                .remove_marketplace(
                    "acme",
                    crate::settings::lifecycle::RemoveMarketplaceParams::default(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, crate::settings::GovernanceError::Store(_)),
                "remove {filename}: {err:?}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), corrupt);

            let err = computer
                .enable_plugin(
                    "audit@acme",
                    crate::settings::installer::EnableOptions::default(),
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::settings::installer::PluginInstallError::Store(_)
                ),
                "enable {filename}: {err:?}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), corrupt);

            let err = computer
                .disable_plugin(
                    "audit@acme",
                    crate::settings::installer::DisableOptions::default(),
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::settings::installer::PluginInstallError::Store(_)
                ),
                "disable {filename}: {err:?}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), corrupt);

            let err = computer
                .uninstall_plugin(
                    "audit@acme",
                    crate::settings::installer::UninstallOptions::default(),
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::settings::installer::PluginInstallError::Store(_)
                ),
                "uninstall {filename}: {err:?}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), corrupt);
            let names: Vec<String> = std::fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                names,
                vec![filename.to_string()],
                "{filename}: zero writes/no backups"
            );
            assert!(
                std::fs::read_dir(&env_home).unwrap().next().is_none(),
                "{filename}: injected HOME zero writes"
            );
            assert!(
                std::fs::read_dir(&env_xdg).unwrap().next().is_none(),
                "{filename}: injected XDG zero writes"
            );
        }
    }

    /// #326 八轮 🟡4：strict known 读失败时 add 冲突解析保守保留已记录冲突（不回退空 known 过滤）。
    #[test]
    fn resolve_add_source_conflicts_preserves_prior_on_known_error_326() {
        let prior = crate::skills::SkillSourceConflict {
            name: "alpha:code-review".to_string(),
            kept_source: "marketplace:mp-a".to_string(),
            rejected_source: "marketplace:mp-b".to_string(),
        };
        let mut reg = crate::skills::SkillRegistry::new();
        reg.record_source_conflicts([prior.clone()]);
        let err = crate::settings::SettingsStoreError::Io {
            path: std::path::PathBuf::from("/tmp/known_marketplaces.json"),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt"),
        };
        assert_eq!(resolve_add_source_conflicts(&reg, Err(err)), vec![prior]);
    }

    /// #326 八轮 🟡5/🟡10：corrupt intent 经 reconcile 只产生一条 store_read_failures 与独立
    /// GovernanceStateReadFailed 诊断，不归为 plugin failed_rematerialize。
    #[tokio::test]
    async fn reconcile_corrupt_intent_reports_single_store_failure_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env_home = tmp.path().join("env-home");
        let env_xdg = tmp.path().join("env-xdg");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&env_home).unwrap();
        std::fs::create_dir_all(&env_xdg).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let env: EnvMap = [
            ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".to_string(),
                env_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let intent = home.join("installed_plugins_intent.json");
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&intent, corrupt).unwrap();
        let computer = Computer::new(
            "c326corrupt-intent8",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(config_dir)
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        let report = computer.reconcile_governance(None, None).await;
        assert_eq!(
            report.store_read_failures.len(),
            1,
            "corrupt intent deduped: {report:?}"
        );
        assert_eq!(
            report.store_read_failures[0].file,
            "installed_plugins_intent.json"
        );
        assert!(
            report.failed_rematerialize.is_empty(),
            "corrupt intent must not be attributed per-pid: {report:?}"
        );
        let snap = computer.status().await;
        assert_eq!(
            snap.diagnostics.len(),
            1,
            "single governance store-read diagnostic: {:?}",
            snap.diagnostics
        );
        assert!(
            snap.diagnostics.iter().all(|d| {
                d.code == DiagnosticCode::GovernanceStateReadFailed
                    && d.operation == DiagnosticOperation::ReadGovernanceState
                    && d.severity == DiagnosticSeverity::Degraded
                    && d.source == DiagnosticSource::Governance
                    && d.target == DiagnosticTarget::Runtime
            }),
            "diagnostic contract: {:?}",
            snap.diagnostics
        );
        assert_eq!(std::fs::read(&intent).unwrap(), corrupt);
    }
    /// #326 九轮 🟡12：多文件同时损坏时 store_read_failures 全部收集，status 单条聚合诊断包含全部
    /// 文件名（不被同一 `(GovernanceStateReadFailed, Runtime)` 键互相覆盖）。
    #[tokio::test]
    async fn reconcile_multi_file_corrupt_aggregates_all_store_failures_in_one_diagnostic_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env_home = tmp.path().join("env-home");
        let env_xdg = tmp.path().join("env-xdg");
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&env_home).unwrap();
        std::fs::create_dir_all(&env_xdg).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let env: EnvMap = [
            ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".to_string(),
                env_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let corrupt = b"{ definitely not valid json";
        for file in [
            "known_marketplaces.json",
            "installed_plugins_intent.json",
            "installed_plugins.json",
        ] {
            std::fs::write(home.join(file), corrupt).unwrap();
        }
        let computer = Computer::new(
            "c326multi8",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_dir(config_dir)
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        let report = computer.reconcile_governance(None, None).await;
        let mut files: Vec<&str> = report
            .store_read_failures
            .iter()
            .map(|f| f.file.as_str())
            .collect();
        files.sort_unstable();
        assert_eq!(
            files,
            vec![
                "installed_plugins.json",
                "installed_plugins_intent.json",
                "known_marketplaces.json"
            ],
            "{report:?}"
        );
        assert!(report.failed_rematerialize.is_empty(), "{report:?}");
        let snap = computer.status().await;
        assert_eq!(
            snap.diagnostics.len(),
            1,
            "multi-file store failures aggregate into single diagnostic: {:?}",
            snap.diagnostics
        );
        let diag = &snap.diagnostics[0];
        assert_eq!(diag.code, DiagnosticCode::GovernanceStateReadFailed);
        assert_eq!(diag.operation, DiagnosticOperation::ReadGovernanceState);
        for needle in [
            "known_marketplaces.json",
            "installed_plugins_intent.json",
            "installed_plugins.json",
        ] {
            assert!(
                diag.message.contains(needle),
                "aggregated diagnostic must mention {needle}: {}",
                diag.message
            );
        }
    }

    /// #326 九轮 🔴1/🟡4：corrupt known + 有效 legacy ledger（无 intent）的 boot 必须在迁移前 strict
    /// preflight 拦截：不写空 intent/enabledPlugins，文件集合与字节完全不变。
    #[tokio::test]
    async fn boot_up_corrupt_known_legacy_home_preserves_file_set_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("skill-home");
        std::fs::create_dir_all(&home).unwrap();
        let env_home = tmp.path().join("env-home");
        let env_xdg = tmp.path().join("env-xdg");
        std::fs::create_dir_all(&env_home).unwrap();
        std::fs::create_dir_all(&env_xdg).unwrap();
        let env: EnvMap = [
            ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".to_string(),
                env_xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let legacy_ledger = br#"{"version":1,"plugins":{"audit@acme":[{"installPath":"/tmp/x","mcpServers":[],"scope":"user"}]}}"#;
        let corrupt_known = b"{ definitely not valid json";
        std::fs::write(home.join("installed_plugins.json"), legacy_ledger).unwrap();
        std::fs::write(home.join("known_marketplaces.json"), corrupt_known).unwrap();
        fn snapshot_tree(
            base: &std::path::Path,
            dir: &std::path::Path,
            out: &mut Vec<(String, &'static str, Vec<u8>)>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let file_type = meta.file_type();
                if file_type.is_symlink() {
                    let target = std::fs::read_link(&path).unwrap();
                    out.push((rel, "symlink", target.to_string_lossy().as_bytes().to_vec()));
                } else if file_type.is_dir() {
                    out.push((rel, "dir", Vec::new()));
                    snapshot_tree(base, &path, out);
                } else if file_type.is_file() {
                    out.push((rel, "file", std::fs::read(&path).unwrap()));
                } else {
                    out.push((rel, "other", Vec::new()));
                }
            }
        }
        let snapshot = |dir: &std::path::Path| -> Vec<(String, &'static str, Vec<u8>)> {
            let mut out = Vec::new();
            snapshot_tree(dir, dir, &mut out);
            out.sort_by(|a, b| a.0.cmp(&b.0));
            out
        };
        let home_before = snapshot(&home);
        let env_home_before = snapshot(&env_home);
        let env_xdg_before = snapshot(&env_xdg);

        let computer = Computer::new(
            "c326bootlegacy8",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_blob_cache_root(tmp.path().join("blob"))
        .with_config_dir(tmp.path().join("config"))
        .with_config_env(env);
        computer.boot_up().await.unwrap();

        assert_eq!(snapshot(&home), home_before, "skill home 文件集合/字节不变");
        assert_eq!(snapshot(&env_home), env_home_before, "注入 HOME 零写入");
        assert_eq!(snapshot(&env_xdg), env_xdg_before, "注入 XDG 零写入");
        assert_eq!(
            std::fs::read(home.join("known_marketplaces.json")).unwrap(),
            corrupt_known
        );
        assert_eq!(
            std::fs::read(home.join("installed_plugins.json")).unwrap(),
            legacy_ledger
        );
        assert!(
            !home.join("installed_plugins_intent.json").exists(),
            "preflight 失败不得写空 intent 标记"
        );
        let snap = computer.status().await;
        assert_eq!(snap.lifecycle, LifecycleState::Degraded);
        assert_eq!(snap.diagnostics.len(), 1, "{:?}", snap.diagnostics);
        assert_eq!(
            snap.diagnostics[0].code,
            DiagnosticCode::GovernanceStateReadFailed
        );
        assert_eq!(
            snap.diagnostics[0].operation,
            DiagnosticOperation::ReadGovernanceState
        );
        computer.shutdown().await.unwrap();
    }
}
