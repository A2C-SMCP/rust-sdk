/**
* 文件名: manager
* 作者: JQQ
* 创建日期: 2025/12/15
* 最后修改日期: 2025/12/15
* 版权: 2023 JQQ. All rights reserved.
* 依赖: tokio, async-trait, serde_json
* 描述: MCP服务器管理器，负责管理多个MCP服务器连接和工具调用路由
*/
use super::auth_error;
use super::bundle_id;
use super::http_client::HttpMCPClient;
use super::model::*;
use super::utils::client_factory;
use super::vrl_runtime::VrlRuntime;
use crate::errors::ComputerError;
use crate::oauth::{
    InMemoryOAuthCredentialStore, OAuthBeginRequest, OAuthCallback, OAuthCancellation,
    OAuthCredentialStore, OAuthError, OAuthFlow, OAuthFlowOutcome, OAuthLaunch, OAuthStatus,
};
use crate::skills::{McpResource, SkillResourceManager, SkillStagingError};
use crate::status::RuntimeStatus;
use crate::weak_registry::WeakRegistry;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc as StdArc;
use std::sync::{Arc, Weak};
use tokio::sync::{mpsc, watch, Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Computer↔MCP 连接状态确认变化通道（#308；内部，不扩展公共 `McpChangeKind`）。
type ConnectionStateSender = mpsc::UnboundedSender<(BundleId, bool)>;

/// manager → Computer 的 capability 变化信号（#322）：health give-up 撤路由后需要 bump revision。
/// 独立于 [`ConnectionStateSender`]，避免污染 #308 的连接状态语义。
type CapabilityChangedSender = mpsc::UnboundedSender<BundleId>;

/// `list_skill_resources` 单 server 翻页上限（防御非终止 cursor）/ per-server page cap for
/// `list_skill_resources` (guards a non-terminating cursor)。对标 Python `_MAX_SKILL_LIST_PAGES`。
const MAX_SKILL_LIST_PAGES: usize = 1000;

/// 单 server SKILL 全量枚举超时（#318：取代散落字面量）/ per-server SKILL enumeration timeout.
const MCP_SKILL_ENUMERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 单资源 `resources/read` 超时（#318：取代散落字面量，错误文案随之派生）。
const MCP_RESOURCE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// SKILL 资源 URI scheme 前缀 / SKILL resource URI scheme prefix。
const SKILL_URI_PREFIX: &str = "skill://";

/// 单条聚合工具的路由项 / A single aggregated-tool route entry（协议 0.3.0 `ExposedToolMapping`）。
///
/// `client:get_tools` 与 `client:tool_call` **共享同一份** `exposed_tool_name -> ExposedToolRoute` 表：前者
/// 产出 `exposed_tool_name`（键），后者按**整键查表**路由到 `bundle_id` + `original_tool_name` 调上游 MCP。
/// **禁**对 `exposed_tool_name` 做字符串 split 反解身份（`alias` 不可逆推 `original`，`bundle_id` 禁 `__` 保单射）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExposedToolRoute {
    /// 归属 MCP Server 唯一标识（路由到 `active_clients` 的键）/ owning server's BundleID（active_clients key）。
    pub bundle_id: BundleId,
    /// MCP Server 人类可读名（诊断/展示用，非路由键）/ human-readable server name（diagnostics only）。
    pub server_name: ServerName,
    /// MCP 上游注册的原始工具名（路由目标）/ upstream-registered original tool name（routing target）。
    pub original_tool_name: ToolName,
    /// 若配置了别名（仅替换工具名部分）/ configured alias if any（replaces the tool-name part only）。
    pub alias: Option<String>,
}

/// Internal result of clearing one server's OAuth state.
///
/// The public manager and [`crate::computer::Computer`] facades retain their existing `Result<()>`
/// signatures. The Computer facade consumes this richer result so it can invalidate Agent-facing
/// capability caches only when the clear actually withdrew a live data plane or stale routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OAuthClearOutcome {
    pub(crate) capability_changed: bool,
}

/// #322：`stop_all` 的分批结果——记录已发生 capability 变化（已真正停止或已 retire/撤路由）的 bundle。
///
/// 中途失败时 Computer 仍需对已停止的 bundle 标 skill 孤儿并刷新 capability。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StopAllOutcome {
    pub(crate) changed_bundles: Vec<BundleId>,
}

/// Result of rebuilding the Agent-facing tool projection.
///
/// Public refresh APIs intentionally retain their historical `Result<()>` shape. The Computer's
/// runtime notification reactor consumes this richer crate-local outcome so duplicate MCP
/// `tools/list_changed` hints do not publish false capability revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToolProjectionRefreshOutcome {
    pub(crate) projection_changed: bool,
}

/// Raw upstream observation; configuration projection is deliberately recomputed each refresh.
#[derive(Clone)]
struct CachedToolList {
    client: Weak<dyn MCPClientProtocol>,
    generation: u64,
    session_epoch: u64,
    tools: Vec<Tool>,
}

fn bump_active_client_generation(generations: &mut HashMap<BundleId, u64>, bundle_id: &BundleId) {
    let generation = generations.entry(bundle_id.clone()).or_default();
    *generation = generation.wrapping_add(1);
}

/// Deterministically withdraw one server's cached tool projection without contacting any MCP.
///
/// This is the fail-closed primitive shared by explicit OAuth clearing and the health monitor's
/// OAuth-required boundary. A full [`MCPServerManager::refresh_tool_routes`] would issue
/// `tools/list` against unrelated servers and could delay local authority revocation.
async fn withdraw_bundle_tool_routes(
    tool_routes: &RwLock<HashMap<ExposedToolName, ExposedToolRoute>>,
    disabled_tools: &RwLock<HashSet<ExposedToolName>>,
    tool_projection: &RwLock<HashMap<ExposedToolName, Value>>,
    tool_owners: &RwLock<HashMap<ExposedToolName, BundleId>>,
    bundle_id: &BundleId,
) -> bool {
    let mut routes = tool_routes.write().await;
    let mut disabled = disabled_tools.write().await;
    let mut projection = tool_projection.write().await;
    let mut owners = tool_owners.write().await;
    let names: HashSet<_> = owners
        .iter()
        .filter(|(_, owner)| *owner == bundle_id)
        .map(|(name, _)| name.clone())
        .chain(
            routes
                .iter()
                .filter(|(_, route)| route.bundle_id == *bundle_id)
                .map(|(name, _)| name.clone()),
        )
        .collect();
    let before = (routes.len(), disabled.len(), projection.len());
    routes.retain(|_, route| route.bundle_id != *bundle_id);
    disabled.retain(|name| !names.contains(name));
    projection.retain(|name, _| !names.contains(name));
    owners.retain(|_, owner| owner != bundle_id);
    before != (routes.len(), disabled.len(), projection.len())
}

/// 启动早退探查结果（#254 S1）/ Result of probing an existing active-client entry before a start。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveEntryState {
    /// 无活跃 entry / No active entry.
    Absent,
    /// 活跃 entry 的 live 状态为 `Connected`（幂等命中）/ Entry is live-connected (idempotent hit).
    Connected,
    /// 活跃 entry 已 stale，已移除并撤销路由 / Stale entry was retired and its routes were withdrawn.
    /// `routes_withdrawn` 用于 #322 失败路径的 capability revision 判定。
    Retired { routes_withdrawn: bool },
}

/// client factory 类型（#152 测试接缝）/ client factory type（test seam）。
///
/// [`MCPServerManager::start_client_by_id`] 默认用自由函数 [`client_factory`]
/// 创建真实 rmcp 客户端（stdio/sse/http）。经 [`MCPServerManager::set_client_factory`] 注入 override 后改用之——
/// **仅为 hermetic 测试**「mount→running」而设：真实 MCP 连接无法在单测复现，注入假 client（如 `MockSkillClient`）
/// 使 `connect()` 成功，方能断言 server 达 `active`。生产路径不注入（保持真实连接）。
pub type ClientFactory = StdArc<
    dyn Fn(MCPServerConfig, Option<ClientNotifyCtx>) -> StdArc<dyn MCPClientProtocol> + Send + Sync,
>;

#[derive(Debug, Clone)]
struct ServerDeclaration {
    name: ServerName,
    /// `true` when the desired config is owned by `Computer` and must be freshly rendered for
    /// every actual start/restart. Public Manager lifecycle APIs must never reuse the cached
    /// process config for these declarations.
    requires_computer_materialization: bool,
}

/// MCP服务器管理器 / MCP server manager
///
/// **身份键 = `bundle_id`（协议 0.3.0，rust-sdk#117）**：`servers_config` / `active_clients` / `retry_counts`
/// 均以 [`BundleId`] 为键（no-double-open 去重、同名跨源 server 共存）。**#141/R4：公开生命周期方法
/// （`start_client_by_id` / `stop_client_by_id` / `remove_server_by_id` / `get_window_detail` 等）一律收
/// `&BundleId`**——管理器内**不再做名解析**（旧 `bundle_id_for_name` 的名未命中→静默 `Ok` 正是
/// `stop` 假回执的来源）。人类可读名→bundle_id 的启发式只存在于 CLI 的 `resolve_target`，库层不参与。
/// `bundle_id` 由 [`bundle_id`] 在管理器内**从所持 config 计算一次**——避免 raw/rendered 连接身份漂移
/// 致的 bundle_id 不一致。
///
/// 幂等方法（`stop_client_by_id` / `remove_server_by_id`）返回 `bool` 而非 `()`：缺席键不报错，但**必须
/// 如实回报「什么都没做」**，否则调用方（CLI）会把拼错的 target 打成 ✅。
///
/// **对外标识一律 `bundle_id`**：desktop `window://` 分组（#118）与 skill `skill://` 枚举/物化（#127）均以
/// `bundle_id` 标注——协议 §身份正交性规定 `name` 是纯 display、允许碰撞、永不做键。唯一仍与 `bundle_id`
/// **正交**的是 `window://` / `skill://` URI 里的 **host** 段：它由 MCP Server 自选，A2C 透传不解释。
///
/// `Clone`（#178）：全部字段均为 `Arc` / `watch::Sender` / `Option<Arc<..>>`，克隆廉价且共享同一底层状态；
/// `lifecycle_locks` 的 `Arc<WeakRegistry<..>>` 克隆共享同一注册表——同 bundle 挂载串行化语义必须跨克隆共享。
#[derive(Clone)]
pub struct MCPServerManager {
    /// Current materialized process configurations. Raw `${input:*}` declarations are owned by
    /// `Computer` and never enter this map.
    servers_config: Arc<RwLock<HashMap<BundleId, MCPServerConfig>>>,
    /// Minimal desired-state metadata used for status/removal before the first materialization.
    server_declarations: Arc<RwLock<HashMap<BundleId, ServerDeclaration>>>,
    /// 活动客户端映射（键 = `bundle_id`）/ Active client mapping keyed by bundle_id。
    active_clients: Arc<RwLock<HashMap<BundleId, StdArc<dyn MCPClientProtocol>>>>,
    /// Per-bundle epochs for active-client mutations, including same-Arc remove/reinsert (ABA).
    active_client_generations: Arc<RwLock<HashMap<BundleId, u64>>>,
    /// 已接受的启动意图；不因 OAuth 尚未授权或连接失败而丢失。
    activation_intents: Arc<RwLock<HashSet<BundleId>>>,
    /// 最近一次数据面连接状态；与 `activation_intents` 正交。
    connection_states: Arc<RwLock<HashMap<BundleId, MCPServerConnectionState>>>,
    /// 聚合工具路由表：`exposed_tool_name -> ExposedToolRoute`（get_tools 与 tool_call 共享，单射整键查表）。
    tool_routes: Arc<RwLock<HashMap<ExposedToolName, ExposedToolRoute>>>,
    /// Last committed Agent-facing tool definitions, keyed by exposed name.
    ///
    /// This is a change-detection snapshot, not the serving source: `list_available_tools` still
    /// obtains fresh definitions from each active MCP server. Keeping the complete serialized Tool
    /// catches schema/description/meta changes that route-name or count comparisons miss.
    tool_projection: Arc<RwLock<HashMap<ExposedToolName, Value>>>,
    /// Explicit ownership for projection and disabled names; exposed names are not reversible IDs.
    tool_owners: Arc<RwLock<HashMap<ExposedToolName, BundleId>>>,
    /// 禁用工具集合（键 = `exposed_tool_name`）/ Disabled tools set keyed by exposed_tool_name。
    disabled_tools: Arc<RwLock<HashSet<ExposedToolName>>>,
    /// Serialize full projection rebuilds; lifecycle revocation never takes this lock.
    tool_route_refresh_lock: Arc<Mutex<()>>,
    tool_list_cache: Arc<Mutex<HashMap<BundleId, CachedToolList>>>,
    // Synchronous state callbacks fence in-flight observations before returning to the transport.
    tool_session_epochs: Arc<std::sync::Mutex<HashMap<BundleId, u64>>>,
    /// 自动重连标志 / Auto reconnect flag
    auto_reconnect: Arc<RwLock<bool>>,
    /// 自动连接标志 / Auto connect flag
    auto_connect: Arc<RwLock<bool>>,
    /// 状态变化通知器 / State change notifier
    state_notifier: watch::Sender<ManagerState>,
    /// 健康检查配置 / Health check configuration
    health_check_config: Arc<RwLock<HealthCheckConfig>>,
    /// 重连策略 / Reconnect policy
    reconnect_policy: Arc<RwLock<ReconnectPolicy>>,
    /// 健康监控任务句柄 / Health monitor task handle
    health_monitor_handle: Arc<RwLock<Option<tokio::task::JoinHandle<()>>>>,
    /// 重试计数器（`bundle_id` -> 重试次数）/ Retry counters (bundle_id -> retry count)
    retry_counts: Arc<RwLock<HashMap<BundleId, u32>>>,
    /// MCP 运行期变化通知发送端（#106）/ runtime MCP change-notification sender。
    ///
    /// 由 `Computer::boot_up` 在**客户端启动前**经 [`set_change_sender`](Self::set_change_sender) 注入；
    /// [`start_client`](Self::start_client) 据此为每个新客户端构造 [`ClientNotifyCtx`]，使 stdio/sse/http
    /// 三传输的服务器主动通知（tools/resources list_changed / resource updated）能上报给 Computer 消费者任务。
    /// 未注入（None）时客户端不转发通知，行为与历史一致。
    change_tx: Arc<RwLock<Option<mpsc::UnboundedSender<McpServerNotification>>>>,
    /// Computer↔MCP 传输层连接状态确认变化（#308）内部通道：`(bundle_id, connected)`。
    ///
    /// **不**扩展公共 [`McpChangeKind`]（0.5.2 patch 不得破坏下游穷尽 match）；由 Computer 的
    /// 单消费者任务与变化通知一起 `select!` 消费。
    connection_tx: Arc<RwLock<Option<ConnectionStateSender>>>,
    /// manager → Computer 的 capability 变化信号（#322）：health give-up 撤路由后发 bundle_id。
    capability_tx: Arc<RwLock<Option<CapabilityChangedSender>>>,
    /// client factory override（#152 测试接缝）/ client factory override（test seam）。
    ///
    /// `None` → [`start_client_by_id`](Self::start_client_by_id) 用真实 [`client_factory`]；
    /// `Some` → 用注入的 factory（hermetic 测试注入假 client）。详见 [`ClientFactory`]。
    client_factory_override: Arc<RwLock<Option<ClientFactory>>>,
    /// HTTP OAuth clients are retained even when the initial MCP handshake requires authorization.
    oauth_clients: Arc<RwLock<HashMap<BundleId, Arc<HttpMCPClient>>>>,
    /// One host-injected keyed store shared by every OAuth MCP managed by this instance.
    oauth_credential_store: Arc<dyn OAuthCredentialStore>,
    /// Optional Computer-owned event sink for OAuth status transitions.
    runtime_status: Option<Arc<RuntimeStatus>>,
    #[cfg(test)]
    test_http_root_certificates: Arc<RwLock<Vec<reqwest::Certificate>>>,
    /// Serialize start/stop/update for each server identity without blocking unrelated servers.
    lifecycle_locks: Arc<WeakRegistry<BundleId, Mutex<()>>>,
}

/// #186 回调断环用的**弱投影锚点集**：闭包只持 `Weak`，使 `manager → client → callback` 的强引用环
/// 在回调侧断开（#106 Weak 断环先例的字段级形态）；spawn 任务 upgrade 失败（manager 已 drop）即 no-op。
#[derive(Clone)]
struct ProjectionAnchors {
    runtime_status: Option<Weak<RuntimeStatus>>,
    server_declarations: Weak<RwLock<HashMap<BundleId, ServerDeclaration>>>,
    servers_config: Weak<RwLock<HashMap<BundleId, MCPServerConfig>>>,
    activation_intents: Weak<RwLock<HashSet<BundleId>>>,
    connection_states: Weak<RwLock<HashMap<BundleId, MCPServerConnectionState>>>,
    active_clients: Weak<RwLock<HashMap<BundleId, StdArc<dyn MCPClientProtocol>>>>,
    /// #322 review：自然死亡收敛后向 Computer 发连接确认 false（skills 标孤儿）。
    connection_tx: Weak<RwLock<Option<ConnectionStateSender>>>,
}

/// 管理器状态 / Manager state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerState {
    /// 未初始化 / Uninitialized
    Uninitialized,
    /// 已初始化 / Initialized
    Initialized,
    /// 运行中 / Running
    Running,
    /// 错误状态 / Error
    Error,
}

impl MCPServerManager {
    fn lifecycle_lock(&self, bundle_id: &BundleId) -> Arc<Mutex<()>> {
        self.lifecycle_locks
            .get_or_insert_with(bundle_id.clone(), || Mutex::new(()))
    }

    #[cfg(test)]
    fn lifecycle_registry_len(&self) -> usize {
        self.lifecycle_locks.len()
    }

    pub(crate) async fn is_client_active(&self, bundle_id: &BundleId) -> bool {
        self.active_clients.read().await.contains_key(bundle_id)
    }

    /// #322 测试/诊断观测接缝：返回 manager remembered 连接状态（不做 live 投影）。
    #[doc(hidden)]
    pub async fn remembered_connection_state(
        &self,
        bundle_id: &BundleId,
    ) -> Option<MCPServerConnectionState> {
        self.connection_states.read().await.get(bundle_id).copied()
    }

    /// 创建新的管理器 / Create new manager
    pub fn new() -> Self {
        let (state_tx, _) = watch::channel(ManagerState::Uninitialized);

        Self {
            servers_config: Arc::new(RwLock::new(HashMap::new())),
            server_declarations: Arc::new(RwLock::new(HashMap::new())),
            active_clients: Arc::new(RwLock::new(HashMap::new())),
            active_client_generations: Arc::new(RwLock::new(HashMap::new())),
            activation_intents: Arc::new(RwLock::new(HashSet::new())),
            connection_states: Arc::new(RwLock::new(HashMap::new())),
            tool_routes: Arc::new(RwLock::new(HashMap::new())),
            tool_projection: Arc::new(RwLock::new(HashMap::new())),
            tool_owners: Arc::new(RwLock::new(HashMap::new())),
            disabled_tools: Arc::new(RwLock::new(HashSet::new())),
            tool_route_refresh_lock: Arc::new(Mutex::new(())),
            tool_list_cache: Arc::new(Mutex::new(HashMap::new())),
            tool_session_epochs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            auto_reconnect: Arc::new(RwLock::new(true)),
            auto_connect: Arc::new(RwLock::new(false)),
            state_notifier: state_tx,
            health_check_config: Arc::new(RwLock::new(HealthCheckConfig::default())),
            reconnect_policy: Arc::new(RwLock::new(ReconnectPolicy::default())),
            health_monitor_handle: Arc::new(RwLock::new(None)),
            retry_counts: Arc::new(RwLock::new(HashMap::new())),
            change_tx: Arc::new(RwLock::new(None)),
            connection_tx: Arc::new(RwLock::new(None)),
            capability_tx: Arc::new(RwLock::new(None)),
            client_factory_override: Arc::new(RwLock::new(None)),
            oauth_clients: Arc::new(RwLock::new(HashMap::new())),
            oauth_credential_store: Arc::new(InMemoryOAuthCredentialStore::default()),
            runtime_status: None,
            #[cfg(test)]
            test_http_root_certificates: Arc::new(RwLock::new(Vec::new())),
            lifecycle_locks: Arc::new(WeakRegistry::default()),
        }
    }

    /// 使用自定义配置创建管理器 / Create manager with custom configuration
    pub fn with_config(
        health_check_config: HealthCheckConfig,
        reconnect_policy: ReconnectPolicy,
    ) -> Self {
        let (state_tx, _) = watch::channel(ManagerState::Uninitialized);

        Self {
            servers_config: Arc::new(RwLock::new(HashMap::new())),
            server_declarations: Arc::new(RwLock::new(HashMap::new())),
            active_clients: Arc::new(RwLock::new(HashMap::new())),
            active_client_generations: Arc::new(RwLock::new(HashMap::new())),
            activation_intents: Arc::new(RwLock::new(HashSet::new())),
            connection_states: Arc::new(RwLock::new(HashMap::new())),
            tool_routes: Arc::new(RwLock::new(HashMap::new())),
            tool_projection: Arc::new(RwLock::new(HashMap::new())),
            tool_owners: Arc::new(RwLock::new(HashMap::new())),
            disabled_tools: Arc::new(RwLock::new(HashSet::new())),
            tool_route_refresh_lock: Arc::new(Mutex::new(())),
            tool_list_cache: Arc::new(Mutex::new(HashMap::new())),
            tool_session_epochs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            auto_reconnect: Arc::new(RwLock::new(reconnect_policy.enabled)),
            auto_connect: Arc::new(RwLock::new(false)),
            state_notifier: state_tx,
            health_check_config: Arc::new(RwLock::new(health_check_config)),
            reconnect_policy: Arc::new(RwLock::new(reconnect_policy)),
            health_monitor_handle: Arc::new(RwLock::new(None)),
            retry_counts: Arc::new(RwLock::new(HashMap::new())),
            change_tx: Arc::new(RwLock::new(None)),
            connection_tx: Arc::new(RwLock::new(None)),
            capability_tx: Arc::new(RwLock::new(None)),
            client_factory_override: Arc::new(RwLock::new(None)),
            oauth_clients: Arc::new(RwLock::new(HashMap::new())),
            oauth_credential_store: Arc::new(InMemoryOAuthCredentialStore::default()),
            runtime_status: None,
            #[cfg(test)]
            test_http_root_certificates: Arc::new(RwLock::new(Vec::new())),
            lifecycle_locks: Arc::new(WeakRegistry::default()),
        }
    }

    /// Create a manager with a host-provided keyed OAuth credential store.
    ///
    /// The store is runtime state and is never serialized into MCP configuration.
    pub fn with_oauth_credential_store(store: Arc<dyn OAuthCredentialStore>) -> Self {
        Self {
            oauth_credential_store: store,
            ..Self::new()
        }
    }

    pub(crate) fn with_runtime_status(mut self, events: Arc<RuntimeStatus>) -> Self {
        self.runtime_status = Some(events);
        self
    }

    /// 获取状态通知器 / Get state notifier
    pub fn get_state_notifier(&self) -> watch::Receiver<ManagerState> {
        self.state_notifier.subscribe()
    }

    /// 注入 MCP 运行期变化通知发送端（#106）/ inject the runtime MCP change-notification sender。
    ///
    /// 必须在 [`start_client_by_id`](Self::start_client_by_id) / [`start_all`](Self::start_all) **之前**调用，才能让随后
    /// 创建的客户端携带 [`ClientNotifyCtx`]。已激活客户端不追溯注入（对齐"启动前接线"约定）。
    pub async fn set_change_sender(&self, tx: mpsc::UnboundedSender<McpServerNotification>) {
        *self.change_tx.write().await = Some(tx);
    }

    /// 注入连接状态确认变化发送端（#308；内部通道，不扩展公共 [`McpChangeKind`]）。
    pub(crate) async fn set_connection_sender(&self, tx: ConnectionStateSender) {
        *self.connection_tx.write().await = Some(tx);
    }

    /// 注入 capability 变化发送端（#322；内部通道，health give-up 撤路由后通知 Computer）。
    pub(crate) async fn set_capability_sender(&self, tx: CapabilityChangedSender) {
        *self.capability_tx.write().await = Some(tx);
    }

    /// 注入 client factory override（#152 测试接缝）/ inject a client factory override（test seam）。
    ///
    /// `None`（默认）→ [`start_client_by_id`](Self::start_client_by_id) 用真实
    /// [`client_factory`]；`Some` → 改用注入 factory（hermetic 测试用）。须在
    /// `start_client_by_id` / `start_all` **之前**调用（已激活客户端不追溯）。详见 [`ClientFactory`]。
    pub async fn set_client_factory(&self, factory: Option<ClientFactory>) {
        *self.client_factory_override.write().await = factory;
    }

    /// 按 config + 通知接缝创建客户端：override 优先，否则真实 [`client_factory`]（#152）/ make a client.
    fn make_client(
        &self,
        config: MCPServerConfig,
        notify: Option<ClientNotifyCtx>,
    ) -> StdArc<dyn MCPClientProtocol> {
        match self.client_factory_override.try_read() {
            Ok(guard) => match guard.as_ref() {
                Some(factory) => factory(config, notify),
                None => client_factory(config, notify),
            },
            // 仅 async 上下文写（set_client_factory）；start 路径无写竞争 → 立即重读真实 factory。
            Err(_) => client_factory(config, notify),
        }
    }

    /// 为指定 server 构造通知上报接缝（发送端已注入时）/ build a per-client notify seam if a sender is set。
    ///
    /// 以 `bundle_id`（server 唯一身份）打来源标签（#127）——消费侧的定向重挂据此寻址。
    async fn notify_ctx_for(&self, bundle_id: &BundleId) -> Option<ClientNotifyCtx> {
        self.change_tx
            .read()
            .await
            .as_ref()
            .map(|tx| ClientNotifyCtx {
                bundle_id: bundle_id.clone(),
                tx: tx.clone(),
            })
    }

    /// 更新管理器状态 / Update manager state
    async fn update_state(&self, state: ManagerState) {
        let _ = self.state_notifier.send(state);
    }

    /// 解析出恒有值的 `bundle_id`：显式配置值优先，否则缺省生成。**在管理器内从所持 config 计算**，避免
    /// raw/rendered 漂移。
    ///
    /// #130：**不再校验显式值**——[`BundleId`] 构造即校验（`mcp.json` 里的畸形 `bundleId` 在 serde 反序列化的
    /// **字段级**即判废，由 `settings::mcp_config::validate_server` 逐-server 降级；程序化构造亦拿不到非法
    /// `BundleId`）⇒ 本函数**无从**收到非法值，故由 `Result` 收敛为**不可失败**。
    fn resolve_key(config: &MCPServerConfig) -> BundleId {
        bundle_id::resolve_bundle_id(config)
    }

    // #141/R4：name→bundle_id 的桥 `bundle_id_for_name` / `active_client_key` **已删除**——库层公开 API 一律收
    // `bundle_id`（消歧的字典序最小 + 碰撞路由是同名歧义的根源）。人机面 name→身份的解析归 CLI `resolve_target`
    // （源 `list_mcp_servers_with_metadata`，多命中列候选、0 命中且合法 id 当 id、否则报错），不再进库层。

    /// 初始化管理器 / Initialize manager.
    ///
    /// Configs passed directly to the standalone manager are treated as already materialized. A
    /// `Computer` initializes an empty manager and registers only declaration metadata; its raw
    /// configs remain outside this layer until an actual start/restart.
    ///
    /// **no-double-open（加载期 first-wins）**：按传入顺序解析每个 server 的 `bundle_id`，重复 `bundle_id`
    /// （无论 connection config 是否相同）仅保留**第一个**，其余作 **Computer 本地配置诊断**（结构化 WARN，
    /// **非协议错误码**，协议 §config-diagnostics）。
    ///
    /// #130：「显式非法 `bundle_id` 作诊断跳过」的分支**已前移**——非法值在 `mcp.json` 反序列化的字段级即被
    /// [`BundleId`] 判废，由 `settings::mcp_config::validate_server` 逐-server drop + 记错（整份文件仍不 abort），
    /// 故到不了这里。「不硬失败整批 boot」的语义不变，只是判废点更早、更响亮。
    pub async fn initialize(&self, servers: Vec<MCPServerConfig>) -> Result<(), ComputerError> {
        // 停止所有现有客户端 / Stop all existing clients
        self.stop_all().await?;

        // 清空所有状态 / Clear all state
        self.clear_all().await?;

        // 添加新配置（按 bundle_id 去重，first-wins + 诊断）/ Add configs, deduped by bundle_id (first-wins)。
        {
            let mut configs = self.servers_config.write().await;
            for server in servers {
                let bid = Self::resolve_key(&server);
                match configs.entry(bid.clone()) {
                    std::collections::hash_map::Entry::Occupied(existing) => {
                        // no-double-open：重复 bundle_id，保留 config 顺序第一个（本地配置诊断，非协议错误码）。
                        warn!(
                            bundle_id = %bid,
                            kept = %existing.get().name(),
                            dropped = %server.name(),
                            "duplicate bundle_id at load; keeping first (no-double-open config diagnostic)"
                        );
                    }
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(server);
                    }
                }
            }
        }
        {
            let configs = self.servers_config.read().await;
            let mut declarations = self.server_declarations.write().await;
            declarations.extend(configs.iter().map(|(bundle_id, config)| {
                (
                    bundle_id.clone(),
                    ServerDeclaration {
                        name: config.name().to_string(),
                        requires_computer_materialization: false,
                    },
                )
            }));
        }

        // 刷新工具路由 / Refresh tool routes
        self.refresh_structural_tool_routes().await?;

        // 更新状态 / Update state
        self.update_state(ManagerState::Initialized).await;

        info!("Manager initialized successfully");
        Ok(())
    }

    /// 添加或更新服务器配置 / Add or update server configuration
    ///
    /// **no-double-open（运行期 update-in-place）**：按解析出的 `bundle_id` **原地更新**（`name` 可变、
    /// `bundle_id` 稳定），传入已存在的 `bundle_id` 不算冲突。
    ///
    /// #130：显式非法 `bundle_id` 已无从抵达（[`BundleId`] 构造即校验），故此处不再有该拒绝分支。
    pub async fn add_or_update_server(&self, config: MCPServerConfig) -> Result<(), ComputerError> {
        let bundle_id = Self::resolve_key(&config);
        let lifecycle = self.lifecycle_lock(&bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;

        // 配置更新应保留控制面的启动意图，即使数据面正等待 OAuth。
        let was_started = self.activation_intents.read().await.contains(&bundle_id);
        let had_active_entry = self.active_clients.read().await.contains_key(&bundle_id);
        // #254 复审：门控看 **live state**，不看成员关系——健康重连失败遗留的 stale entry
        // （live Disconnected）不得再以「is started」阻止配置更新。`state()` 在锁外调用。
        let live_connected = {
            let client = { self.active_clients.read().await.get(&bundle_id).cloned() };
            client.is_some_and(|client| client.state() == ClientState::Connected)
        };

        if live_connected {
            let auto_reconnect = *self.auto_reconnect.read().await;
            if !auto_reconnect {
                return Err(ComputerError::InvalidConfiguration(format!(
                    "Server {} (bundle_id={}) is started. Stop it before updating config",
                    config.name(),
                    bundle_id
                )));
            }
        }

        // Atomically retire the old OAuth capability before any fallible MCP stop. Callback
        // facades can no longer reacquire or recreate this client while replacement is in flight.
        let replaced_oauth = self.oauth_clients.write().await.remove(&bundle_id);
        if let Some(client) = replaced_oauth {
            client
                .cancel_and_drain_oauth_flow()
                .await
                .map_err(|error| {
                    ComputerError::ConnectionError(format!("failed to drain OAuth flow: {error}"))
                })?;
        }
        if had_active_entry {
            // 含 stale entry：先清退数据面（inner 会在 fallible refresh 之前收敛 remembered）。
            self.disconnect_client_by_id_inner(&bundle_id).await?;
        }

        // 更新配置（原地更新：同 bundle_id 覆盖）/ Update configuration (update-in-place by bundle_id)
        {
            let mut configs = self.servers_config.write().await;
            configs.insert(bundle_id.clone(), config.clone());
        }
        self.server_declarations.write().await.insert(
            bundle_id.clone(),
            ServerDeclaration {
                name: config.name().to_string(),
                requires_computer_materialization: false,
            },
        );

        // 检查是否需要自动连接 / Check if need auto connect
        let auto_connect = *self.auto_connect.read().await;
        if live_connected || auto_connect {
            self.start_client_by_id_inner(&bundle_id).await?;
        } else if was_started {
            // Replacing an authorization-blocked server must retire the old OAuth capability
            // without synchronously starting another provider transaction. Activation remains
            // explicit and observable, while the new config has no live data-plane connection.
            self.connection_states
                .write()
                .await
                .insert(bundle_id.clone(), MCPServerConnectionState::Disconnected);
        }
        self.fire_projected_if_changed(&bundle_id).await;

        // 刷新工具路由 / Refresh tool routes
        self.refresh_structural_tool_routes().await?;

        Ok(())
    }

    /// 移除服务器配置（**bundle_id 寻址**，协议 §身份 MUST 用 bundle_id）；返回**是否真的移除** / remove by identity。
    ///
    /// 直接按身份键操作，**无** name→bundle_id 桥的歧义（对齐 Python `aremove_server(bundle_id)`）。
    ///
    /// #141/R4：形参由 `&str` 收敛为 `&BundleId`（库层公开 API 一律收身份），顺带消灭「非法串 → `refresh + Ok(())`
    /// 静默成功」这一与本 Issue 同形的假回执残留（非法值现在**构造不出** `BundleId`，在类型层即被拦）。
    /// 未注册的合法身份键 → 幂等 no-op 但如实返回 `false`（供调用方打真实回执）。
    pub async fn remove_server_by_id(&self, bundle_id: &BundleId) -> Result<bool, ComputerError> {
        self.remove_server_by_id_with_outcome(bundle_id).await.0
    }

    /// #322：与 [`Self::remove_server_by_id`] 同语义，额外返回 `capability_changed`——
    /// stop 失败但已撤路由/移除活跃 client 时 Computer 仍需 bump capability。
    pub(crate) async fn remove_server_by_id_with_outcome(
        &self,
        bundle_id: &BundleId,
    ) -> (Result<bool, ComputerError>, bool) {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        let exists = self.is_known_bundle(bundle_id).await;
        if !exists {
            return match self.refresh_structural_tool_routes().await {
                Ok(()) => (Ok(false), false),
                Err(error) => (Err(error), false),
            };
        }

        // Retire OAuth before a fallible transport stop so removal always cancels a pending flow.
        let removed_oauth = self.oauth_clients.write().await.remove(bundle_id);
        if let Some(client) = removed_oauth {
            if let Err(error) = client.cancel_and_drain_oauth_flow().await {
                let error =
                    ComputerError::ConnectionError(format!("failed to drain OAuth flow: {error}"));
                return (Err(error), false);
            }
        }

        // 停止客户端（按 bundle_id）/ Stop client (by bundle_id)
        let (stop_result, stop_changed) =
            self.stop_client_by_id_inner_with_outcome(bundle_id).await;
        if let Err(error) = stop_result {
            // 失败但可能已撤路由/移除活跃 client：把 capability_changed 带回落上抛。
            return (Err(error), stop_changed);
        }

        // 移除配置 / Remove configuration
        {
            let mut configs = self.servers_config.write().await;
            configs.remove(bundle_id);
        }
        self.server_declarations.write().await.remove(bundle_id);
        self.connection_states.write().await.remove(bundle_id);
        // 刷新工具路由 / Refresh tool routes
        if let Err(error) = self.refresh_structural_tool_routes().await {
            return (Err(error), true);
        }

        (Ok(true), stop_changed)
    }

    /// 启动所有启用的服务器 / Start all enabled servers
    pub async fn start_all(&self) -> Result<(), ComputerError> {
        // 直接取身份键（bundle_id）迭代，避免逐个 name→bundle_id 解析。
        let bundle_ids: Vec<BundleId> = {
            let configs = self.servers_config.read().await;
            configs
                .iter()
                .filter(|(_, config)| !config.disabled())
                .map(|(bid, _)| bid.clone())
                .collect()
        };

        for bundle_id in bundle_ids {
            self.start_client_by_id(&bundle_id).await?;
        }

        // 更新状态 / Update state
        self.update_state(ManagerState::Running).await;

        info!("All servers started successfully");
        Ok(())
    }

    /// 启动单个客户端（**身份键寻址**）/ Start single client (bundle_id-addressed)。
    ///
    /// #141/R4：删除 name 寻址的 `start_client`——库层公开 API 一律收 `bundle_id`；name→身份的解析归 CLI
    /// `resolve_target`（未知即报错，不再 `Unknown server` 混淆同名歧义）。
    pub async fn start_client_by_id(&self, bundle_id: &BundleId) -> Result<(), ComputerError> {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        self.ensure_public_lifecycle_allowed(bundle_id, "start")
            .await?;
        self.start_client_by_id_inner(bundle_id).await
    }

    async fn ensure_public_lifecycle_allowed(
        &self,
        bundle_id: &BundleId,
        operation: &str,
    ) -> Result<(), ComputerError> {
        let requires_computer_materialization = self
            .server_declarations
            .read()
            .await
            .get(bundle_id)
            .is_some_and(|declaration| declaration.requires_computer_materialization);
        if requires_computer_materialization {
            return Err(ComputerError::InvalidConfiguration(format!(
                "Server bundle_id {bundle_id} is Computer-owned; {operation} it through Computer for fresh materialization"
            )));
        }
        Ok(())
    }

    /// 探查并清退 stale 活跃 entry（#254 S1）。
    ///
    /// 启动幂等判定一律看 **live state**（[`MCPClientProtocol::state`]），不看 `active_clients` 成员关系：
    /// 健康重连失败会留下 live=`Disconnected`、remembered=`Error` 的死 entry，成员早退会谎报成功。
    ///
    /// 清退顺序：remove + generation bump 在 `active_clients` 写锁内完成；**释放写锁后**才 withdraw 路由——
    /// 路由刷新的提交锁序是 tool 四表 → `active_clients.read()`（[`Self::refresh_tool_routes_observations`]），
    /// 持 `active_clients.write()` 等 tool 锁会 ABBA（既有 OAuth health 分支同样先 drop 再 withdraw）。
    ///
    /// 本 helper **不 fire、不改 remembered**：调用点随后写 `Connecting` 并 fire（或 stop 已在更早处
    /// 发布 `Stopped`），保证事件流与快照同源。
    async fn inspect_and_retire_stale_active_client(
        &self,
        bundle_id: &BundleId,
    ) -> ActiveEntryState {
        loop {
            let client = {
                let clients = self.active_clients.read().await;
                clients.get(bundle_id).cloned()
            };
            let Some(client) = client else {
                return ActiveEntryState::Absent;
            };
            // `state()` 的 try_read 失败会走 block_in_place —— 必须在任何 manager 锁之外调用。
            if client.state() == ClientState::Connected {
                return ActiveEntryState::Connected;
            }

            let retired = {
                let mut clients = self.active_clients.write().await;
                if !clients
                    .get(bundle_id)
                    .is_some_and(|current| StdArc::ptr_eq(current, &client))
                {
                    // 并发替换（如 `clear_all` 不经 per-bundle lifecycle 锁）：重新探查，避免双启动。
                    false
                } else {
                    clients.remove(bundle_id);
                    let mut generations = self.active_client_generations.write().await;
                    bump_active_client_generation(&mut generations, bundle_id);
                    true
                }
            };
            if !retired {
                continue;
            }

            let routes_withdrawn = withdraw_bundle_tool_routes(
                &self.tool_routes,
                &self.disabled_tools,
                &self.tool_projection,
                &self.tool_owners,
                bundle_id,
            )
            .await;
            return ActiveEntryState::Retired { routes_withdrawn };
        }
    }

    /// Start from a freshly materialized configuration while preserving idempotent-start semantics.
    ///
    /// The per-server lifecycle lock is held before deciding whether materialization is needed, so
    /// concurrent starts cannot invoke an input resolver more than once for the same actual start.
    /// 保留既有签名供测试使用；生产路径（Computer）改用 `_with_outcome` 版本（#322）。
    #[allow(dead_code)]
    pub(crate) async fn start_client_by_id_materialized<F, Fut>(
        &self,
        bundle_id: &BundleId,
        disabled: bool,
        materialize: F,
    ) -> Result<bool, ComputerError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<MCPServerConfig, ComputerError>>,
    {
        self.start_client_by_id_materialized_with_outcome(bundle_id, disabled, materialize)
            .await
            .0
    }

    /// #322：与 [`Self::start_client_by_id_materialized`] 同语义，额外返回 `capability_changed`。
    /// 失败但已撤路由（stale 清退 / connect 失败 / 激活后 refresh 失败）时为 `true`，供 Computer
    /// 在失败路径补 bump capability revision；幂等命中与早退失败为 `false`。
    pub(crate) async fn start_client_by_id_materialized_with_outcome<F, Fut>(
        &self,
        bundle_id: &BundleId,
        disabled: bool,
        materialize: F,
    ) -> (Result<bool, ComputerError>, bool)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<MCPServerConfig, ComputerError>>,
    {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;

        if !self.is_known_bundle(bundle_id).await {
            return (
                Err(ComputerError::InvalidConfiguration(format!(
                    "Unknown server bundle_id: {bundle_id}"
                ))),
                false,
            );
        }
        // #254 S1：幂等命中只看 **live state**（Connected）。stale entry 不在此清退——retire 会改变
        // `project_one` 的 live→remembered 回退（Disconnected → Error），而下面 materialize / OAuth
        // retire / 配置替换均可失败；若提前清退且随后失败，事件流会停留在旧投影、破坏 #186 resync。
        // 清退推后到 `start_client_by_id_inner`（materialize 之后），其后紧接着写 Connecting + fire。
        let live_entry = {
            let clients = self.active_clients.read().await;
            clients.get(bundle_id).cloned()
        };
        if live_entry.is_some_and(|client| client.state() == ClientState::Connected) {
            return (Ok(false), false);
        }
        if disabled {
            return (
                Err(ComputerError::InvalidConfiguration(format!(
                    "Cannot start disabled server: {bundle_id}"
                ))),
                false,
            );
        }

        let config = match materialize().await {
            Ok(config) => config,
            Err(error) => return (Err(error), false),
        };
        if let Err(error) = self.retire_oauth_client(bundle_id).await {
            return (Err(error), false);
        }
        if let Err(error) = self.replace_materialized_config(bundle_id, config).await {
            return (Err(error), false);
        }
        let (result, capability_changed) =
            self.start_client_by_id_inner_with_outcome(bundle_id).await;
        match result {
            Ok(()) => (Ok(true), capability_changed),
            Err(error) => (Err(error), capability_changed),
        }
    }

    async fn replace_materialized_config(
        &self,
        bundle_id: &BundleId,
        config: MCPServerConfig,
    ) -> Result<(), ComputerError> {
        let resolved = Self::resolve_key(&config);
        if &resolved != bundle_id {
            return Err(ComputerError::InvalidConfiguration(format!(
                "materialized config identity changed from {bundle_id} to {resolved}"
            )));
        }
        self.servers_config
            .write()
            .await
            .insert(bundle_id.clone(), config.clone());
        let mut declarations = self.server_declarations.write().await;
        declarations
            .entry(bundle_id.clone())
            .and_modify(|declaration| declaration.name = config.name().to_string())
            .or_insert_with(|| ServerDeclaration {
                name: config.name().to_string(),
                requires_computer_materialization: true,
            });
        Ok(())
    }

    async fn retire_oauth_client(&self, bundle_id: &BundleId) -> Result<(), ComputerError> {
        if let Some(client) = self.oauth_clients.write().await.remove(bundle_id) {
            client
                .cancel_and_drain_oauth_flow()
                .await
                .map_err(|error| {
                    ComputerError::ConnectionError(format!("failed to drain OAuth flow: {error}"))
                })?;
        }
        Ok(())
    }

    async fn start_client_by_id_inner(&self, bundle_id: &BundleId) -> Result<(), ComputerError> {
        self.start_client_by_id_inner_with_outcome(bundle_id)
            .await
            .0
    }

    /// #322：启动主体，额外返回 `capability_changed`（stale 清退 / 失败撤路由 / 激活后 refresh 失败）。
    async fn start_client_by_id_inner_with_outcome(
        &self,
        bundle_id: &BundleId,
    ) -> (Result<(), ComputerError>, bool) {
        // 获取配置 / Get configuration
        let config = {
            let configs = self.servers_config.read().await;
            configs.get(bundle_id).cloned()
        };

        let config = match config {
            Some(config) => config,
            None if self
                .server_declarations
                .read()
                .await
                .contains_key(bundle_id) => {
                return (
                    Err(ComputerError::InvalidConfiguration(format!(
                        "Server bundle_id {bundle_id} has no materialized config; start it through Computer"
                    ))),
                    false,
                )
            }
            None => {
                return (
                    Err(ComputerError::InvalidConfiguration(format!(
                        "Unknown server bundle_id: {bundle_id}"
                    ))),
                    false,
                )
            }
        };

        let server_name = config.name().to_string();
        if config.disabled() {
            return (
                Err(ComputerError::InvalidConfiguration(format!(
                    "Cannot start disabled server: {}",
                    server_name
                ))),
                false,
            );
        }

        // `start` first records the accepted control-plane intent. A subsequent OAuth challenge
        // or transport error changes only the orthogonal connection state.
        self.activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        // #186：激活意图是「已提交」状态之一部分；此刻 live/remembered 均缺失 → 投影 (Started, Disconnected)。
        self.fire_projected_if_changed(bundle_id).await;

        // 检查是否已连接 / Check if already connected
        // 读 guard 须先放再 fire：#186 投影发布会重读 `active_clients`，持读锁跨 fire 与他任务
        // 排队的写锁构成 ABBA 死锁（同「fire 不得在 manager 锁内调用」不变量）。
        // #254 S1：以 live state 为准——Connected 才是幂等命中；stale（如健康重连失败遗留的
        // Disconnected entry）先移除 + generation bump + 撤路由，再走下面的真实启动。
        let mut capability_changed = false;
        match self.inspect_and_retire_stale_active_client(bundle_id).await {
            ActiveEntryState::Connected => {
                self.connection_states
                    .write()
                    .await
                    .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
                self.fire_projected_if_changed(bundle_id).await;
                return (Ok(()), false); // 已经启动 / Already started
            }
            ActiveEntryState::Absent => {}
            ActiveEntryState::Retired { routes_withdrawn } => {
                capability_changed |= routes_withdrawn;
            }
        }

        self.connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connecting);
        self.fire_projected_if_changed(bundle_id).await;

        // 创建客户端（注入通知上报接缝，用 **bundle_id** 打来源标签——消费侧定向重挂按身份寻址，#106/#127）。
        let notify = self.notify_ctx_for(bundle_id).await;
        let client: StdArc<dyn MCPClientProtocol> = match config.clone() {
            MCPServerConfig::Http(http) => {
                let existing = { self.oauth_clients.read().await.get(bundle_id).cloned() };
                // #322 review：自然死亡后缓存的 Error 态 HTTP client 不可 connect（can_connect 仅
                // Initialized|Disconnected）；先 best-effort 拆除回 Disconnected，仍不可连则移出缓存
                // 并新建，避免 start_client_by_id / start_all 永久复用死 client。
                let existing = match existing {
                    Some(existing) if existing.state() == ClientState::Error => {
                        if let Err(error) = existing.disconnect().await {
                            warn!(
                                bundle_id = %bundle_id,
                                error = %error,
                                "Failed to reset Error-state cached HTTP client; recreating"
                            );
                        }
                        if existing.state() == ClientState::Error {
                            self.oauth_clients.write().await.remove(bundle_id);
                            None
                        } else {
                            Some(existing)
                        }
                    }
                    other => other,
                };
                let concrete = if let Some(existing) = existing {
                    existing.set_notify(notify);
                    existing
                } else {
                    let candidate = HttpMCPClient::new(http.server_parameters)
                        .with_oauth_context(
                            bundle_id.clone(),
                            Arc::clone(&self.oauth_credential_store),
                            self.runtime_status.clone(),
                        )
                        .with_notify(notify.clone());
                    #[cfg(test)]
                    let candidate = candidate.with_test_root_certificates(
                        self.test_http_root_certificates.read().await.clone(),
                    );
                    let candidate = Arc::new(candidate);
                    let mut oauth_clients = self.oauth_clients.write().await;
                    if let Some(existing) = oauth_clients.get(bundle_id).cloned() {
                        existing.set_notify(notify);
                        existing
                    } else {
                        oauth_clients.insert(bundle_id.clone(), candidate.clone());
                        candidate
                    }
                };
                concrete
            }
            _ => self.make_client(config, notify),
        };

        // #186：live 状态变化先在同步短临界区推进观测世代，隔离旧 tools/list；
        // 投影发布仍 spawn 到独立任务，读取执行时刻投影，RuntimeStatus 去重吸收。
        // 回调只持**弱锚点集**（#106 Weak 断环先例的字段级形态）：manager → client → callback 的
        // 强引用环在回调侧断开，异常路径（未 shutdown）不再整图泄漏；spawn 任务 upgrade 失败
        // （manager 已 drop）即 no-op。
        {
            let owner = bundle_id.clone();
            let anchors = self.projection_anchors();
            let epochs = Arc::downgrade(&self.tool_session_epochs);
            // #322：仅持弱引用，避免 client → callback → client 强引用环；迟到回调靠 ptr_eq 防覆盖。
            // 捕获 per-bundle lifecycle 锁，使 Error 收敛与 start/stop/health 重连串行（#322 review）。
            let lifecycle = self.lifecycle_lock(bundle_id);
            let client_weak = StdArc::downgrade(&client);
            client.set_state_change_callback(Box::new(move |_from, to| {
                if let Some(epochs) = epochs.upgrade() {
                    let mut epochs = epochs.lock().unwrap_or_else(|e| e.into_inner());
                    bump_active_client_generation(&mut epochs, &owner);
                }
                let anchors = anchors.clone();
                let owner = owner.clone();
                let client_weak = client_weak.clone();
                let lifecycle = lifecycle.clone();
                tokio::spawn(async move {
                    // #322 S5：自然死亡（live Error）经回调收敛 remembered 状态，再发布投影。
                    let mut converged = false;
                    if to == ClientState::Error {
                        if let Some(dead_client) = client_weak.upgrade() {
                            let lifecycle_guard = lifecycle.lock().await;
                            converged =
                                Self::converge_error_remembered(&anchors, &owner, &dead_client)
                                    .await;
                            drop(lifecycle_guard);
                        }
                    }
                    if converged {
                        // #322 review：自然死亡 = 确认 down → 通知 Computer 标 skill 孤儿
                        // （路由保持不动，工具列表与投影一致）。
                        if let Some(connection_tx) = anchors.connection_tx.upgrade() {
                            if let Some(tx) = connection_tx.read().await.as_ref() {
                                let _ = tx.send((owner.clone(), false));
                            }
                        }
                    }
                    Self::fire_projected(&anchors, &owner).await;
                });
            }));
        }

        // 连接服务器 / Connect to server
        if let Err(error) = client.connect().await {
            let connection = if matches!(
                &error,
                MCPClientError::HttpAuthentication(HttpAuthenticationError::OAuthRequired)
            ) {
                MCPServerConnectionState::AuthorizationRequired
            } else {
                MCPServerConnectionState::Error
            };
            self.connection_states
                .write()
                .await
                .insert(bundle_id.clone(), connection);
            self.fire_projected_if_changed(bundle_id).await;
            // #254 S1：失败路径不得残留路由——stale 清退已撤一次，这里幂等兜底（失败后诊断/投影
            // 由上面的 Error fire 如实保留，不被任何假成功清除）。
            capability_changed |= withdraw_bundle_tool_routes(
                &self.tool_routes,
                &self.disabled_tools,
                &self.tool_projection,
                &self.tool_owners,
                bundle_id,
            )
            .await;
            return (
                Err(match error {
                    MCPClientError::HttpAuthentication(error) => {
                        ComputerError::HttpAuthentication(error)
                    }
                    MCPClientError::StdioInitialization(error) => {
                        ComputerError::StdioInitialization(
                            crate::mcp_clients::StdioInitializationError::new(
                                format!("Failed to connect to {}: {}", server_name, error),
                                error.diagnostic().clone(),
                            ),
                        )
                    }
                    error => ComputerError::ConnectionError(format!(
                        "Failed to connect to {}: {}",
                        server_name, error
                    )),
                }),
                capability_changed,
            );
        }

        // 添加到活动客户端（按 bundle_id）/ Add to active clients (by bundle_id)
        {
            let mut clients = self.active_clients.write().await;
            clients.insert(bundle_id.clone(), client);
            let mut generations = self.active_client_generations.write().await;
            bump_active_client_generation(&mut generations, bundle_id);
        }
        self.connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        self.fire_projected_if_changed(bundle_id).await;

        // 刷新工具路由 / Refresh tool routes
        if let Err(error) = self.refresh_structural_tool_routes().await {
            // client 已插入 active_clients 并记录 Connected：即使刷新失败，工具投影也可能已变化，
            // 失败路径必须让 Computer 刷新 capability。
            return (Err(error), true);
        }

        info!(
            "Client {} (bundle_id={}) started successfully",
            server_name, bundle_id
        );
        (Ok(()), capability_changed)
    }

    /// 停止单个客户端（**身份键寻址**）；返回**是否真的停了**/ Stop by bundle_id; returns whether it actually stopped。
    ///
    /// #141/R4：删除 name 寻址的 `stop_client`（它在 name 未命中时 `refresh + Ok(())` 谎报成功）。
    ///
    /// 🔴 **返回 `bool` 是假回执的根治点**：库层对缺席键保持**幂等**（无可停、非错误），但把「有没有停到东西」
    /// **如实上报**给调用方——否则 CLI 无从分辨「真停了」与「压根没这个活跃客户端」，只能一律打 ✅，那正是
    /// 本 Issue 要消灭的谎报（拼错的 server 名恰好是合法 bundle_id 字面量时尤甚）。
    /// `Ok(true)` = 确有启动意图或活跃连接被停止；`Ok(false)` = 该身份键既未启动也未连接。
    pub async fn stop_client_by_id(&self, bundle_id: &BundleId) -> Result<bool, ComputerError> {
        self.stop_client_by_id_with_outcome(bundle_id).await.0
    }

    /// #322：与 [`Self::stop_client_by_id`] 同语义，额外返回 `capability_changed`。
    /// 成功停到、或失败但已撤路由/已移除活跃 client 时为 `true`；「无可停」幂等 no-op 为 `false`。
    pub(crate) async fn stop_client_by_id_with_outcome(
        &self,
        bundle_id: &BundleId,
    ) -> (Result<bool, ComputerError>, bool) {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        self.stop_client_by_id_inner_with_outcome(bundle_id).await
    }

    async fn stop_client_by_id_inner(&self, bundle_id: &BundleId) -> Result<bool, ComputerError> {
        self.stop_client_by_id_inner_with_outcome(bundle_id).await.0
    }

    async fn stop_client_by_id_inner_with_outcome(
        &self,
        bundle_id: &BundleId,
    ) -> (Result<bool, ComputerError>, bool) {
        let was_started = self.activation_intents.write().await.remove(bundle_id);
        self.fire_projected_if_changed(bundle_id).await;

        // #254 复审：只有确有启动意图或活动客户端时才收敛 remembered（未知 bundle_id 不得凭空造
        // `connection_states` 条目）。无活动客户端时在此写；有客户端时由
        // `disconnect_client_by_id_inner` 在 fallible refresh 之前写。
        if was_started && !self.active_clients.read().await.contains_key(bundle_id) {
            self.connection_states
                .write()
                .await
                .insert(bundle_id.clone(), MCPServerConnectionState::Disconnected);
        }

        let (result, retire_changed) = self
            .disconnect_client_by_id_inner_with_outcome(bundle_id)
            .await;
        let capability_changed = matches!(&result, Ok(true)) || retire_changed;
        let result = match result {
            Ok(was_connected) => {
                if was_started || was_connected {
                    info!("Client (bundle_id={}) stopped successfully", bundle_id);
                } else {
                    debug!(
                        "Server bundle_id={} was neither started nor connected — nothing to stop (idempotent)",
                        bundle_id
                    );
                }
                Ok(was_started || was_connected)
            }
            Err(error) => Err(error),
        };
        (result, capability_changed)
    }

    /// Retire only the data-plane client while preserving the control-plane activation intent.
    async fn disconnect_client_by_id_inner(
        &self,
        bundle_id: &BundleId,
    ) -> Result<bool, ComputerError> {
        self.disconnect_client_by_id_inner_with_outcome(bundle_id)
            .await
            .0
    }

    /// #322：与 [`Self::disconnect_client_by_id_inner`] 同语义，额外返回 `capability_changed`
    /// （`was_active || routes_withdrawn`）——失败路径已撤路由时 Computer 仍需 bump capability。
    async fn disconnect_client_by_id_inner_with_outcome(
        &self,
        bundle_id: &BundleId,
    ) -> (Result<bool, ComputerError>, bool) {
        // 移除客户端 / Remove client
        let mut client = {
            let mut clients = self.active_clients.write().await;
            let client = clients.remove(bundle_id);
            if client.is_some() {
                let mut generations = self.active_client_generations.write().await;
                bump_active_client_generation(&mut generations, bundle_id);
            }
            client
        };
        let was_active = client.is_some();

        // #254 S1：先撤路由再 fallible disconnect——旧序在 disconnect 失败时 `?` 早退，路由会停留在
        // 旧表。锁序：此刻不持 `active_clients` 锁（上面移除块的 guard 已释放）。
        let routes_withdrawn = withdraw_bundle_tool_routes(
            &self.tool_routes,
            &self.disabled_tools,
            &self.tool_projection,
            &self.tool_owners,
            bundle_id,
        )
        .await;
        let capability_changed = was_active || routes_withdrawn;

        // 断开连接 / Disconnect。按 live state 决策（#254 决策：Connected/Error 才尝试 disconnect；
        // Disconnected 视为已停并返回 Ok；真实 disconnect 失败仍上抛）。
        // #322 S5：`ClientState::Error` 已可由传输惰性死亡检测到达，且 `can_disconnect` 接受 Error，
        // 故该分支在错误态会真正执行 teardown 并回到 Disconnected。
        let disconnect_result = if let Some(ref mut c) = client {
            match c.state() {
                ClientState::Connected | ClientState::Error => c.disconnect().await.map_err(|e| {
                    ComputerError::ConnectionError(format!(
                        "Failed to disconnect from {}: {}",
                        bundle_id, e
                    ))
                }),
                ClientState::Initialized | ClientState::Disconnected => {
                    debug!(
                        "Server bundle_id={} is already stopped (live state {}); skip disconnect",
                        bundle_id,
                        c.state()
                    );
                    Ok(())
                }
            }
        } else {
            Ok(())
        };

        // #254 复审：remembered 收敛放在 fallible `refresh_structural_tool_routes` **之前**（也覆盖
        // disconnect Err）——否则下一次 start 的首个投影仍会沿用旧 remembered，先发假 `(Started, Connected)`
        // 再发 Connecting。仅确有活动 entry 时写，未知 bundle_id 不造条目。
        if was_active {
            self.connection_states
                .write()
                .await
                .insert(bundle_id.clone(), MCPServerConnectionState::Disconnected);
        }

        if let Err(error) = disconnect_result {
            return (Err(error), capability_changed);
        }

        // 刷新工具路由（幂等，无论是否停到都保持路由一致）/ Refresh tool routes
        if let Err(error) = self.refresh_structural_tool_routes().await {
            return (Err(error), capability_changed);
        }

        (Ok(was_active), capability_changed)
    }

    /// 重启服务器（**身份键寻址**）/ Restart server (bundle_id-addressed)。#141：公开供 CLI `restart`。
    pub async fn restart_client_by_id(&self, bundle_id: &BundleId) -> Result<(), ComputerError> {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        self.ensure_public_lifecycle_allowed(bundle_id, "restart")
            .await?;
        // #141：**先查声明再动手**。此前用 `unwrap_or(false)` 兜底，未知 bundle_id 走成
        // 「stop 幂等 no-op + enabled=false 不 start」⇒ 静默 `Ok(())` ——与被根治的 `stop` 假回执同形。
        // restart 语义蕴含「事后应在跑」，故对不存在的声明必须报错（与 `start_client_by_id` 一致）；
        // 声明存在但 `disabled` 则停而不起，仍是 `Ok`（尊重停用意图，非假成功）。
        let is_declared = self
            .server_declarations
            .read()
            .await
            .contains_key(bundle_id);
        let enabled = {
            let configs = self.servers_config.read().await;
            let config = match configs.get(bundle_id) {
                Some(config) => config,
                None if is_declared => {
                    return Err(ComputerError::InvalidConfiguration(format!(
                        "Server bundle_id {bundle_id} has no materialized config; restart it through Computer"
                    )))
                }
                None => {
                    return Err(ComputerError::InvalidConfiguration(format!(
                        "Unknown server bundle_id: {bundle_id}"
                    )))
                }
            };
            !config.disabled()
        };

        self.stop_client_by_id_inner(bundle_id).await?;

        if enabled {
            self.start_client_by_id_inner(bundle_id).await?;
        }

        Ok(())
    }

    /// Restart from a freshly materialized config. Materialization completes before the old client
    /// is stopped, so input/command failures leave a running process untouched.
    pub(crate) async fn restart_client_by_id_materialized<F, Fut>(
        &self,
        bundle_id: &BundleId,
        disabled: bool,
        materialize: F,
    ) -> Result<(), ComputerError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<MCPServerConfig, ComputerError>>,
    {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        if !self.is_known_bundle(bundle_id).await {
            return Err(ComputerError::InvalidConfiguration(format!(
                "Unknown server bundle_id: {bundle_id}"
            )));
        }

        if disabled {
            self.retire_oauth_client(bundle_id).await?;
            self.stop_client_by_id_inner(bundle_id).await?;
            self.servers_config.write().await.remove(bundle_id);
            return Ok(());
        }

        let config = materialize().await?;
        let enabled = !config.disabled();
        let resolved = Self::resolve_key(&config);
        if &resolved != bundle_id {
            return Err(ComputerError::InvalidConfiguration(format!(
                "materialized config identity changed from {bundle_id} to {resolved}"
            )));
        }
        self.retire_oauth_client(bundle_id).await?;
        self.stop_client_by_id_inner(bundle_id).await?;
        self.servers_config
            .write()
            .await
            .insert(bundle_id.clone(), config.clone());
        // 声明写入必须在独立块内完成：`start_client_by_id_inner` 内部的 #186 投影发布会读
        // `server_declarations`，写 guard 若存活到调用点即构成同任务自死锁（持写锁等读锁）。
        {
            let mut declarations = self.server_declarations.write().await;
            declarations
                .entry(bundle_id.clone())
                .and_modify(|declaration| declaration.name = config.name().to_string())
                .or_insert_with(|| ServerDeclaration {
                    name: config.name().to_string(),
                    requires_computer_materialization: true,
                });
        }
        if enabled {
            self.start_client_by_id_inner(bundle_id).await?;
        }
        Ok(())
    }

    /// Register only declaration metadata. Raw config remains exclusively Computer-owned.
    pub(crate) async fn register_raw_server(
        &self,
        config: MCPServerConfig,
    ) -> Result<(), ComputerError> {
        let bundle_id = Self::resolve_key(&config);
        let lifecycle = self.lifecycle_lock(&bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        self.server_declarations.write().await.insert(
            bundle_id.clone(),
            ServerDeclaration {
                name: config.name().to_string(),
                requires_computer_materialization: true,
            },
        );
        // #186：与 `add_or_update_server` 的 fire 语义对齐——首个提交即投影 (Stopped, Disconnected)，
        // 纯事件订阅方（不轮询快照）也能看到新增 server（guard 为语句临时量，fire 前已释放）。
        self.fire_projected_if_changed(&bundle_id).await;
        Ok(())
    }

    /// 停止所有客户端 / Stop all clients
    pub async fn stop_all(&self) -> Result<(), ComputerError> {
        self.stop_all_with_outcome().await.0
    }

    /// #322：与 [`Self::stop_all`] 同语义，额外返回已发生 capability 变化的 bundle 列表——
    /// 分批停止中途失败时，已停/已撤路由/已 retire 的部分仍需 Computer bump capability 并标孤儿。
    pub(crate) async fn stop_all_with_outcome(
        &self,
    ) -> (Result<(), ComputerError>, StopAllOutcome) {
        let mut bundle_ids: HashSet<BundleId> = {
            let clients = self.active_clients.read().await;
            clients.keys().cloned().collect()
        };
        bundle_ids.extend(self.activation_intents.read().await.iter().cloned());

        let mut outcome = StopAllOutcome::default();
        for bundle_id in bundle_ids {
            let (result, changed) = self.stop_client_by_id_with_outcome(&bundle_id).await;
            if changed {
                outcome.changed_bundles.push(bundle_id.clone());
            }
            if let Err(error) = result {
                return (Err(error), outcome);
            }
        }

        // 更新状态 / Update state
        self.update_state(ManagerState::Initialized).await;

        info!("All servers stopped successfully");
        (Ok(()), outcome)
    }

    /// 清空所有状态 / Clear all state
    async fn clear_all(&self) -> Result<(), ComputerError> {
        self.servers_config.write().await.clear();
        self.server_declarations.write().await.clear();
        {
            let mut clients = self.active_clients.write().await;
            if !clients.is_empty() {
                let removed = clients.keys().cloned().collect::<Vec<_>>();
                clients.clear();
                let mut generations = self.active_client_generations.write().await;
                for bundle_id in removed {
                    bump_active_client_generation(&mut generations, &bundle_id);
                }
            }
        }
        self.activation_intents.write().await.clear();
        self.connection_states.write().await.clear();
        self.tool_routes.write().await.clear();
        self.disabled_tools.write().await.clear();
        self.tool_projection.write().await.clear();
        self.tool_owners.write().await.clear();
        // Revocation must not wait for an upstream RPC. A refresh already in flight
        // validates the now-empty authority snapshot and evicts its obsolete weak entries.
        if let Ok(mut cache) = self.tool_list_cache.try_lock() {
            cache.clear();
        }
        let oauth_clients = {
            let mut clients = self.oauth_clients.write().await;
            clients
                .drain()
                .map(|(_, client)| client)
                .collect::<Vec<_>>()
        };
        let mut first_error = None;
        for client in oauth_clients {
            if let Err(error) = client.cancel_and_drain_oauth_flow().await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), |error| {
            Err(ComputerError::ConnectionError(format!(
                "failed to drain OAuth flow: {error}"
            )))
        })
    }

    /// 已注册（routed）工具数——读**已缓存**的 `tool_routes`，**不发** `tools/list` RPC（#114 S7 status 用）。
    /// Registered/routed tool count from the cached routes; issues no MCP RPC (cheap for status snapshots)。
    ///
    /// 与 [`list_available_tools`](Self::list_available_tools) 的区别：后者为产出完整 `Tool` 会对每个活跃 server 拉
    /// 一次 `tools/list`（网络/子进程往返）；本方法只取路由表长度。路由由 start/stop/refresh 维护，反映 desired 已加载
    /// 工具集，适合廉价、非阻塞的 status 计数。
    pub async fn tool_count(&self) -> usize {
        self.tool_routes.read().await.len()
    }

    /// 关闭管理器 / Close manager
    pub async fn close(&self) -> Result<(), ComputerError> {
        // 与 `Computer::shutdown` 的停止序列对齐：先停后台监控任务（其自持 manager 强引用，
        // 不停止则 manager 永不回收、任务空转轮询）。
        self.stop_health_monitor().await;
        let stop_result = self.stop_all().await;
        // OAuth cleanup is unconditional: a transport disconnect failure must not leave browser
        // authorization running until the provider timeout.
        let clear_result = self.clear_all().await;
        self.update_state(ManagerState::Uninitialized).await;
        stop_result?;
        clear_result?;
        info!("Manager closed successfully");
        Ok(())
    }

    /// 兼容别名：重建工具路由（旧名 `refresh_tool_mapping`）/ compat alias for [`Self::refresh_tool_routes`]。
    ///
    /// #106 消费者任务经此在 `emit_update_tool_list` **之前**重建路由。保留旧名以免破坏既有调用点。
    pub async fn refresh_tool_mapping(&self) -> Result<(), ComputerError> {
        self.refresh_tool_routes().await
    }

    /// Rebuild routes and report whether the complete Agent-facing tool projection changed.
    ///
    /// Crate-local by design: external callers retain the stable `Result<()>` compatibility API,
    /// while the Computer notification reactor uses the outcome to suppress duplicate revisions.
    pub(crate) async fn refresh_tool_mapping_with_outcome(
        &self,
    ) -> Result<ToolProjectionRefreshOutcome, ComputerError> {
        self.refresh_tool_routes_with_outcome().await
    }

    /// 重建聚合工具路由表 `tool_routes`（`exposed_tool_name -> ExposedToolRoute`，协议 0.3.0 BundleID 模型）。
    ///
    /// exposed 名 = `{bundle_id}__{alias ?? 原始工具名}`（[`bundle_id::exposed_tool_name`]），跨 Server / bundle
    /// 天然唯一（`bundle_id` 禁 `__` 保单射）。**不再有**跨 server 同名硬错误（前缀化后重名消失，即 #116 收益）；
    /// **同一 bundle_id 内** alias 撞出相同 exposed 名 = **Computer 本地配置诊断**（WARN，first-wins，非协议错误码）。
    /// `forbidden_tools` 按 `original_tool_name` 或 `exposed_tool_name` 命中 → 不进路由、记入 `disabled_tools`。
    ///
    /// #106：运行期 `tools/list_changed` 到达时须在 `emit_update_tool_list` **之前**调用，否则新增工具不进路由
    /// → `list_available_tools` 漏掉 → Agent 回拉看不到（"坑 1"）。消费者任务在 event-loop 外调用，无重入风险。
    pub async fn refresh_tool_routes(&self) -> Result<(), ComputerError> {
        self.refresh_tool_routes_with_outcome().await.map(|_| ())
    }

    async fn refresh_tool_routes_with_outcome(
        &self,
    ) -> Result<ToolProjectionRefreshOutcome, ComputerError> {
        self.refresh_tool_routes_observations(true).await
    }

    async fn refresh_structural_tool_routes(&self) -> Result<(), ComputerError> {
        self.refresh_tool_routes_observations(false)
            .await
            .map(|_| ())
    }

    async fn refresh_tool_routes_observations(
        &self,
        force: bool,
    ) -> Result<ToolProjectionRefreshOutcome, ComputerError> {
        let _refresh_guard = self.tool_route_refresh_lock.lock().await;
        let mut cache = self.tool_list_cache.lock().await;
        // Invalidate once per invocation, not per snapshot retry: successful observations from
        // an unchanged session can be reused while another bundle is concurrently committed.
        if force {
            cache.clear();
        }
        loop {
            let mut routes: HashMap<ExposedToolName, ExposedToolRoute> = HashMap::new();
            let mut projection: HashMap<ExposedToolName, Value> = HashMap::new();
            // Keep the owner alongside each disabled name until commit so stale snapshots can be
            // filtered without reverse-parsing the exposed name.
            let mut disabled: HashMap<ExposedToolName, BundleId> = HashMap::new();

            // Snapshot clients/configs, then release both global locks before any tools/list RPC.
            // In particular, OAuth clear must be able to revoke a client while an upstream list
            // call is blocked. Keep the complete active snapshot (including entries without a
            // config) so commit can detect additions/removals/replacements and retry instead of
            // overwriting a newer projection with an older full-table rebuild.
            let (snapshot_generations, snapshot_clients, entries) = {
                let clients = self.active_clients.read().await;
                let configs = self.servers_config.read().await;
                let generations = self.active_client_generations.read().await;
                let snapshot_generations = clients
                    .keys()
                    .map(|bundle_id| {
                        (
                            bundle_id.clone(),
                            generations.get(bundle_id).copied().unwrap_or_default(),
                        )
                    })
                    .collect::<HashMap<_, _>>();
                let snapshot_clients = clients
                    .iter()
                    .map(|(bundle_id, client)| (bundle_id.clone(), StdArc::clone(client)))
                    .collect::<HashMap<_, _>>();
                let entries = clients
                    .iter()
                    .filter_map(|(bundle_id, client)| {
                        configs
                            .get(bundle_id)
                            .cloned()
                            .map(|config| (bundle_id.clone(), StdArc::clone(client), config))
                    })
                    .collect::<Vec<_>>();
                (snapshot_generations, snapshot_clients, entries)
            };

            let snapshot_epochs = self
                .tool_session_epochs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            cache.retain(|id, _| snapshot_clients.contains_key(id));
            let mut failed = HashSet::new();
            let mut first_error = None;
            for (bundle_id, client, config) in &entries {
                let server_name = config.name().to_string();

                // #134：`default_tool_meta.alias` 天生 per-tool、放 default 位无合理用例（无法把 N 个工具改成
                // 同一名）。merged_tool_meta 已不再继承它；此处每 server 每次 refresh 打一次配置诊断，把「静默
                // 忽略」变响亮（不静默丢 + 配置诊断姿态）。空串按未设处理，与 python 真值判定逐行同构。
                if config
                    .default_tool_meta()
                    .and_then(|d| d.alias.as_deref())
                    .is_some_and(|a| !a.is_empty())
                {
                    warn!(
                        bundle_id = %bundle_id,
                        server_name = %server_name,
                        "default_tool_meta.alias is ignored (aliases are per-tool; a default alias would \
                         collapse all tools of this server into one exposed name). Rename via per-tool \
                         tool_meta.<tool>.alias instead (config diagnostic)"
                    );
                }

                let generation = snapshot_generations[bundle_id];
                let session_epoch = snapshot_epochs.get(bundle_id).copied().unwrap_or_default();
                let reusable = cache.get(bundle_id).filter(|entry| {
                    client.state() == ClientState::Connected
                        && Weak::ptr_eq(&entry.client, &StdArc::downgrade(client))
                        && entry.generation == generation
                        && entry.session_epoch == session_epoch
                });
                let observation = match reusable {
                    Some(entry) => Ok(entry.tools.clone()),
                    None => {
                        cache.remove(bundle_id);
                        client.list_tools().await
                    }
                };
                match observation {
                    Ok(tools) => {
                        cache.insert(
                            bundle_id.clone(),
                            CachedToolList {
                                client: StdArc::downgrade(client),
                                generation,
                                session_epoch,
                                tools: tools.clone(),
                            },
                        );
                        for tool in tools {
                            let original_tool_name = tool.name.to_string();

                            // 合并工具元数据取 alias（仅替换工具名部分）/ merged alias (replaces the tool-name part)。
                            let tool_meta = self.merged_tool_meta(config, &original_tool_name);
                            let alias = tool_meta.as_ref().and_then(|meta| meta.alias.clone());

                            // exposed 名 = {bundle_id}__{alias ?? original}，恒带前缀、跨 bundle 唯一。
                            let exposed = bundle_id::exposed_tool_name(
                                bundle_id,
                                alias.as_deref(),
                                &original_tool_name,
                            );

                            // forbidden_tools 按 original 或 exposed 命中 → 不暴露、不路由（记入 disabled 供 4001 前
                            // 更明确的 PermissionError）。The forbidden check precedes routing so a disabled tool
                            // is neither exposed nor routed.
                            let forbidden_tools = config.forbidden_tools();
                            if forbidden_tools
                                .iter()
                                .any(|f| f == &original_tool_name || f == &exposed)
                            {
                                disabled.insert(exposed, bundle_id.clone());
                                continue;
                            }

                            // 同一 bundle_id 内 alias 撞出相同 exposed 名：本地配置诊断，first-wins（跨 bundle 不会撞）。
                            if let Some(existing) = routes.get(&exposed) {
                                warn!(
                                    bundle_id = %bundle_id,
                                    exposed = %exposed,
                                    kept = %existing.original_tool_name,
                                    dropped = %original_tool_name,
                                    "duplicate exposed_tool_name within one bundle_id (alias collision); \
                                     keeping first (config diagnostic)"
                                );
                                continue;
                            }

                            let display_tool = Self::agent_facing_tool(tool, &exposed, tool_meta)?;
                            projection.insert(exposed.clone(), serde_json::to_value(display_tool)?);
                            routes.insert(
                                exposed,
                                ExposedToolRoute {
                                    bundle_id: bundle_id.clone(),
                                    server_name: server_name.clone(),
                                    original_tool_name,
                                    alias,
                                },
                            );
                        }
                    }
                    Err(e) => {
                        error!(
                            "Error listing tools for {} (bundle_id={}): {}",
                            server_name, bundle_id, e
                        );
                        // Carry this bundle's committed projection without interpreting a read
                        // failure as a removal. Other healthy bundles can still make progress.
                        failed.insert(bundle_id.clone());
                        cache.remove(bundle_id);
                        first_error.get_or_insert_with(|| ComputerError::ConnectionError(format!(
                            "failed to refresh tools for server '{server_name}' (bundle_id={bundle_id}): {e}"
                        )));
                    }
                }
            }

            // Validate the complete active snapshot at commit. Take projection locks before the
            // active-client guard so readers never encounter an ABBA lock order. A changed set or
            // identity means this full-table result is stale; retry under the refresh mutex.
            let mut tool_routes = self.tool_routes.write().await;
            let mut disabled_tools = self.disabled_tools.write().await;
            let mut committed_projection = self.tool_projection.write().await;
            let mut committed_owners = self.tool_owners.write().await;
            let active_clients = self.active_clients.read().await;
            let active_generations = self.active_client_generations.read().await;
            let configs = self.servers_config.read().await;
            let epochs = self
                .tool_session_epochs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let snapshot_is_current = entries
                .iter()
                .all(|(id, _, config)| configs.get(id) == Some(config))
                && entries.len()
                    == active_clients
                        .keys()
                        .filter(|id| configs.contains_key(*id))
                        .count()
                && snapshot_clients
                    .keys()
                    .all(|id| epochs.get(id) == snapshot_epochs.get(id))
                && active_clients.len() == snapshot_clients.len()
                && snapshot_clients.iter().all(|(bundle_id, snapshot)| {
                    active_clients
                        .get(bundle_id)
                        .is_some_and(|current| StdArc::ptr_eq(snapshot, current))
                        && active_generations
                            .get(bundle_id)
                            .copied()
                            .unwrap_or_default()
                            == snapshot_generations
                                .get(bundle_id)
                                .copied()
                                .unwrap_or_default()
                });
            if !snapshot_is_current {
                drop(epochs);
                drop(configs);
                drop(active_generations);
                drop(active_clients);
                drop(committed_owners);
                drop(committed_projection);
                drop(disabled_tools);
                drop(tool_routes);
                continue;
            }
            let mut owners: HashMap<_, _> = routes
                .iter()
                .map(|(name, route)| (name.clone(), route.bundle_id.clone()))
                .chain(
                    disabled
                        .iter()
                        .map(|(name, owner)| (name.clone(), owner.clone())),
                )
                .collect();
            let mut disabled: HashSet<ExposedToolName> = disabled.into_keys().collect();
            // Compare only successfully observed bundles on both sides. Then carry failed
            // bundles verbatim, including disabled names with no route entry.
            let is_failed = |name: &String| {
                committed_owners
                    .get(name)
                    .is_some_and(|owner| failed.contains(owner))
            };
            // HashMap iteration order is not meaningful.
            let projection_changed = if failed.is_empty() {
                *committed_projection != projection
            } else {
                let old: HashMap<_, _> = committed_projection
                    .iter()
                    .filter(|(n, _)| !is_failed(n))
                    .collect();
                let new: HashMap<_, _> = projection.iter().collect();
                old != new
            };
            for (name, route) in tool_routes
                .iter()
                .filter(|(_, route)| failed.contains(&route.bundle_id))
            {
                routes.insert(name.clone(), route.clone());
            }
            disabled.extend(
                disabled_tools
                    .iter()
                    .filter(|name| is_failed(name))
                    .cloned(),
            );
            projection.extend(
                committed_projection
                    .iter()
                    .filter(|(name, _)| is_failed(name))
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
            if failed.len() == entries.len() && !failed.is_empty() {
                return Err(first_error.expect("failed observations have an error"));
            }

            // Commit routes, disabled set, and the comparison snapshot from the same tools/list
            // generation. Readers of each table see either its old or new whole value; the
            // refresh mutex serializes competing full rebuilds.
            *tool_routes = routes;
            *disabled_tools = disabled;
            owners.extend(
                committed_owners
                    .iter()
                    .filter(|(_, owner)| failed.contains(*owner))
                    .map(|(name, owner)| (name.clone(), owner.clone())),
            );
            *committed_projection = projection;
            *committed_owners = owners;
            drop(active_generations);
            drop(active_clients);

            debug!(
                projection_changed,
                "Tool routes and Agent-facing projection refreshed successfully"
            );
            return Ok(ToolProjectionRefreshOutcome { projection_changed });
        }
    }

    /// 验证工具调用并路由 / Validate a tool call and route it（协议 0.3.0 BundleID 模型）。
    ///
    /// 入参 `exposed_tool_name` = `client:tool_call` 的 `tool_name`（`{bundle_id}__{alias ?? 原始名}`）。经**共享**
    /// `tool_routes` **整键查表**（**不** split 反解）路由，返回 `(bundle_id, server_name,
    /// original_tool_name)`：`bundle_id` 是 `active_clients` 的键（供 [`call_tool`](Self::call_tool)），`server_name`
    /// 为诊断/历史用人类可读名，`original_tool_name` 是调上游 MCP 的原始名。映射未命中 →
    /// [`ComputerError::InvalidConfiguration`]（Computer 层映射协议 `4001 Tool Not Found`）。被 `forbidden_tools`
    /// 禁用 → [`ComputerError::PermissionError`]（比 4001 更明确的本地拒绝）。
    pub async fn validate_tool_call(
        &self,
        exposed_tool_name: &str,
        _parameters: &serde_json::Value,
    ) -> Result<(BundleId, ServerName, ToolName), ComputerError> {
        // 被 forbidden_tools 禁用 / disabled by forbidden_tools。
        if self.disabled_tools.read().await.contains(exposed_tool_name) {
            return Err(ComputerError::PermissionError(format!(
                "Tool '{}' is disabled by configuration",
                exposed_tool_name
            )));
        }

        // 整键查共享路由表 / whole-key lookup in the shared route table。
        let routes = self.tool_routes.read().await;
        let route = routes.get(exposed_tool_name).ok_or_else(|| {
            ComputerError::InvalidConfiguration(format!(
                "Tool '{}' not found in any active server",
                exposed_tool_name
            ))
        })?;

        Ok((
            route.bundle_id.clone(),
            route.server_name.clone(),
            route.original_tool_name.clone(),
        ))
    }

    /// 把 pub API 收到的 `&str` 身份键转为 [`BundleId`]（#130 过渡垫片）/ parse a pub-API id param。
    ///
    /// 形参改收 `BundleId` 属 **#141**（库层 API 一律收 bundle_id）；在此之前，非法串**必然**不是活动键
    /// ⇒ 归入既有的「未激活」错误，**无新增失败模式、无行为变更**。
    fn active_key(bundle_id: &str, tool_name: &str) -> Result<BundleId, ComputerError> {
        BundleId::try_from(bundle_id).map_err(|_| {
            ComputerError::InvalidConfiguration(format!(
                "Server '{}' for tool '{}' is not active",
                bundle_id, tool_name
            ))
        })
    }

    /// 调用工具 / Call tool
    pub async fn call_tool(
        &self,
        bundle_id: &str,
        tool_name: &str,
        parameters: serde_json::Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<CallToolResult, ComputerError> {
        let key = Self::active_key(bundle_id, tool_name)?;
        // 获取客户端引用 / Get client reference
        let client = {
            let clients = self.active_clients.read().await;
            clients
                .get(&key)
                .ok_or_else(|| {
                    ComputerError::InvalidConfiguration(format!(
                        "Server '{}' for tool '{}' is not active",
                        bundle_id, tool_name
                    ))
                })?
                .clone()
        };
        // 执行工具调用 / Execute tool call
        let result = if let Some(timeout) = timeout {
            tokio::time::timeout(timeout, client.call_tool(tool_name, parameters))
                .await
                .map_err(|_| ComputerError::TimeoutError("Tool execution timed out".to_string()))?
        } else {
            client.call_tool(tool_name, parameters).await
        };

        self.finalize_tool_result(&key, tool_name, result).await
    }

    /// 可取消工具调用（INT-02 #70 取消最后一公里）/ Cancellable tool call.
    ///
    /// 与 [`Self::call_tool`] 同：套用 manager 级 `timeout`，并对**完成**结果跑相同收尾
    /// （授权分流 / `tool_meta` / VRL，见 `Self::finalize_tool_result`）。差异仅在改调
    /// [`MCPClientProtocol::call_tool_cancellable`] 并透传 `cancel`：
    /// - [`CancellableCallOutcome::Cancelled`]（取消胜出）→ 原样上抛，由 `Computer` 写结果级 `meta.a2c_cancelled`；
    /// - 完成 / 上游错误 → 经 `finalize_tool_result` 收尾后包回 [`CancellableCallOutcome::Completed`]；
    /// - 超时 → [`ComputerError::TimeoutError`]（`Computer` 写 `meta.a2c_timeout`）。
    pub async fn call_tool_cancellable(
        &self,
        bundle_id: &str,
        tool_name: &str,
        parameters: serde_json::Value,
        timeout: Option<std::time::Duration>,
        cancel: CancellationToken,
    ) -> Result<CancellableCallOutcome, ComputerError> {
        let key = Self::active_key(bundle_id, tool_name)?;
        // 获取客户端引用 / Get client reference
        let client = {
            let clients = self.active_clients.read().await;
            clients
                .get(&key)
                .ok_or_else(|| {
                    ComputerError::InvalidConfiguration(format!(
                        "Server '{}' for tool '{}' is not active",
                        bundle_id, tool_name
                    ))
                })?
                .clone()
        };

        // 执行可取消调用（manager 级 timeout 包裹；token 透传至客户端就地中断 + best-effort 远端补发）。
        // ⚠️ 超时分支语义：manager 级 timeout 触发时直接 **drop** client future、**不**经取消 token 的
        // select! 分支，故超时**不**向远端补发 MCP notifications/cancelled（区别于 Agent 显式取消）。这是
        // best-effort 协作式取消的有意取舍（timeout ≠ cancel）：超时的 stdio 工具子进程可能仍在跑，但 Agent
        // 已据 meta.a2c_timeout 拿到超时态响应。如需超时也补发，须改成 token 路径取消而非 drop（后续评估）。
        let outcome = if let Some(timeout) = timeout {
            tokio::time::timeout(
                timeout,
                client.call_tool_cancellable(tool_name, parameters, cancel),
            )
            .await
            .map_err(|_| ComputerError::TimeoutError("Tool execution timed out".to_string()))?
        } else {
            client
                .call_tool_cancellable(tool_name, parameters, cancel)
                .await
        };

        match outcome {
            // 取消胜出：在途调用已就地中断（rmcp 传输已 best-effort 补发 notifications/cancelled）。上抛由
            // Computer 写取消态结果，不在此构造（保持「控制流结果 vs 协议态结果」分层）。
            Ok(CancellableCallOutcome::Cancelled) => Ok(CancellableCallOutcome::Cancelled),
            // 完成：跑与 call_tool 一致的收尾（授权分流可能把 4006/4007 转成协议形状授权结果）。
            Ok(CancellableCallOutcome::Completed(r)) => self
                .finalize_tool_result(&key, tool_name, Ok(r))
                .await
                .map(CancellableCallOutcome::Completed),
            // 上游错误：交由 finalize 的授权分流（Err 路径）；非授权类仍上抛 ProtocolError。
            Err(e) => self
                .finalize_tool_result(&key, tool_name, Err(e))
                .await
                .map(CancellableCallOutcome::Completed),
        }
    }

    /// 工具调用结果收尾——[`Self::call_tool`] 与 [`Self::call_tool_cancellable`] 共用 / shared finalize。
    ///
    /// 上游错误分流（AUTH-01 #23）：授权类（4006/4007）→ 协议形状授权 `CallToolResult` 透传；其余 ProtocolError。
    /// 成功结果：注入合并后的 `tool_meta` + 可选 VRL 转换。
    async fn finalize_tool_result(
        &self,
        bundle_id: &BundleId,
        tool_name: &str,
        result: Result<CallToolResult, MCPClientError>,
    ) -> Result<CallToolResult, ComputerError> {
        // 上游错误分流（AUTH-01 #23）：授权类（4006/4007）→ 以协议形状的授权 CallToolResult 透传
        // （error-handling.md §403，内嵌结果级 meta，**非** flat ErrorPayload）；其余维持通用 ProtocolError。
        // Branch upstream errors: authorization (4006/4007) surfaces a protocol-shaped auth
        // CallToolResult; everything else stays a generic ProtocolError.
        let mut result = match result {
            Ok(r) => r,
            Err(e) => match auth_error::classify_auth_error(&e) {
                Some(code) => {
                    let hint = auth_error::build_default_auth_hint(code);
                    // 协议 0.3.0 §身份正交性（#18）：授权错误 `meta.mcp_server` = **bundle_id**（形参 bundle_id
                    // 即 call_tool 传入的 bundle_id 身份键），与 `get_config` 归属一致，Agent 可 correlate 到具体 server。
                    return Ok(auth_error::build_auth_error_result(
                        bundle_id.as_str(),
                        code,
                        hint,
                    ));
                }
                None => {
                    return Err(ComputerError::ProtocolError(format!(
                        "Tool execution failed: {}",
                        e
                    )))
                }
            },
        };

        // 添加工具元数据到结果 / Add tool metadata to result
        let config = {
            let configs = self.servers_config.read().await;
            configs.get(bundle_id).cloned()
        };

        if let Some(config) = config {
            if let Some(tool_meta) = self.merged_tool_meta(&config, tool_name) {
                if result.meta.is_none() {
                    result.meta = Some(rmcp::model::Meta::new());
                }
                if let Some(ref mut meta) = result.meta {
                    meta.insert(
                        A2C_TOOL_META.to_string(),
                        serde_json::to_value(tool_meta).unwrap(),
                    );
                }
            }

            // VRL转换 / VRL transformation
            if let Some(vrl_script) = config.vrl() {
                // 获取原始参数用于VRL处理
                // Note: 这里需要从调用栈获取原始参数，暂时使用空对象
                let parameters = serde_json::json!({});

                // 创建VRL事件，包含工具调用结果和元数据
                let mut event = serde_json::to_value(&result).unwrap_or_default();
                if let Value::Object(ref mut map) = event {
                    map.insert(
                        "tool_name".to_string(),
                        Value::String(tool_name.to_string()),
                    );
                    map.insert("parameters".to_string(), parameters);
                }

                // 执行VRL转换
                let mut runtime = VrlRuntime::new();
                match runtime.run(vrl_script, event, "UTC") {
                    Ok(vrl_result) => {
                        // 将转换后的结果存储到meta中
                        if result.meta.is_none() {
                            result.meta = Some(rmcp::model::Meta::new());
                        }
                        if let Some(ref mut meta) = result.meta {
                            // 将转换后的结果序列化为JSON字符串
                            if let Ok(transformed_json) =
                                serde_json::to_string(&vrl_result.processed_event)
                            {
                                meta.insert(
                                    A2C_VRL_TRANSFORMED.to_string(),
                                    Value::String(transformed_json),
                                );
                            }
                        }
                        debug!(
                            "VRL转换成功 / VRL transformation succeeded for tool '{}'",
                            tool_name
                        );
                    }
                    Err(e) => {
                        warn!(
                            "VRL转换失败 / VRL transformation failed for tool '{}': {}. 原始结果将正常返回 / Original result will be returned normally.",
                            tool_name, e
                        );
                    }
                }
            }
        }

        Ok(result)
    }

    /// 执行工具（支持别名） / Execute tool (supports alias)
    pub async fn execute_tool(
        &self,
        tool_name: &str,
        parameters: serde_json::Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<CallToolResult, ComputerError> {
        let (bundle_id, _server_name, original_tool_name) =
            self.validate_tool_call(tool_name, &parameters).await?;
        self.call_tool(bundle_id.as_str(), &original_tool_name, parameters, timeout)
            .await
    }

    /// 单 server 的投影规则（#186 单源化 #182 语义）/ orthogonal runtime projection for one server。
    ///
    /// `connection` 优先级：激活 `Stopped` → `Disconnected`（掩蔽 remembered 残留）→
    /// `remembered == AuthorizationRequired`（终态用户操作边界，优先于并发采样的 live）→
    /// live `ClientState` 映射 → `remembered` 回退（无则 `Disconnected`）。**本函数为快照与事件的
    /// 单一真相**——两者靠它保持一致（resync 不变量）。
    fn project_one(
        bundle_id: BundleId,
        name: ServerName,
        activation: MCPServerActivationState,
        remembered: Option<MCPServerConnectionState>,
        live: Option<ClientState>,
    ) -> MCPServerRuntimeStatus {
        let connection = if activation == MCPServerActivationState::Stopped {
            MCPServerConnectionState::Disconnected
        } else if remembered == Some(MCPServerConnectionState::AuthorizationRequired) {
            MCPServerConnectionState::AuthorizationRequired
        } else if let Some(state) = live {
            match state {
                ClientState::Initialized => MCPServerConnectionState::Connecting,
                ClientState::Connected => MCPServerConnectionState::Connected,
                ClientState::Disconnected => MCPServerConnectionState::Disconnected,
                ClientState::Error => MCPServerConnectionState::Error,
            }
        } else {
            remembered.unwrap_or(MCPServerConnectionState::Disconnected)
        };
        MCPServerRuntimeStatus {
            bundle_id,
            name,
            activation,
            connection,
        }
    }

    /// 声明行集：声明 ∪ 已物化配置（后者是当前渲染进程名，优先）/ declared runtime rows。
    ///
    /// 合并规则的**单一代码落点**（#186 复审）：快照路径与弱锚点投影都经
    /// [`Self::declared_runtime_rows_from`] 取行，避免两处复制同一规则后漂移。
    async fn declared_runtime_rows(&self) -> Vec<(BundleId, ServerName)> {
        Self::declared_runtime_rows_from(&self.server_declarations, &self.servers_config).await
    }

    /// 声明行合并核心：通过字段锁引用读取（非 `&self`），供弱锚点升级后的回调投影复用。
    async fn declared_runtime_rows_from(
        server_declarations: &RwLock<HashMap<BundleId, ServerDeclaration>>,
        servers_config: &RwLock<HashMap<BundleId, MCPServerConfig>>,
    ) -> Vec<(BundleId, ServerName)> {
        let mut declared_names: HashMap<BundleId, ServerName> = server_declarations
            .read()
            .await
            .iter()
            .map(|(bundle_id, declaration)| (bundle_id.clone(), declaration.name.clone()))
            .collect();
        // Keep direct test/standalone injections observable, while preferring the current rendered
        // process name whenever a materialized config exists.
        declared_names.extend(
            servers_config
                .read()
                .await
                .iter()
                .map(|(bundle_id, config)| (bundle_id.clone(), config.name().to_string())),
        );
        declared_names.into_iter().collect()
    }

    /// 获取正交的服务器运行时状态 / Get orthogonal server runtime statuses.
    pub async fn get_server_runtime_statuses(&self) -> Vec<MCPServerRuntimeStatus> {
        let configs = self.declared_runtime_rows().await;
        let activation_intents = self.activation_intents.read().await.clone();
        let remembered_connections = self.connection_states.read().await.clone();
        // `client.state()` 可能走 `BaseMCPClient` 的 block_in_place 降级路径——guard 释放后再调用
        // （与 `project_runtime_status` 同姿势，避免持读锁阻塞 worker，#186 复审）。
        let live_connections: HashMap<BundleId, ClientState> = {
            let clients = self.active_clients.read().await.clone();
            clients
                .into_iter()
                .map(|(bundle_id, client)| (bundle_id, client.state()))
                .collect()
        };

        configs
            .into_iter()
            .map(|(bundle_id, name)| {
                let activation = if activation_intents.contains(&bundle_id) {
                    MCPServerActivationState::Started
                } else {
                    MCPServerActivationState::Stopped
                };
                let remembered = remembered_connections.get(&bundle_id).copied();
                Self::project_one(
                    bundle_id.clone(),
                    name,
                    activation,
                    remembered,
                    live_connections.get(&bundle_id).copied(),
                )
            })
            .collect()
    }

    /// 单 server 的当前投影（#186 事件变化检测用；与快照同源）/ projected status for one server。
    ///
    /// 锁序与 [`Self::get_server_runtime_statuses`] 一致（声明名 → 激活意图 → remembered → live），
    /// 每把读锁 clone 后即放、不跨 await；`client.state()` 在 `active_clients` guard 释放后调用
    /// （同步 trait 调用，避免持锁触发 `BaseMCPClient::state()` 的 block_in_place 降级路径）。
    async fn project_runtime_status(&self, bundle_id: &BundleId) -> Option<MCPServerRuntimeStatus> {
        Self::project_runtime_status_from(
            &self.server_declarations,
            &self.servers_config,
            &self.activation_intents,
            &self.connection_states,
            &self.active_clients,
            bundle_id,
        )
        .await
    }

    /// 投影核心（快照 / 事件 / 弱锚点 fire 三方**单一真相**）：通过字段锁引用而非 `&self` 读取，
    /// 使回调弱引用升级后的任务复用同一投影逻辑（#186 复审断环）。
    async fn project_runtime_status_from(
        server_declarations: &RwLock<HashMap<BundleId, ServerDeclaration>>,
        servers_config: &RwLock<HashMap<BundleId, MCPServerConfig>>,
        activation_intents: &RwLock<HashSet<BundleId>>,
        connection_states: &RwLock<HashMap<BundleId, MCPServerConnectionState>>,
        active_clients: &RwLock<HashMap<BundleId, StdArc<dyn MCPClientProtocol>>>,
        bundle_id: &BundleId,
    ) -> Option<MCPServerRuntimeStatus> {
        let (name, activation, remembered, live) = {
            let name = Self::declared_runtime_rows_from(server_declarations, servers_config)
                .await
                .into_iter()
                .find(|(id, _)| id == bundle_id)
                .map(|(_, name)| name)?;
            let activation = if activation_intents.read().await.contains(bundle_id) {
                MCPServerActivationState::Started
            } else {
                MCPServerActivationState::Stopped
            };
            let remembered = connection_states.read().await.get(bundle_id).copied();
            let live_client = { active_clients.read().await.get(bundle_id).cloned() };
            let live = live_client.map(|client| client.state());
            (name, activation, remembered, live)
        };
        Some(Self::project_one(
            bundle_id.clone(),
            name,
            activation,
            remembered,
            live,
        ))
    }

    /// 回调闭包捕获的弱锚点集（[`ProjectionAnchors`]）/ weak anchors captured by the state-change callback.
    fn projection_anchors(&self) -> ProjectionAnchors {
        ProjectionAnchors {
            runtime_status: self.runtime_status.as_ref().map(Arc::downgrade),
            server_declarations: Arc::downgrade(&self.server_declarations),
            servers_config: Arc::downgrade(&self.servers_config),
            activation_intents: Arc::downgrade(&self.activation_intents),
            connection_states: Arc::downgrade(&self.connection_states),
            active_clients: Arc::downgrade(&self.active_clients),
            connection_tx: Arc::downgrade(&self.connection_tx),
        }
    }

    /// #322 S5：传输自然死亡（live `Error`）经状态回调收敛 manager remembered 状态。
    ///
    /// 调用方持有 per-bundle lifecycle 锁（与 start/stop/health 重连串行）。五重 guard 防止陈旧/迟到写入：
    /// 1. 弱引用 client 已亡（manager 已 drop 或 client 已释放）；
    /// 2. `dead_client` 当前 live 状态仍为 `Error`（重连/断开已改写则跳过）；
    /// 3. 当前无 activation intent（已被 stop/remove）；
    /// 4. `active_clients` 已指向别的 client（`Arc::ptr_eq` 不匹配）；
    /// 5. remembered 已是 `AuthorizationRequired`（OAuth 清除优先，不得被覆盖）。
    ///
    /// 锁序：lifecycle 锁 → 各 manager 锁（分别获取、不嵌套）；本函数不在任何锁内调用 `fire_projected`。
    /// 返回是否实际写入了 remembered Error（调用方据此发一次 connection-state=false）。
    async fn converge_error_remembered(
        anchors: &ProjectionAnchors,
        bundle_id: &BundleId,
        dead_client: &StdArc<dyn MCPClientProtocol>,
    ) -> bool {
        if dead_client.state() != ClientState::Error {
            return false;
        }
        let (Some(activation_intents), Some(active_clients), Some(connection_states)) = (
            anchors.activation_intents.upgrade(),
            anchors.active_clients.upgrade(),
            anchors.connection_states.upgrade(),
        ) else {
            return false;
        };
        if !activation_intents.read().await.contains(bundle_id) {
            return false;
        }
        let is_current = active_clients
            .read()
            .await
            .get(bundle_id)
            .is_some_and(|current| StdArc::ptr_eq(current, dead_client));
        if !is_current {
            return false;
        }
        let mut states = connection_states.write().await;
        if matches!(
            states.get(bundle_id),
            Some(MCPServerConnectionState::AuthorizationRequired)
        ) {
            return false;
        }
        states.insert(bundle_id.clone(), MCPServerConnectionState::Error);
        true
    }

    /// 经弱锚点升级后的投影发布（[`Self::fire_projected_if_changed`] 的断环形态）：任一锚点已亡
    /// （manager 已 drop）→ no-op。投影核心与快照 / 事件同源。
    async fn fire_projected(anchors: &ProjectionAnchors, bundle_id: &BundleId) {
        let Some(runtime_status) = &anchors.runtime_status else {
            return;
        };
        let (
            Some(runtime_status),
            Some(server_declarations),
            Some(servers_config),
            Some(activation_intents),
            Some(connection_states),
            Some(active_clients),
        ) = (
            runtime_status.upgrade(),
            anchors.server_declarations.upgrade(),
            anchors.servers_config.upgrade(),
            anchors.activation_intents.upgrade(),
            anchors.connection_states.upgrade(),
            anchors.active_clients.upgrade(),
        )
        else {
            return;
        };
        let Some(status) = Self::project_runtime_status_from(
            &server_declarations,
            &servers_config,
            &activation_intents,
            &connection_states,
            &active_clients,
            bundle_id,
        )
        .await
        else {
            return;
        };
        runtime_status.update_server_status(bundle_id.clone(), status);
    }

    /// #186：投影变化检测并发布逐 server 状态事件。
    ///
    /// 单 server 投影与快照**同源**（[`Self::project_runtime_status`] 与
    /// [`Self::get_server_runtime_statuses`] 共用 [`Self::project_one`]），resync 不变量成立；
    /// 重复 / 未变状态由 [`RuntimeStatus::update_server_status`] 去重吸收。
    /// 无事件 sink（裸 `MCPServerManager::new()` 单测）或 server 未声明 → no-op。
    ///
    /// **调用约束（死锁不变量）**：本函数读取全部 manager 状态锁，调用方除 per-bundle
    /// lifecycle 锁（本函数不触碰它）外**不得持有任何 manager 锁**——持写锁调用即同任务
    /// 自死锁（持写锁等读锁、永不唤醒）。
    pub(crate) async fn fire_projected_if_changed(&self, bundle_id: &BundleId) {
        let Some(runtime_status) = &self.runtime_status else {
            return;
        };
        let Some(status) = self.project_runtime_status(bundle_id).await else {
            return;
        };
        runtime_status.update_server_status(bundle_id.clone(), status);
    }

    /// 获取服务器状态列表 `(bundle_id, name, is_active, state)` / Get server status list。
    ///
    /// **每行自带身份键（#127）**：`.0` = `bundle_id`（唯一身份、寻址键），`.1` = display 名（人类可读、
    /// 可碰撞、非身份）。此前只出 name，调用方（CLI `status`）须再按 name 去 join 一张 name-keyed 的
    /// bundle_id 映射——同名 server 在那张映射里折叠，导致两行打印**同一个** `bundle_id`、用户按
    /// `server rm <bundle_id>` 删错对象。同源直出即消除该 join。
    ///
    /// 兼容 tuple 中 `is_active` 现在投影控制面 `is_started`；`state` 投影数据面连接状态。新代码应优先使用
    /// [`Self::get_server_runtime_statuses`]，避免再次把两个维度耦合。
    pub async fn get_server_status(&self) -> Vec<(BundleId, ServerName, bool, String)> {
        self.get_server_runtime_statuses()
            .await
            .into_iter()
            .map(|status| {
                let is_started = status.is_started();
                (
                    status.bundle_id,
                    status.name,
                    is_started,
                    status.connection.to_string(),
                )
            })
            .collect()
    }

    /// 获取所有服务器配置（用于 GetComputerConfigRet）
    /// Get all server configurations (for GetComputerConfigRet)
    ///
    /// **协议 0.3.0 §身份正交性（#18）**：返回字典 **key = `bundle_id`**（server 唯一身份，非 `name`）；每个 value
    /// 额外带 `name`（纯 display，key 不再人类可读，故须显式暴露展示名）。
    /// Returns format: `{ bundle_id: { name, type, status, disabled, ... } }`。
    pub async fn get_server_configs(&self) -> serde_json::Value {
        let configs = self.servers_config.read().await.clone();
        self.get_server_configs_for(&configs).await
    }

    /// Project caller-owned configs with this Manager's runtime status. `Computer` uses this with
    /// raw desired declarations so control-plane responses never expose rendered input values.
    pub(crate) async fn get_server_configs_for(
        &self,
        configs: &HashMap<BundleId, MCPServerConfig>,
    ) -> serde_json::Value {
        let runtime_statuses: HashMap<BundleId, MCPServerRuntimeStatus> = self
            .get_server_runtime_statuses()
            .await
            .into_iter()
            .map(|status| (status.bundle_id.clone(), status))
            .collect();

        let mut result = serde_json::Map::new();

        for (bundle_id, config) in configs.iter() {
            let runtime = runtime_statuses.get(bundle_id);
            let is_active = runtime.is_some_and(MCPServerRuntimeStatus::is_started);
            let is_connected = runtime.is_some_and(MCPServerRuntimeStatus::is_connected);
            let state = runtime
                .map(|status| status.connection.to_string())
                .unwrap_or_else(|| MCPServerConnectionState::Disconnected.to_string());

            // 构建服务器配置信息 / Build server config info
            let mut server_info = serde_json::Map::new();

            // 展示名（key 现为 bundle_id，须显式带 name 供 display / tool→server 归属）/ display name。
            server_info.insert(
                "name".to_string(),
                serde_json::Value::String(config.name().to_string()),
            );

            // 添加类型信息 / Add type info
            let server_type = match config {
                MCPServerConfig::Stdio(_) => "stdio",
                MCPServerConfig::Sse(_) => "sse",
                MCPServerConfig::Http(_) => "http",
            };
            server_info.insert(
                "type".to_string(),
                serde_json::Value::String(server_type.to_string()),
            );

            // 添加状态信息 / Add status info
            server_info.insert("status".to_string(), serde_json::Value::String(state));
            server_info.insert("is_active".to_string(), serde_json::Value::Bool(is_active));
            server_info.insert(
                "is_connected".to_string(),
                serde_json::Value::Bool(is_connected),
            );
            server_info.insert(
                "disabled".to_string(),
                serde_json::Value::Bool(config.disabled()),
            );

            // 添加禁用工具列表 / Add forbidden tools list
            let forbidden_tools: Vec<serde_json::Value> = config
                .forbidden_tools()
                .iter()
                .map(|t| serde_json::Value::String(t.clone()))
                .collect();
            server_info.insert(
                "forbidden_tools".to_string(),
                serde_json::Value::Array(forbidden_tools),
            );

            // 添加工具元数据 / Add tool metadata
            if let Ok(tool_meta_json) = serde_json::to_value(config.tool_meta()) {
                server_info.insert("tool_meta".to_string(), tool_meta_json);
            }

            // 添加默认工具元数据 / Add default tool metadata
            if let Some(default_meta) = config.default_tool_meta() {
                if let Ok(default_meta_json) = serde_json::to_value(default_meta) {
                    server_info.insert("default_tool_meta".to_string(), default_meta_json);
                }
            }

            // 添加 VRL 脚本（如果有）/ Add VRL script if present
            if let Some(vrl) = config.vrl() {
                server_info.insert(
                    "vrl".to_string(),
                    serde_json::Value::String(vrl.to_string()),
                );
            }

            // 添加服务器参数（根据类型）/ Add server parameters based on type
            match config {
                MCPServerConfig::Stdio(stdio_config) => {
                    if let Ok(params_json) = serde_json::to_value(&stdio_config.server_parameters) {
                        server_info.insert("server_parameters".to_string(), params_json);
                    }
                    if let Some(timeout_secs) = stdio_config.connect_timeout_secs {
                        server_info.insert(
                            "connect_timeout_secs".to_string(),
                            serde_json::Value::from(timeout_secs),
                        );
                    }
                }
                MCPServerConfig::Sse(sse_config) => {
                    if let Ok(params_json) = serde_json::to_value(&sse_config.server_parameters) {
                        server_info.insert("server_parameters".to_string(), params_json);
                    }
                }
                MCPServerConfig::Http(http_config) => {
                    if let Ok(params_json) = serde_json::to_value(&http_config.server_parameters) {
                        server_info.insert("server_parameters".to_string(), params_json);
                    }
                }
            }

            // key = bundle_id（server 唯一身份，协议 0.3.0 #18）；name 已作为 value 字段暴露。
            result.insert(
                bundle_id.to_string(),
                serde_json::Value::Object(server_info),
            );
        }

        serde_json::Value::Object(result)
    }

    /// 获取可用工具列表 / Get available tools list
    ///
    /// 与 [`validate_tool_call`](Self::validate_tool_call) **共享同一份** `tool_routes`：每项
    /// 产出 `SMCPTool.name = exposed_tool_name`（`{bundle_id}__{alias ?? 原始名}`）。原始工具名只从 `route`
    /// 读取（永不从 exposed 名 split 反解，协议 0.3.0 单射性）。
    ///
    /// 本方法丢弃每项的 `bundle_id`；wire 产出需要 [`SMCPTool`](smcp::SMCPTool) 的 `bundle_id`（协议 0.3.0
    /// D1 / #136）时改用 `list_available_tools_with_bundle_id`（本 crate 内部）。
    pub async fn list_available_tools(&self) -> Vec<Tool> {
        self.list_available_tools_with_bundle_id()
            .await
            .into_iter()
            .map(|(_, tool)| tool)
            .collect()
    }

    /// 同 [`list_available_tools`](Self::list_available_tools)，但每项额外携带其**解析后** `bundle_id`
    /// （= `route.bundle_id`，恒非空）。
    ///
    /// 供 wire 产出 [`SMCPTool.bundle_id`](smcp::SMCPTool) 用（协议 0.3.0 D1 / #136）：Agent 据此把工具
    /// 归属回具体 server，**MUST NOT** 切分 exposed name 的 `__` 前缀反推——故 bundle_id 只从 `route` 取，
    /// 与 `name`（exposed 名）在同一循环内配对，无二次解析。
    pub(crate) async fn list_available_tools_with_bundle_id(&self) -> Vec<(BundleId, Tool)> {
        // Snapshot local projection/authority/config only. No global guard may cross tools/list:
        // OAuth clear must be able to remove the active client and withdraw routes even when an
        // upstream server never answers this Agent pull.
        let snapshots = {
            let routes = self.tool_routes.read().await;
            let clients = self.active_clients.read().await;
            let configs = self.servers_config.read().await;
            let generations = self.active_client_generations.read().await;
            routes
                .iter()
                .filter_map(|(exposed_name, route)| {
                    let client = clients.get(&route.bundle_id)?.clone();
                    let generation = generations
                        .get(&route.bundle_id)
                        .copied()
                        .unwrap_or_default();
                    // #200：装配点携带 **config**（而非预合并 tool_meta）——三层合并 reconcile 需在拿到
                    // 原生 Tool 后按「有声明/无声明」分四分支（config-only 预合并丢掉了「声明存在性」信息）。
                    let config = configs.get(&route.bundle_id).cloned();
                    Some((
                        exposed_name.clone(),
                        route.clone(),
                        client,
                        generation,
                        config,
                    ))
                })
                .collect::<Vec<_>>()
        };
        let mut candidates = Vec::new();

        // #200 畸形声明诊断：每 server 每次 tools/list 刷新至多一次（#151 R1' 防刷屏先例，协议
        // config-diagnostics 按 server 聚合——批量畸形工具只打一条）。
        let mut warned_servers: HashSet<BundleId> = HashSet::new();

        // 每 bundle_id 仅拉一次 tools/list，跨该 server 的多个 routed tool 复用（对齐 Python `available_tools`
        // 的 `servers_cached_tools`；修 #91：此前每 tool 都调 list_tools → N 工具 = N 次冗余往返）。「每 server
        // 一次」仅在 list_tools **成功**时成立：持续报错则不写缓存、后续 routed tool 会重试（吞错、跳过、不 panic）。
        let mut server_tools_cache: HashMap<BundleId, Vec<Tool>> = HashMap::new();

        for (exposed_name, route, client, generation, config) in snapshots {
            let bundle_id = &route.bundle_id;

            // 该 server 首见 → 拉一次并缓存；拉取失败 → 跳过（保留吞错、跳过语义）。
            if !server_tools_cache.contains_key(bundle_id) {
                match client.list_tools().await {
                    Ok(list) => {
                        server_tools_cache.insert(bundle_id.clone(), list);
                    }
                    Err(_) => continue,
                }
            }
            let tool_list = &server_tools_cache[bundle_id];

            // 原始工具名只从 route 取（不从 exposed 名解析）/ original tool name comes from the route only。
            let original_name = &route.original_tool_name;

            // 从缓存查匹配项；命中则产出**改名副本**（exposed 名，缓存被复用勿原地 mutate；与 Python 一致）。
            if let Some(tool) = tool_list
                .iter()
                .find(|t| t.name.as_ref() == original_name.as_str())
            {
                // #200：三层合并 reconcile 落点（协议 §ToolMeta 三层合并规则）——对每个 Tool 无条件消费并
                // 校验 Server 声明（即使 tool_meta/default_tool_meta 均不存在），四分支产出 agent-facing 副本。
                let display_tool = self.agent_facing_tool_reconciled(
                    tool.clone(),
                    &exposed_name,
                    config.as_ref(),
                    &route,
                    &mut warned_servers,
                );

                candidates.push((exposed_name, route, client, generation, display_tool));
            }
        }

        // Revalidate both authority identity and route identity immediately before publishing the
        // pull result. The guards are held only for local filtering, so clear either follows this
        // completed pull or wins first and removes every stale candidate.
        let routes = self.tool_routes.read().await;
        let clients = self.active_clients.read().await;
        let generations = self.active_client_generations.read().await;
        candidates
            .into_iter()
            .filter_map(
                |(exposed_name, route, snapshot_client, snapshot_generation, tool)| {
                    let route_is_current = routes.get(&exposed_name) == Some(&route);
                    let client_is_current = clients
                        .get(&route.bundle_id)
                        .is_some_and(|current| StdArc::ptr_eq(current, &snapshot_client));
                    let generation_is_current = generations
                        .get(&route.bundle_id)
                        .copied()
                        .unwrap_or_default()
                        == snapshot_generation;
                    (generation_is_current && route_is_current && client_is_current)
                        .then_some((route.bundle_id, tool))
                },
            )
            .collect()
    }

    /// 活动客户端快照，附 `bundle_id`（身份键）+ 展示名。供需要身份的窗口枚举路径共用。
    ///
    /// 身份/分组/寻址一律用 `.0` 的 `bundle_id`（协议 §身份正交性：`name` 允许碰撞）；展示名
    /// （`.1`）仅供**展示**场合（诊断、日志）。极端情况下（config 已移除但 client 尚存）展示名
    /// 回退用 `bundle_id` 作名。
    async fn active_clients_with_identity(
        &self,
    ) -> Vec<(BundleId, ServerName, StdArc<dyn MCPClientProtocol>)> {
        let clients = self.active_clients.read().await;
        let configs = self.servers_config.read().await;
        clients
            .iter()
            .map(|(bundle_id, client)| {
                let name = configs
                    .get(bundle_id)
                    .map(|c| c.name().to_string())
                    .unwrap_or_else(|| bundle_id.to_string());
                (bundle_id.clone(), name, client.clone())
            })
            .collect()
    }

    /// 列出所有窗口资源 / List all window resources
    /// 聚合所有活动客户端的 window:// 资源，可选按 URI 完全匹配过滤
    /// Aggregates window:// resources from all active clients, optionally filtered by exact URI match
    ///
    /// #161 起为 [`list_windows_with_diagnostics`](Self::list_windows_with_diagnostics) 的丢身份投影
    /// （仅保留展示名）——失败 server 同样 warn+skip，聚合循环不再重复实现。
    pub async fn list_all_windows(&self, window_uri: Option<&str>) -> Vec<(ServerName, Resource)> {
        self.list_windows_with_diagnostics(window_uri)
            .await
            .windows
            .into_iter()
            .map(|(_, server_name, resource)| (server_name, resource))
            .collect()
    }

    /// 枚举所有窗口资源，携带**稳定身份 `bundle_id`** + 展示名，**不读取窗口内容**。
    ///
    /// Enumerate all window resources tagged with **stable identity `bundle_id`** + display name,
    /// **without reading window contents**.
    ///
    /// 介于 [`list_all_windows`](Self::list_all_windows)（仅展示名、丢身份）与
    /// [`get_windows_details`](Self::get_windows_details)（携带身份但 eager-read 且读取失败丢窗）之间：
    /// 只调用 [`list_windows`](MCPClientProtocol::list_windows)（resources/list），**从不调用**
    /// [`get_window_detail`](MCPClientProtocol::get_window_detail)（resources/read）。因此：
    /// - 两个展示名相同、`bundle_id` 不同的 server，其窗口均无歧义返回（协议 §身份正交性）。
    /// - 单个窗口 `resources/read` 失败**不影响**该窗口或其余窗口的枚举结果（本方法压根不读取）。
    ///
    /// `window://` host 属 MCP 自选、透传不解释（正交）。`window_uri` 为 `Some` 时按 URI 完全匹配过滤。
    /// 需读取单个窗口详情请用 [`get_window_detail`](Self::get_window_detail)。
    ///
    /// #161 起为 [`list_windows_with_diagnostics`](Self::list_windows_with_diagnostics) 的 `.windows`
    /// 投影（逐 server 失败诊断在结构化结果中，本签名保持向后兼容）。
    pub async fn list_windows_with_identity(
        &self,
        window_uri: Option<&str>,
    ) -> Vec<(BundleId, ServerName, Resource)> {
        self.list_windows_with_diagnostics(window_uri).await.windows
    }

    /// #161：结构化窗口枚举——携带逐 server 诊断，可区分「成功空集 / capability 缺失 / 全部失败 /
    /// 部分成功」（下游 TFRC-75 需分别展示；`list_windows_with_identity` 只保留其 `.windows` 投影）。
    ///
    /// Structured window enumeration with per-server diagnostics, distinguishing success-empty /
    /// missing-capability / all-failed / partial-success (see [`WindowEnumerationReport::status`]).
    ///
    /// 与 [`list_windows_with_identity`](Self::list_windows_with_identity) 同源的契约：
    /// - 只调 [`list_windows`](MCPClientProtocol::list_windows)（resources/list），**从不调用**
    ///   [`get_window_detail`](MCPClientProtocol::get_window_detail)（resources/read）。
    /// - 逐 server 失败 **不中断其余 server**：成功窗口全保留（`windows`），失败进 `failures`
    ///   （以 `bundle_id` 标识——协议 §身份正交性，展示名仅随附）。
    /// - capability 缺失的区分依赖 client 层能力门（`list_windows` 未声明 `resources` →
    ///   `CapabilityNotSupported`，三传输统一，INT-04 #78 同款）。
    ///
    /// `servers_with_resources_capability` 为「通过能力门」的近似计数（连接失败先于能力检查，
    /// 详见 [`WindowEnumerationReport`] 字段文档）。`window_uri` 为 `Some` 时按 URI 完全匹配过滤
    /// （只作用于 `windows`，不影响 `servers_attempted`/`failures`/能力计数）。
    pub async fn list_windows_with_diagnostics(
        &self,
        window_uri: Option<&str>,
    ) -> WindowEnumerationReport {
        let entries = self.active_clients_with_identity().await;
        let servers_attempted = entries.len();

        let mut windows = Vec::new();
        let mut failures = Vec::new();
        for (bundle_id, server_name, client) in entries {
            let enumerated = match client.list_windows().await {
                Ok(w) => w,
                Err(e) => {
                    warn!(
                        "Failed to list windows from server '{}': {}",
                        server_name, e
                    );
                    failures.push(WindowEnumerationFailure {
                        bundle_id,
                        server_name,
                        category: WindowEnumerationErrorCategory::from(&e),
                        message: e.to_string(),
                    });
                    continue;
                }
            };
            for resource in enumerated {
                if let Some(uri_filter) = window_uri {
                    if resource.uri.as_str() != uri_filter {
                        continue;
                    }
                }
                windows.push((bundle_id.clone(), server_name.clone(), resource));
            }
        }

        let servers_with_resources_capability = servers_attempted
            - failures
                .iter()
                .filter(|f| {
                    f.category == WindowEnumerationErrorCategory::MissingResourcesCapability
                })
                .count();

        WindowEnumerationReport {
            windows,
            servers_attempted,
            servers_with_resources_capability,
            failures,
        }
    }

    /// 枚举活跃 MCP Server 的 `skill://` 资源（附 server 归属），**完整消费 cursor 翻页直至末尾**。
    /// Enumerate `skill://` resources from active MCP servers (with owning server), exhausting cursor pages。
    ///
    /// 与 [`list_resources_page`](MCPClientProtocol::list_resources_page)（单页、Agent 控制翻页）不同：
    /// SKILL 物化由 Computer 主导，须拿到**全量** `skill://` 集合，故在此完整消费翻页（协议 skill.md §12）。
    /// 未声明 `resources` 能力或枚举出错的 server **跳过**（记 ERROR、不中断其余），对齐「SKILL 通道不使用
    /// 4015——无 resources 能力的 server 在物化阶段即被排除」（skill.md §1.5）。
    /// Unlike `list_resources_page` (single-page, Agent-driven): Computer-driven SKILL materialization needs
    /// the full `skill://` set, so pages are exhausted here. Servers lacking `resources` or erroring are skipped.
    ///
    /// `bundle_id` 给定则仅枚举该 server（用于 ResourceListChanged 单 server 重枚举）。
    ///
    /// **协议 0.3.0 §身份正交性（#127）**：标注与过滤均用 `bundle_id`（`active_clients` 键，server 唯一
    /// 身份），**不经 name 解析**——mcp 形态 SKILL 的 name / `source` / 磁盘落点全部由它构成（skill.md
    /// §1.3），退回 display 名会让两个同名 server 撞名、令其一的 SKILL 隐身。对齐 [`list_resources`] 的
    /// bundle_id 直查先例。
    ///
    /// [`list_resources`]: Self::list_resources
    pub async fn list_skill_resources(&self, bundle_id: Option<&str>) -> Vec<(BundleId, Resource)> {
        // bundle_id 直查/过滤 active_clients（身份键 == 键，不经 name 解析）。
        let clients: Vec<(BundleId, StdArc<dyn MCPClientProtocol>)> = self
            .active_clients
            .read()
            .await
            .iter()
            .filter(|(bid, _)| bundle_id.is_none() || bundle_id == Some(bid.as_str()))
            .map(|(bid, client)| (bid.clone(), client.clone()))
            .collect();

        let mut results = Vec::new();
        for (sname, client) in clients {
            let mut cursor: Option<String> = None;
            let mut pages = 0usize;
            loop {
                match client.list_resources_page(cursor.clone()).await {
                    Ok((page, next)) => {
                        for resource in page {
                            if resource.uri.starts_with(SKILL_URI_PREFIX) {
                                results.push((sname.clone(), resource));
                            }
                        }
                        pages += 1;
                        match next {
                            Some(c) => cursor = Some(c),
                            None => break,
                        }
                        if pages >= MAX_SKILL_LIST_PAGES {
                            error!(
                                "list_skill_resources: server '{}' exceeded {} pages \
                                 (non-terminating cursor?); aborting enumeration for this server",
                                sname, MAX_SKILL_LIST_PAGES
                            );
                            break;
                        }
                    }
                    Err(e) => {
                        // 未声明 resources 能力 / 连接异常 / 翻页失败 → 跳过该 server，不阻断其余。
                        error!("Error listing skill resources for '{}': {}", sname, e);
                        break;
                    }
                }
            }
        }
        results
    }

    /// 带结构化诊断的 SKILL 枚举（#308）：按 server 并发、单 server 独立超时；任一页失败 / 翻页超限 →
    /// `Failed`（**绝不**当作权威空集）；缺 `resources` capability → `NoResourcesCapability`（权威空）。
    ///
    /// 与旧 [`list_skill_resources`](Self::list_skill_resources)（有损投影，仅保留成功页）不同：调用方
    /// （刷新引擎）据此区分「成功空集合 / 失败」并落实「枚举失败保留既有 refs」语义。
    #[allow(deprecated)] // #318：populate deprecated `servers_attempted` for patch compatibility.
    pub async fn enumerate_skill_resources_with_diagnostics(
        &self,
        bundle_id: Option<&str>,
    ) -> SkillEnumerationReport {
        let clients: Vec<(BundleId, StdArc<dyn MCPClientProtocol>)> = self
            .active_clients
            .read()
            .await
            .iter()
            .filter(|(bid, _)| bundle_id.is_none() || bundle_id == Some(bid.as_str()))
            .map(|(bid, client)| (bid.clone(), client.clone()))
            .collect();
        let servers_attempted = clients.len();
        let servers =
            futures::future::join_all(clients.into_iter().map(|(bid, client)| async move {
                let outcome = match tokio::time::timeout(
                    MCP_SKILL_ENUMERATION_TIMEOUT,
                    Self::enumerate_skill_resources_one(client.as_ref()),
                )
                .await
                {
                    Err(_) => SkillServerEnumerationOutcome::Failed {
                        category: SkillEnumerationErrorCategory::Timeout,
                        message: "SKILL enumeration timed out".to_string(),
                    },
                    Ok(Ok(resources)) => SkillServerEnumerationOutcome::Resources(resources),
                    Ok(Err((SkillEnumerationErrorCategory::MissingResourcesCapability, _))) => {
                        SkillServerEnumerationOutcome::NoResourcesCapability
                    }
                    Ok(Err((category, message))) => {
                        SkillServerEnumerationOutcome::Failed { category, message }
                    }
                };
                SkillServerEnumeration {
                    bundle_id: bid,
                    outcome,
                }
            }))
            .await;
        SkillEnumerationReport {
            servers,
            servers_attempted,
        }
    }

    /// 枚举单个 server 的全量 `skill://` 资源（翻页穷举）；失败带分类返回。
    async fn enumerate_skill_resources_one(
        client: &dyn MCPClientProtocol,
    ) -> Result<Vec<Resource>, (SkillEnumerationErrorCategory, String)> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            let (page, next) = client
                .list_resources_page(cursor.clone())
                .await
                .map_err(|e| {
                    let category = match &e {
                        // 仅「首页未读到任何 skill:// 且无既有页」才是权威空集；翻页中途的
                        // capability 错误不得当成功空列表（否则会移除既有 refs）。
                        MCPClientError::CapabilityNotSupported(_)
                            if pages == 0 && out.is_empty() =>
                        {
                            SkillEnumerationErrorCategory::MissingResourcesCapability
                        }
                        MCPClientError::CapabilityNotSupported(_) => {
                            SkillEnumerationErrorCategory::Protocol
                        }
                        MCPClientError::ConnectionError(_) => {
                            SkillEnumerationErrorCategory::Connection
                        }
                        MCPClientError::HttpAuthentication(_) => {
                            SkillEnumerationErrorCategory::Authentication
                        }
                        MCPClientError::ProtocolError(_) => SkillEnumerationErrorCategory::Protocol,
                        MCPClientError::TimeoutError(_) => SkillEnumerationErrorCategory::Timeout,
                        _ => SkillEnumerationErrorCategory::Other,
                    };
                    (category, e.to_string())
                })?;
            out.extend(
                page.into_iter()
                    .filter(|resource| resource.uri.starts_with(SKILL_URI_PREFIX)),
            );
            pages += 1;
            match next {
                Some(c) => cursor = Some(c),
                None => return Ok(out),
            }
            if pages >= MAX_SKILL_LIST_PAGES {
                return Err((
                    SkillEnumerationErrorCategory::CursorExhausted,
                    format!(
                        "server exceeded {MAX_SKILL_LIST_PAGES} pages (non-terminating cursor?)"
                    ),
                ));
            }
        }
    }

    /// 发布 Computer↔MCP 传输层连接状态确认变化（#308）：重连成功 / 确认 down，经**独立内部**
    /// connection channel 交给 Computer 的单一消费者（不扩展公共 `McpChangeKind`），用于孤儿标记与重连恢复。
    pub(crate) async fn notify_connection_state(&self, bundle_id: &BundleId, connected: bool) {
        if let Some(tx) = self.connection_tx.read().await.as_ref() {
            let _ = tx.send((bundle_id.clone(), connected));
        }
    }

    /// 发布 capability 变化信号（#322）：health give-up 撤路由后由 Computer 消费者 bump revision。
    pub(crate) async fn notify_capability_changed(&self, bundle_id: &BundleId) {
        if let Some(tx) = self.capability_tx.read().await.as_ref() {
            let _ = tx.send(bundle_id.clone());
        }
    }

    /// 当前活跃（含 Error 待重连）client 的 bundle_id 集（对账用）。
    pub(crate) async fn active_bundle_ids(&self) -> Vec<BundleId> {
        self.active_clients.read().await.keys().cloned().collect()
    }

    /// 当前**已连接**（`ClientState::Connected`）的 bundle_id 集——惰性首装只覆盖已连接 source
    /// （协议 skill.md §5/§8.4：不启动/不枚举未连接 server）。
    pub(crate) async fn connected_bundle_ids(&self) -> Vec<BundleId> {
        self.active_clients
            .read()
            .await
            .iter()
            .filter(|(_, client)| client.state() == ClientState::Connected)
            .map(|(bundle_id, _)| bundle_id.clone())
            .collect()
    }

    /// 该 bundle 是否**已知**（已登记声明或已有配置）/ whether the bundle is known.
    ///
    /// #318：与 [`Self::active_bundle_ids`]（已启动）互补——用于把「已知但未启动」与「未知 id」
    /// 区分开（与 `remove_server_by_id` 的存在性检查同源）。
    pub(crate) async fn is_known_bundle(&self, bundle_id: &BundleId) -> bool {
        if self
            .server_declarations
            .read()
            .await
            .contains_key(bundle_id)
        {
            return true;
        }
        self.servers_config.read().await.contains_key(bundle_id)
    }

    /// 单页透传指定 MCP Server 的 `resources/list`（`client:get_resources` 路由层）。
    /// Single-page passthrough of a server's `resources/list` (the `client:get_resources` router)。
    ///
    /// **协议 0.3.0 §身份正交性（#18）**：入参 `bundle_id` = `get_resources.mcp_server`（server 唯一身份，**非
    /// name**），**直查** `active_clients`——不经 name 解析（wire 契约已定 bundle_id）。仅作透传：定位 client →
    /// 调 [`list_resources_page`](MCPClientProtocol::list_resources_page)，不做 scheme/元数据过滤、不聚合，翻页由
    /// 调用方经 cursor 控制。未命中 bundle_id → [`ComputerError::McpServerNotFound`]（携 bundle_id，映射 4014）；
    /// 无 `resources` 能力 → [`ComputerError::McpCapabilityNotSupported`]（映射 4015）。
    pub async fn list_resources(
        &self,
        bundle_id: &str,
        cursor: Option<String>,
    ) -> Result<(Vec<Resource>, Option<String>), ComputerError> {
        // bundle_id 寻址：直查 active_clients（身份键 == 键，不经 name 解析）。未命中 → 4014 携 bundle_id。
        // #141 裁决：形参**保留** `&str`，不改 `&BundleId`。本方法是 **wire 入口**（`mcp_server` 由
        // `client:*` 载荷直送，见 `socketio_client.rs`），正确形状是「边界处解析、失败即协议错」——这里
        // 已经 `try_from` + 非法串归入既有的「未命中 → 4014」。改收 `&BundleId` 只会把解析与 4014 映射
        // 推给每个调用方（含 socketio handler），反而分散。R4 约束的是**做 name 启发式**的治理/生命周期
        // API，本方法零启发式、直接按身份键查表 ⇒ 不在其射程内。
        //
        // 同理适用：`list_skill_resources`、`SkillResourceManager` trait 边界。
        let client = match BundleId::try_from(bundle_id) {
            Ok(key) => self.active_clients.read().await.get(&key).cloned(),
            Err(_) => None,
        };
        let client =
            client.ok_or_else(|| ComputerError::McpServerNotFound(bundle_id.to_string()))?;

        match client.list_resources_page(cursor).await {
            Ok(pair) => Ok(pair),
            Err(MCPClientError::CapabilityNotSupported(cap)) => {
                Err(ComputerError::McpCapabilityNotSupported {
                    bundle_id: bundle_id.to_string(),
                    capability: cap,
                })
            }
            Err(e) => Err(ComputerError::ProtocolError(format!(
                "list_resources '{bundle_id}': {e}"
            ))),
        }
    }

    /// 获取所有窗口资源的详情 / Get details of all window resources
    /// 复用 list_all_windows 聚合窗口列表，再逐个获取内容
    /// Reuses list_all_windows to aggregate window list, then fetches each detail
    /// 返回每个 window 详情，附 **`bundle_id`（分组键）** + `server_name`（展示名）（协议 0.3.0 §身份正交性 #18：
    /// desktop 按 bundle_id 分组避免同名 server 误并）。`window://` host 仍属 MCP 自选、透传不解释、正交。
    pub async fn get_windows_details(
        &self,
        window_uri: Option<&str>,
    ) -> Vec<(BundleId, ServerName, Resource, ReadResourceResult)> {
        // (bundle_id, name, client) 快照与 `list_windows_with_identity` 共用：bundle_id = active_clients 键
        // （分组），name 从 servers_config 取（展示）。
        let entries = self.active_clients_with_identity().await;
        let mut results = Vec::new();
        for (bundle_id, server_name, client) in entries {
            let windows = match client.list_windows().await {
                Ok(w) => w,
                Err(e) => {
                    warn!(
                        "Failed to list windows from server '{}': {}",
                        server_name, e
                    );
                    continue;
                }
            };
            for resource in windows {
                if let Some(uri_filter) = window_uri {
                    if resource.uri.as_str() != uri_filter {
                        continue;
                    }
                }
                match client.get_window_detail(resource.clone()).await {
                    Ok(detail) => {
                        results.push((bundle_id.clone(), server_name.clone(), resource, detail));
                    }
                    Err(e) => {
                        warn!(
                            "Failed to get window detail for '{}' from server '{}': {}",
                            resource.uri, server_name, e
                        );
                    }
                }
            }
        }
        results
    }

    /// 读取指定 server 的单个资源（**`bundle_id` 直查**，通用 `resources/read`）/ read a resource by bundle_id。
    ///
    /// 身份键直查 `active_clients`、**不经 name 解析**——[`get_window_detail`](Self::get_window_detail)
    /// （name 寻址公开面）与 [`SkillResourceManager::read_resource`]（#127 起 bundle_id 寻址）共用本实现，
    /// 避免两条读路径分叉。
    async fn read_resource_by_id(
        &self,
        bundle_id: &BundleId,
        resource: Resource,
    ) -> Result<ReadResourceResult, ComputerError> {
        let client = {
            let clients = self.active_clients.read().await;
            clients.get(bundle_id).cloned().ok_or_else(|| {
                ComputerError::InvalidState(format!("Server '{}' not connected", bundle_id))
            })?
        };
        client
            .get_window_detail(resource)
            .await
            .map_err(|e| ComputerError::ProtocolError(format!("Get window detail error: {}", e)))
    }

    /// 获取单个窗口资源的详情 / Get detail of a single window resource
    ///
    /// **名称寻址**公开面（`window://` 通道沿用 display 名寻址，内部解析为身份键后委托
    /// `read_resource_by_id`）。
    pub async fn get_window_detail(
        &self,
        bundle_id: &BundleId,
        resource: Resource,
    ) -> Result<ReadResourceResult, ComputerError> {
        // #141/R4：按身份寻址，删 `active_client_key` name 桥（同名歧义 + 文档化的碰撞路由）。
        {
            let clients = self.active_clients.read().await;
            if !clients.contains_key(bundle_id) {
                return Err(ComputerError::InvalidState(format!(
                    "Server (bundle_id={bundle_id}) not connected"
                )));
            }
        }
        self.read_resource_by_id(bundle_id, resource).await
    }
}

/// Server 声明层白名单输入（协议 §ToolMeta 三层合并规则：白名单**仅 `tags`** 一项）。
///
/// MUST NOT 复用完整 [`ToolMeta`] 作输入模型——白名单外字段（`auto_apply` 等）走**字段级过滤**：
/// 值不参与合并、声明其余部分（`tags`）仍生效（Disc#56 本侧确认 P1、裁决不变量 2）。字段级过滤靠
/// 本私有结构「只读 `tags`」实现——白名单外字段**无从**进入 canonical。
#[derive(Debug, Clone, Default)]
struct ServerDeclaredToolMeta {
    tags: Option<Vec<String>>,
}

/// 解析 `Tool._meta["a2c_tool_meta"]` Server 声明（native JSON Value，非 wire 的 JSON 字符串）
/// → `(合法提取物, None)` 或 `(None, 丢弃原因)`。
///
/// 畸形判据仅两条（协议 §ToolMeta 三层合并规则）：声明非对象 / `tags` 非 `list[str]`；含白名单外字段
/// （`auto_apply` 等）**合法**——字段级过滤，值不参与合并、声明其余部分仍生效。`tags` 缺失或显式
/// `null`：合法声明但无 tags → 继承下一层（返回 `tags=None`）。**显式 `a2c_tool_meta: null` 属「声明
/// 非对象」畸形判据**（调用方以 key 存在性判定有无声明，本例恒入畸形支）。
/// wire canonical 出线形式（协议 §ToolMeta 三层合并规则：解析后含 ToolMeta 全字段（未设置=null），
/// 双 SDK 同形；key 序非判定面）。
///
/// [`ToolMeta`] 自身带 `skip_serializing_if` 序列化会**丢 None 字段**，与 python
/// `model_dump(mode="json")`（恒含全字段 null）不同形——三层合并 reconcile 的写入端必须显式铸
/// 全四键值，否则「对拍按解析后字段值」会因键缺失而分叉（V9 锚点）。
fn tool_meta_canonical_value(meta: &ToolMeta) -> Value {
    serde_json::json!({
        "auto_apply": meta.auto_apply,
        "alias": meta.alias,
        "tags": meta.tags,
        "ret_object_mapper": meta.ret_object_mapper,
    })
}

fn parse_server_declared_tool_meta(
    raw: &Value,
) -> (Option<ServerDeclaredToolMeta>, Option<&'static str>) {
    let Some(obj) = raw.as_object() else {
        return (None, Some("声明非对象"));
    };
    let Some(raw_tags) = obj.get("tags") else {
        return (Some(ServerDeclaredToolMeta::default()), None);
    };
    if raw_tags.is_null() {
        return (Some(ServerDeclaredToolMeta::default()), None);
    }
    let Some(list) = raw_tags.as_array() else {
        return (None, Some("tags 非 list[str]"));
    };
    if !list.iter().all(|t| t.is_string()) {
        return (None, Some("tags 非 list[str]"));
    }
    let tags = list
        .iter()
        .map(|t| t.as_str().expect("checked string").to_string())
        .collect();
    (Some(ServerDeclaredToolMeta { tags: Some(tags) }), None)
}

impl MCPServerManager {
    /// 合并工具元数据 / Merge tool metadata
    ///
    /// #134：`alias` 天生 per-tool（把某个工具改名），故**只取自具体 `tool_meta[tool]`，绝不从
    /// `default_tool_meta` 继承**——否则同 server 多工具会全塌成同一个 `{bundle_id}__{alias}`、first-wins
    /// 静默丢弃其余。default 的其余字段（`auto_apply`/`tags`/`ret_object_mapper`）仍作默认值照常回落。
    /// 被忽略的 `default_tool_meta.alias` 由 [`refresh_tool_routes`](Self::refresh_tool_routes) 每 server 打一次
    /// 配置诊断 WARN（与 python-sdk #151 同方案）。
    fn merged_tool_meta(&self, config: &MCPServerConfig, tool_name: &str) -> Option<ToolMeta> {
        let specific = config.tool_meta().get(tool_name);
        let default = config.default_tool_meta();

        match (specific, default) {
            (None, None) => None,
            (Some(s), None) => Some(s.clone()),
            (None, Some(d)) => {
                // default 位的 alias 绝不回落到任何工具。
                let mut merged = d.clone();
                merged.alias = None;
                Some(merged)
            }
            (Some(s), Some(d)) => {
                // 浅合并，specific优先 / Shallow merge, specific takes priority
                let mut merged = d.clone();
                if s.auto_apply.is_some() {
                    merged.auto_apply = s.auto_apply;
                }
                // alias 仅源自 specific（含 None 语义）——绝不继承 default。
                merged.alias = s.alias.clone();
                if s.tags.is_some() {
                    merged.tags = s.tags.clone();
                }
                if s.ret_object_mapper.is_some() {
                    merged.ret_object_mapper = s.ret_object_mapper.clone();
                }
                Some(merged)
            }
        }
    }

    /// 三层合并（协议 §ToolMeta 三层合并规则，protocol#51 / PR#57 裁决）：两层配置合并终值上，仅 `tags`
    /// 按第三层回落——配置终值 tags 缺失/`null` 时采纳 Server 声明值；`[]` 显式清除、不回落；其余字段
    /// （`auto_apply`/`alias`/`ret_object_mapper`）仍仅来自 Computer 配置（字段级过滤）。**无配置**时合法
    /// 声明产出 tags-only canonical（声明无 tags → 全 null，与 python `ToolMeta(tags=…)` 同形）。
    fn three_layer_tool_meta(
        &self,
        config: Option<&MCPServerConfig>,
        tool_name: &str,
        declared: &ServerDeclaredToolMeta,
    ) -> ToolMeta {
        match config.and_then(|c| self.merged_tool_meta(c, tool_name)) {
            None => ToolMeta {
                tags: declared.tags.clone(),
                ..ToolMeta::new()
            },
            Some(mut merged) => {
                if merged.tags.is_none() {
                    merged.tags = declared.tags.clone();
                }
                merged
            }
        }
    }

    /// 产出 agent-facing 改名副本：**无条件 reconcile**（协议 §ToolMeta 三层合并规则，protocol#51 / PR#57
    /// 裁决；镜像 python `available_tools` 的四分支 inline 逻辑）。**仅**
    /// [`list_available_tools_with_bundle_id`](Self::list_available_tools_with_bundle_id) 的组装点使用；
    /// [`refresh_tool_routes`](Self::refresh_tool_routes) 维持 config-only（裁决③：三个
    /// config-only 消费点零行为差）。
    ///
    /// 以 **key 存在性**判定有无声明——显式 `a2c_tool_meta: null` 属「声明非对象」畸形判据，不得以值判空
    /// 短路为「无声明」（否则 key 原样出线、违反 canonical-final）。原生 `_meta` 其它 key 全程原样保留
    /// （shallow copy）。
    ///
    /// 畸形声明（非对象 / `tags` 非 `list[str]`）→ 丢弃声明 + 本地诊断（MUST NOT 令 tools/list 失败或工具
    /// 消失）；诊断按 server 聚合（`warned_servers`），每 server 每次刷新至多一次（#151 R1' 防刷屏先例）。
    fn agent_facing_tool_reconciled(
        &self,
        mut tool: Tool,
        exposed_name: &str,
        config: Option<&MCPServerConfig>,
        route: &ExposedToolRoute,
        warned_servers: &mut HashSet<BundleId>,
    ) -> Tool {
        let bundle_id = &route.bundle_id;
        let tool_name = route.original_tool_name.as_str();
        let config_meta = config.and_then(|c| self.merged_tool_meta(c, tool_name));
        let mut merged_meta = tool.meta.as_ref().map(|m| m.0.clone()).unwrap_or_default();

        if let Some(declared_raw) = merged_meta.get(A2C_TOOL_META).cloned() {
            match parse_server_declared_tool_meta(&declared_raw) {
                (Some(declared), None) => {
                    // 合法声明：三层合并 canonical 恒覆写（含「合法+无配置」→ tags-only canonical）。
                    let final_meta = self.three_layer_tool_meta(config, tool_name, &declared);
                    merged_meta.insert(
                        A2C_TOOL_META.to_string(),
                        tool_meta_canonical_value(&final_meta),
                    );
                }
                (None, Some(reason)) => {
                    // 畸形声明 → 丢弃 + 本地诊断；有配置终值 → 配置 canonical（维持现状）；无 → 删除该 key。
                    if warned_servers.insert(bundle_id.clone()) {
                        warn!(
                            bundle_id = %bundle_id,
                            server_name = %route.server_name,
                            tool = %tool_name,
                            reason,
                            "malformed ToolMeta server declaration dropped; using config canonical \
                             or removing the key instead (local diagnostic, not a protocol error)"
                        );
                    }
                    match config_meta {
                        Some(cm) => {
                            merged_meta
                                .insert(A2C_TOOL_META.to_string(), tool_meta_canonical_value(&cm));
                        }
                        None => {
                            merged_meta.remove(A2C_TOOL_META);
                        }
                    }
                }
                _ => unreachable!(
                    "parse_server_declared_tool_meta yields exactly one valid/malformed arm"
                ),
            }
        } else if let Some(cm) = config_meta {
            // 无声明：维持现状（配置合并产物非空才写）。
            merged_meta.insert(A2C_TOOL_META.to_string(), tool_meta_canonical_value(&cm));
        }

        tool.name = exposed_name.to_string().into();
        tool.meta = if merged_meta.is_empty() {
            None
        } else {
            Some(rmcp::model::Meta(merged_meta))
        };
        tool
    }

    /// Apply the exact local projection that Agent-facing enumeration exposes.
    ///
    /// Route refresh uses the serialized result for semantic change detection, while
    /// `list_available_tools_with_bundle_id` returns the Tool itself. Keeping the transformation in
    /// one helper prevents revision detection from drifting away from the served projection.
    fn agent_facing_tool(
        mut tool: Tool,
        exposed_name: &str,
        tool_meta: Option<ToolMeta>,
    ) -> Result<Tool, serde_json::Error> {
        tool.name = exposed_name.to_string().into();
        if let Some(tool_meta) = tool_meta {
            if tool.meta.is_none() {
                tool.meta = Some(rmcp::model::Meta::new());
            }
            if let Some(ref mut meta) = tool.meta {
                // 与 wire canonical 同形（全字段含 null）：投影与发布产状共享同一变换，防 revision 漂移。
                meta.insert(
                    A2C_TOOL_META.to_string(),
                    tool_meta_canonical_value(&tool_meta),
                );
            }
        }
        Ok(tool)
    }

    /// 启用自动连接 / Enable auto connect
    pub async fn enable_auto_connect(&self) {
        *self.auto_connect.write().await = true;
    }

    /// 禁用自动连接 / Disable auto connect
    pub async fn disable_auto_connect(&self) {
        *self.auto_connect.write().await = false;
    }

    /// 启用自动重连 / Enable auto reconnect
    pub async fn enable_auto_reconnect(&self) {
        *self.auto_reconnect.write().await = true;
    }

    /// 禁用自动重连 / Disable auto reconnect
    pub async fn disable_auto_reconnect(&self) {
        *self.auto_reconnect.write().await = false;
    }

    /// 设置健康检查配置 / Set health check configuration
    pub async fn set_health_check_config(&self, config: HealthCheckConfig) {
        *self.health_check_config.write().await = config;
    }

    /// 获取健康检查配置 / Get health check configuration
    pub async fn get_health_check_config(&self) -> HealthCheckConfig {
        self.health_check_config.read().await.clone()
    }

    /// 设置重连策略 / Set reconnect policy
    pub async fn set_reconnect_policy(&self, policy: ReconnectPolicy) {
        *self.reconnect_policy.write().await = policy;
    }

    /// 获取重连策略 / Get reconnect policy
    pub async fn get_reconnect_policy(&self) -> ReconnectPolicy {
        self.reconnect_policy.read().await.clone()
    }

    /// 启动健康监控 / Start health monitoring
    /// 定期检查所有活动客户端的健康状态，并在检测到故障时自动重连
    /// Periodically checks health of all active clients and auto-reconnects on failure
    pub async fn start_health_monitor(&self) {
        // 先停止现有的监控任务 / Stop existing monitor task first
        self.stop_health_monitor().await;

        let health_config = self.health_check_config.clone();
        let reconnect_policy = self.reconnect_policy.clone();
        let active_clients = self.active_clients.clone();
        let active_client_generations = self.active_client_generations.clone();
        let _servers_config = self.servers_config.clone();
        let retry_counts = self.retry_counts.clone();
        let auto_reconnect = self.auto_reconnect.clone();
        let lifecycle_locks = self.lifecycle_locks.clone();
        let connection_states = self.connection_states.clone();
        let tool_routes = self.tool_routes.clone();
        let tool_owners = self.tool_owners.clone();
        let tool_projection = self.tool_projection.clone();
        let disabled_tools = self.disabled_tools.clone();
        // #186 health 重连状态变化也须走统一事件发布（manager.clone 为全 Arc 浅拷贝）。
        let manager_ref = self.clone();

        let handle = tokio::spawn(async move {
            loop {
                let config = health_config.read().await.clone();
                if !config.enabled {
                    // 健康检查禁用，等待一段时间后重新检查配置
                    // Health check disabled, wait and re-check config
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    continue;
                }

                // 获取所有活动客户端 / Get all active clients
                // 键 = bundle_id（`active_clients` 的身份键、非 display 名）——下方循环变量即以 `bundle_id` 命名。
                // #322：同时快照 generation；同 Arc remove/reinsert（ABA）时仅 ptr_eq 不足以证明快照仍当前。
                let clients: Vec<(BundleId, StdArc<dyn MCPClientProtocol>, u64)> = {
                    let clients_guard = active_clients.read().await;
                    let generations = active_client_generations.read().await;
                    clients_guard
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                v.clone(),
                                generations.get(k).copied().unwrap_or_default(),
                            )
                        })
                        .collect()
                };

                // 对每个客户端执行健康检查 / Perform health check on each client
                // 注：`clients` 键（`bundle_id`）源自 `active_clients`（`HashMap<BundleId,_>`），即 server 身份键、非 display 名。
                for (bundle_id, client, snapshot_generation) in clients {
                    let check_result = tokio::time::timeout(
                        std::time::Duration::from_secs(config.timeout_secs),
                        client.health_check(),
                    )
                    .await;

                    let is_healthy = match check_result {
                        Ok(result) => result.is_healthy,
                        Err(_) => {
                            warn!(bundle_id = %bundle_id, "MCP server health check timed out");
                            false
                        }
                    };

                    if !is_healthy {
                        warn!(bundle_id = %bundle_id, "MCP server is unhealthy");

                        // 检查是否启用自动重连 / Check if auto-reconnect is enabled
                        let should_reconnect = *auto_reconnect.read().await;
                        if !should_reconnect {
                            continue;
                        }

                        let policy = reconnect_policy.read().await.clone();
                        let retry_count = *retry_counts.read().await.get(&bundle_id).unwrap_or(&0);

                        if policy.should_retry(retry_count) {
                            let delay = policy.calculate_delay(retry_count);
                            let max_retries_label = if policy.max_retries == 0 {
                                "∞".to_string()
                            } else {
                                policy.max_retries.to_string()
                            };
                            info!(
                                bundle_id = %bundle_id,
                                retry = retry_count + 1,
                                max_retries = %max_retries_label,
                                ?delay,
                                "Attempting to reconnect MCP server"
                            );

                            tokio::time::sleep(delay).await;

                            // Health reconnect mutates the same server lifecycle as explicit
                            // start/stop/update. Reject a stale snapshot after waiting.
                            let lifecycle = lifecycle_locks
                                .get_or_insert_with(bundle_id.clone(), || Mutex::new(()));
                            let _lifecycle_guard = lifecycle.lock().await;
                            let is_current = {
                                let clients = active_clients.read().await;
                                let generations = active_client_generations.read().await;
                                clients
                                    .get(&bundle_id)
                                    .is_some_and(|current| StdArc::ptr_eq(current, &client))
                                    && generations.get(&bundle_id).copied().unwrap_or_default()
                                        == snapshot_generation
                            };
                            if !is_current {
                                retry_counts.write().await.remove(&bundle_id);
                                continue;
                            }

                            connection_states
                                .write()
                                .await
                                .insert(bundle_id.clone(), MCPServerConnectionState::Connecting);
                            manager_ref.fire_projected_if_changed(&bundle_id).await;

                            // 尝试断开并重新连接 / Try disconnect and reconnect
                            if let Err(e) = client.disconnect().await {
                                warn!(bundle_id = %bundle_id, error = %e, "Failed to disconnect MCP server");
                            }

                            match client.connect().await {
                                Ok(_) => {
                                    info!(bundle_id = %bundle_id, "Successfully reconnected to MCP server");
                                    connection_states.write().await.insert(
                                        bundle_id.clone(),
                                        MCPServerConnectionState::Connected,
                                    );
                                    manager_ref.fire_projected_if_changed(&bundle_id).await;
                                    // #308：重连成功 → 通知 reactor 做 scoped 首装/恢复孤儿。
                                    manager_ref.notify_connection_state(&bundle_id, true).await;
                                    // 重置重试计数 / Reset retry count
                                    retry_counts.write().await.remove(&bundle_id);
                                }
                                Err(e) => {
                                    error!(bundle_id = %bundle_id, error = %e, "Failed to reconnect to MCP server");
                                    if matches!(
                                        &e,
                                        MCPClientError::HttpAuthentication(
                                            HttpAuthenticationError::OAuthRequired
                                        )
                                    ) {
                                        // Authorization is a user-action boundary, not a transient
                                        // health failure. Retire the unusable data plane and its
                                        // routes, retain activation, and stop automatic retries.
                                        connection_states.write().await.insert(
                                            bundle_id.clone(),
                                            MCPServerConnectionState::AuthorizationRequired,
                                        );
                                        manager_ref.fire_projected_if_changed(&bundle_id).await;
                                        // #308：认证边界属确认 down（数据面已退役）→ 标孤儿。
                                        manager_ref
                                            .notify_connection_state(&bundle_id, false)
                                            .await;
                                        let is_current = {
                                            let clients = active_clients.read().await;
                                            let generations =
                                                active_client_generations.read().await;
                                            clients.get(&bundle_id).is_some_and(|current| {
                                                StdArc::ptr_eq(current, &client)
                                            }) && generations
                                                .get(&bundle_id)
                                                .copied()
                                                .unwrap_or_default()
                                                == snapshot_generation
                                        };
                                        if is_current {
                                            let mut clients = active_clients.write().await;
                                            if clients.get(&bundle_id).is_some_and(|current| {
                                                StdArc::ptr_eq(current, &client)
                                            }) {
                                                clients.remove(&bundle_id);
                                                let mut generations =
                                                    active_client_generations.write().await;
                                                bump_active_client_generation(
                                                    &mut generations,
                                                    &bundle_id,
                                                );
                                            }
                                        }
                                        let routes_withdrawn = withdraw_bundle_tool_routes(
                                            &tool_routes,
                                            &disabled_tools,
                                            &tool_projection,
                                            &tool_owners,
                                            &bundle_id,
                                        )
                                        .await;
                                        // #322 review：OAuth 边界撤路由后须同步 capability / 工具列表。
                                        if routes_withdrawn {
                                            manager_ref.notify_capability_changed(&bundle_id).await;
                                        }
                                        retry_counts.write().await.remove(&bundle_id);
                                    } else {
                                        connection_states.write().await.insert(
                                            bundle_id.clone(),
                                            MCPServerConnectionState::Error,
                                        );
                                        manager_ref.fire_projected_if_changed(&bundle_id).await;
                                        // #308：连接已确认失败（Error）→ 标孤儿（SDK 文档化窗口内）。
                                        manager_ref
                                            .notify_connection_state(&bundle_id, false)
                                            .await;
                                        retry_counts
                                            .write()
                                            .await
                                            .insert(bundle_id.clone(), retry_count + 1);
                                    }
                                }
                            }
                        } else {
                            error!(
                                bundle_id = %bundle_id,
                                max_retries = policy.max_retries,
                                "Max retries reached for MCP server, giving up"
                            );
                            // #322 S5：重试耗尽 = 确认 down。主动 retire 数据面、撤路由、清 retry；
                            // 若撤了路由则发 capability 信号（Agent 不应继续看到已撤工具）。
                            let lifecycle = manager_ref.lifecycle_lock(&bundle_id);
                            let _lifecycle_guard = lifecycle.lock().await;
                            let still_current = {
                                let clients = active_clients.read().await;
                                let generations = active_client_generations.read().await;
                                clients
                                    .get(&bundle_id)
                                    .is_some_and(|current| StdArc::ptr_eq(current, &client))
                                    && generations.get(&bundle_id).copied().unwrap_or_default()
                                        == snapshot_generation
                            };
                            if !still_current {
                                // 快照过期：client 已被 stop/替换/clear，不得触碰替换者。
                                retry_counts.write().await.remove(&bundle_id);
                                continue;
                            }
                            // 先移除活跃 entry 再写 remembered 并 fire——project_one 对 Error 偏好
                            // live 状态，先 fire 会把已退役 client 的 live 状态发布出去。
                            {
                                let mut clients = active_clients.write().await;
                                clients.remove(&bundle_id);
                                let mut generations = active_client_generations.write().await;
                                bump_active_client_generation(&mut generations, &bundle_id);
                            }
                            connection_states
                                .write()
                                .await
                                .insert(bundle_id.clone(), MCPServerConnectionState::Error);
                            let routes_withdrawn = withdraw_bundle_tool_routes(
                                &tool_routes,
                                &disabled_tools,
                                &tool_projection,
                                &tool_owners,
                                &bundle_id,
                            )
                            .await;
                            // 尽力清理底层传输（S4 起 teardown 有界）；失败只 warn。
                            if let Err(e) = client.disconnect().await {
                                warn!(
                                    bundle_id = %bundle_id,
                                    error = %e,
                                    "Failed to disconnect MCP server after health give-up"
                                );
                            }
                            manager_ref.fire_projected_if_changed(&bundle_id).await;
                            // #308：重试耗尽 = 确认 down → 标孤儿。
                            manager_ref.notify_connection_state(&bundle_id, false).await;
                            if routes_withdrawn {
                                manager_ref.notify_capability_changed(&bundle_id).await;
                            }
                            retry_counts.write().await.remove(&bundle_id);
                        }
                    } else {
                        // 健康检查通过，重置重试计数 / Health check passed, reset retry count
                        let mut retries = retry_counts.write().await;
                        retries.remove(&bundle_id);
                        debug!(bundle_id = %bundle_id, "MCP server is healthy");
                    }
                }

                // 等待下一次健康检查 / Wait for next health check
                tokio::time::sleep(std::time::Duration::from_secs(config.interval_secs)).await;
            }
        });

        *self.health_monitor_handle.write().await = Some(handle);
        info!("Health monitor started");
    }

    /// 停止健康监控 / Stop health monitoring
    pub async fn stop_health_monitor(&self) {
        if let Some(handle) = self.health_monitor_handle.write().await.take() {
            handle.abort();
            info!("Health monitor stopped");
        }
    }

    /// 检查单个服务器的健康状态（**bundle_id 寻址**）/ Check health of a single server by bundle_id（#141/R4）。
    pub async fn check_server_health(&self, bundle_id: &BundleId) -> Option<HealthCheckResult> {
        let clients = self.active_clients.read().await;
        if let Some(client) = clients.get(bundle_id) {
            let config = self.health_check_config.read().await;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(config.timeout_secs),
                client.health_check(),
            )
            .await;

            match result {
                Ok(health_result) => Some(health_result),
                Err(_) => Some(HealthCheckResult {
                    is_healthy: false,
                    checked_at: std::time::Instant::now(),
                    error: Some("Health check timed out".to_string()),
                    response_time_ms: None,
                }),
            }
        } else {
            None
        }
    }

    /// 检查所有服务器的健康状态 / Check health of all servers
    ///
    /// 返回 map 以**身份键 `bundle_id`** 为键（#127；此前为 display 名——同名 server 会在 map 里折叠、
    /// **丢一条**健康结果，令不健康者被同名健康者静默掩盖）。
    pub async fn check_all_health(&self) -> HashMap<BundleId, HealthCheckResult> {
        let mut results = HashMap::new();
        // 以 (bundle_id, client) 快照迭代——键即身份键。
        let clients: Vec<(BundleId, StdArc<dyn MCPClientProtocol>)> = self
            .active_clients
            .read()
            .await
            .iter()
            .map(|(bid, client)| (bid.clone(), client.clone()))
            .collect();

        let config = self.health_check_config.read().await.clone();

        for (bundle_id, client) in clients {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(config.timeout_secs),
                client.health_check(),
            )
            .await;

            let health_result = match result {
                Ok(hr) => hr,
                Err(_) => HealthCheckResult {
                    is_healthy: false,
                    checked_at: std::time::Instant::now(),
                    error: Some("Health check timed out".to_string()),
                    response_time_ms: None,
                },
            };

            results.insert(bundle_id, health_result);
        }

        results
    }

    /// 获取重试计数 / Get retry counts
    ///
    /// 键 = **`bundle_id`**（身份键），与 [`check_all_health`](Self::check_all_health) 一致（#127 起两者同键；
    /// 此前本函数已是 bundle_id 键却无文档说明，与紧邻的 name 键 `check_all_health` 同为 `HashMap<String, _>`、
    /// 类型上无从分辨）。
    pub async fn get_retry_counts(&self) -> HashMap<BundleId, u32> {
        self.retry_counts.read().await.clone()
    }

    /// 重置特定服务器的重试计数（**bundle_id 寻址**）/ Reset retry count by bundle_id（#141/R4）。
    pub async fn reset_retry_count(&self, bundle_id: &BundleId) {
        self.retry_counts.write().await.remove(bundle_id);
    }

    /// 重置所有重试计数 / Reset all retry counts
    pub async fn reset_all_retry_counts(&self) {
        self.retry_counts.write().await.clear();
    }
}

/// SKILL staging 接缝实现（#74 INT-04）：把 manager 的 rmcp-typed 枚举/读取适配成 staging 层
/// 解耦类型 [`McpResource`] + 字节，供 [`stage_mcp_skills`](crate::skills::stage_mcp_skills) 物化消费。
/// The SKILL staging seam: adapts the manager's rmcp-typed enumeration/read into staging's decoupled
/// [`McpResource`] + bytes, consumed by `stage_mcp_skills`。
#[async_trait::async_trait]
impl SkillResourceManager for MCPServerManager {
    async fn list_skill_resources(
        &self,
        bundle_id: Option<&str>,
    ) -> Result<Vec<(String, McpResource)>, SkillStagingError> {
        let pairs = MCPServerManager::list_skill_resources(self, bundle_id).await;
        let mut out = Vec::with_capacity(pairs.len());
        for (bid, resource) in pairs {
            // rmcp `Resource._meta`（`Option<Meta(JsonObject)>`）→ staging 的 `Map<String, Value>`。
            let meta = resource.meta.clone().map(|m| m.0).unwrap_or_default();
            out.push((
                // trait 边界收 `String`（`SkillResourceManager` 定义在 skills 模块）。#141 裁决：**保留**
                // ——见 `list_resources` 处的同一理由（值已是身份键、零 name 启发式，改型只搬运不消错）。
                bid.into_string(),
                McpResource {
                    uri: resource.uri.clone(),
                    meta,
                },
            ));
        }
        Ok(out)
    }

    async fn read_resource(
        &self,
        bundle_id: &str,
        uri: &str,
    ) -> Result<Vec<u8>, SkillStagingError> {
        // 复用 manager 的 bundle_id 直查通用 read（#127：身份寻址，不经 name 解析——`active_client_key`
        // 的 name-first 回退会在「某 server 的 display 名恰等于另一 server 的 bundle_id」时路由到错的 server）。
        // Reuse the manager's bundle_id-direct generic read (no name resolution).
        let resource = make_resource(uri, uri, None, None);
        // trait 边界仍收 `&str`（→ #132/#141）；非法 bundle_id 串必然不是活动键 → 与「未连接」同义。
        let key = BundleId::try_from(bundle_id).map_err(|e| {
            SkillStagingError(format!("read_resource '{uri}' from '{bundle_id}': {e}"))
        })?;
        // #308：单资源读取加超时——防止 provider 对 `resources/read` 永不响应时物化无限挂起
        // （刷新串行化下会拖死后续 stop_all/shutdown）。
        let result = tokio::time::timeout(
            MCP_RESOURCE_READ_TIMEOUT,
            self.read_resource_by_id(&key, resource),
        )
        .await
        .map_err(|_| {
            SkillStagingError(format!(
                "read_resource '{uri}' from '{bundle_id}': timed out after {}s",
                MCP_RESOURCE_READ_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| SkillStagingError(format!("read_resource '{uri}' from '{bundle_id}': {e}")))?;

        // 拼接 content blocks → 字节：文本按 UTF-8，二进制按 base64（MCP 标准编码）解码。
        // Concatenate content blocks → bytes: text as UTF-8, blob as standard-base64.
        let mut bytes = Vec::new();
        for content in result.contents {
            match content {
                ResourceContents::TextResourceContents { text, .. } => {
                    bytes.extend_from_slice(text.as_bytes());
                }
                ResourceContents::BlobResourceContents { blob, .. } => {
                    use base64::Engine as _;
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(blob.as_bytes())
                        .map_err(|e| SkillStagingError(format!("base64 decode '{uri}': {e}")))?;
                    bytes.extend_from_slice(&decoded);
                }
                _ => {
                    return Err(SkillStagingError(format!(
                        "unsupported resource content from '{bundle_id}' at '{uri}'"
                    )));
                }
            }
        }
        Ok(bytes)
    }
}

impl MCPServerManager {
    /// Return the authorization state of a protected HTTP MCP server.
    pub async fn oauth_status(&self, bundle_id: &BundleId) -> Result<OAuthStatus, OAuthError> {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        let client = self.oauth_client_for(bundle_id).await?;
        client.oauth_status().await
    }

    /// Start Authorization Code + PKCE. The caller opens the returned URL.
    pub async fn create_oauth_flow(
        &self,
        bundle_id: &BundleId,
        request: OAuthBeginRequest,
    ) -> Result<OAuthFlow, OAuthError> {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        let client = self.oauth_client_for(bundle_id).await?;
        client.create_oauth_flow(request).await
    }

    /// Compatibility facade that waits for [`OAuthFlow::launch`].
    pub async fn begin_oauth(
        &self,
        bundle_id: &BundleId,
        request: OAuthBeginRequest,
    ) -> Result<OAuthLaunch, OAuthError> {
        self.create_oauth_flow(bundle_id, request)
            .await?
            .launch()
            .await
    }

    /// Complete an authorization callback and return its structured outcome.
    pub async fn complete_oauth(
        &self,
        bundle_id: &BundleId,
        callback: OAuthCallback,
    ) -> Result<OAuthFlowOutcome, OAuthError> {
        self.oauth_flow_for_callback(bundle_id)
            .await?
            .complete(callback)
            .await
    }

    /// Terminate a pending browser flow, delete its PKCE/CSRF state, and return the resulting status.
    pub async fn cancel_oauth(
        &self,
        bundle_id: &BundleId,
        cancellation: OAuthCancellation,
    ) -> Result<OAuthFlowOutcome, OAuthError> {
        self.oauth_flow_for_callback(bundle_id)
            .await?
            .cancel_compat(cancellation)
            .await
    }

    pub(crate) async fn oauth_flow_for_callback(
        &self,
        bundle_id: &BundleId,
    ) -> Result<OAuthFlow, OAuthError> {
        let client = {
            let lifecycle = self.lifecycle_lock(bundle_id);
            let _lifecycle_guard = lifecycle.lock().await;
            self.oauth_client_for_callback(bundle_id).await?
        };
        client.active_oauth_flow()
    }

    /// Remove stored tokens and pending authorization state.
    pub async fn clear_oauth(&self, bundle_id: &BundleId) -> Result<(), OAuthError> {
        self.clear_oauth_with_outcome(bundle_id).await.map(|_| ())
    }

    /// Remove stored OAuth state and report whether Agent-facing capability was withdrawn.
    pub(crate) async fn clear_oauth_with_outcome(
        &self,
        bundle_id: &BundleId,
    ) -> Result<OAuthClearOutcome, OAuthError> {
        let lifecycle = self.lifecycle_lock(bundle_id);
        let _lifecycle_guard = lifecycle.lock().await;
        let client = self.oauth_client_for(bundle_id).await?;
        client.clear_oauth().await?;

        let is_started = self.activation_intents.read().await.contains(bundle_id);
        self.connection_states.write().await.insert(
            bundle_id.clone(),
            if is_started {
                MCPServerConnectionState::AuthorizationRequired
            } else {
                MCPServerConnectionState::Disconnected
            },
        );
        self.fire_projected_if_changed(bundle_id).await;
        let mut connected = {
            let mut clients = self.active_clients.write().await;
            let connected = clients.remove(bundle_id);
            if connected.is_some() {
                let mut generations = self.active_client_generations.write().await;
                bump_active_client_generation(&mut generations, bundle_id);
            }
            connected
        };
        let had_connected_client = connected.is_some();
        // Revoke cached invocation authority before awaiting a fallible transport disconnect.
        // Readers can no longer enumerate or route this bundle once this await completes.
        let routes_withdrawn = withdraw_bundle_tool_routes(
            &self.tool_routes,
            &self.disabled_tools,
            &self.tool_projection,
            &self.tool_owners,
            bundle_id,
        )
        .await;
        if let Some(ref mut connected) = connected {
            if let Err(error) = connected.disconnect().await {
                warn!(
                    "OAuth credentials cleared for bundle_id={}, but transport disconnect failed: {}",
                    bundle_id, error
                );
            }
        }
        Ok(OAuthClearOutcome {
            capability_changed: had_connected_client || routes_withdrawn,
        })
    }

    async fn oauth_client_for(
        &self,
        bundle_id: &BundleId,
    ) -> Result<Arc<HttpMCPClient>, OAuthError> {
        if let Some(client) = self.oauth_clients.read().await.get(bundle_id).cloned() {
            return Ok(client);
        }
        let config = self
            .servers_config
            .read()
            .await
            .get(bundle_id)
            .cloned()
            .ok_or(OAuthError::NotConfigured)?;
        let MCPServerConfig::Http(http) = config else {
            return Err(OAuthError::UnsupportedTransport);
        };
        let client = Arc::new(
            HttpMCPClient::new(http.server_parameters).with_oauth_context(
                bundle_id.clone(),
                Arc::clone(&self.oauth_credential_store),
                self.runtime_status.clone(),
            ),
        );
        let mut oauth_clients = self.oauth_clients.write().await;
        Ok(oauth_clients
            .entry(bundle_id.clone())
            .or_insert(client)
            .clone())
    }

    async fn oauth_client_for_callback(
        &self,
        bundle_id: &BundleId,
    ) -> Result<Arc<HttpMCPClient>, OAuthError> {
        if let Some(client) = self.oauth_clients.read().await.get(bundle_id).cloned() {
            if client.oauth_callback_configured() {
                return Ok(client);
            }
        }

        // Preserve the facade's distinction between an unknown/non-OAuth server and a callback
        // for which no live flow exists, without recreating a retired client from stale config.
        let config = self
            .servers_config
            .read()
            .await
            .get(bundle_id)
            .cloned()
            .ok_or(OAuthError::NotConfigured)?;
        let MCPServerConfig::Http(_http) = config else {
            return Err(OAuthError::UnsupportedTransport);
        };
        Err(OAuthError::NotConfigured)
    }
}

impl Default for MCPServerManager {
    fn default() -> Self {
        Self::new()
    }
}

/// 测试支撑：可控分页/失败的假 MCP client + 资源/注入助手，`pub(crate)` 供 manager 与 computer 两处
/// 集成测试共用（单一 mock 真源）/ test-support mock + helpers shared by manager and computer tests。
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// 测试夹具：构造合法 [`BundleId`]（非法字面量在此 panic —— 夹具写错须立刻暴露，而非静默成 `String`）。
    ///
    /// #130：夹具此前直写 `String`；改型后身份键须经构造校验，这也顺带守护「夹具取值必须是合法 bundle_id」。
    pub(crate) fn bid(s: &str) -> BundleId {
        BundleId::try_from(s).expect("测试夹具的 bundle_id 字面量必须合法")
    }

    /// 受控分页的假 MCP client：按 cursor 顺序返回各页，可注入翻页失败 / 能力缺失 / read 文本。
    /// Controllable fake MCP client paginating canned pages, with injectable failure/cap-fail/read text.
    pub(crate) struct MockSkillClient {
        pub(crate) pages: Vec<Vec<Resource>>,
        pub(crate) fail: bool,
        /// `list_resources_page` 返回 `CapabilityNotSupported`（模拟无 `resources` 能力）。
        pub(crate) cap_fail: bool,
        pub(crate) read_text: String,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for MockSkillClient {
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
            cursor: Option<String>,
        ) -> Result<(Vec<Resource>, Option<String>), MCPClientError> {
            if self.cap_fail {
                return Err(MCPClientError::CapabilityNotSupported("resources".into()));
            }
            if self.fail {
                return Err(MCPClientError::ProtocolError("boom".into()));
            }
            let idx: usize = cursor.as_deref().and_then(|c| c.parse().ok()).unwrap_or(0);
            match self.pages.get(idx) {
                Some(page) => {
                    let next = if idx + 1 < self.pages.len() {
                        Some((idx + 1).to_string())
                    } else {
                        None
                    };
                    Ok((page.clone(), next))
                }
                None => Ok((vec![], None)),
            }
        }
        async fn get_window_detail(
            &self,
            _resource: Resource,
        ) -> Result<ReadResourceResult, MCPClientError> {
            Ok(ReadResourceResult::new(vec![ResourceContents::text(
                self.read_text.clone(),
                "skill://x",
            )]))
        }
        async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    /// #214：受控「慢握手」假 client——`connect()` 阻塞至测试释放，配合原子计数观测
    /// 启动并发度。语义：`entered` 记 connect 已进入；`active`/`max_active` 记**在途未完成**
    /// 的 connect 活跃数（非硬件并行——current-thread runtime 下排队者 park 在 release 锁上，
    /// 计数仍先行发生于锁前；对「门控失效即达 N+1」的断言有效，不构成物理并行度证明）。
    /// 释放 = `release_pass(n)`：每次 connect 恰好消费一个一次性消息（不回收复用）。
    /// A controllable slow-handshake fake client for concurrency-limit assertions.
    pub(crate) struct ConnectControl {
        pub(crate) entered: AtomicUsize,
        pub(crate) active: AtomicUsize,
        pub(crate) max_active: AtomicUsize,
        release_tx: mpsc::UnboundedSender<()>,
        release_rx: Mutex<mpsc::UnboundedReceiver<()>>,
    }

    impl ConnectControl {
        pub(crate) fn new() -> Arc<Self> {
            let (release_tx, release_rx) = mpsc::unbounded_channel();
            Arc::new(Self {
                entered: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                release_tx,
                release_rx: Mutex::new(release_rx),
            })
        }

        /// 放行 n 个在途 connect；每个 connect 恰好消费一个放行消息（**一次性**、不回收复用——
        /// 逐项逐步放行可观测「未放行即串行」）。
        pub(crate) fn release_pass(&self, n: usize) {
            for _ in 0..n {
                let _ = self.release_tx.send(());
            }
        }

        async fn hold_connect(&self) -> Result<(), MCPClientError> {
            self.entered.fetch_add(1, AtomicOrdering::SeqCst);
            let active = self.active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            self.max_active.fetch_max(active, AtomicOrdering::SeqCst);
            // 阻塞直至测试放行（超时由测试侧兜底）。持锁等待保证了消息的串行消费（无丢失）。
            {
                let mut rx = self.release_rx.lock().await;
                rx.recv().await.ok_or_else(|| {
                    MCPClientError::ConnectionError("test release gate dropped".into())
                })?;
            }
            self.active.fetch_sub(1, AtomicOrdering::SeqCst);
            Ok(())
        }
    }

    /// 每 server 一个 client 实例（共享同一 controller）；`connect` 阻塞至 controller 放行。
    pub(crate) struct ControlledClient {
        pub(crate) ctl: Arc<ConnectControl>,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for ControlledClient {
        fn state(&self) -> ClientState {
            ClientState::Connected
        }
        async fn connect(&self) -> Result<(), MCPClientError> {
            self.ctl.hold_connect().await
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
            Ok(ReadResourceResult::new(vec![ResourceContents::text(
                String::new(),
                "skill://x",
            )]))
        }
        async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    /// Client whose connection deterministically fails, for restart commit-boundary tests.
    pub(crate) struct ConnectFailClient;

    #[async_trait::async_trait]
    impl MCPClientProtocol for ConnectFailClient {
        fn state(&self) -> ClientState {
            ClientState::Error
        }

        async fn connect(&self) -> Result<(), MCPClientError> {
            Err(MCPClientError::ConnectionError(
                "injected connect failure".into(),
            ))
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
    }

    /// 构造带 `_meta.source` 的 `skill://` 资源（mount_dir 固定占位）/ a `skill://` resource with `_meta.source`。
    pub(crate) fn skill_resource(uri: &str, source: Option<&str>) -> Resource {
        skill_resource_mounted(uri, source, "/tmp/mount")
    }

    /// 同上但 mount_dir 取真实路径（供 mounted 物化 happy-path 测试）/ with a real mount_dir for materialization。
    pub(crate) fn skill_resource_mounted(
        uri: &str,
        source: Option<&str>,
        mount_dir: &str,
    ) -> Resource {
        use rmcp::model::Meta;
        let mut resource = Resource::new(uri, "skill");
        if let Some(src) = source {
            let mut m = serde_json::Map::new();
            m.insert("source".into(), Value::String(src.to_string()));
            m.insert("mount_dir".into(), Value::String(mount_dir.to_string()));
            resource.meta = Some(Meta(m));
        }
        resource
    }

    /// 把假 client 注入 manager 的 `active_clients`（键 = `bundle_id`）/ inject a fake client。
    pub(crate) async fn inject(
        manager: &MCPServerManager,
        bundle_id: &BundleId,
        client: MockSkillClient,
    ) {
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), StdArc::new(client));
    }

    /// 构造带**显式** bundle_id 的 stdio 配置（其余占位）/ a stdio config with an explicit bundle_id。
    pub(crate) fn stdio_cfg_with_bundle(name: &str, bundle_id: Option<&str>) -> MCPServerConfig {
        let mut c = StdioServerConfig::new(
            name,
            StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        );
        c.bundle_id = bundle_id.map(bid);
        MCPServerConfig::Stdio(c)
    }

    /// 把一条 config 注入 `servers_config`（键 = `bundle_id`）/ inject a server config keyed by bundle_id。
    ///
    /// 供需要 **display 名 ≠ bundle_id**（含两个 server 共用 display 名）的测试构造身份/展示分离的场景——
    /// 仅 [`inject`] 时 `servers_config` 为空，展示名会回退成 bundle_id，测不出两者分歧。
    pub(crate) async fn inject_config(
        manager: &MCPServerManager,
        bundle_id: &BundleId,
        config: MCPServerConfig,
    ) {
        manager
            .servers_config
            .write()
            .await
            .insert(bundle_id.clone(), config);
    }

    // ── INT-02 #70：可取消调用的共享假 client（manager 三态 + computer 端到端共用）──────────

    /// 可配置行为的假 MCP client，覆盖可取消调用三态（用默认 trait 实现的 select-drop 竞速）。经
    /// [`inject_callable`] 注入，供 manager（`call_tool_cancellable` 三态）与 computer
    /// （`execute_tool_cancellable` / `acancel_tool` 端到端）测试共享。字段私有——构造走 `inject_callable`。
    pub(crate) struct CancelMockClient {
        behavior: CancelBehavior,
    }

    /// [`CancelMockClient`] 的注入行为 / injected behavior for the cancellable mock。
    pub(crate) enum CancelBehavior {
        /// 立即返回成功结果 / return Ok immediately.
        CompleteOk,
        /// 永不返回（模拟在途阻塞——由取消令牌就地中断）/ never resolves (interrupted by cancel token).
        BlockForever,
        /// 睡眠后返回（配合短 timeout 触发 manager 级超时）/ sleep then Ok.
        Sleep(std::time::Duration),
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for CancelMockClient {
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
            match &self.behavior {
                CancelBehavior::CompleteOk => {
                    Ok(CallToolResult::success(vec![Content::text("done")]))
                }
                CancelBehavior::BlockForever => std::future::pending().await,
                CancelBehavior::Sleep(d) => {
                    tokio::time::sleep(*d).await;
                    Ok(CallToolResult::success(vec![Content::text("late")]))
                }
            }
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
        async fn subscribe_window(&self, _r: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _r: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    /// 注入可取消假 client + exposed→route 路由，使 `validate_tool_call` 可解析（供 computer 端到端测试）。
    /// 测试中 `server` 同时充当 `bundle_id` 与展示名；`tool` 直接作 `exposed_tool_name` 路由键。
    /// Inject a cancellable fake client + an exposed→route entry so `validate_tool_call` resolves.
    pub(crate) async fn inject_callable(
        manager: &MCPServerManager,
        server: &str,
        tool: &str,
        behavior: CancelBehavior,
    ) {
        manager
            .active_clients
            .write()
            .await
            .insert(bid(server), StdArc::new(CancelMockClient { behavior }));
        manager.tool_routes.write().await.insert(
            tool.to_string(),
            ExposedToolRoute {
                bundle_id: bid(server),
                server_name: server.to_string(),
                original_tool_name: tool.to_string(),
                alias: None,
            },
        );
    }

    /// #178 回归夹具：数据面方法永不 resolve（模拟卡死的远端 server）；控制面（`disconnect`）
    /// 立即返回，使 `shutdown`/`close` 可完成。`list_tools` / `call_tool` / `list_resources_page`
    /// 挂起，用于验证「持锁跨无界 rmcp await 会冻结 Computer 生命周期」缺陷的修复。
    pub(crate) struct HangingMockClient;

    #[async_trait::async_trait]
    impl MCPClientProtocol for HangingMockClient {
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
            std::future::pending().await
        }
        async fn call_tool(
            &self,
            _tool: &str,
            _params: Value,
        ) -> Result<CallToolResult, MCPClientError> {
            std::future::pending().await
        }
        async fn list_windows(&self) -> Result<Vec<Resource>, MCPClientError> {
            std::future::pending().await
        }
        async fn list_resources_page(
            &self,
            _cursor: Option<String>,
        ) -> Result<(Vec<Resource>, Option<String>), MCPClientError> {
            std::future::pending().await
        }
        async fn get_window_detail(
            &self,
            _resource: Resource,
        ) -> Result<ReadResourceResult, MCPClientError> {
            Err(MCPClientError::ProtocolError("n/a".into()))
        }
        async fn subscribe_window(&self, _r: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _r: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    /// #178：注入挂起 client + exposed→route 路由，使 `validate_tool_call` 可解析（同
    /// `inject_callable` 约定：`server` 同时充当 `bundle_id` 与展示名，`tool` 作路由键）。
    pub(crate) async fn inject_hanging(manager: &MCPServerManager, server: &str, tool: &str) {
        manager
            .active_clients
            .write()
            .await
            .insert(bid(server), StdArc::new(HangingMockClient));
        manager.tool_routes.write().await.insert(
            tool.to_string(),
            ExposedToolRoute {
                bundle_id: bid(server),
                server_name: server.to_string(),
                original_tool_name: tool.to_string(),
                alias: None,
            },
        );
    }

    /// 返回固定工具列表的假 client：仅 `list_tools` 有意义，供 `refresh_tool_mapping` /
    /// `list_available_tools` 的 forbidden/alias 回归测试构造工具来源（对标 Python python-sdk
    /// #106/#107）。A fake client returning a fixed tool list; only `list_tools` is meaningful.
    pub(crate) struct MockToolsClient {
        pub(crate) tools: Vec<Tool>,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for MockToolsClient {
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
            Ok(self.tools.clone())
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
    }

    /// 返回一个固定 `window://` 资源 + 空 detail 的假 client，供 `get_windows_details` / `list_windows_with_identity`
    /// 的身份投影与「读取失败不丢窗」测试（#118 / #153）。`fail_detail = true` 让 `get_window_detail` 报错
    /// （`list_windows` 仍成功），用于演练单窗口 `resources/read` 失败。`detail_calls` 计 `get_window_detail`
    /// 调用次数，供 #153 锁死「`list_windows_with_identity` 从不读取」契约（仿 [`CountingToolsClient`]）。
    pub(crate) struct WindowMockClient {
        pub(crate) uri: String,
        pub(crate) fail_detail: bool,
        pub(crate) detail_calls: StdArc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for WindowMockClient {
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
            Ok(vec![make_resource(&self.uri, "w", None, None)])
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
            self.detail_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail_detail {
                Err(MCPClientError::ProtocolError("forced read failure".into()))
            } else {
                Ok(ReadResourceResult::new(vec![]))
            }
        }
        async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    /// [`WindowEnumClient::list_windows`] 的可注入结果。`MCPClientError` 非 `Clone`（含
    /// `rmcp::ServiceError`），不能预存 `Result` 值——存小枚举、调用时**现造**对应错误。
    /// Injectable `list_windows` outcome; errors are minted on call (`MCPClientError` isn't `Clone`).
    pub(crate) enum WindowListOutcome {
        /// 枚举成功，返回给定资源集（空 `Vec` = 成功空集）。
        Ok(Vec<Resource>),
        /// → `CapabilityNotSupported("resources")`（未声明 resources capability，4015 语义）。
        CapabilityMissing,
        /// → `ConnectionError`。
        ConnectionFailed,
        /// → `ProtocolError`。
        ProtocolFailed,
    }

    /// #161：`list_windows` 结果可注入的假 client，供 `list_windows_with_diagnostics` 的
    /// 四态/诊断测试。`detail_calls` 计 `get_window_detail` 调用次数，供「枚举零 read」
    /// 契约断言（仿 [`WindowMockClient`] 的 #153 手法）。
    pub(crate) struct WindowEnumClient {
        pub(crate) outcome: WindowListOutcome,
        pub(crate) detail_calls: StdArc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for WindowEnumClient {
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
            match &self.outcome {
                WindowListOutcome::Ok(resources) => Ok(resources.clone()),
                WindowListOutcome::CapabilityMissing => Err(
                    MCPClientError::CapabilityNotSupported("resources".to_string()),
                ),
                WindowListOutcome::ConnectionFailed => Err(MCPClientError::ConnectionError(
                    "forced connection failure".into(),
                )),
                WindowListOutcome::ProtocolFailed => Err(MCPClientError::ProtocolError(
                    "forced protocol failure".into(),
                )),
            }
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
            self.detail_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ReadResourceResult::new(vec![]))
        }
        async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    /// 把 [`WindowEnumClient`] 注入 `manager.active_clients`（#161 诊断测试夹具；展示名配套由
    /// 调用方经 [`inject_config`] 写入 `servers_config`）。
    pub(crate) async fn inject_window_enum(
        manager: &MCPServerManager,
        bundle_id: &BundleId,
        client: WindowEnumClient,
    ) {
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), StdArc::new(client));
    }

    /// 用给定工具集构造 [`MockToolsClient`] 并注入 `active_clients`；配套 `ServerConfig` 由调用方写入
    /// `servers_config`（`refresh_tool_mapping` 同时读两者）。Inject a `MockToolsClient` into `active_clients`.
    pub(crate) async fn inject_tools(
        manager: &MCPServerManager,
        bundle_id: &BundleId,
        tools: Vec<Tool>,
    ) {
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), StdArc::new(MockToolsClient { tools }));
    }

    /// Replace one active client with a deterministic `tools/list` failure.
    pub(crate) async fn inject_err_tools(manager: &MCPServerManager, bundle_id: &BundleId) {
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), StdArc::new(ErrToolsClient));
    }

    /// 计数版 [`MockToolsClient`]：`list_tools` 每次调用 `calls += 1`，供 #91「每 server 仅拉一次
    /// `tools/list`」回归验证。A counting fake whose `list_tools` bumps a shared call counter.
    pub(crate) struct CountingToolsClient {
        pub(crate) tools: Vec<Tool>,
        pub(crate) calls: StdArc<std::sync::atomic::AtomicUsize>,
        pub(crate) connected: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for CountingToolsClient {
        fn state(&self) -> ClientState {
            if self.connected.load(std::sync::atomic::Ordering::SeqCst) {
                ClientState::Connected
            } else {
                ClientState::Disconnected
            }
        }
        async fn connect(&self) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn list_tools(&self) -> Result<Vec<Tool>, MCPClientError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.state() != ClientState::Connected {
                return Err(MCPClientError::ConnectionError("disconnected".into()));
            }
            Ok(self.tools.clone())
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
    }

    /// `list_tools` 恒返错误的假 client（供 #91 `list_available_tools` 的 `Err=>continue` 分支回归）/
    /// a fake whose `list_tools` always errors.
    pub(crate) struct ErrToolsClient;

    #[async_trait::async_trait]
    impl MCPClientProtocol for ErrToolsClient {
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
            Err(MCPClientError::ProtocolError("list_tools boom".into()))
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
    }

    /// 注入 [`CountingToolsClient`] 到 `active_clients`，返回 `list_tools` 调用计数句柄 / inject + return counter.
    pub(crate) async fn inject_counting_tools(
        manager: &MCPServerManager,
        name: &str,
        tools: Vec<Tool>,
    ) -> StdArc<std::sync::atomic::AtomicUsize> {
        let calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        manager.active_clients.write().await.insert(
            bid(name),
            StdArc::new(CountingToolsClient {
                tools,
                calls: calls.clone(),
                connected: std::sync::atomic::AtomicBool::new(true),
            }),
        );
        calls
    }

    /// 为该 bundle 播一条路由 / 所有者 / 禁用名 / 投影（#322 移至 test_support，manager 与 computer 测试共用）。
    /// `withdraw_bundle_tool_routes` 的 names 集由 routes ∪ owners 推导，故两者都要 seed。
    pub(crate) async fn seed_bundle_routes(
        manager: &MCPServerManager,
        bundle_id: &BundleId,
        exposed: &str,
    ) {
        manager.tool_routes.write().await.insert(
            exposed.to_string(),
            ExposedToolRoute {
                bundle_id: bundle_id.clone(),
                server_name: bundle_id.as_str().to_string(),
                original_tool_name: "echo".to_string(),
                alias: None,
            },
        );
        manager
            .tool_owners
            .write()
            .await
            .insert(exposed.to_string(), bundle_id.clone());
        let disabled = format!("{exposed}__disabled");
        manager
            .disabled_tools
            .write()
            .await
            .insert(disabled.clone());
        manager
            .tool_owners
            .write()
            .await
            .insert(disabled, bundle_id.clone());
        manager
            .tool_projection
            .write()
            .await
            .insert(exposed.to_string(), serde_json::json!({ "name": "echo" }));
    }

    pub(crate) async fn assert_bundle_routes_withdrawn(
        manager: &MCPServerManager,
        bundle_id: &BundleId,
        exposed: &str,
    ) {
        assert!(!manager.tool_routes.read().await.contains_key(exposed));
        assert!(!manager.tool_projection.read().await.contains_key(exposed));
        assert!(!manager.tool_owners.read().await.contains_key(exposed));
        assert!(!manager
            .disabled_tools
            .read()
            .await
            .contains(&format!("{exposed}__disabled")));
        assert!(manager
            .tool_routes
            .read()
            .await
            .values()
            .all(|route| route.bundle_id != *bundle_id));
    }

    /// #322：向 `active_clients` 注入指定 client（computer 测试共用，字段对 computer 模块私有）。
    pub(crate) async fn inject_active_client(
        manager: &MCPServerManager,
        bundle_id: &BundleId,
        client: StdArc<dyn MCPClientProtocol>,
    ) {
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), client);
    }

    /// #322：disconnect 必定失败但 live 状态为 Connected 的假 client（stop 失败路径 capability 测试）。
    pub(crate) struct DisconnectFailClient;

    #[async_trait::async_trait]
    impl MCPClientProtocol for DisconnectFailClient {
        fn state(&self) -> ClientState {
            ClientState::Connected
        }
        async fn connect(&self) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), MCPClientError> {
            Err(MCPClientError::ConnectionError(
                "forced disconnect failure".into(),
            ))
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
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        assert_bundle_routes_withdrawn, bid, inject_window_enum, seed_bundle_routes,
        stdio_cfg_with_bundle, WindowEnumClient, WindowListOutcome,
    };
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{sleep, Duration};
    use tracing::instrument::WithSubscriber;

    /// 共享 tracing callsite 的测试统一挂此 capture subscriber（#325 六次复审：callsite interest 为全局
    /// 缓存，若仅部分用例挂 capture，未挂用例先命中会把 callsite 缓存为 never 令捕获偶发为空）。
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn contents(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).to_string()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_subscriber() -> (
        CapturedLogs,
        impl tracing::Subscriber + Send + Sync + 'static,
    ) {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(logs.clone())
            .finish();
        (logs, subscriber)
    }

    /// 最小假 client：`call_tool` 返回注入的 transport 错误，用于覆盖 `call_tool` 授权分流（AUTH-01 #23）。
    /// 余方法 trivial。Minimal fake whose `call_tool` returns an injected transport error.
    struct AuthErrClient {
        msg: String,
        disconnect_error: bool,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for AuthErrClient {
        fn state(&self) -> ClientState {
            ClientState::Connected
        }
        async fn connect(&self) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), MCPClientError> {
            if self.disconnect_error {
                Err(MCPClientError::ConnectionError(
                    "forced disconnect failure".into(),
                ))
            } else {
                Ok(())
            }
        }
        async fn list_tools(&self) -> Result<Vec<Tool>, MCPClientError> {
            Ok(vec![])
        }
        async fn call_tool(
            &self,
            _tool: &str,
            _params: Value,
        ) -> Result<CallToolResult, MCPClientError> {
            Err(MCPClientError::ConnectionError(self.msg.clone()))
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
            Ok(ReadResourceResult::new(vec![]))
        }
        async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    /// A tools/list client controlled by the test so clear can race an in-flight route refresh.
    struct BlockingToolsClient {
        list_started: tokio::sync::Notify,
        release_list: tokio::sync::Notify,
        block_next_list: std::sync::atomic::AtomicBool,
        tool_name: String,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for BlockingToolsClient {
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
            if self.block_next_list.swap(false, Ordering::SeqCst) {
                self.list_started.notify_one();
                self.release_list.notified().await;
            }
            Ok(vec![tool_named(&self.tool_name)])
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
            Ok(ReadResourceResult::new(vec![]))
        }
        async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
    }

    struct HealthRaceClient {
        health_started: tokio::sync::Notify,
        release_health: tokio::sync::Notify,
        connect_calls: AtomicUsize,
        disconnect_calls: AtomicUsize,
        oauth_required_on_connect: bool,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for HealthRaceClient {
        fn state(&self) -> ClientState {
            ClientState::Connected
        }
        async fn connect(&self) -> Result<(), MCPClientError> {
            self.connect_calls.fetch_add(1, Ordering::SeqCst);
            if self.oauth_required_on_connect {
                Err(MCPClientError::HttpAuthentication(
                    HttpAuthenticationError::OAuthRequired,
                ))
            } else {
                Ok(())
            }
        }
        async fn disconnect(&self) -> Result<(), MCPClientError> {
            self.disconnect_calls.fetch_add(1, Ordering::SeqCst);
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
            Ok(ReadResourceResult::new(vec![]))
        }
        async fn subscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn unsubscribe_window(&self, _resource: Resource) -> Result<(), MCPClientError> {
            Ok(())
        }
        async fn health_check(&self) -> HealthCheckResult {
            self.health_started.notify_one();
            self.release_health.notified().await;
            HealthCheckResult {
                is_healthy: false,
                checked_at: std::time::Instant::now(),
                error: Some("forced unhealthy".into()),
                response_time_ms: None,
            }
        }
    }

    /// 注入 `AuthErrClient` 到 `active_clients`（auth 分支在 `servers_config` 读取前早返回，仅需此）。
    async fn inject_auth_err(manager: &MCPServerManager, name: &str, msg: &str) {
        manager.active_clients.write().await.insert(
            bid(name),
            StdArc::new(AuthErrClient {
                msg: msg.to_string(),
                disconnect_error: false,
            }),
        );
    }

    #[tokio::test]
    async fn clear_oauth_outcome_is_fail_closed_and_idempotent_when_disconnect_fails() {
        let manager = MCPServerManager::new();
        let bundle_id = bid("oauth-clear-outcome");
        let mut config = HttpServerConfig::new(
            "OAuth clear outcome",
            HttpServerParameters {
                url: "https://mcp.example.test/mcp".to_string(),
                headers: HashMap::new(),
            },
        );
        config.bundle_id = Some(bundle_id.clone());
        manager
            .servers_config
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConfig::Http(config));
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        manager.active_clients.write().await.insert(
            bundle_id.clone(),
            StdArc::new(AuthErrClient {
                msg: "unused".into(),
                disconnect_error: true,
            }),
        );
        manager.tool_routes.write().await.insert(
            "oauth-clear-outcome__protected".to_string(),
            ExposedToolRoute {
                bundle_id: bundle_id.clone(),
                server_name: "OAuth clear outcome".to_string(),
                original_tool_name: "protected".to_string(),
                alias: None,
            },
        );
        manager
            .disabled_tools
            .write()
            .await
            .insert("oauth-clear-outcome__disabled".to_string());
        manager.tool_owners.write().await.insert(
            "oauth-clear-outcome__disabled".to_string(),
            bundle_id.clone(),
        );

        let first = manager.clear_oauth_with_outcome(&bundle_id).await.unwrap();
        assert!(first.capability_changed);
        assert!(manager.activation_intents.read().await.contains(&bundle_id));
        assert_eq!(
            manager.connection_states.read().await.get(&bundle_id),
            Some(&MCPServerConnectionState::AuthorizationRequired)
        );
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
        assert!(manager
            .tool_routes
            .read()
            .await
            .values()
            .all(|route| route.bundle_id != bundle_id));
        assert!(manager
            .disabled_tools
            .read()
            .await
            .iter()
            .all(|tool| !tool.starts_with("oauth-clear-outcome__")));

        let second = manager.clear_oauth_with_outcome(&bundle_id).await.unwrap();
        assert!(!second.capability_changed);
    }

    #[tokio::test]
    async fn clear_oauth_wins_against_inflight_tool_route_refresh() {
        let manager = Arc::new(MCPServerManager::new());
        let bundle_id = bid("oauth-clear-refresh-race");
        let mut config = HttpServerConfig::new(
            "OAuth clear refresh race",
            HttpServerParameters {
                url: "https://mcp.example.test/mcp".to_string(),
                headers: HashMap::new(),
            },
        );
        config.bundle_id = Some(bundle_id.clone());
        manager
            .servers_config
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConfig::Http(config));
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        let client = Arc::new(BlockingToolsClient {
            list_started: tokio::sync::Notify::new(),
            release_list: tokio::sync::Notify::new(),
            block_next_list: std::sync::atomic::AtomicBool::new(true),
            tool_name: "protected".into(),
        });
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), client.clone());

        let refresh_manager = manager.clone();
        let refresh = tokio::spawn(async move { refresh_manager.refresh_tool_routes().await });
        client.list_started.notified().await;

        let clear_manager = manager.clone();
        let clear_bundle_id = bundle_id.clone();
        let clear = tokio::spawn(async move {
            clear_manager
                .clear_oauth_with_outcome(&clear_bundle_id)
                .await
        });
        let clear_result = tokio::time::timeout(Duration::from_secs(1), clear).await;
        // Always release the refresh task, including when the timeout assertion below fails.
        client.release_list.notify_one();
        let outcome = clear_result
            .expect("clear must not wait for an in-flight tools/list RPC")
            .expect("clear task must not panic")
            .expect("OAuth clear must succeed");
        assert!(outcome.capability_changed);

        refresh
            .await
            .expect("refresh task must not panic")
            .expect("route refresh must succeed");
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
        assert!(manager
            .tool_routes
            .read()
            .await
            .values()
            .all(|route| route.bundle_id != bundle_id));
        assert!(manager
            .disabled_tools
            .read()
            .await
            .iter()
            .all(|tool| !tool.starts_with("oauth-clear-refresh-race__")));

        let second = manager.clear_oauth_with_outcome(&bundle_id).await.unwrap();
        assert!(!second.capability_changed);
    }

    #[tokio::test]
    async fn clear_oauth_wins_against_inflight_agent_tool_pull() {
        let manager = Arc::new(MCPServerManager::new());
        let bundle_id = bid("oauth-clear-agent-pull-race");
        let mut config = HttpServerConfig::new(
            "OAuth clear Agent pull race",
            HttpServerParameters {
                url: "https://mcp.example.test/mcp".to_string(),
                headers: HashMap::new(),
            },
        );
        config.bundle_id = Some(bundle_id.clone());
        manager
            .servers_config
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConfig::Http(config));
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        let client = Arc::new(BlockingToolsClient {
            list_started: tokio::sync::Notify::new(),
            release_list: tokio::sync::Notify::new(),
            block_next_list: std::sync::atomic::AtomicBool::new(true),
            tool_name: "protected".into(),
        });
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), client.clone());
        manager.tool_routes.write().await.insert(
            "oauth-clear-agent-pull-race__protected".to_string(),
            ExposedToolRoute {
                bundle_id: bundle_id.clone(),
                server_name: "OAuth clear Agent pull race".to_string(),
                original_tool_name: "protected".to_string(),
                alias: None,
            },
        );

        let pull_manager = manager.clone();
        let pull =
            tokio::spawn(async move { pull_manager.list_available_tools_with_bundle_id().await });
        client.list_started.notified().await;

        let clear_manager = manager.clone();
        let clear_bundle_id = bundle_id.clone();
        let clear = tokio::spawn(async move {
            clear_manager
                .clear_oauth_with_outcome(&clear_bundle_id)
                .await
        });
        let clear_result = tokio::time::timeout(Duration::from_secs(1), clear).await;
        // Always release the Agent pull, including when the timeout assertion below fails.
        client.release_list.notify_one();
        let outcome = clear_result
            .expect("clear must not wait for an Agent tools/list RPC")
            .expect("clear task must not panic")
            .expect("OAuth clear must succeed");
        assert!(outcome.capability_changed);

        let pulled_tools = pull.await.expect("Agent pull task must not panic");
        assert!(
            pulled_tools.is_empty(),
            "an Agent pull that finishes after clear must not publish stale tools"
        );
        let second = manager.clear_oauth_with_outcome(&bundle_id).await.unwrap();
        assert!(!second.capability_changed);
    }

    #[tokio::test]
    async fn agent_tool_pull_preserves_stable_bundle_when_another_bundle_is_cleared() {
        let manager = Arc::new(MCPServerManager::new());
        let stable_bundle = bid("stable-agent-tools");
        let cleared_bundle = bid("cleared-unrelated-bundle");
        manager.servers_config.write().await.insert(
            stable_bundle.clone(),
            stdio_cfg("stable-agent-tools", vec![], HashMap::new()),
        );
        let mut cleared_config = HttpServerConfig::new(
            "Cleared unrelated bundle",
            HttpServerParameters {
                url: "https://mcp.example.test/mcp".to_string(),
                headers: HashMap::new(),
            },
        );
        cleared_config.bundle_id = Some(cleared_bundle.clone());
        manager.servers_config.write().await.insert(
            cleared_bundle.clone(),
            MCPServerConfig::Http(cleared_config),
        );
        manager
            .activation_intents
            .write()
            .await
            .insert(cleared_bundle.clone());

        let stable_client = Arc::new(BlockingToolsClient {
            list_started: tokio::sync::Notify::new(),
            release_list: tokio::sync::Notify::new(),
            block_next_list: std::sync::atomic::AtomicBool::new(true),
            tool_name: "stable".into(),
        });
        let mut active_clients = manager.active_clients.write().await;
        active_clients.insert(stable_bundle.clone(), stable_client.clone());
        active_clients.insert(
            cleared_bundle.clone(),
            Arc::new(AuthErrClient {
                msg: "unused".into(),
                disconnect_error: false,
            }),
        );
        drop(active_clients);
        manager.tool_routes.write().await.insert(
            "stable-agent-tools__stable".to_string(),
            ExposedToolRoute {
                bundle_id: stable_bundle.clone(),
                server_name: "stable-agent-tools".to_string(),
                original_tool_name: "stable".to_string(),
                alias: None,
            },
        );

        let pull_manager = manager.clone();
        let pull =
            tokio::spawn(async move { pull_manager.list_available_tools_with_bundle_id().await });
        stable_client.list_started.notified().await;

        let outcome = manager
            .clear_oauth_with_outcome(&cleared_bundle)
            .await
            .unwrap();
        assert!(outcome.capability_changed);
        stable_client.release_list.notify_one();

        let pulled_tools = pull.await.expect("Agent pull task must not panic");
        assert_eq!(pulled_tools.len(), 1);
        assert_eq!(pulled_tools[0].0, stable_bundle);
        assert_eq!(
            pulled_tools[0].1.name.as_ref(),
            "stable-agent-tools__stable"
        );
    }

    #[tokio::test]
    async fn route_refresh_retries_when_active_client_set_changes_midflight() {
        let manager = Arc::new(MCPServerManager::new());
        let first_bundle = bid("refresh-old-snapshot");
        let second_bundle = bid("refresh-new-client");
        manager.servers_config.write().await.insert(
            first_bundle.clone(),
            stdio_cfg("refresh-old-snapshot", vec![], HashMap::new()),
        );
        let first_client = Arc::new(BlockingToolsClient {
            list_started: tokio::sync::Notify::new(),
            release_list: tokio::sync::Notify::new(),
            block_next_list: std::sync::atomic::AtomicBool::new(true),
            tool_name: "old_tool".into(),
        });
        manager
            .active_clients
            .write()
            .await
            .insert(first_bundle.clone(), first_client.clone());

        let first_manager = manager.clone();
        let mut first_refresh =
            tokio::spawn(async move { first_manager.refresh_tool_routes().await });
        first_client.list_started.notified().await;

        manager.servers_config.write().await.insert(
            second_bundle.clone(),
            stdio_cfg("refresh-new-client", vec![], HashMap::new()),
        );
        let second_client = Arc::new(BlockingToolsClient {
            list_started: tokio::sync::Notify::new(),
            release_list: tokio::sync::Notify::new(),
            block_next_list: std::sync::atomic::AtomicBool::new(true),
            tool_name: "new_tool".into(),
        });
        manager
            .active_clients
            .write()
            .await
            .insert(second_bundle.clone(), second_client.clone());
        let second_manager = manager.clone();
        let second_refresh =
            tokio::spawn(async move { second_manager.refresh_tool_routes().await });

        first_client.release_list.notify_one();
        tokio::time::timeout(
            Duration::from_secs(1),
            second_client.list_started.notified(),
        )
        .await
        .expect("the first refresh must retry the expanded active-client snapshot");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut first_refresh)
                .await
                .is_err(),
            "the stale full-table refresh must not commit before listing the new client"
        );
        second_client.release_list.notify_one();

        first_refresh
            .await
            .expect("first refresh task must not panic")
            .expect("first refresh must succeed");
        second_refresh
            .await
            .expect("second refresh task must not panic")
            .expect("second refresh must succeed");
        let routes = manager.tool_routes.read().await;
        assert!(routes.contains_key("refresh-old-snapshot__old_tool"));
        assert!(routes.contains_key("refresh-new-client__new_tool"));
    }

    #[tokio::test]
    async fn test_call_tool_upstream_401_yields_auth_result_4006() {
        // 上游 401 → call_tool 不再 Err，而是返回协议形状的授权 CallToolResult（_meta.error_code=4006）。
        let manager = MCPServerManager::new();
        inject_auth_err(&manager, "srv", "HTTP error: 401 Unauthorized").await;

        let r = manager
            .call_tool("srv", "t", serde_json::json!({}), None)
            .await
            .expect("auth error should surface as Ok(CallToolResult), not Err");

        assert_eq!(r.is_error, Some(true));
        let meta = r.meta.as_ref().expect("meta present");
        assert_eq!(meta.get("error_code").and_then(|v| v.as_i64()), Some(4006));
        assert_eq!(meta.get("mcp_server").and_then(|v| v.as_str()), Some("srv"));
        assert!(meta.get("auth_hint").is_some());
    }

    #[tokio::test]
    async fn test_call_tool_non_auth_error_stays_protocol_error() {
        // 非授权上游错误 → 维持通用 ProtocolError（覆盖 classify 的 None 臂）。
        let manager = MCPServerManager::new();
        inject_auth_err(&manager, "srv", "boom: something broke").await;

        let err = manager
            .call_tool("srv", "t", serde_json::json!({}), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, ComputerError::ProtocolError(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_manager_creation() {
        let manager = MCPServerManager::new();
        let status = manager.get_server_status().await;
        assert!(status.is_empty());
    }

    #[tokio::test]
    async fn test_manager_initialization() {
        let manager = MCPServerManager::new();
        let mut http_config = HttpServerConfig::new(
            "test_http",
            HttpServerParameters {
                url: "http://localhost:8080".to_string(),
                headers: HashMap::new(),
            },
        );
        http_config.disabled = true;

        // 创建服务器配置 / Create server configurations
        let configs = vec![
            // STDIO服务器配置 / STDIO server configuration
            MCPServerConfig::Stdio(StdioServerConfig {
                env_file: None,
                connect_timeout_secs: None,
                bundle_id: None,
                name: "test_stdio".to_string(),
                disabled: false,
                forbidden_tools: vec![],
                tool_meta: HashMap::new(),
                default_tool_meta: None,
                vrl: None,
                server_parameters: StdioServerParameters {
                    command: "echo".to_string(),
                    args: vec!["hello".to_string()],
                    env: HashMap::new(),
                    cwd: None,
                },
            }),
            // HTTP服务器配置 / HTTP server configuration
            MCPServerConfig::Http(http_config),
        ];

        // 初始化管理器 / Initialize manager
        let result = manager.initialize(configs).await;
        assert!(result.is_ok());

        // 检查状态 / Check status
        let status = manager.get_server_status().await;
        assert_eq!(status.len(), 2);

        // 验证状态 / Verify status（#127：行形态 = (bundle_id, name, is_active, state)）
        let stdio_status = status
            .iter()
            .find(|(_, name, _, _)| name == "test_stdio")
            .unwrap();
        assert!(!stdio_status.2); // 未激活 / Not active

        let http_status = status
            .iter()
            .find(|(_, name, _, _)| name == "test_http")
            .unwrap();
        assert!(!http_status.2); // 未激活 / Not active
    }

    #[tokio::test]
    async fn test_add_server() {
        let manager = MCPServerManager::new();

        // 添加服务器配置 / Add server configuration
        let config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            bundle_id: None,
            name: "test_server".to_string(),
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });

        let result = manager.add_or_update_server(config).await;
        assert!(result.is_ok());

        // 检查状态 / Check status（`.0` = bundle_id（此处缺省生成 == name）、`.1` = 展示名）
        let status = manager.get_server_status().await;
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].0.as_str(), "test_server");
        assert_eq!(status[0].1, "test_server");
    }

    #[tokio::test]
    async fn concurrent_start_uses_one_client_lifecycle() {
        let manager = MCPServerManager::new();
        let created = Arc::new(AtomicUsize::new(0));
        let factory_created = Arc::clone(&created);
        manager
            .set_client_factory(Some(Arc::new(move |_, _| {
                factory_created.fetch_add(1, Ordering::SeqCst);
                Arc::new(super::test_support::MockSkillClient {
                    pages: vec![],
                    fail: false,
                    cap_fail: false,
                    read_text: String::new(),
                })
            })))
            .await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("concurrent", Some("concurrent")))
            .await
            .unwrap();
        let bundle_id = bid("concurrent");

        let (first, second) = tokio::join!(
            manager.start_client_by_id(&bundle_id),
            manager.start_client_by_id(&bundle_id)
        );

        assert!(first.is_ok());
        assert!(second.is_ok());
        assert_eq!(created.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn lifecycle_registry_reclaims_inactive_server_slots() {
        let manager = MCPServerManager::new();

        for index in 0..32 {
            let bundle_id = bid(&format!("inactive-lifecycle-{index}"));
            drop(manager.lifecycle_lock(&bundle_id));
        }

        assert!(
            manager.lifecycle_registry_len() <= 1,
            "inactive server lifecycle slots must be reclaimed"
        );
    }

    /// #141：`restart_client_by_id` 对**未声明**的 bundle_id 必须报错，不得静默 `Ok`。
    ///
    /// 修复前的形状与被根治的 `stop` 假回执同源：stop 幂等 no-op → `configs.get(id)` 落空 →
    /// `unwrap_or(false)` 判为「未启用」→ 不 start → `Ok(())`。调用方据此以为「已重启」，实则什么都没发生。
    #[tokio::test]
    async fn restart_unknown_bundle_id_is_error_not_silent_ok_141() {
        let manager = MCPServerManager::new();
        let err = manager
            .restart_client_by_id(&BundleId::try_from("never-declared").unwrap())
            .await
            .expect_err("未声明的 bundle_id MUST NOT 静默 Ok");
        assert!(
            format!("{err}").contains("never-declared"),
            "错误须点名该 bundle_id，实际: {err}"
        );
    }

    /// #141：声明存在但 `disabled` → 停而不起，仍是 `Ok`（尊重停用意图，与「未知 id」区分开）。
    #[tokio::test]
    async fn restart_disabled_but_declared_is_ok_141() {
        let manager = MCPServerManager::new();
        let config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            bundle_id: None,
            name: "disabled_server".to_string(),
            disabled: true,
            forbidden_tools: vec![],
            tool_meta: HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });
        manager.add_or_update_server(config).await.unwrap();

        manager
            .restart_client_by_id(&BundleId::try_from("disabled_server").unwrap())
            .await
            .expect("已声明但停用 → 停而不起，非错误");
    }

    #[tokio::test]
    async fn test_remove_server() {
        let manager = MCPServerManager::new();

        // 添加服务器 / Add server
        let config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            bundle_id: None,
            name: "test_server".to_string(),
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });

        manager.add_or_update_server(config).await.unwrap();

        // 移除服务器 / Remove server
        let removed = manager
            .remove_server_by_id(&BundleId::try_from("test_server").unwrap())
            .await
            .unwrap();
        assert!(removed, "确有该声明 ⇒ 回执 MUST 为 true");

        // 检查状态 / Check status
        let status = manager.get_server_status().await;
        assert!(status.is_empty());
    }

    /// no-double-open（加载期）：两个 config 解析出相同 bundle_id（同名缺省生成）→ 仅保留**配置顺序第一个**。
    #[tokio::test]
    async fn no_double_open_initialize_first_wins() {
        let manager = MCPServerManager::new();
        // 同名 "dup" 两条（缺省生成 bundle_id 均为 "dup"）；args 不同以区分「留了哪条」。
        let mut first = stdio_cfg_with_bundle("dup", None);
        if let MCPServerConfig::Stdio(ref mut c) = first {
            c.server_parameters.args = vec!["first".to_string()];
        }
        let mut second = stdio_cfg_with_bundle("dup", None);
        if let MCPServerConfig::Stdio(ref mut c) = second {
            c.server_parameters.args = vec!["second".to_string()];
        }
        manager.initialize(vec![first, second]).await.unwrap();

        // 仅一条存活，且是第一条（args=first）。
        let status = manager.get_server_status().await;
        assert_eq!(status.len(), 1, "重复 bundle_id 应只留一条: {status:?}");
        let configs = manager.servers_config.read().await;
        let kept = configs.get(&bid("dup")).expect("bundle_id=dup 应存在");
        match kept {
            MCPServerConfig::Stdio(c) => {
                assert_eq!(
                    c.server_parameters.args,
                    vec!["first".to_string()],
                    "应保留配置顺序第一个"
                );
            }
            _ => panic!("wrong variant"),
        }
    }

    /// 显式不同 bundle_id 使**同名** server 共存（#116 目标）：两条都在，键为各自 bundle_id。
    #[tokio::test]
    async fn distinct_explicit_bundle_ids_coexist_same_name() {
        let manager = MCPServerManager::new();
        let a = stdio_cfg_with_bundle("playwright", Some("playwright"));
        let b = stdio_cfg_with_bundle("playwright", Some("playwright_isolated"));
        manager.initialize(vec![a, b]).await.unwrap();

        let configs = manager.servers_config.read().await;
        assert_eq!(configs.len(), 2, "不同 bundle_id 的同名 server 应共存");
        assert!(configs.contains_key(&bid("playwright")));
        assert!(configs.contains_key(&bid("playwright_isolated")));
        // 两者 name 相同、身份不同。
        assert_eq!(
            configs.get(&bid("playwright")).unwrap().name(),
            "playwright"
        );
        assert_eq!(
            configs.get(&bid("playwright_isolated")).unwrap().name(),
            "playwright"
        );
    }

    /// no-double-open（运行期）：add_or_update 传已存在的 bundle_id → **原地更新**（不新增条目）。
    #[tokio::test]
    async fn no_double_open_add_updates_in_place() {
        let manager = MCPServerManager::new();
        let mut v1 = stdio_cfg_with_bundle("srv", Some("fixed_id"));
        if let MCPServerConfig::Stdio(ref mut c) = v1 {
            c.server_parameters.args = vec!["v1".to_string()];
        }
        manager.add_or_update_server(v1).await.unwrap();

        // name 变、bundle_id 不变 → 原地替换。
        let mut v2 = stdio_cfg_with_bundle("srv-renamed", Some("fixed_id"));
        if let MCPServerConfig::Stdio(ref mut c) = v2 {
            c.server_parameters.args = vec!["v2".to_string()];
        }
        manager.add_or_update_server(v2).await.unwrap();

        let configs = manager.servers_config.read().await;
        assert_eq!(configs.len(), 1, "同 bundle_id 应原地更新，不新增");
        let updated = configs.get(&bid("fixed_id")).expect("bundle_id 稳定");
        assert_eq!(updated.name(), "srv-renamed", "name 可变");
        match updated {
            MCPServerConfig::Stdio(c) => {
                assert_eq!(c.server_parameters.args, vec!["v2".to_string()])
            }
            _ => panic!(),
        }
    }

    /// #130：「显式非法 bundle_id 抵达 manager」这一失效模式已被**类型**消灭。
    ///
    /// 原测断言「运行期 add → Err；加载期 initialize → 跳过该条」。[`BundleId`] 构造即校验后，非法值**根本
    /// 构造不出来** ⇒ manager 无从收到它，那两个分支不再可达（已随 `resolve_key` 的 `Result` 一并移除）。
    ///
    /// **保证没有消失，只是前移且更响亮**，由两处接管——本测钉死①，②见
    /// `settings::mcp_config::tests::malformed_bundle_id_degrades_per_server_130`：
    /// 1. **构造边界**：非法值 → `Err`，编译期就不存在"带着非法 id 的 config"这种值；
    /// 2. **parse 边界**：`mcp.json` 的畸形 `bundleId` → 该 server **单条**判废 + 记错，**整份文件照常解析**
    ///    （即原「不硬失败整批 boot」语义的新家）。
    #[test]
    fn invalid_explicit_bundle_id_is_unconstructible_130() {
        // 含 `__` / `.` / 空 —— 原测覆盖的三类非法值，现在连值都造不出来。
        for bad in ["a__b", "has__sep", "a.b", ""] {
            assert!(
                BundleId::try_from(bad).is_err(),
                "{bad:?} 是非法 bundle_id，MUST 构造失败"
            );
        }
        // 不过度矫正：合法值仍可构造。
        assert!(BundleId::try_from("good_id").is_ok());
    }

    /// 空名 stdio → fallback 缺省生成（`bundle_` + 16 hex），仍可作身份键注册。
    #[tokio::test]
    async fn nameless_server_uses_fallback_bundle_id() {
        let manager = MCPServerManager::new();
        // 名字全符号 → 规范化为空 → fallback。
        manager
            .add_or_update_server(stdio_cfg_with_bundle("***", None))
            .await
            .unwrap();
        let configs = manager.servers_config.read().await;
        assert_eq!(configs.len(), 1);
        let key = configs.keys().next().unwrap();
        assert!(
            key.as_str().starts_with("bundle_"),
            "空规范化应触发 fallback: {key}"
        );
        assert_eq!(key.as_str().len(), "bundle_".len() + 16);
    }

    /// #141/R4：`reset_retry_count` 按 **bundle_id 寻址**（推翻旧 name→bundle_id 解析——name 桥
    /// `bundle_id_for_name` 已删，库层不再 name 寻址）。
    #[tokio::test]
    async fn reset_retry_count_by_bundle_id_141() {
        let manager = MCPServerManager::new();
        manager.retry_counts.write().await.insert(bid("bid"), 3);
        manager.reset_retry_count(&bid("bid")).await;
        assert!(
            !manager.get_retry_counts().await.contains_key(&bid("bid")),
            "按 bundle_id 清除重试计数"
        );
    }

    /// #118 P1：`get_config` 输出 `servers` 字典 **key = bundle_id**（非 name），value 带 `name` display 字段。
    #[tokio::test]
    async fn get_config_keyed_by_bundle_id_with_name_field_118() {
        let manager = MCPServerManager::new();
        // 展示名 "display-name" ≠ 显式 bundle_id "id_x"，以区分 key/name。
        manager.servers_config.write().await.insert(
            bid("id_x"),
            stdio_cfg_with_bundle("display-name", Some("id_x")),
        );

        let cfg = manager.get_server_configs().await;
        let obj = cfg.as_object().expect("object");
        assert!(obj.contains_key("id_x"), "key 应为 bundle_id: {obj:?}");
        assert!(!obj.contains_key("display-name"), "key 不应为 name");
        assert_eq!(
            obj["id_x"]["name"],
            serde_json::json!("display-name"),
            "value 应带 name display 字段（key 不再人类可读）"
        );
    }

    #[tokio::test]
    async fn get_config_preserves_stdio_connect_timeout() {
        let manager = MCPServerManager::new();
        let mut config = stdio_cfg_with_bundle("slow-server", Some("slow_id"));
        if let MCPServerConfig::Stdio(stdio) = &mut config {
            stdio.connect_timeout_secs = Some(90);
        } else {
            panic!("expected stdio config");
        }
        manager
            .servers_config
            .write()
            .await
            .insert(bid("slow_id"), config);

        let cfg = manager.get_server_configs().await;
        assert_eq!(
            cfg["slow_id"]["connect_timeout_secs"],
            serde_json::json!(90)
        );
    }

    /// #118 P2/P3：`get_resources` 按 bundle_id 未命中 → `McpServerNotFound`（4014），载荷携 **bundle_id**。
    #[tokio::test]
    async fn get_resources_miss_returns_4014_with_bundle_id_118() {
        let manager = MCPServerManager::new();
        let err = manager
            .list_resources("no_such_bundle", None)
            .await
            .unwrap_err();
        assert_eq!(err.error_code(), 4014);
        match err {
            ComputerError::McpServerNotFound(id) => {
                assert_eq!(id, "no_such_bundle", "4014 载荷应回显未命中的 bundle_id")
            }
            other => panic!("expected McpServerNotFound, got {other:?}"),
        }
    }

    /// #118 P5：`get_windows_details` 投影——`.0` = **bundle_id**（active_clients 键），`.1` = 展示名
    /// （servers_config），window://host 属 MCP 自选、原样保留（正交）。用 bundle_id ≠ name 端到端区分该链。
    #[tokio::test]
    async fn get_windows_details_projects_bundle_id_and_name_118() {
        use super::test_support::WindowMockClient;
        let manager = MCPServerManager::new();
        // bundle_id "id_x" ≠ 展示名 "display-name"。
        manager.servers_config.write().await.insert(
            bid("id_x"),
            stdio_cfg_with_bundle("display-name", Some("id_x")),
        );
        manager.active_clients.write().await.insert(
            bid("id_x"),
            StdArc::new(WindowMockClient {
                uri: "window://a.mcp.com/w".to_string(),
                fail_detail: false,
                detail_calls: StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
        );

        let details = manager.get_windows_details(None).await;
        assert_eq!(details.len(), 1, "应返回一个 window 详情");
        let (bundle_id, name, resource, _detail) = &details[0];
        assert_eq!(
            bundle_id.as_str(),
            "id_x",
            ".0 应为 bundle_id（active_clients 键）"
        );
        assert_eq!(name, "display-name", ".1 应为展示名（servers_config）");
        assert_eq!(
            resource.uri.as_str(),
            "window://a.mcp.com/w",
            "window://host 属 MCP 自选、原样保留（正交，不受 #118 改动）"
        );
    }

    /// #153：`list_windows_with_identity` 的 `.0` = **bundle_id**（`active_clients` 键），`.1` = 展示名。
    ///
    /// 两个 display 名相同、`bundle_id` 不同的合法共存 server：旧 `list_all_windows` 路径经
    /// `active_clients_by_name()` 把两者都标成同一展示名，下游无法区分；新方法按 bundle_id 标注，两者无歧义。
    /// 且本方法只调 `list_windows`（resources/list），不读取窗口内容。
    #[tokio::test]
    async fn list_windows_with_identity_keys_by_bundle_id_153() {
        use super::test_support::{stdio_cfg_with_bundle, WindowMockClient};
        let manager = MCPServerManager::new();
        // 两个 server 共用 display 名 "same-display-name"，bundle_id 各异（协议：name 允许碰撞）。
        for (id, uri) in [
            ("id_a", "window://a.example.com/w"),
            ("id_b", "window://b.example.com/w"),
        ] {
            manager.servers_config.write().await.insert(
                bid(id),
                stdio_cfg_with_bundle("same-display-name", Some(id)),
            );
            manager.active_clients.write().await.insert(
                bid(id),
                StdArc::new(WindowMockClient {
                    uri: uri.to_string(),
                    fail_detail: false,
                    detail_calls: StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
            );
        }

        let mut entries = manager.list_windows_with_identity(None).await;
        entries.sort_by_key(|(bid, _, _)| bid.clone());
        assert_eq!(entries.len(), 2, "两个同名 server 的窗口均应返回");

        let (bid_a, name_a, res_a) = &entries[0];
        let (bid_b, name_b, res_b) = &entries[1];
        assert_eq!(
            bid_a.as_str(),
            "id_a",
            ".0 应为 bundle_id（active_clients 键）"
        );
        assert_eq!(bid_b.as_str(), "id_b");
        assert_eq!(
            name_a, "same-display-name",
            ".1 应为展示名（servers_config）"
        );
        assert_eq!(
            name_b, "same-display-name",
            "两 server 共用展示名但仍可由 bundle_id 区分"
        );
        assert_eq!(res_a.uri.as_str(), "window://a.example.com/w");
        assert_eq!(res_b.uri.as_str(), "window://b.example.com/w");
    }

    /// #153：`list_windows_with_identity` 只调 `list_windows`（resources/list）、**从不调**
    /// `get_window_detail`（resources/read），故单窗口读取失败不会令窗口从结果中消失。
    ///
    /// 契约 #1/#3 的**确定性**证明：用共享计数器断言新方法后 `detail_calls == 0`（压根没读取），
    /// 再调 `get_windows_details` 断言计数 `> 0`——既证明计数器接线正常（免「恒 0」假绿），又演示两路径差异
    /// （此处只看是否触发 `resources/read`，不依赖 `get_windows_details` 的丢窗行为，免未来耦合误红）。
    #[tokio::test]
    async fn list_windows_with_identity_survives_read_failure_153() {
        use super::test_support::{stdio_cfg_with_bundle, WindowMockClient};
        let manager = MCPServerManager::new();
        manager.servers_config.write().await.insert(
            bid("id_x"),
            stdio_cfg_with_bundle("display-name", Some("id_x")),
        );
        // list_windows 成功、get_window_detail 失败；detail_calls 共享计数以锁死「从不读取」。
        let detail_calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        manager.active_clients.write().await.insert(
            bid("id_x"),
            StdArc::new(WindowMockClient {
                uri: "window://a.mcp.com/w".to_string(),
                fail_detail: true,
                detail_calls: detail_calls.clone(),
            }),
        );

        let enumerated = manager.list_windows_with_identity(None).await;
        assert_eq!(
            enumerated.len(),
            1,
            "读取失败不应令窗口从枚举结果消失（本方法不读取）"
        );
        let (bid, name, resource) = &enumerated[0];
        assert_eq!(bid.as_str(), "id_x");
        assert_eq!(name, "display-name");
        assert_eq!(resource.uri.as_str(), "window://a.mcp.com/w");
        // 确定性契约证明：新方法不应触发任何 resources/read。
        assert_eq!(
            detail_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "list_windows_with_identity 不应调用 get_window_detail（resources/read）"
        );

        // 计数器接线自检 + 行为对照：get_windows_details 会 eager-read（计数 >0）。
        // 证明计数非恒 0（防 mock 忘增计数致假绿），且新方法确未读取——不依赖丢窗行为。
        let _details = manager.get_windows_details(None).await;
        assert!(
            detail_calls.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "对照：get_windows_details 应触发 resources/read（证明计数器接线 + 新方法确未读取）"
        );
    }

    /// #161 夹具：注入一个给定 `list_windows` 结果与展示名的 server（bundle_id = `id`）。
    async fn inject_enum_server(
        manager: &MCPServerManager,
        id: &str,
        display: &str,
        outcome: WindowListOutcome,
        detail_calls: StdArc<std::sync::atomic::AtomicUsize>,
    ) {
        manager
            .servers_config
            .write()
            .await
            .insert(bid(id), stdio_cfg_with_bundle(display, Some(id)));
        inject_window_enum(
            manager,
            &bid(id),
            WindowEnumClient {
                outcome,
                detail_calls,
            },
        )
        .await;
    }

    /// #161：两个 server 均未声明 `resources` capability → `AllServersMissingCapability`，
    /// 与「成功空集」「其它失败」可区分（验收②）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_missing_capability_161() {
        let manager = MCPServerManager::new();
        for (id, display) in [("id_a", "srv-a"), ("id_b", "srv-b")] {
            inject_enum_server(
                &manager,
                id,
                display,
                WindowListOutcome::CapabilityMissing,
                StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
            )
            .await;
        }

        let report = manager.list_windows_with_diagnostics(None).await;
        assert!(report.windows.is_empty(), "无 capability 不产出窗口");
        assert_eq!(report.servers_attempted, 2);
        assert_eq!(
            report.servers_with_resources_capability, 0,
            "两 server 均未过能力门"
        );
        assert_eq!(report.failures.len(), 2, "每 server 恰一条诊断");
        let mut by_bid: std::collections::BTreeMap<&str, &super::WindowEnumerationFailure> = report
            .failures
            .iter()
            .map(|f| (f.bundle_id.as_str(), f))
            .collect();
        assert_eq!(by_bid.len(), 2);
        let fa = by_bid.remove("id_a").expect("id_a 失败诊断在列");
        assert_eq!(fa.server_name, "srv-a", "诊断携带展示名（仅展示用）");
        assert_eq!(
            fa.category,
            WindowEnumerationErrorCategory::MissingResourcesCapability
        );
        assert!(
            !fa.message.is_empty(),
            "安全消息非空（MCPClientError Display）"
        );
        let fb = by_bid.remove("id_b").expect("id_b 失败诊断在列");
        assert_eq!(
            fb.category,
            WindowEnumerationErrorCategory::MissingResourcesCapability
        );
        assert_eq!(
            report.status(),
            WindowEnumerationStatus::AllServersMissingCapability
        );
    }

    /// #161：声明 capability 且枚举成功但零窗口 → `SuccessEmpty`（与 capability 缺失/失败可区分）；
    /// 且 `list_windows_with_identity` == `report.windows`（投影契约）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_success_empty_161() {
        let manager = MCPServerManager::new();
        inject_enum_server(
            &manager,
            "id_ok",
            "srv-ok",
            WindowListOutcome::Ok(vec![]),
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;

        let report = manager.list_windows_with_diagnostics(None).await;
        assert!(report.windows.is_empty());
        assert!(report.failures.is_empty());
        assert_eq!(report.servers_attempted, 1);
        assert_eq!(report.servers_with_resources_capability, 1);
        assert_eq!(report.status(), WindowEnumerationStatus::SuccessEmpty);

        // 投影契约：with_identity 是 report.windows 的投影（issue：现有 API 可保留并投影）。
        let projected = manager.list_windows_with_identity(None).await;
        assert_eq!(projected.len(), report.windows.len());
    }

    /// #161：所有 server 枚举失败（非能力缺失类）→ `AllServersFailed`；category 按
    /// `MCPClientError` 变体映射（Connection/Protocol）。`servers_with_resources_capability`
    /// 语义 = attempted − 能力缺失失败数（连接失败先于能力检查，按「未过门」计——锁死 doc 语义）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_all_failed_161() {
        let manager = MCPServerManager::new();
        inject_enum_server(
            &manager,
            "id_conn",
            "srv-conn",
            WindowListOutcome::ConnectionFailed,
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;
        inject_enum_server(
            &manager,
            "id_proto",
            "srv-proto",
            WindowListOutcome::ProtocolFailed,
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;

        let report = manager.list_windows_with_diagnostics(None).await;
        assert!(report.windows.is_empty());
        assert_eq!(report.servers_attempted, 2);
        assert_eq!(report.failures.len(), 2);
        let conn = report
            .failures
            .iter()
            .find(|f| f.bundle_id.as_str() == "id_conn")
            .expect("id_conn 诊断在列");
        assert_eq!(conn.category, WindowEnumerationErrorCategory::Connection);
        let proto = report
            .failures
            .iter()
            .find(|f| f.bundle_id.as_str() == "id_proto")
            .expect("id_proto 诊断在列");
        assert_eq!(proto.category, WindowEnumerationErrorCategory::Protocol);
        // 近似语义：无能力缺失失败 → with_capability = attempted = 2（连接失败不扣减）。
        assert_eq!(report.servers_with_resources_capability, 2);
        assert_eq!(report.status(), WindowEnumerationStatus::AllServersFailed);
    }

    /// #161：部分失败——3 个 server 中 1 成功（1 窗口）、1 能力缺失、1 协议失败 →
    /// `PartialSuccess`，成功 server 的窗口**不丢**（验收③）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_partial_success_161() {
        let manager = MCPServerManager::new();
        inject_enum_server(
            &manager,
            "id_ok",
            "srv-ok",
            WindowListOutcome::Ok(vec![make_resource(
                "window://ok.example.com/w",
                "w",
                None,
                None,
            )]),
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;
        inject_enum_server(
            &manager,
            "id_cap",
            "srv-cap",
            WindowListOutcome::CapabilityMissing,
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;
        inject_enum_server(
            &manager,
            "id_bad",
            "srv-bad",
            WindowListOutcome::ProtocolFailed,
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;

        let report = manager.list_windows_with_diagnostics(None).await;
        assert_eq!(report.windows.len(), 1, "部分失败不丢成功 server 的窗口");
        assert_eq!(report.windows[0].0.as_str(), "id_ok");
        assert_eq!(
            report.windows[0].2.uri.as_str(),
            "window://ok.example.com/w"
        );
        assert_eq!(report.failures.len(), 2);
        assert_eq!(report.servers_attempted, 3);
        assert_eq!(
            report.servers_with_resources_capability, 2,
            "attempted(3) − 能力缺失(1)"
        );
        assert_eq!(report.status(), WindowEnumerationStatus::PartialSuccess);
    }

    /// #161：两个 server 共用展示名、bundle_id 各异（协议：name 允许碰撞），其一失败 →
    /// 诊断以 **bundle_id** 标识失败者、窗口以 bundle_id 归属成功者（验收④：不以展示名寻址）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_same_display_name_161() {
        let manager = MCPServerManager::new();
        inject_enum_server(
            &manager,
            "id_good",
            "dup.disp",
            WindowListOutcome::Ok(vec![make_resource(
                "window://good.example.com/w",
                "w",
                None,
                None,
            )]),
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;
        inject_enum_server(
            &manager,
            "id_bad",
            "dup.disp",
            WindowListOutcome::CapabilityMissing,
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;

        let report = manager.list_windows_with_diagnostics(None).await;
        assert_eq!(report.failures.len(), 1);
        assert_eq!(
            report.failures[0].bundle_id.as_str(),
            "id_bad",
            "诊断以 bundle_id 标识（展示名碰撞不可寻址）"
        );
        assert_eq!(report.failures[0].server_name, "dup.disp");
        assert_eq!(report.windows.len(), 1);
        assert_eq!(
            report.windows[0].0.as_str(),
            "id_good",
            "窗口归属成功 server 的 bundle_id"
        );
        assert_eq!(report.status(), WindowEnumerationStatus::PartialSuccess);
    }

    /// #161：枚举零 read——`list_windows_with_diagnostics` 只调 `resources/list`（验收①），
    /// 共享计数器断言 `detail_calls == 0`；对照调 `get_windows_details` 后 `> 0`
    /// （双向断言防「计数器恒 0」假绿，仿 #153 手法）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_zero_reads_161() {
        let manager = MCPServerManager::new();
        let detail_calls = StdArc::new(std::sync::atomic::AtomicUsize::new(0));
        inject_enum_server(
            &manager,
            "id_x",
            "srv-x",
            WindowListOutcome::Ok(vec![make_resource(
                "window://x.example.com/w",
                "w",
                None,
                None,
            )]),
            detail_calls.clone(),
        )
        .await;

        let report = manager.list_windows_with_diagnostics(None).await;
        assert_eq!(report.windows.len(), 1);
        assert_eq!(
            report.status(),
            WindowEnumerationStatus::Success,
            "全成功且有窗 → Success（审查 🟡1：五态中此态也须锚定，防 is_empty 突变假绿）"
        );
        assert_eq!(
            detail_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "枚举不应调用 get_window_detail（resources/read）"
        );

        // 对照：eager-read 路径会触发计数（证明计数器接线 + 枚举确未读取）。
        let _details = manager.get_windows_details(None).await;
        assert!(
            detail_calls.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "对照：get_windows_details 应触发 resources/read"
        );
    }

    /// #161：零活跃 server → `SuccessEmpty`（`servers_attempted == 0` 供消费方细分）；
    /// `list_all_windows` 投影路径同步回归（空）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_empty_manager_161() {
        let manager = MCPServerManager::new();
        let report = manager.list_windows_with_diagnostics(None).await;
        assert_eq!(report.servers_attempted, 0);
        assert!(report.failures.is_empty());
        assert!(report.windows.is_empty());
        assert_eq!(report.status(), WindowEnumerationStatus::SuccessEmpty);

        assert!(manager.list_all_windows(None).await.is_empty());
    }

    /// #161：`window_uri = Some(_)` 过滤只作用于 `windows`（命中保留、未命中剔除），**不影响**
    /// `servers_attempted` / `failures` / `servers_with_resources_capability`（doc 承诺的锚定——
    /// 审查 🟡2：过滤代码自旧循环搬入，防搬运中反转匹配条件无人察觉）。
    #[tokio::test]
    async fn list_windows_with_diagnostics_uri_filter_keeps_counters_161() {
        let manager = MCPServerManager::new();
        inject_enum_server(
            &manager,
            "id_hit",
            "srv-hit",
            WindowListOutcome::Ok(vec![
                make_resource("window://hit.example.com/want", "w1", None, None),
                make_resource("window://hit.example.com/skip", "w2", None, None),
            ]),
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;
        inject_enum_server(
            &manager,
            "id_cap",
            "srv-cap",
            WindowListOutcome::CapabilityMissing,
            StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
        .await;

        let unfiltered = manager.list_windows_with_diagnostics(None).await;
        assert_eq!(unfiltered.windows.len(), 2, "不加过滤时两窗均在");

        let filtered = manager
            .list_windows_with_diagnostics(Some("window://hit.example.com/want"))
            .await;
        assert_eq!(filtered.windows.len(), 1, "仅 URI 完全匹配的窗口保留");
        assert_eq!(
            filtered.windows[0].2.uri.as_str(),
            "window://hit.example.com/want"
        );
        // 过滤不影响诊断/计数（含失败 server 的 failures 照常出现）。
        assert_eq!(filtered.servers_attempted, 2);
        assert_eq!(filtered.failures.len(), 1);
        assert_eq!(filtered.failures[0].bundle_id.as_str(), "id_cap");
        assert_eq!(filtered.servers_with_resources_capability, 1);
        assert_eq!(filtered.status(), WindowEnumerationStatus::PartialSuccess);

        // 未命中任何 URI → windows 空，但 failures/计数不变（非「成功空集」混淆源——server 仍枚举过）。
        let none_hit = manager
            .list_windows_with_diagnostics(Some("window://nowhere"))
            .await;
        assert!(none_hit.windows.is_empty());
        assert_eq!(none_hit.failures.len(), 1);
        assert_eq!(none_hit.servers_attempted, 2);
    }

    /// #127：`list_skill_resources` 的 `.0` = **bundle_id**（`active_clients` 键），非 display 名。
    ///
    /// SKILL 通道是最后一个仍以 display 名标注/寻址的通道（协议 skill.md §1.3 已废止该例外）。
    /// 两个 display 名相同、`bundle_id` 不同的**合法共存** server：旧实现经 `active_clients_by_name()`
    /// 把两者都标成同一个 display 名 → staging 合成同一个 `mcp:<name>:<skill>` → 后者被去重丢弃、
    /// 其 SKILL 对 Agent **隐身**。
    #[tokio::test]
    async fn list_skill_resources_keys_by_bundle_id_127() {
        use super::test_support::{inject, inject_config, skill_resource, MockSkillClient};
        let manager = MCPServerManager::new();
        // 两个 server 共用 display 名 "same-display-name"，bundle_id 各异（协议：name 允许碰撞）。
        for id in ["id_a", "id_b"] {
            inject_config(
                &manager,
                &bid(id),
                stdio_cfg_with_bundle("same-display-name", Some(id)),
            )
            .await;
            inject(
                &manager,
                &bid(id),
                MockSkillClient {
                    pages: vec![vec![skill_resource(
                        &format!("skill://h.example.com/{id}"),
                        Some("mounted"),
                    )]],
                    fail: false,
                    cap_fail: false,
                    read_text: String::new(),
                },
            )
            .await;
        }

        let mut keys: Vec<BundleId> = manager
            .list_skill_resources(None)
            .await
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![bid("id_a"), bid("id_b")],
            ".0 应为 bundle_id：两个同名 server 须各自可辨（旧实现两条都标 'same-display-name'）"
        );

        // 定向枚举按 bundle_id 寻址；display 名不再是寻址键。
        let scoped = manager.list_skill_resources(Some("id_a")).await;
        assert_eq!(scoped.len(), 1, "定向枚举应只命中 id_a");
        assert_eq!(scoped[0].0.as_str(), "id_a");
        assert!(
            manager
                .list_skill_resources(Some("same-display-name"))
                .await
                .is_empty(),
            "display 名非寻址键，不应命中任何 server"
        );
    }

    /// #127 扫漏：`check_all_health` 的键 = **bundle_id**，非 display 名。
    ///
    /// 旧实现按 display 名建 map：两个同名 server 只剩**一条**健康结果——不健康的那个会被同名健康者
    /// 静默掩盖（后写覆盖先写），使观测端点对「哪个软件挂了」给出错误答案。
    #[tokio::test]
    async fn check_all_health_keys_by_bundle_id_127() {
        use super::test_support::{inject, inject_config, MockSkillClient};
        let manager = MCPServerManager::new();
        for id in ["id_a", "id_b"] {
            inject_config(
                &manager,
                &bid(id),
                stdio_cfg_with_bundle("same-display-name", Some(id)),
            )
            .await;
            inject(
                &manager,
                &bid(id),
                MockSkillClient {
                    pages: vec![],
                    fail: false,
                    cap_fail: false,
                    read_text: String::new(),
                },
            )
            .await;
        }

        let health = manager.check_all_health().await;
        let mut keys: Vec<BundleId> = health.keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![bid("id_a"), bid("id_b")],
            "键应为 bundle_id：两个同名 server 各须有独立健康结果（旧实现丢一条）"
        );
    }

    #[tokio::test]
    async fn test_tool_conflict_detection() {
        let manager = MCPServerManager::new();

        // 创建两个服务器，有同名工具 / Create two servers with same tool name
        let configs = vec![
            // 第一个服务器 / First server
            MCPServerConfig::Stdio(StdioServerConfig {
                env_file: None,
                connect_timeout_secs: None,
                bundle_id: None,
                name: "server1".to_string(),
                disabled: false,
                forbidden_tools: vec![],
                tool_meta: HashMap::new(),
                default_tool_meta: None,
                vrl: None,
                server_parameters: StdioServerParameters {
                    command: "echo".to_string(),
                    args: vec!["server1".to_string()],
                    env: HashMap::new(),
                    cwd: None,
                },
            }),
            // 第二个服务器 / Second server
            MCPServerConfig::Stdio(StdioServerConfig {
                env_file: None,
                connect_timeout_secs: None,
                bundle_id: None,
                name: "server2".to_string(),
                disabled: false,
                forbidden_tools: vec![],
                tool_meta: HashMap::new(),
                default_tool_meta: None,
                vrl: None,
                server_parameters: StdioServerParameters {
                    command: "echo".to_string(),
                    args: vec!["server2".to_string()],
                    env: HashMap::new(),
                    cwd: None,
                },
            }),
        ];

        // 初始化应该成功 / Initialization should succeed
        let result = manager.initialize(configs).await;
        assert!(result.is_ok());

        // 启动所有服务器 / Start all servers（协议 0.3.0：同名工具经 {bundle_id}__ 前缀天然不冲突，不再报错；
        // 此处仅验证真实 echo 进程启动路径不 panic——连接可能失败，属预期）。
        let _result = manager.start_all().await;

        // 等待连接建立 / Wait for connections to establish
        sleep(Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn test_health_check_config() {
        let manager = MCPServerManager::new();

        // 验证默认配置 / Verify default config
        let config = manager.get_health_check_config().await;
        assert_eq!(config.interval_secs, 30);
        assert_eq!(config.timeout_secs, 5);
        assert!(config.enabled);

        // 更新配置 / Update config
        let new_config = HealthCheckConfig {
            interval_secs: 60,
            timeout_secs: 10,
            enabled: false,
        };
        manager.set_health_check_config(new_config.clone()).await;

        let updated = manager.get_health_check_config().await;
        assert_eq!(updated.interval_secs, 60);
        assert_eq!(updated.timeout_secs, 10);
        assert!(!updated.enabled);
    }

    #[tokio::test]
    async fn health_monitor_does_not_reconnect_client_removed_during_health_check() {
        let manager = MCPServerManager::new();
        let bundle_id = bid("health-race");
        manager.servers_config.write().await.insert(
            bundle_id.clone(),
            stdio_cfg_with_bundle("health-race", Some("health-race")),
        );
        let client = Arc::new(HealthRaceClient {
            health_started: tokio::sync::Notify::new(),
            release_health: tokio::sync::Notify::new(),
            connect_calls: AtomicUsize::new(0),
            disconnect_calls: AtomicUsize::new(0),
            oauth_required_on_connect: false,
        });
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), client.clone());
        manager
            .set_health_check_config(HealthCheckConfig {
                interval_secs: 3600,
                timeout_secs: 5,
                enabled: true,
            })
            .await;
        manager
            .set_reconnect_policy(ReconnectPolicy {
                enabled: true,
                max_retries: 1,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                backoff_factor: 1.0,
            })
            .await;

        let health_started = client.health_started.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), health_started)
            .await
            .expect("health monitor did not inspect the client");
        assert!(manager.stop_client_by_id(&bundle_id).await.unwrap());
        client.release_health.notify_one();
        sleep(Duration::from_millis(100)).await;
        manager.stop_health_monitor().await;

        assert_eq!(client.disconnect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            client.connect_calls.load(Ordering::SeqCst),
            0,
            "a stale health snapshot must not reconnect a removed client"
        );
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
    }

    #[tokio::test]
    async fn health_reconnect_oauth_required_retires_data_plane_and_routes() {
        let manager = MCPServerManager::new();
        let bundle_id = bid("health-oauth");
        manager.servers_config.write().await.insert(
            bundle_id.clone(),
            stdio_cfg_with_bundle("health-oauth", Some("health-oauth")),
        );
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        let client = Arc::new(HealthRaceClient {
            health_started: tokio::sync::Notify::new(),
            release_health: tokio::sync::Notify::new(),
            connect_calls: AtomicUsize::new(0),
            disconnect_calls: AtomicUsize::new(0),
            oauth_required_on_connect: true,
        });
        let (cap_tx, mut cap_rx) = mpsc::unbounded_channel();
        manager.set_capability_sender(cap_tx).await;
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), client.clone());
        manager.tool_routes.write().await.insert(
            "health-oauth__echo".to_string(),
            ExposedToolRoute {
                bundle_id: bundle_id.clone(),
                server_name: "health-oauth".to_string(),
                original_tool_name: "echo".to_string(),
                alias: None,
            },
        );
        manager
            .disabled_tools
            .write()
            .await
            .insert("health-oauth__disabled".to_string());
        manager
            .tool_owners
            .write()
            .await
            .insert("health-oauth__disabled".to_string(), bundle_id.clone());
        manager
            .set_health_check_config(HealthCheckConfig {
                interval_secs: 3600,
                timeout_secs: 5,
                enabled: true,
            })
            .await;
        manager
            .set_reconnect_policy(ReconnectPolicy {
                enabled: true,
                max_retries: 3,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                backoff_factor: 1.0,
            })
            .await;

        let health_started = client.health_started.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), health_started)
            .await
            .expect("health monitor did not inspect the client");
        client.release_health.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !manager.active_clients.read().await.contains_key(&bundle_id) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("OAuth-blocked health reconnect did not retire the client");
        let cap_bundle = tokio::time::timeout(Duration::from_secs(2), cap_rx.recv())
            .await
            .expect("OAuth-blocked retire capability signal not emitted")
            .expect("capability channel closed");
        assert_eq!(
            cap_bundle, bundle_id,
            "OAuth-required retire that withdrew routes must signal capability change"
        );
        manager.stop_health_monitor().await;

        let runtime = manager.get_server_runtime_statuses().await;
        assert_eq!(runtime[0].activation, MCPServerActivationState::Started);
        assert_eq!(
            runtime[0].connection,
            MCPServerConnectionState::AuthorizationRequired
        );
        assert!(manager
            .tool_routes
            .read()
            .await
            .values()
            .all(|route| route.bundle_id != bundle_id));
        assert!(manager
            .disabled_tools
            .read()
            .await
            .iter()
            .all(|tool| !tool.starts_with("health-oauth__")));
        assert!(!manager.retry_counts.read().await.contains_key(&bundle_id));
        assert_eq!(client.connect_calls.load(Ordering::SeqCst), 1);
        manager.close().await.unwrap();
    }

    #[tokio::test]
    async fn stop_all_clears_activation_without_a_connected_client() {
        let manager = MCPServerManager::new();
        let bundle_id = bid("activation-only");
        manager.servers_config.write().await.insert(
            bundle_id.clone(),
            stdio_cfg_with_bundle("activation-only", Some("activation-only")),
        );
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id, MCPServerConnectionState::AuthorizationRequired);

        manager.stop_all().await.unwrap();

        let runtime = manager.get_server_runtime_statuses().await;
        assert_eq!(runtime[0].activation, MCPServerActivationState::Stopped);
        assert_eq!(
            runtime[0].connection,
            MCPServerConnectionState::Disconnected
        );
    }

    #[tokio::test]
    async fn test_reconnect_policy() {
        let manager = MCPServerManager::new();

        // 验证默认策略 / Verify default policy
        let policy = manager.get_reconnect_policy().await;
        assert!(policy.enabled);
        assert_eq!(policy.max_retries, 5);
        assert_eq!(policy.initial_delay_ms, 1000);
        assert_eq!(policy.max_delay_ms, 30000);
        assert_eq!(policy.backoff_factor, 2.0);

        // 测试延迟计算 / Test delay calculation
        assert_eq!(policy.calculate_delay(0).as_millis(), 1000);
        assert_eq!(policy.calculate_delay(1).as_millis(), 2000);
        assert_eq!(policy.calculate_delay(2).as_millis(), 4000);
        assert_eq!(policy.calculate_delay(3).as_millis(), 8000);

        // 测试 should_retry / Test should_retry
        assert!(policy.should_retry(0));
        assert!(policy.should_retry(4));
        assert!(!policy.should_retry(5)); // max is 5

        // 测试无限重试 / Test infinite retry
        let infinite_policy = ReconnectPolicy {
            enabled: true,
            max_retries: 0,
            ..Default::default()
        };
        assert!(infinite_policy.should_retry(100));
    }

    #[tokio::test]
    async fn test_retry_counts() {
        let manager = MCPServerManager::new();

        // 初始应该为空 / Should be empty initially
        let counts = manager.get_retry_counts().await;
        assert!(counts.is_empty());

        // 通过内部操作添加重试计数 / Add retry counts through internal operation
        {
            manager.retry_counts.write().await.insert(bid("server1"), 3);
            manager.retry_counts.write().await.insert(bid("server2"), 5);
        }

        let counts = manager.get_retry_counts().await;
        assert_eq!(counts.get(&bid("server1")), Some(&3));
        assert_eq!(counts.get(&bid("server2")), Some(&5));

        // 重置单个服务器 / Reset single server
        manager.reset_retry_count(&bid("server1")).await;
        let counts = manager.get_retry_counts().await;
        assert!(!counts.contains_key(&bid("server1")));
        assert_eq!(counts.get(&bid("server2")), Some(&5));

        // 重置所有 / Reset all
        manager.reset_all_retry_counts().await;
        let counts = manager.get_retry_counts().await;
        assert!(counts.is_empty());
    }

    #[tokio::test]
    async fn test_manager_with_custom_config() {
        let health_config = HealthCheckConfig {
            interval_secs: 15,
            timeout_secs: 3,
            enabled: true,
        };
        let reconnect_policy = ReconnectPolicy {
            enabled: true,
            max_retries: 10,
            initial_delay_ms: 500,
            max_delay_ms: 60000,
            backoff_factor: 1.5,
        };

        let manager =
            MCPServerManager::with_config(health_config.clone(), reconnect_policy.clone());

        let got_health = manager.get_health_check_config().await;
        assert_eq!(got_health.interval_secs, 15);
        assert_eq!(got_health.timeout_secs, 3);

        let got_reconnect = manager.get_reconnect_policy().await;
        assert_eq!(got_reconnect.max_retries, 10);
        assert_eq!(got_reconnect.initial_delay_ms, 500);
    }

    #[tokio::test]
    async fn test_merged_tool_meta() {
        let manager = MCPServerManager::new();

        // Case 1: specific only
        let config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            bundle_id: None,
            name: "s".to_string(),
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::from([(
                "tool_a".to_string(),
                ToolMeta {
                    auto_apply: Some(true),
                    alias: None,
                    tags: Some(vec!["tag1".to_string()]),
                    ret_object_mapper: None,
                },
            )]),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });
        let meta = manager.merged_tool_meta(&config, "tool_a").unwrap();
        assert_eq!(meta.auto_apply, Some(true));
        assert_eq!(meta.tags, Some(vec!["tag1".to_string()]));

        // Case 2: default only
        let config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            bundle_id: None,
            name: "s".to_string(),
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::new(),
            default_tool_meta: Some(ToolMeta {
                auto_apply: Some(false),
                alias: Some("ignored_default_alias".to_string()),
                tags: Some(vec!["default_tag".to_string()]),
                ret_object_mapper: None,
            }),
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });
        let meta = manager.merged_tool_meta(&config, "any_tool").unwrap();
        assert_eq!(meta.auto_apply, Some(false));
        assert_eq!(meta.tags, Some(vec!["default_tag".to_string()]));
        // #134：default 位的 alias 绝不回落到任何工具（其余字段照常作默认值）。
        assert_eq!(meta.alias, None);

        // Case 3: specific + default merge (specific wins)
        let config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            bundle_id: None,
            name: "s".to_string(),
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::from([(
                "tool_a".to_string(),
                ToolMeta {
                    auto_apply: Some(true),
                    alias: None,
                    tags: None,
                    ret_object_mapper: None,
                },
            )]),
            default_tool_meta: Some(ToolMeta {
                auto_apply: Some(false),
                alias: Some("default_alias".to_string()),
                tags: Some(vec!["default_tag".to_string()]),
                ret_object_mapper: None,
            }),
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });
        let meta = manager.merged_tool_meta(&config, "tool_a").unwrap();
        assert_eq!(meta.auto_apply, Some(true)); // specific wins
                                                 // #134：alias 天生 per-tool，绝不从 default 继承——specific 无 alias ⇒ 结果为 None（旧行为曾误取 default_alias）。
        assert_eq!(meta.alias, None);
        assert_eq!(meta.tags, Some(vec!["default_tag".to_string()])); // 其余字段仍从 default 回落

        // Case 4: no config
        let config = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            bundle_id: None,
            name: "s".to_string(),
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        });
        assert!(manager.merged_tool_meta(&config, "tool_a").is_none());
    }

    #[tokio::test]
    async fn test_list_all_windows_empty_manager() {
        let manager = MCPServerManager::new();
        let windows = manager.list_all_windows(None).await;
        assert!(windows.is_empty());
    }

    #[tokio::test]
    async fn test_get_window_detail_server_not_connected() {
        use super::make_resource;
        let manager = MCPServerManager::new();
        let resource = make_resource(
            "window://test/status",
            "Test",
            None,
            Some("text/plain".into()),
        );
        let result = manager
            .get_window_detail(&bid("unknown_server"), resource)
            .await;
        assert!(result.is_err());
        match result {
            Err(ComputerError::InvalidState(msg)) => {
                assert!(msg.contains("not connected"));
            }
            other => panic!("Expected InvalidState, got {:?}", other),
        }
    }

    // ---- #74 INT-04：list_skill_resources + SkillResourceManager 接缝 ----
    // Mock / helpers 提升至 `super::test_support`（`pub(crate)`），供 computer.rs 集成测试复用。
    use super::test_support::{inject, skill_resource, MockSkillClient};

    #[tokio::test]
    async fn test_list_skill_resources_filters_and_exhausts_pages() {
        let manager = MCPServerManager::new();
        let pages = vec![
            vec![
                skill_resource("skill://srv/a", Some("mounted")),
                make_resource("window://w", "w", None, None),
            ],
            vec![skill_resource("skill://srv/b", Some("mounted"))],
        ];
        inject(
            &manager,
            &bid("srv"),
            MockSkillClient {
                pages,
                fail: false,
                cap_fail: false,
                read_text: "x".into(),
            },
        )
        .await;

        let got = manager.list_skill_resources(None).await;
        let uris: Vec<&str> = got.iter().map(|(_, r)| r.uri.as_str()).collect();
        // window:// 被过滤；两页都被消费 / window:// filtered out; both pages consumed.
        assert_eq!(uris, vec!["skill://srv/a", "skill://srv/b"]);
        assert!(got.iter().all(|(s, _)| s.as_str() == "srv"));
    }

    #[tokio::test]
    async fn test_skill_resource_manager_trait_meta_and_read_bytes() {
        let manager = MCPServerManager::new();
        inject(
            &manager,
            &bid("srv"),
            MockSkillClient {
                pages: vec![vec![skill_resource("skill://srv/a", Some("mounted"))]],
                fail: false,
                cap_fail: false,
                read_text: "hello-bytes".into(),
            },
        )
        .await;

        // 经 SkillResourceManager trait：Resource → McpResource（提取 `_meta`）。
        let pairs = SkillResourceManager::list_skill_resources(&manager, None)
            .await
            .unwrap();
        assert_eq!(pairs.len(), 1);
        let (sname, mcp_res) = &pairs[0];
        assert_eq!(sname, "srv");
        assert_eq!(mcp_res.uri, "skill://srv/a");
        assert_eq!(
            mcp_res.meta.get("source").and_then(|v| v.as_str()),
            Some("mounted")
        );

        // read_resource → 字节（文本 content 拼接为 UTF-8 字节）。
        let bytes = SkillResourceManager::read_resource(&manager, "srv", "skill://srv/a")
            .await
            .unwrap();
        assert_eq!(bytes, b"hello-bytes");
    }

    #[tokio::test]
    async fn test_list_skill_resources_per_server_isolation_and_filter() {
        let manager = MCPServerManager::new();
        inject(
            &manager,
            &bid("bad"),
            MockSkillClient {
                pages: vec![],
                fail: true,
                cap_fail: false,
                read_text: String::new(),
            },
        )
        .await;
        inject(
            &manager,
            &bid("good"),
            MockSkillClient {
                pages: vec![vec![skill_resource("skill://good/a", Some("mounted"))]],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            },
        )
        .await;

        // 出错 server 跳过，good 的结果仍在 / erroring server skipped, good's result remains.
        let got = manager.list_skill_resources(None).await;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.as_str(), "good");
        assert_eq!(got[0].1.uri, "skill://good/a");

        // server_name 过滤：只枚举指定 server / server_name filter narrows enumeration.
        let only_good = manager.list_skill_resources(Some("good")).await;
        assert_eq!(only_good.len(), 1);
        let none = manager.list_skill_resources(Some("missing")).await;
        assert!(none.is_empty());
    }

    // ---- #68：list_resources（get_resources 路由 + 4014/4015 映射）----

    #[tokio::test]
    async fn test_list_resources_unknown_server_4014() {
        let manager = MCPServerManager::new();
        let err = manager.list_resources("nope", None).await.unwrap_err();
        assert_eq!(err.error_code(), 4014);
        assert!(matches!(err, ComputerError::McpServerNotFound(s) if s == "nope"));
    }

    #[tokio::test]
    async fn test_list_resources_capability_not_supported_4015() {
        let manager = MCPServerManager::new();
        inject(
            &manager,
            &bid("srv"),
            MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: true,
                read_text: String::new(),
            },
        )
        .await;
        let err = manager.list_resources("srv", None).await.unwrap_err();
        assert_eq!(err.error_code(), 4015);
        assert!(matches!(
            err,
            ComputerError::McpCapabilityNotSupported { bundle_id, capability }
            if bundle_id == "srv" && capability == "resources"
        ));
    }

    #[tokio::test]
    async fn test_list_resources_single_page_passthrough_cursor() {
        let manager = MCPServerManager::new();
        inject(
            &manager,
            &bid("srv"),
            MockSkillClient {
                pages: vec![
                    vec![make_resource("res://a", "a", None, None)],
                    vec![make_resource("res://b", "b", None, None)],
                ],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            },
        )
        .await;

        // 首页（cursor=None）：返回第 1 页 + next cursor（透传，不聚合第 2 页）。
        let (page1, next1) = manager.list_resources("srv", None).await.unwrap();
        assert_eq!(page1.len(), 1);
        assert_eq!(page1[0].uri, "res://a");
        assert_eq!(next1.as_deref(), Some("1"));

        // 第 2 页（透传 cursor）：返回第 2 页 + 末页（next=None）。
        let (page2, next2) = manager.list_resources("srv", next1).await.unwrap();
        assert_eq!(page2[0].uri, "res://b");
        assert!(next2.is_none());
    }

    // ── INT-02 #70：call_tool_cancellable 三态（completed / cancelled / timeout）─────────
    // CancelMockClient / CancelBehavior / inject_callable 已上移至 test_support（pub(crate)），
    // 供 manager（本节）与 computer（execute_tool_cancellable 端到端）测试共享。
    use super::test_support::{inject_callable, CancelBehavior};

    async fn manager_with_cancel_mock(behavior: CancelBehavior) -> MCPServerManager {
        let manager = MCPServerManager::new();
        inject_callable(&manager, "srv", "t", behavior).await;
        manager
    }

    #[tokio::test]
    async fn test_call_tool_cancellable_completed() {
        // 正常完成 → Completed(result)，无取消/超时（令牌未 fire）。
        let manager = manager_with_cancel_mock(CancelBehavior::CompleteOk).await;
        let outcome = manager
            .call_tool_cancellable(
                "srv",
                "t",
                serde_json::json!({}),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        match outcome {
            CancellableCallOutcome::Completed(r) => assert_ne!(r.is_error, Some(true)),
            CancellableCallOutcome::Cancelled => panic!("未 fire 令牌不应取消"),
        }
    }

    #[tokio::test]
    async fn test_call_tool_cancellable_cancelled() {
        // 在途阻塞 + 令牌已 fire → 就地中断回 Cancelled（biased select 先轮询阻塞的 call_tool=pending，
        // 再命中已就绪的取消分支）。
        let manager = manager_with_cancel_mock(CancelBehavior::BlockForever).await;
        let token = CancellationToken::new();
        token.cancel();
        let outcome = manager
            .call_tool_cancellable("srv", "t", serde_json::json!({}), None, token)
            .await
            .unwrap();
        assert!(
            matches!(outcome, CancellableCallOutcome::Cancelled),
            "在途阻塞 + 取消令牌应回 Cancelled"
        );
    }

    #[tokio::test]
    async fn test_call_tool_cancellable_timeout() {
        // 睡眠 10s + 50ms timeout → manager 级超时 → Err(TimeoutError)（Computer 据此写 meta.a2c_timeout）。
        let manager =
            manager_with_cancel_mock(CancelBehavior::Sleep(Duration::from_secs(10))).await;
        let err = manager
            .call_tool_cancellable(
                "srv",
                "t",
                serde_json::json!({}),
                Some(Duration::from_millis(50)),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ComputerError::TimeoutError(_)),
            "超时应回 TimeoutError，实得: {err:?}"
        );
    }

    // ── forbidden_tools / alias 暴露面回归（对标 Python python-sdk #106/#107）─────────────────
    use super::test_support::{inject_counting_tools, inject_tools, ErrToolsClient};

    /// 最小 Stdio 工具：仅 name + 空 object inputSchema（参照 `socketio_client::tests::make_tool`）。
    fn tool_named(name: &str) -> Tool {
        let input_schema: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({"type": "object"})).unwrap();
        Tool::new(name.to_string(), "t", StdArc::new(input_schema))
    }

    fn tool_with_property(name: &str, property: &str) -> Tool {
        let input_schema: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(serde_json::json!({
                "type": "object",
                "properties": { (property): { "type": "string" } },
                "required": [property]
            }))
            .unwrap();
        Tool::new(name.to_string(), "t", StdArc::new(input_schema))
    }

    /// Stdio ServerConfig 构造器（forbidden_tools / tool_meta 可定制），server_parameters 占位。
    fn stdio_cfg(
        name: &str,
        forbidden: Vec<String>,
        tool_meta: HashMap<String, ToolMeta>,
    ) -> MCPServerConfig {
        let mut c = StdioServerConfig::new(
            name,
            StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        );
        c.forbidden_tools = forbidden;
        c.tool_meta = tool_meta;
        MCPServerConfig::Stdio(c)
    }

    /// exposed_tool_name 便捷构造（`{bundle_id}__{tool}`）；测试中 server 名简单即等于其 bundle_id。
    fn exposed(bundle: &str, tool: &str) -> String {
        format!("{bundle}__{tool}")
    }

    /// 注入 (client, config) 并重建路由；键统一用 `resolve_bundle_id(&cfg)`（= 简单名本身），与生产语义一致。
    /// `refresh_tool_routes` 同时读 active_clients + servers_config（均按 bundle_id 键）。
    async fn setup_and_refresh(
        manager: &MCPServerManager,
        servers: Vec<(&str, Vec<Tool>, MCPServerConfig)>,
    ) -> Result<(), ComputerError> {
        for (_name, tools, cfg) in servers {
            let bid = super::bundle_id::resolve_bundle_id(&cfg);
            inject_tools(manager, &bid, tools).await;
            manager.servers_config.write().await.insert(bid, cfg);
        }
        manager.refresh_tool_routes().await
    }

    #[tokio::test]
    async fn tool_observation_cache_scales_linearly_and_force_still_reads_all() {
        for count in [6, 20] {
            let manager = MCPServerManager::new();
            let mut counters = Vec::new();
            for index in 0..count {
                let name = format!("server{index}");
                counters
                    .push(inject_counting_tools(&manager, &name, vec![tool_named("tool")]).await);
                manager
                    .servers_config
                    .write()
                    .await
                    .insert(bid(&name), stdio_cfg(&name, vec![], HashMap::new()));
                manager.refresh_structural_tool_routes().await.unwrap();
            }
            assert_eq!(
                counters
                    .iter()
                    .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
                    .sum::<usize>(),
                count
            );
            assert_eq!(manager.tool_routes.read().await.len(), count);
            manager.refresh_tool_routes().await.unwrap();
            assert!(counters
                .iter()
                .all(|c| c.load(std::sync::atomic::Ordering::SeqCst) == 2));
            manager.active_clients.write().await.clear();
            manager.refresh_structural_tool_routes().await.unwrap();
            assert!(manager.tool_list_cache.lock().await.is_empty());
        }
    }

    #[tokio::test]
    async fn tool_observation_cache_reprojects_config_and_rejects_session_and_client_changes() {
        let manager = MCPServerManager::new();
        let calls = inject_counting_tools(&manager, "srv", vec![tool_named("tool")]).await;
        manager
            .servers_config
            .write()
            .await
            .insert(bid("srv"), stdio_cfg("srv", vec![], HashMap::new()));
        manager.refresh_structural_tool_routes().await.unwrap();
        manager.servers_config.write().await.insert(
            bid("srv"),
            stdio_cfg("srv", vec![], meta_with_alias("tool", "alias")),
        );
        manager.refresh_structural_tool_routes().await.unwrap();
        assert!(manager.tool_routes.read().await.contains_key("srv__alias"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        bump_active_client_generation(
            &mut manager.tool_session_epochs.lock().unwrap(),
            &bid("srv"),
        );
        manager.refresh_structural_tool_routes().await.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        bump_active_client_generation(
            &mut *manager.active_client_generations.write().await,
            &bid("srv"),
        );
        manager.refresh_structural_tool_routes().await.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
        let replacement = inject_counting_tools(&manager, "srv", vec![tool_named("new")]).await;
        manager.refresh_structural_tool_routes().await.unwrap();
        assert_eq!(replacement.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(manager.tool_routes.read().await.contains_key("srv__new"));
        assert!(!manager.tool_routes.read().await.contains_key("srv__alias"));
    }

    #[tokio::test]
    async fn tool_observation_cache_never_masks_a_dead_session() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let manager = MCPServerManager::new();
        let calls = StdArc::new(AtomicUsize::new(0));
        let client = StdArc::new(super::test_support::CountingToolsClient {
            tools: vec![tool_named("tool")],
            calls: calls.clone(),
            connected: AtomicBool::new(true),
        });
        manager
            .active_clients
            .write()
            .await
            .insert(bid("srv"), client.clone());
        manager
            .servers_config
            .write()
            .await
            .insert(bid("srv"), stdio_cfg("srv", vec![], HashMap::new()));
        manager.refresh_structural_tool_routes().await.unwrap();
        client.connected.store(false, Ordering::SeqCst);
        assert!(manager.refresh_structural_tool_routes().await.is_err());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "unavailable sessions must attempt a real read, never reuse old data"
        );
        assert!(manager.tool_list_cache.lock().await.is_empty());
        assert!(manager.list_available_tools().await.is_empty());
        client.connected.store(true, Ordering::SeqCst);
        manager.refresh_structural_tool_routes().await.unwrap();
        assert_eq!(manager.tool_routes.read().await.len(), 1);
    }

    #[tokio::test]
    async fn tool_observation_failed_bundle_does_not_capture_prefix_neighbor() {
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![
                (
                    "a",
                    vec![tool_named("stable")],
                    stdio_cfg("a", vec![], HashMap::new()),
                ),
                (
                    "a_",
                    vec![tool_named("old")],
                    stdio_cfg_with_bundle("a_", Some("a_")),
                ),
            ],
        )
        .await
        .unwrap();
        manager
            .active_clients
            .write()
            .await
            .insert(bid("a"), StdArc::new(ErrToolsClient));
        inject_tools(&manager, &bid("a_"), vec![tool_named("new")]).await;
        assert!(
            manager
                .refresh_tool_mapping_with_outcome()
                .await
                .unwrap()
                .projection_changed
        );
        assert!(!manager.tool_projection.read().await.contains_key("a___old"));
        assert!(manager.tool_projection.read().await.contains_key("a___new"));
        withdraw_bundle_tool_routes(
            &manager.tool_routes,
            &manager.disabled_tools,
            &manager.tool_projection,
            &manager.tool_owners,
            &bid("a"),
        )
        .await;
        assert!(manager.tool_projection.read().await.contains_key("a___new"));
    }

    #[tokio::test]
    async fn tool_observation_failure_carries_one_bundle_while_other_bundles_progress() {
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![
                (
                    "a",
                    vec![tool_named("old")],
                    stdio_cfg("a", vec![], HashMap::new()),
                ),
                (
                    "b",
                    vec![tool_named("stable")],
                    stdio_cfg("b", vec![], HashMap::new()),
                ),
            ],
        )
        .await
        .unwrap();
        manager
            .active_clients
            .write()
            .await
            .insert(bid("b"), StdArc::new(ErrToolsClient));
        inject_tools(&manager, &bid("a"), vec![tool_named("new")]).await;
        assert!(
            manager
                .refresh_tool_mapping_with_outcome()
                .await
                .unwrap()
                .projection_changed
        );
        assert!(manager.tool_routes.read().await.contains_key("b__stable"));
        assert!(manager.tool_routes.read().await.contains_key("a__new"));
        assert!(!manager.tool_list_cache.lock().await.contains_key(&bid("b")));
        inject_tools(&manager, &bid("b"), vec![tool_named("stable")]).await;
        assert!(
            !manager
                .refresh_tool_mapping_with_outcome()
                .await
                .unwrap()
                .projection_changed
        );
    }

    #[tokio::test]
    async fn refresh_outcome_compares_complete_agent_facing_projection() {
        let manager = MCPServerManager::new();
        let bundle_id = bid("srv");
        manager
            .servers_config
            .write()
            .await
            .insert(bundle_id.clone(), stdio_cfg("srv", vec![], HashMap::new()));

        inject_tools(
            &manager,
            &bundle_id,
            vec![tool_with_property("dynamic", "x")],
        )
        .await;
        assert!(
            manager
                .refresh_tool_mapping_with_outcome()
                .await
                .expect("initial refresh")
                .projection_changed,
            "empty → one tool must be a projection change"
        );
        assert!(
            !manager
                .refresh_tool_mapping_with_outcome()
                .await
                .expect("duplicate refresh")
                .projection_changed,
            "an identical tools/list result must not report a change"
        );

        inject_tools(
            &manager,
            &bundle_id,
            vec![tool_with_property("dynamic", "y")],
        )
        .await;
        assert!(
            manager
                .refresh_tool_mapping_with_outcome()
                .await
                .expect("schema refresh")
                .projection_changed,
            "schema-only change with the same route and count must be detected"
        );
        assert!(
            !manager
                .refresh_tool_mapping_with_outcome()
                .await
                .expect("duplicate schema refresh")
                .projection_changed,
            "repeating the same changed schema must settle to unchanged"
        );

        inject_tools(&manager, &bundle_id, vec![]).await;
        assert!(
            manager
                .refresh_tool_mapping_with_outcome()
                .await
                .expect("removal refresh")
                .projection_changed,
            "tool removal must be a projection change"
        );
        assert!(
            !manager
                .refresh_tool_mapping_with_outcome()
                .await
                .expect("duplicate empty refresh")
                .projection_changed,
            "an unchanged empty projection must not report a change"
        );
    }

    #[tokio::test]
    async fn refresh_error_preserves_last_committed_projection() {
        let manager = MCPServerManager::new();
        let bundle_id = bid("srv");
        manager
            .servers_config
            .write()
            .await
            .insert(bundle_id.clone(), stdio_cfg("srv", vec![], HashMap::new()));
        inject_tools(&manager, &bundle_id, vec![tool_named("stable")]).await;
        manager
            .refresh_tool_mapping_with_outcome()
            .await
            .expect("initial refresh");

        let routes_before = manager.tool_routes.read().await.clone();
        let disabled_before = manager.disabled_tools.read().await.clone();
        let projection_before = manager.tool_projection.read().await.clone();

        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id, StdArc::new(ErrToolsClient));
        let error = manager
            .refresh_tool_mapping_with_outcome()
            .await
            .expect_err("tools/list failure must abort the refresh transaction");

        assert!(matches!(error, ComputerError::ConnectionError(_)));
        assert_eq!(*manager.tool_routes.read().await, routes_before);
        assert_eq!(*manager.disabled_tools.read().await, disabled_before);
        assert_eq!(*manager.tool_projection.read().await, projection_before);
    }

    fn meta_with_alias(original: &str, alias: &str) -> HashMap<String, ToolMeta> {
        let mut tm = HashMap::new();
        tm.insert(
            original.to_string(),
            ToolMeta {
                alias: Some(alias.to_string()),
                ..ToolMeta::new()
            },
        );
        tm
    }

    /// alias 反映到对外暴露的 Tool.name，但**仍带 `{bundle_id}__` 前缀**（协议 0.3.0：alias 只替换工具名部分）。
    /// 原始名、裸 alias 均不出现。
    #[tokio::test]
    async fn test_available_tools_exposes_alias_as_name() {
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "srv",
                vec![tool_named("tool5")],
                stdio_cfg("srv", vec![], meta_with_alias("tool5", "aliased_tool")),
            )],
        )
        .await
        .expect("refresh ok");

        let names: Vec<String> = manager
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            names.contains(&exposed("srv", "aliased_tool")),
            "暴露名应为 {{bundle_id}}__alias: {names:?}"
        );
        assert!(
            !names.contains(&exposed("srv", "tool5"))
                && !names.contains(&"aliased_tool".to_string()),
            "原始名与裸 alias 均不应出现: {names:?}"
        );
    }

    /// #91：一次 `list_available_tools` 对同一 server 只应发**一次** `tools/list`（此前每 mapped tool
    /// 各发一次 → N 工具 = N 次冗余往返 + N 行重复 `Found N tools` 日志）。对齐 Python `available_tools`
    /// 的 `servers_cached_tools` per-server 缓存。
    #[tokio::test]
    async fn list_available_tools_calls_list_tools_once_per_server() {
        let manager = MCPServerManager::new();
        // srv 暴露 3 个工具 → tool_mapping 三条都指向 srv。
        let calls = inject_counting_tools(
            &manager,
            "srv",
            vec![tool_named("a"), tool_named("b"), tool_named("c")],
        )
        .await;
        manager
            .servers_config
            .write()
            .await
            .insert(bid("srv"), stdio_cfg("srv", vec![], HashMap::new()));
        manager.refresh_tool_mapping().await.expect("refresh ok");

        // 归零，隔离 refresh_tool_mapping 自身那次 list_tools —— 仅测 list_available_tools。
        calls.store(0, std::sync::atomic::Ordering::SeqCst);
        let out = manager.list_available_tools().await;

        assert_eq!(out.len(), 3, "3 个工具都应暴露");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "list_available_tools 应每 server 仅调用 list_tools 一次（#91）"
        );
    }

    /// #136 D1（**防假绿**·Epic #129 关键坑）：`list_available_tools_with_bundle_id` 每项携带的
    /// bundle_id 是**解析后** bundle_id（= `servers_config`/`active_clients` 键 = `route.bundle_id`），
    /// **非**从 display 名派生。用**显式 bundle_id ≠ `normalize_name(display 名)`** 令任何名派生实现显红。
    ///
    /// 缺省路径下 `bundle_id == normalize_name(name)` 会盖住裂缝（四轮扫漏之源），故此处显式令二者分叉。
    #[tokio::test]
    async fn list_available_tools_carries_resolved_bundle_id_not_name_derived() {
        let manager = MCPServerManager::new();
        // 展示名 "Display Name"（normalize → "display_name"）≠ 显式 bundle_id "id_x"，令名派生实现暴露。
        inject_counting_tools(&manager, "id_x", vec![tool_named("real_tool")]).await;
        manager.servers_config.write().await.insert(
            bid("id_x"),
            stdio_cfg_with_bundle("Display Name", Some("id_x")),
        );
        manager.refresh_tool_mapping().await.expect("refresh ok");

        let out = manager.list_available_tools_with_bundle_id().await;
        assert_eq!(out.len(), 1, "应暴露一个工具");
        let (bundle_id, tool) = &out[0];
        assert_eq!(
            bundle_id.as_str(),
            "id_x",
            "bundle_id 应为解析后值（servers_config 键 / route.bundle_id），\
             非从 display 名 'Display Name' 派生的 'display_name'"
        );
        assert_eq!(
            tool.name.as_ref(),
            exposed("id_x", "real_tool"),
            "exposed 名 = {{bundle_id}}__{{tool}}"
        );
    }

    /// #136 F2：`get_server_configs`（`get_config.servers` 数据源）读**运行期活跃集**——经**运行期
    /// 公开入口** `add_or_update_server` 注入一个 server 后即以其 bundle_id 为 key 反映（非空、非构造期
    /// 死快照，对齐 python#149 的修复方向）。走公开入口而非直写 `servers_config`，同时守护「运行期变更
    /// 入口 ↔ get_config 所读 map」之间的接线（`auto_connect` 默认关，不触发真实连接）。
    #[tokio::test]
    async fn get_server_configs_reflects_runtime_active_set() {
        let manager = MCPServerManager::new();
        // 构造后初始为空（无死快照残留）。
        assert!(
            manager
                .get_server_configs()
                .await
                .as_object()
                .expect("object")
                .is_empty(),
            "初始应为空"
        );

        // 经运行期公开入口注入 → 立即以 bundle_id 键反映。
        manager
            .add_or_update_server(stdio_cfg_with_bundle("Display Name", Some("id_x")))
            .await
            .expect("add_or_update_server ok");
        let cfg = manager.get_server_configs().await;
        let obj = cfg.as_object().expect("object");
        assert!(
            obj.contains_key("id_x"),
            "运行期新增 server 应即以 bundle_id 为 key 出现（活跃集，非死快照）: {obj:?}"
        );
        assert_eq!(
            obj["id_x"]["name"],
            serde_json::json!("Display Name"),
            "value 带 display 名（key = bundle_id 非 name）"
        );
    }

    /// #91：缓存**按 server 键隔离** —— 多 server 各自仅一次 `list_tools`、工具不串（防「全局单缓存」退化，
    /// 该退化在单 server 用例下无法暴露）。
    #[tokio::test]
    async fn list_available_tools_caches_per_server_not_globally() {
        let manager = MCPServerManager::new();
        let calls_a =
            inject_counting_tools(&manager, "srvA", vec![tool_named("a1"), tool_named("a2")]).await;
        let calls_b =
            inject_counting_tools(&manager, "srvB", vec![tool_named("b1"), tool_named("b2")]).await;
        {
            let mut cfgs = manager.servers_config.write().await;
            cfgs.insert(bid("srvA"), stdio_cfg("srvA", vec![], HashMap::new()));
            cfgs.insert(bid("srvB"), stdio_cfg("srvB", vec![], HashMap::new()));
        }
        manager.refresh_tool_mapping().await.expect("refresh ok");

        calls_a.store(0, std::sync::atomic::Ordering::SeqCst);
        calls_b.store(0, std::sync::atomic::Ordering::SeqCst);
        let out = manager.list_available_tools().await;
        let names: Vec<String> = out.iter().map(|t| t.name.to_string()).collect();

        assert_eq!(
            calls_a.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "srvA 仅一次"
        );
        assert_eq!(
            calls_b.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "srvB 仅一次"
        );
        assert_eq!(out.len(), 4, "两 server 4 个工具全暴露");
        for (bundle, tool) in [
            ("srvA", "a1"),
            ("srvA", "a2"),
            ("srvB", "b1"),
            ("srvB", "b2"),
        ] {
            assert!(
                names.contains(&exposed(bundle, tool)),
                "{bundle}__{tool} 应暴露且不串: {names:?}"
            );
        }
    }

    /// #91：`list_tools` 持续报错的 server 被**跳过**（不暴露其工具、不 panic），保留原吞错语义。
    #[tokio::test]
    async fn list_available_tools_skips_server_when_list_tools_errs() {
        let manager = MCPServerManager::new();
        // 直接注入常错 client + 手填一条路由（模拟此前已路由，但此刻 list_tools 失败），精确命中 Err 分支。
        manager
            .active_clients
            .write()
            .await
            .insert(bid("srv"), StdArc::new(ErrToolsClient));
        manager
            .servers_config
            .write()
            .await
            .insert(bid("srv"), stdio_cfg("srv", vec![], HashMap::new()));
        manager.tool_routes.write().await.insert(
            exposed("srv", "t"),
            ExposedToolRoute {
                bundle_id: bid("srv"),
                server_name: "srv".to_string(),
                original_tool_name: "t".to_string(),
                alias: None,
            },
        );

        let out = manager.list_available_tools().await;
        assert!(out.is_empty(), "list_tools 失败的 server 不应暴露工具");
    }

    // ==================== #200：ToolMeta Server 声明 tags 三层合并（protocol#51 / PR#57 / Disc#56）====================
    //
    // wire 契约见 a2c-smcp-protocol develop `data-structures.md §ToolMeta 三层合并规则`（PR#57 bc97eb8）；
    // 对拍 python-sdk#199 / PR#202 的向量（`tests/unit_tests/computer/mcp_clients/test_manager.py` #199 段）。
    // 结果**全部经真实工具流**（MockToolsClient 注入 `Tool.meta` → refresh → list_available_tools 装配点），
    // 非直接调用三函数——防「测函数 ≠ 测接线」假绿（#142 教训）。

    /// fixture 形态同 conformance §2.6 / python `_DECLARED_TOOL_META`：声明含白名单外字段（auto_apply）
    /// 与原生 `_meta` key（custom_key）——「含白名单外字段」**不**是畸形判据，字段级过滤后不进入终值。
    fn declared_tool_meta_fixture() -> serde_json::Value {
        serde_json::json!({"custom_key": "v", "a2c_tool_meta": {"tags": ["read"], "auto_apply": true}})
    }

    /// 构造携带 `Tool._meta` 的 mock 工具（顶层 meta 对象，非 wire 字符串形态）。
    fn tool_with_meta(name: &str, meta: serde_json::Value) -> Tool {
        let mut t = tool_named(name);
        t.meta = Some(rmcp::model::Meta(
            serde_json::from_value(meta).expect("meta fixture 必须是对象"),
        ));
        t
    }

    /// canonical 终值断言（V9 锚点）：`a2c_tool_meta` 解析后含 ToolMeta **全字段**（未设置=null），与 python
    /// `model_dump(mode="json")` 同形；key 序非判定面。字段缺失即判定失败——skip_if 丢 null 实现会由此转红。
    fn assert_canonical(tool: &Tool, expected: serde_json::Value) {
        let meta = tool.meta.as_ref().expect("tool.meta 应存在");
        let v = meta.0.get(A2C_TOOL_META).expect("a2c_tool_meta key 应存在");
        assert_eq!(v, &expected, "canonical 终值应为全字段（未设置=null）");
    }

    #[tokio::test]
    async fn toolmeta_declared_tags_no_config_tags_only_canonical() {
        // V1：无任何配置 + 合法声明 → tags-only canonical 覆写；白名单外 auto_apply 字段级过滤不进入终值；
        // 原生 `_meta` key（custom_key）原样保留。
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "decl",
                vec![tool_with_meta("safe_read", declared_tool_meta_fixture())],
                stdio_cfg("decl", vec![], HashMap::new()),
            )],
        )
        .await
        .expect("refresh ok");

        let out = manager.list_available_tools_with_bundle_id().await;
        let tool = out
            .iter()
            .find(|(_, t)| t.name.as_ref() == exposed("decl", "safe_read"))
            .expect("工具应暴露");
        assert_eq!(
            tool.1.meta.as_ref().unwrap().0.get("custom_key"),
            Some(&serde_json::Value::String("v".into())),
            "原生 _meta key MUST 原样保留"
        );
        assert_canonical(
            &tool.1,
            serde_json::json!({
                "auto_apply": null, "alias": null, "tags": ["read"], "ret_object_mapper": null
            }),
        );
    }

    #[tokio::test]
    async fn toolmeta_declared_config_overrides_and_field_filter() {
        // V8：配置覆盖 → 三层合并 canonical；声明 auto_apply=true 整体消失（不字段级残留）。
        let mut tm = HashMap::new();
        tm.insert(
            "safe_read".to_string(),
            ToolMeta {
                tags: Some(vec!["specific".to_string()]),
                auto_apply: Some(false),
                ..Default::default()
            },
        );
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "decl",
                vec![tool_with_meta("safe_read", declared_tool_meta_fixture())],
                stdio_cfg("decl", vec![], tm),
            )],
        )
        .await
        .expect("refresh ok");

        let out = manager.list_available_tools_with_bundle_id().await;
        let tool = out
            .iter()
            .find(|(_, t)| t.name.as_ref() == exposed("decl", "safe_read"))
            .expect("工具应暴露");
        assert_canonical(
            &tool.1,
            serde_json::json!({
                "auto_apply": false, "alias": null, "tags": ["specific"], "ret_object_mapper": null
            }),
        );
    }

    #[tokio::test]
    async fn toolmeta_three_layer_default_per_tool_declared() {
        // conformance §2.6 V2/V3/V10（镜像 python `test_merged_tool_meta_three_layer`）：
        // - V2 generic：无 per-tool → default 覆盖声明（default > Server 声明）；
        // - V3 specific：per-tool 覆盖 default（tool_meta[tool] > default > Server 声明，恒三层齐备）；
        // - V10 nulled：per-tool `tags: null` 与缺失等价 → 继承 default（不回落声明——default 是更高层）。
        let mut tm = HashMap::new();
        tm.insert(
            "specific".to_string(),
            ToolMeta {
                tags: Some(vec!["specific".to_string()]),
                ..Default::default()
            },
        );
        tm.insert(
            "nulled".to_string(),
            ToolMeta {
                tags: None,
                ..Default::default()
            },
        );
        let mut cfg = stdio_cfg("decl", vec![], tm);
        if let MCPServerConfig::Stdio(c) = &mut cfg {
            c.default_tool_meta = Some(ToolMeta {
                tags: Some(vec!["default".to_string()]),
                ..Default::default()
            });
        }
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "decl",
                vec![
                    tool_with_meta("generic", declared_tool_meta_fixture()),
                    tool_with_meta("specific", declared_tool_meta_fixture()),
                    tool_with_meta("nulled", declared_tool_meta_fixture()),
                ],
                cfg,
            )],
        )
        .await
        .expect("refresh ok");

        let out = manager.list_available_tools_with_bundle_id().await;
        let tags_of = |name: &str| {
            out.iter()
                .find(|(_, t)| t.name.as_ref() == exposed("decl", name))
                .expect("工具应暴露")
                .1
                .meta
                .as_ref()
                .unwrap()
                .0[A2C_TOOL_META]["tags"]
                .clone()
        };

        assert_eq!(tags_of("generic"), serde_json::json!(["default"]), "V2");
        assert_eq!(tags_of("specific"), serde_json::json!(["specific"]), "V3");
        assert_eq!(tags_of("nulled"), serde_json::json!(["default"]), "V10");
    }

    #[tokio::test]
    async fn toolmeta_per_tool_over_default_and_empty_clears_declared() {
        // V3/V4：per-tool > default；per-tool `tags: []` 显式清除所有下层值（不回落 Server 声明）。
        let mut tm = HashMap::new();
        tm.insert(
            "cleared".to_string(),
            ToolMeta {
                tags: Some(vec![]),
                ..Default::default()
            },
        );
        let mut cfg = stdio_cfg("decl", vec![], tm);
        if let MCPServerConfig::Stdio(c) = &mut cfg {
            c.default_tool_meta = Some(ToolMeta {
                tags: Some(vec!["default".to_string()]),
                ..Default::default()
            });
        }
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "decl",
                vec![tool_with_meta("cleared", declared_tool_meta_fixture())],
                cfg,
            )],
        )
        .await
        .expect("refresh ok");

        let out = manager.list_available_tools_with_bundle_id().await;
        let tool = out
            .iter()
            .find(|(_, t)| t.name.as_ref() == exposed("decl", "cleared"))
            .expect("工具应暴露");
        assert_eq!(
            tool.1.meta.as_ref().unwrap().0[A2C_TOOL_META]["tags"],
            serde_json::json!([]),
            "[] 显式清除、不回落 default/声明"
        );
    }

    #[tokio::test]
    async fn toolmeta_config_null_tags_inherit_declared_auto_apply_from_config() {
        // V5/V10：配置 tags 缺失/null → 继承下一层（声明值）；auto_apply 仅来自配置。
        let mut tm = HashMap::new();
        tm.insert(
            "safe_read".to_string(),
            ToolMeta {
                tags: None,
                auto_apply: Some(true),
                ..Default::default()
            },
        );
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "decl",
                vec![tool_with_meta("safe_read", declared_tool_meta_fixture())],
                stdio_cfg("decl", vec![], tm),
            )],
        )
        .await
        .expect("refresh ok");

        let out = manager.list_available_tools_with_bundle_id().await;
        let tool = out
            .iter()
            .find(|(_, t)| t.name.as_ref() == exposed("decl", "safe_read"))
            .expect("工具应暴露");
        assert_canonical(
            &tool.1,
            serde_json::json!({
                "auto_apply": true, "alias": null, "tags": ["read"], "ret_object_mapper": null
            }),
        );
    }

    #[tokio::test]
    async fn toolmeta_declared_null_tags_canonical_all_null() {
        // 声明层 `tags: null`（合法，与缺失等价，继承下一层）→ 无配置时恒写 tags-only canonical（全字段 null）
        // ——声明 dict 连同白名单外字段（auto_apply）整体被 canonical 覆写、无残留。
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "decl",
                vec![tool_with_meta(
                    "safe_read",
                    serde_json::json!({"a2c_tool_meta": {"tags": null, "auto_apply": true}}),
                )],
                stdio_cfg("decl", vec![], HashMap::new()),
            )],
        )
        .await
        .expect("refresh ok");

        let out = manager.list_available_tools_with_bundle_id().await;
        let tool = out
            .iter()
            .find(|(_, t)| t.name.as_ref() == exposed("decl", "safe_read"))
            .expect("工具应暴露");
        assert_canonical(
            &tool.1,
            serde_json::json!({
                "auto_apply": null, "alias": null, "tags": null, "ret_object_mapper": null
            }),
        );
    }

    #[tokio::test]
    async fn toolmeta_malformed_declaration_discarded_no_config() {
        // V7a：畸形声明（tags 非 list[str] / 声明非对象 / tags 含非 str 元素）→ 丢弃 + 诊断；
        // tools/list 正常、工具可用——畸形不令工具消失；无配置终值 → `a2c_tool_meta` 键**删除**。
        let (_logs, subscriber) = capture_subscriber();
        let run = async {
            let manager = MCPServerManager::new();
            setup_and_refresh(
                &manager,
                vec![(
                    "malformed",
                    vec![
                        tool_with_meta(
                            "bad_tags",
                            serde_json::json!({"a2c_tool_meta": {"tags": "read"}}),
                        ),
                        tool_with_meta(
                            "bad_shape",
                            serde_json::json!({"a2c_tool_meta": "not-an-object"}),
                        ),
                        tool_with_meta(
                            "bad_elem",
                            serde_json::json!({"a2c_tool_meta": {"tags": ["read", 1]}}),
                        ),
                        tool_named("good_tool"),
                    ],
                    stdio_cfg("malformed", vec![], HashMap::new()),
                )],
            )
            .await
            .expect("refresh ok");

            let out = manager.list_available_tools_with_bundle_id().await;
            let names: std::collections::HashSet<String> =
                out.iter().map(|(_, t)| t.name.to_string()).collect();
            assert_eq!(
                names,
                [
                    "malformed__bad_tags",
                    "malformed__bad_shape",
                    "malformed__bad_elem",
                    "malformed__good_tool"
                ]
                .into_iter()
                .map(String::from)
                .collect(),
                "畸形声明 MUST NOT 令工具消失"
            );
            for (_, tool) in &out {
                assert!(
                    tool.meta
                        .as_ref()
                        .is_none_or(|m| !m.0.contains_key(A2C_TOOL_META)),
                    "无配置终值时畸形/无声明工具的 a2c_tool_meta 键 MUST 删除：{:?}",
                    tool.meta
                );
            }
        };
        run.with_subscriber(subscriber).await;
    }

    #[tokio::test]
    async fn toolmeta_malformed_declaration_null_and_config_canonical_kept() {
        // V7b + 显式 null 声明：有配置终值 → 配置 canonical（维持现状），声明值（含 auto_apply）不进入；
        // 显式 `a2c_tool_meta: null` 属「声明非对象」畸形判据（canonical-final：Server null 不得原样出线）。
        let (_logs, subscriber) = capture_subscriber();
        let run = async {
            let mut tm = HashMap::new();
            tm.insert(
                "bad_tags".to_string(),
                ToolMeta {
                    tags: Some(vec!["cfg".to_string()]),
                    ..Default::default()
                },
            );
            tm.insert(
                "null_with_config".to_string(),
                ToolMeta {
                    tags: Some(vec!["cfg".to_string()]),
                    ..Default::default()
                },
            );
            let manager = MCPServerManager::new();
            setup_and_refresh(
            &manager,
            vec![(
                "malformed",
                vec![
                    tool_with_meta(
                        "bad_tags",
                        serde_json::json!({"a2c_tool_meta": {"tags": "read", "auto_apply": true}}),
                    ),
                    tool_with_meta(
                        "null_with_config",
                        serde_json::json!({"a2c_tool_meta": null}),
                    ),
                ],
                stdio_cfg("malformed", vec![], tm),
            )],
        )
        .await
        .expect("refresh ok");

            let out = manager.list_available_tools_with_bundle_id().await;
            for exposed_name in ["malformed__bad_tags", "malformed__null_with_config"] {
                let tool = out
                    .iter()
                    .find(|(_, t)| t.name.as_ref() == exposed_name)
                    .expect("工具应暴露");
                assert_eq!(
                    tool.1.meta.as_ref().unwrap().0[A2C_TOOL_META]["tags"],
                    serde_json::json!(["cfg"]),
                    "畸形声明 + 有配置 → 配置 canonical"
                );
                assert_eq!(
                    tool.1.meta.as_ref().unwrap().0[A2C_TOOL_META]["auto_apply"],
                    serde_json::Value::Null,
                    "声明 auto_apply 不进入终值"
                );
            }
        };
        run.with_subscriber(subscriber).await;
    }

    #[tokio::test]
    async fn toolmeta_malformed_warn_per_refresh_dedup() {
        // 验收「畸形声明降级：...warn! 诊断」的诊断语义（镜像 python
        // `test_available_tools_malformed_warns_per_refresh`）：每 server **每次** tools/list 刷新至多一条
        // 畸形声明诊断——同刷新批量畸形只打一条；跨刷新不累计抑制（`warned_servers` 是每次调用的局部量）。
        // 变异防护：若去重集被提为实例字段（跨刷新永久抑制）→ 计数 1 → 转红；若按工具有无去重 → 计数 4 → 转红。
        let (logs, subscriber) = capture_subscriber();

        let manager = MCPServerManager::new();
        let run = async {
            setup_and_refresh(
                &manager,
                vec![(
                    "malformed",
                    vec![
                        tool_with_meta(
                            "bad_tags",
                            serde_json::json!({"a2c_tool_meta": {"tags": "read"}}),
                        ),
                        tool_with_meta(
                            "bad_shape",
                            serde_json::json!({"a2c_tool_meta": "not-an-object"}),
                        ),
                    ],
                    stdio_cfg("malformed", vec![], HashMap::new()),
                )],
            )
            .await
            .expect("refresh ok");

            for _ in 0..2 {
                manager.list_available_tools().await;
            }
        };
        run.with_subscriber(subscriber).await;

        let rendered = logs.contents();
        let hits = rendered
            .matches("malformed ToolMeta server declaration")
            .count();
        assert_eq!(
            hits, 2,
            "两次刷新应各打一条畸形声明诊断（同刷新批量畸形至多一条）：{rendered}"
        );
        assert!(
            rendered.contains("bundle_id=malformed"),
            "诊断 MUST 携带 bundle_id 便于定位：{rendered}"
        );
    }

    /// 两 server 同名 tool1：协议 0.3.0 前缀化后跨 server **天然不冲突**（`server1__tool1` ⊥ `server2__tool1`），
    /// #116 收益。forbid server1 侧仅禁用 `server1__tool1`，server2 侧独立暴露、寻址无误伤（无跨 server 对账）。
    #[tokio::test]
    async fn test_same_tool_name_across_servers_no_conflict() {
        let manager = MCPServerManager::new();
        let res = setup_and_refresh(
            &manager,
            vec![
                (
                    "server1",
                    vec![tool_named("tool1")],
                    stdio_cfg("server1", vec!["tool1".to_string()], HashMap::new()),
                ),
                (
                    "server2",
                    vec![tool_named("tool1")],
                    stdio_cfg("server2", vec![], HashMap::new()),
                ),
            ],
        )
        .await;

        assert!(res.is_ok(), "前缀化后跨 server 同名不应报错: {res:?}");
        // server2 侧独立路由；server1 侧被 forbid（各自独立的 exposed 名，无对账）。
        let routes = manager.tool_routes.read().await;
        let route = routes
            .get(&exposed("server2", "tool1"))
            .expect("server2 路由存在");
        assert_eq!(route.bundle_id.as_str(), "server2");
        assert_eq!(route.original_tool_name, "tool1");
        assert!(
            !routes.contains_key(&exposed("server1", "tool1")),
            "server1 侧被 forbid，不路由"
        );
        drop(routes);
        assert!(
            manager
                .disabled_tools
                .read()
                .await
                .contains(&exposed("server1", "tool1")),
            "server1 侧应禁用"
        );
        let (bid, sname, orig) = manager
            .validate_tool_call(&exposed("server2", "tool1"), &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(
            (bid.as_str(), sname.as_str(), orig.as_str()),
            ("server2", "server2", "tool1")
        );
        // 暴露面：仅 server2__tool1 一条（server1 侧被禁）。
        let names: Vec<String> = manager
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(
            names.iter().filter(|n| n.ends_with("__tool1")).count(),
            1,
            "暴露面 *__tool1 应恰一次: {names:?}"
        );
        assert!(names.contains(&exposed("server2", "tool1")));
    }

    /// 对原始名 forbid 时，即便配了 alias，alias 也被抑制（forbid 优先于 alias）。
    #[tokio::test]
    async fn test_forbidden_original_name_suppresses_alias() {
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "srv",
                vec![tool_named("tool5")],
                stdio_cfg(
                    "srv",
                    vec!["tool5".to_string()],
                    meta_with_alias("tool5", "aliased_tool"),
                ),
            )],
        )
        .await
        .expect("refresh ok");

        let names: Vec<String> = manager
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            !names.contains(&exposed("srv", "aliased_tool"))
                && !names.contains(&exposed("srv", "tool5")),
            "forbid 原始名应同时抑制 alias: {names:?}"
        );
        let routes = manager.tool_routes.read().await;
        assert!(
            !routes.contains_key(&exposed("srv", "aliased_tool"))
                && !routes.contains_key(&exposed("srv", "tool5"))
        );
    }

    /// 单 server 工具被 forbid（按原始名）：不路由、禁用集含 exposed 名、调用 PermissionError。
    #[tokio::test]
    async fn test_forbidden_tool_without_provider_stays_disabled() {
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "server1",
                vec![tool_named("tool2")],
                stdio_cfg("server1", vec!["tool2".to_string()], HashMap::new()),
            )],
        )
        .await
        .expect("refresh ok");

        assert!(manager
            .disabled_tools
            .read()
            .await
            .contains(&exposed("server1", "tool2")));
        assert!(!manager
            .tool_routes
            .read()
            .await
            .contains_key(&exposed("server1", "tool2")));
        let err = manager
            .validate_tool_call(&exposed("server1", "tool2"), &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ComputerError::PermissionError(_)),
            "禁用工具调用应 PermissionError，实得: {err:?}"
        );
    }

    /// 禁用工具不出现在 `list_available_tools` 暴露面（不可见且不可调用）；同 server 未禁用工具正常暴露。
    #[tokio::test]
    async fn test_forbidden_tool_not_in_available_list() {
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "server1",
                vec![tool_named("tool2"), tool_named("safe")],
                stdio_cfg("server1", vec!["tool2".to_string()], HashMap::new()),
            )],
        )
        .await
        .expect("refresh ok");

        let names: Vec<String> = manager
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            !names.contains(&exposed("server1", "tool2")),
            "禁用工具不应出现在暴露面: {names:?}"
        );
        assert!(
            names.contains(&exposed("server1", "safe")),
            "未禁用工具应正常暴露: {names:?}"
        );
    }

    /// 按 **exposed_tool_name** forbid（协议 0.3.0：forbidden_tools 匹配 original 或 exposed）：
    /// 该 aliased 工具被禁用、不暴露、不路由、调用 PermissionError。
    #[tokio::test]
    async fn test_forbidden_by_exposed_name_disables_aliased_tool() {
        let manager = MCPServerManager::new();
        setup_and_refresh(
            &manager,
            vec![(
                "srv",
                vec![tool_named("tool5")],
                stdio_cfg(
                    "srv",
                    vec![exposed("srv", "aliased_tool")],
                    meta_with_alias("tool5", "aliased_tool"),
                ),
            )],
        )
        .await
        .expect("refresh ok");

        let names: Vec<String> = manager
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            !names.contains(&exposed("srv", "aliased_tool"))
                && !names.contains(&exposed("srv", "tool5")),
            "按 exposed 名 forbid 应禁用该工具且原始名也不出现: {names:?}"
        );
        assert!(manager
            .disabled_tools
            .read()
            .await
            .contains(&exposed("srv", "aliased_tool")));
        assert!(!manager
            .tool_routes
            .read()
            .await
            .contains_key(&exposed("srv", "aliased_tool")));
        let err = manager
            .validate_tool_call(&exposed("srv", "aliased_tool"), &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ComputerError::PermissionError(_)));
    }

    /// 便捷：构造带 `default_tool_meta`（可含 per-tool `tool_meta`）的 Stdio 配置。
    fn stdio_cfg_with_default_meta(
        name: &str,
        tool_meta: HashMap<String, ToolMeta>,
        default_tool_meta: Option<ToolMeta>,
    ) -> MCPServerConfig {
        let mut c = StdioServerConfig::new(
            name,
            StdioServerParameters {
                command: "echo".to_string(),
                args: vec![],
                env: HashMap::new(),
                cwd: None,
            },
        );
        c.tool_meta = tool_meta;
        c.default_tool_meta = default_tool_meta;
        MCPServerConfig::Stdio(c)
    }

    /// #134 复现（回归守护）：一 server 暴露 ≥2 工具 + `default_tool_meta.alias` → alias 天生 per-tool，
    /// 绝不从 default 继承，故各工具按**原始名**暴露、无一塌名丢弃。旧行为下三者塌成同一个 `srv__custom`、
    /// first-wins 静默丢 2/3（该测试在旧码红、修后绿）。
    #[tokio::test]
    async fn test_default_tool_meta_alias_no_collapse_all_tools_exposed() {
        let manager = MCPServerManager::new();
        let cfg = stdio_cfg_with_default_meta(
            "srv",
            HashMap::new(),
            Some(ToolMeta {
                alias: Some("custom".to_string()),
                ..ToolMeta::new()
            }),
        );
        setup_and_refresh(
            &manager,
            vec![(
                "srv",
                vec![tool_named("alpha"), tool_named("beta"), tool_named("gamma")],
                cfg,
            )],
        )
        .await
        .expect("refresh ok");

        let names: Vec<String> = manager
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();

        // 三工具均按原始名暴露，无一塌名到 srv__custom。
        for tool in ["alpha", "beta", "gamma"] {
            assert!(
                names.contains(&exposed("srv", tool)),
                "工具 {tool} 应按原始名暴露: {names:?}"
            );
        }
        assert!(
            !names.contains(&exposed("srv", "custom")),
            "default alias 不应产生 srv__custom: {names:?}"
        );
        assert_eq!(names.len(), 3, "恰好三个工具、无丢弃: {names:?}");

        // 每个 exposed 名都能路由回各自 original（真·可调用，非仅出现在列表）。
        for tool in ["alpha", "beta", "gamma"] {
            let (b, _s, orig) = manager
                .validate_tool_call(&exposed("srv", tool), &serde_json::json!({}))
                .await
                .unwrap();
            assert_eq!((b.as_str(), orig.as_str()), ("srv", tool));
        }
    }

    /// #134 边界：per-tool `tool_meta[alpha].alias` 仍优先生效，且不受「default alias 被忽略」牵连——
    /// `alpha` 暴露 `srv__renamed`、`beta` 暴露原始名 `srv__beta`，无塌名、default alias 不出线。
    /// 镜像 python `test_per_tool_alias_wins_over_default_alias_no_collapse`。
    #[tokio::test]
    async fn test_per_tool_alias_wins_over_ignored_default_alias() {
        let manager = MCPServerManager::new();
        let cfg = stdio_cfg_with_default_meta(
            "srv",
            meta_with_alias("alpha", "renamed"),
            Some(ToolMeta {
                alias: Some("custom".to_string()),
                ..ToolMeta::new()
            }),
        );
        setup_and_refresh(
            &manager,
            vec![("srv", vec![tool_named("alpha"), tool_named("beta")], cfg)],
        )
        .await
        .expect("refresh ok");

        let names: Vec<String> = manager
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            names.contains(&exposed("srv", "renamed")),
            "alpha 应用 per-tool alias: {names:?}"
        );
        assert!(
            names.contains(&exposed("srv", "beta")),
            "beta 应按原始名暴露: {names:?}"
        );
        assert!(
            !names.contains(&exposed("srv", "custom")),
            "default alias 应被忽略: {names:?}"
        );
        assert!(
            !names.contains(&exposed("srv", "alpha")),
            "alpha 原始名已被 per-tool alias 取代: {names:?}"
        );
        assert_eq!(names.len(), 2, "{names:?}");
    }

    /// #134：`default_tool_meta.alias` 被忽略（alias 天生 per-tool），工具按原始名暴露；forbid 原始名仍抑制。
    /// （本测试原名 `..._flows_through_exposure_and_forbid` + 原断言恰是旧 bug 行为的活文档，随 #134 重写。）
    #[tokio::test]
    async fn test_default_tool_meta_alias_ignored_original_exposed_and_forbid() {
        let cfg_default = |forbidden: Vec<String>| {
            let mut c = StdioServerConfig::new(
                "srv",
                StdioServerParameters {
                    command: "echo".to_string(),
                    args: vec![],
                    env: HashMap::new(),
                    cwd: None,
                },
            );
            c.forbidden_tools = forbidden;
            c.default_tool_meta = Some(ToolMeta {
                alias: Some("def_alias".to_string()),
                ..ToolMeta::new()
            });
            MCPServerConfig::Stdio(c)
        };

        // (a) default alias 被忽略 → 工具按原始名暴露（带 bundle_id 前缀），def_alias 不出线。
        let mgr_a = MCPServerManager::new();
        inject_tools(&mgr_a, &bid("srv"), vec![tool_named("t")]).await;
        mgr_a
            .servers_config
            .write()
            .await
            .insert(bid("srv"), cfg_default(vec![]));
        mgr_a.refresh_tool_routes().await.expect("refresh ok");
        let names: Vec<String> = mgr_a
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            names.contains(&exposed("srv", "t")) && !names.contains(&exposed("srv", "def_alias")),
            "default alias 应被忽略、工具按原始名暴露: {names:?}"
        );

        // (b) 对原始名 forbid 时该工具被抑制（default alias 既已忽略、暴露名即原始名）/ forbidding original suppresses it
        let mgr_b = MCPServerManager::new();
        inject_tools(&mgr_b, &bid("srv"), vec![tool_named("t")]).await;
        mgr_b
            .servers_config
            .write()
            .await
            .insert(bid("srv"), cfg_default(vec!["t".to_string()]));
        mgr_b.refresh_tool_routes().await.expect("refresh ok");
        let names2: Vec<String> = mgr_b
            .list_available_tools()
            .await
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(
            !names2.contains(&exposed("srv", "def_alias"))
                && !names2.contains(&exposed("srv", "t")),
            "forbid 原始名应抑制该工具（def_alias 本就忽略、不出线）: {names2:?}"
        );
    }

    /// 协议 0.3.0 前缀化消除了旧的「跨 server alias/原始名撞名」难题：A 的 alias `shared` → `serverA__shared`，
    /// B 的原始名 `shared` → `serverB__shared`，两者天然不同键、各自独立路由/禁用，无需对账（对比 #116 前需消歧）。
    #[tokio::test]
    async fn test_alias_and_other_server_original_never_collide() {
        let manager = MCPServerManager::new();
        let res = setup_and_refresh(
            &manager,
            vec![
                // server A：原始名 x，alias 为 shared → serverA__shared
                (
                    "serverA",
                    vec![tool_named("x")],
                    stdio_cfg("serverA", vec![], meta_with_alias("x", "shared")),
                ),
                // server B：原始名就叫 shared，被 B forbid → serverB__shared 禁用
                (
                    "serverB",
                    vec![tool_named("shared")],
                    stdio_cfg("serverB", vec!["shared".to_string()], HashMap::new()),
                ),
            ],
        )
        .await;

        assert!(res.is_ok(), "前缀化后不应冲突: {res:?}");
        // A 的 alias 独立路由到 serverA__shared → 解析回 A 的原始名 x。
        let (bid, sname, orig) = manager
            .validate_tool_call(&exposed("serverA", "shared"), &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(
            (bid.as_str(), sname.as_str(), orig.as_str()),
            ("serverA", "serverA", "x")
        );
        // B 的原始名 shared 被 forbid → serverB__shared 禁用、不路由（与 A 侧互不影响）。
        assert!(manager
            .disabled_tools
            .read()
            .await
            .contains(&exposed("serverB", "shared")));
        assert!(!manager
            .tool_routes
            .read()
            .await
            .contains_key(&exposed("serverB", "shared")));
    }

    // =========================================================================
    // #186 逐 MCP runtime 状态变更事件（红灯基线：修复前下列断言全部失败——
    // 状态写入点不发布事件，`collect_status_changes` 恒空）
    // =========================================================================

    /// 提取 `mcpserver_status_changed` 事件的 `(revision, status)`（实现后已改为 type 匹配）。
    fn status_change_of(
        ev: &crate::status::ComputerEvent,
    ) -> Option<(u64, MCPServerRuntimeStatus)> {
        match ev {
            crate::status::ComputerEvent::MCPServerStatusChanged {
                status, revision, ..
            } => Some((*revision, status.clone())),
            _ => None,
        }
    }

    /// 在等待窗口内收集全部 `mcpserver_status_changed` 事件（Lagged 跳过；静默窗口止）。
    async fn collect_status_changes(
        rx: &mut tokio::sync::broadcast::Receiver<crate::status::ComputerEvent>,
        wait_ms: u64,
    ) -> Vec<(u64, MCPServerRuntimeStatus)> {
        let mut out = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_millis(wait_ms), rx.recv()).await {
                Err(_) => break,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break,
                Ok(Ok(ev)) => {
                    if let Some(change) = status_change_of(&ev) {
                        out.push(change);
                    }
                }
            }
        }
        out
    }

    async fn inject_mock_factory(manager: &MCPServerManager) {
        let factory: ClientFactory = Arc::new(|_, _| {
            Arc::new(super::test_support::MockSkillClient {
                pages: vec![],
                fail: false,
                cap_fail: false,
                read_text: String::new(),
            })
        });
        manager.set_client_factory(Some(factory)).await;
    }

    #[tokio::test]
    async fn start_publishes_activation_and_connection_sequence() {
        // #186：显式 start → (Started,Disconnected) → (Started,Connecting) → (Started,Connected)。
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        inject_mock_factory(&manager).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("seq", Some("seq")))
            .await
            .unwrap();
        let bundle_id = bid("seq");

        manager.start_client_by_id(&bundle_id).await.unwrap();

        let changes = collect_status_changes(&mut rx, 300).await;
        let got: Vec<&str> = changes
            .iter()
            .map(|(_, s)| match (s.activation, s.connection) {
                (MCPServerActivationState::Stopped, MCPServerConnectionState::Disconnected) => {
                    "stopped/disconnected"
                }
                (MCPServerActivationState::Started, MCPServerConnectionState::Disconnected) => {
                    "started/disconnected"
                }
                (MCPServerActivationState::Started, MCPServerConnectionState::Connecting) => {
                    "started/connecting"
                }
                (MCPServerActivationState::Started, MCPServerConnectionState::Connected) => {
                    "started/connected"
                }
                (a, c) => panic!("unexpected status: {a:?}/{c:?}"),
            })
            .collect();
        assert_eq!(
            got,
            vec![
                "stopped/disconnected",
                "started/disconnected",
                "started/connecting",
                "started/connected"
            ],
            "add（首个提交 Stopped/Disconnected）+ start 按序发布（#186）"
        );
        for (_, change) in &changes {
            assert_eq!(change.bundle_id, bundle_id, "事件必须携带 server 标识");
        }
    }

    #[tokio::test]
    async fn stop_publishes_stopped_disconnected() {
        // #186：显式 stop → (Stopped,Disconnected)，revision 严格递增。
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        inject_mock_factory(&manager).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("stopped", Some("stopped")))
            .await
            .unwrap();
        let bundle_id = bid("stopped");

        manager.start_client_by_id(&bundle_id).await.unwrap();
        manager.stop_client_by_id(&bundle_id).await.unwrap();

        let changes = collect_status_changes(&mut rx, 300).await;
        let (last_rev, last) = changes.last().expect("stop 必须发布状态事件（#186）");
        assert_eq!(last.activation, MCPServerActivationState::Stopped);
        assert_eq!(last.connection, MCPServerConnectionState::Disconnected);
        // 事件序：start 序列在前，stop 状态为末尾；revision 全程严格单调（#186 新鲜度契约）。
        assert!(*last_rev > 0, "stop 事件必须携带正 revision");
        assert!(
            changes.windows(2).all(|w| w[0].0 < w[1].0),
            "状态事件 revision 必须严格单调递增"
        );
    }

    #[tokio::test]
    async fn first_connect_failure_publishes_error() {
        // #186：首次连接失败（非 OAuth）→ (Started,Error)；快照投影与事件一致（resync 不变量）。
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        let factory: ClientFactory =
            Arc::new(|_, _| Arc::new(super::test_support::ConnectFailClient));
        manager.set_client_factory(Some(factory)).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("fail", Some("fail")))
            .await
            .unwrap();
        let bundle_id = bid("fail");

        assert!(manager.start_client_by_id(&bundle_id).await.is_err());

        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes.last().expect("首连失败必须发布状态事件（#186）");
        assert_eq!(last.activation, MCPServerActivationState::Started);
        assert_eq!(last.connection, MCPServerConnectionState::Error);
        let snapshot = manager.get_server_runtime_statuses().await;
        let row = snapshot.iter().find(|s| s.bundle_id == bundle_id).unwrap();
        assert_eq!(row, last, "resync：快照投影必须与事件一致");
    }

    /// #186 health 重连事件测试用：live state 可迁移（disconnect→Disconnected / connect→Connected）、
    /// connect 可注入首次失败；`health_check` 经 Notify 门控返回不健康（对齐 `HealthRaceClient` 姿势）。
    struct LiveStateClient {
        state: std::sync::RwLock<ClientState>,
        connect_calls: AtomicUsize,
        /// 首次 connect 注入失败（重连失败场景）。
        fail_first_connect: bool,
        health_ready: Arc<tokio::sync::Notify>,
        health_release: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl MCPClientProtocol for LiveStateClient {
        fn state(&self) -> ClientState {
            *self.state.read().unwrap()
        }
        async fn connect(&self) -> Result<(), MCPClientError> {
            let is_first = self.connect_calls.fetch_add(1, Ordering::SeqCst) == 0;
            if is_first && self.fail_first_connect {
                *self.state.write().unwrap() = ClientState::Disconnected;
                return Err(MCPClientError::ConnectionError(
                    "injected first connect failure".into(),
                ));
            }
            *self.state.write().unwrap() = ClientState::Connected;
            Ok(())
        }
        async fn disconnect(&self) -> Result<(), MCPClientError> {
            // 镜像真实传输的状态守卫（base_client.rs:can_disconnect）：Connected/Error 可断开。
            // 否则 pre-fix 的 stop 谎报测试会因「无条件 Ok」假绿（#254 S1 红测试前提）。
            let mut state = self.state.write().unwrap();
            if !matches!(*state, ClientState::Connected | ClientState::Error) {
                return Err(MCPClientError::ConnectionError(format!(
                    "Cannot disconnect in state: {}",
                    *state
                )));
            }
            *state = ClientState::Disconnected;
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
            self.health_ready.notify_one();
            self.health_release.notified().await;
            HealthCheckResult {
                is_healthy: false,
                checked_at: std::time::Instant::now(),
                error: Some("injected unhealthy".into()),
                response_time_ms: None,
            }
        }
    }

    fn live_state_client(
        fail_first_connect: bool,
        ready: &Arc<tokio::sync::Notify>,
        release: &Arc<tokio::sync::Notify>,
    ) -> LiveStateClient {
        LiveStateClient {
            state: std::sync::RwLock::new(ClientState::Connected),
            connect_calls: AtomicUsize::new(0),
            fail_first_connect,
            health_ready: Arc::clone(ready),
            health_release: Arc::clone(release),
        }
    }

    /// 组装「已连接 + 已启动」的 manager 与已注入 live client（health 重连测试统一前置）。
    async fn health_ready_manager(
        status: &Arc<RuntimeStatus>,
        id: &str,
        client: LiveStateClient,
    ) -> (MCPServerManager, BundleId, Arc<LiveStateClient>) {
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(status));
        let bundle_id = bid(id);
        manager
            .servers_config
            .write()
            .await
            .insert(bundle_id.clone(), stdio_cfg_with_bundle(id, Some(id)));
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        let client = Arc::new(client);
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), client.clone());
        manager
            .set_health_check_config(HealthCheckConfig {
                interval_secs: 3600,
                timeout_secs: 5,
                enabled: true,
            })
            .await;
        manager
            .set_reconnect_policy(ReconnectPolicy {
                enabled: true,
                max_retries: 1,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                backoff_factor: 1.0,
            })
            .await;
        (manager, bundle_id, client)
    }

    #[tokio::test]
    async fn health_reconnect_failure_publishes_disconnected() {
        // #186：健康重连失败 → 提交投影 (Started, Disconnected)（live 优先 remember Error，用户拍板）。
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let (manager, bundle_id, client) = health_ready_manager(
            &status,
            "health-fail",
            live_state_client(
                true,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        let ready = client.health_ready.clone();
        let release = client.health_release.clone();

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");
        release.notify_one();
        sleep(Duration::from_millis(300)).await;
        manager.stop_health_monitor().await;

        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes
            .last()
            .expect("health 重连失败必须发布状态事件（#186）");
        assert_eq!(last.bundle_id, bundle_id);
        assert_eq!(last.activation, MCPServerActivationState::Started);
        assert_eq!(
            last.connection,
            MCPServerConnectionState::Disconnected,
            "重连失败投影 = (Started, Disconnected)（live 优先，用户拍板）"
        );
        let snapshot = manager.get_server_runtime_statuses().await;
        let row = snapshot.iter().find(|s| s.bundle_id == bundle_id).unwrap();
        assert_eq!(row, last, "resync：快照投影必须与事件一致");
    }

    #[tokio::test]
    async fn health_reconnect_recovery_publishes_connected() {
        // #186：健康重连恢复 → 末事件 (Started, Connected)；revision 单调（恢复 > 断连）。
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let (manager, bundle_id, client) = health_ready_manager(
            &status,
            "health-ok",
            live_state_client(
                false,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        let ready = client.health_ready.clone();
        let release = client.health_release.clone();

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");
        release.notify_one();
        sleep(Duration::from_millis(300)).await;
        manager.stop_health_monitor().await;

        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes
            .last()
            .expect("health 重连恢复必须发布状态事件（#186）");
        assert_eq!(last.bundle_id, bundle_id);
        assert_eq!(last.activation, MCPServerActivationState::Started);
        assert_eq!(last.connection, MCPServerConnectionState::Connected);
    }

    #[tokio::test]
    async fn health_reconnect_emits_connection_state_true() {
        // #308：health 重连成功 → 内部连接通道发 (bundle, true)。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, client) = health_ready_manager(
            &status,
            "conn-true",
            live_state_client(
                false,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        manager.set_connection_sender(tx).await;
        let ready = client.health_ready.clone();
        let release = client.health_release.clone();

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");
        release.notify_one();
        let (emitted_bundle, connected) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("connection-state event not emitted")
            .expect("connection-state channel closed");
        assert_eq!(emitted_bundle, bundle_id);
        assert!(connected, "重连成功必须发 connected=true");
        manager.stop_health_monitor().await;
    }

    #[tokio::test]
    async fn health_reconnect_failure_emits_connection_state_false() {
        // #308：health 重连失败 → 内部连接通道发 (bundle, false)（确认 down）。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, client) = health_ready_manager(
            &status,
            "conn-false",
            live_state_client(
                true,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        manager.set_connection_sender(tx).await;
        let ready = client.health_ready.clone();
        let release = client.health_release.clone();

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");
        release.notify_one();
        let (emitted_bundle, connected) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("connection-state event not emitted")
            .expect("connection-state channel closed");
        assert_eq!(emitted_bundle, bundle_id);
        assert!(!connected, "重连失败必须发 connected=false");
        manager.stop_health_monitor().await;
    }

    // =========================================================================
    // #254 S1：teardown / start 诚实性（健康重连失败后的 stale entry）
    // =========================================================================

    /// 触发一次健康重连失败并停止监控：(manager, bundle_id, 旧 client)。
    /// 等待 live=Disconnected 且 remembered=Error 落定，避免与监控任务竞态。
    async fn drive_health_reconnect_failure(
        status: &Arc<RuntimeStatus>,
        id: &str,
        client: LiveStateClient,
    ) -> (MCPServerManager, BundleId, Arc<LiveStateClient>) {
        let ready = client.health_ready.clone();
        let release = client.health_release.clone();
        let (manager, bundle_id, client) = health_ready_manager(status, id, client).await;

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let live_disconnected = client.state() == ClientState::Disconnected;
                let remembered_error = manager
                    .connection_states
                    .read()
                    .await
                    .get(&bundle_id)
                    .copied()
                    == Some(MCPServerConnectionState::Error);
                if live_disconnected && remembered_error {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("health reconnect failure did not settle");
        manager.stop_health_monitor().await;
        (manager, bundle_id, client)
    }

    fn fresh_live_state_client() -> Arc<LiveStateClient> {
        Arc::new(live_state_client(
            false,
            &Arc::new(tokio::sync::Notify::new()),
            &Arc::new(tokio::sync::Notify::new()),
        ))
    }

    #[tokio::test]
    async fn health_reconnect_failure_then_stop_is_ok_and_withdraws_routes() {
        // #254 S1：重连失败（live Disconnected / remembered Error）后 stop 必须如实 Ok，且路由已撤。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, _stale) = drive_health_reconnect_failure(
            &status,
            "health-stop",
            live_state_client(
                true,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        seed_bundle_routes(&manager, &bundle_id, "health-stop__echo").await;
        // 锚定 `was_active`：去掉预置 activation intent，stop 的回执只能来自 stale active entry。
        manager.activation_intents.write().await.remove(&bundle_id);

        let stopped = manager
            .stop_client_by_id(&bundle_id)
            .await
            .expect("stop after a failed reconnect must be an honest Ok");
        assert!(stopped, "stopping a stale active entry must report true");
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
        assert_bundle_routes_withdrawn(&manager, &bundle_id, "health-stop__echo").await;
    }

    #[tokio::test]
    async fn health_reconnect_failure_then_close_is_ok() {
        // #254 S1：同一 stale 终态下 shutdown/close 不得因 stop_all 的假失败而 Err。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, _stale) = drive_health_reconnect_failure(
            &status,
            "health-close",
            live_state_client(
                true,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;

        manager
            .close()
            .await
            .expect("close after a failed reconnect must be Ok");
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
    }

    // =========================================================================
    // #322 S5：自然死亡收敛 / health give-up retire / 失败路径 capability
    // =========================================================================

    #[tokio::test]
    async fn live_error_callback_converges_remembered_and_projects_error() {
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        let client: StdArc<super::super::base_client::BaseMCPClient<&'static str>> =
            Arc::new(super::super::base_client::BaseMCPClient::new("dead"));
        let factory_client = client.clone();
        let factory: ClientFactory =
            Arc::new(move |_, _| factory_client.clone() as StdArc<dyn MCPClientProtocol>);
        manager.set_client_factory(Some(factory)).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("dead", Some("dead")))
            .await
            .unwrap();
        let bundle_id = bid("dead");
        manager.start_client_by_id(&bundle_id).await.unwrap();
        let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();
        manager.set_connection_sender(conn_tx).await;
        let _ = collect_status_changes(&mut rx, 200).await;

        client.update_state(ClientState::Error).await;

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if manager
                    .connection_states
                    .read()
                    .await
                    .get(&bundle_id)
                    .copied()
                    == Some(MCPServerConnectionState::Error)
                {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("live Error callback did not converge remembered state");

        // #322 review：自然死亡 = 确认 down → 发一次 connection-state=false（Computer 标 skill 孤儿）。
        let (emitted_bundle, connected) =
            tokio::time::timeout(Duration::from_secs(2), conn_rx.recv())
                .await
                .expect("natural-death connection-state event not emitted")
                .expect("connection-state channel closed");
        assert_eq!(emitted_bundle, bundle_id);
        assert!(!connected, "natural death must emit connected=false");

        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes
            .last()
            .expect("live Error callback must publish a status event");
        assert_eq!(last.bundle_id, bundle_id);
        assert_eq!(last.activation, MCPServerActivationState::Started);
        assert_eq!(last.connection, MCPServerConnectionState::Error);
        let snapshot = manager.get_server_runtime_statuses().await;
        let row = snapshot.iter().find(|s| s.bundle_id == bundle_id).unwrap();
        assert_eq!(row, last, "resync：快照投影必须与事件一致");
    }

    #[tokio::test]
    async fn stale_error_callback_cannot_clobber_replacement() {
        let status = Arc::new(RuntimeStatus::new());
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        let old_client: StdArc<super::super::base_client::BaseMCPClient<&'static str>> =
            Arc::new(super::super::base_client::BaseMCPClient::new("old"));
        let factory_client = old_client.clone();
        let factory: ClientFactory =
            Arc::new(move |_, _| factory_client.clone() as StdArc<dyn MCPClientProtocol>);
        manager.set_client_factory(Some(factory)).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("stale", Some("stale")))
            .await
            .unwrap();
        let bundle_id = bid("stale");
        manager.start_client_by_id(&bundle_id).await.unwrap();

        let replacement =
            Arc::new(super::super::base_client::BaseMCPClient::<&'static str>::new("new"));
        replacement.update_state(ClientState::Connected).await;
        let replacement_dyn: StdArc<dyn MCPClientProtocol> = replacement.clone();
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), replacement_dyn.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);

        old_client.update_state(ClientState::Error).await;
        sleep(Duration::from_millis(150)).await;

        assert_eq!(
            manager
                .connection_states
                .read()
                .await
                .get(&bundle_id)
                .copied(),
            Some(MCPServerConnectionState::Connected),
            "stale client callback must not clobber the replacement's remembered state"
        );
        let active = manager
            .active_clients
            .read()
            .await
            .get(&bundle_id)
            .cloned()
            .unwrap();
        assert!(StdArc::ptr_eq(&active, &replacement_dyn));
        let snapshot = manager.get_server_runtime_statuses().await;
        let row = snapshot.iter().find(|s| s.bundle_id == bundle_id).unwrap();
        assert_eq!(row.connection, MCPServerConnectionState::Connected);
    }

    #[tokio::test]
    async fn error_callback_does_not_override_authorization_required() {
        let status = Arc::new(RuntimeStatus::new());
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        let client: StdArc<super::super::base_client::BaseMCPClient<&'static str>> =
            Arc::new(super::super::base_client::BaseMCPClient::new("oauth"));
        let factory_client = client.clone();
        let factory: ClientFactory =
            Arc::new(move |_, _| factory_client.clone() as StdArc<dyn MCPClientProtocol>);
        manager.set_client_factory(Some(factory)).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("oauth", Some("oauth")))
            .await
            .unwrap();
        let bundle_id = bid("oauth");
        manager.start_client_by_id(&bundle_id).await.unwrap();

        manager.connection_states.write().await.insert(
            bundle_id.clone(),
            MCPServerConnectionState::AuthorizationRequired,
        );
        client.update_state(ClientState::Error).await;
        sleep(Duration::from_millis(150)).await;

        assert_eq!(
            manager
                .connection_states
                .read()
                .await
                .get(&bundle_id)
                .copied(),
            Some(MCPServerConnectionState::AuthorizationRequired),
            "AuthorizationRequired must win over a late/legacy Error transition"
        );
    }

    #[tokio::test]
    async fn health_give_up_retires_client_withdraws_routes_and_signals() {
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let ready = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (manager, bundle_id, client) = health_ready_manager(
            &status,
            "give-up",
            live_state_client(false, &ready, &release),
        )
        .await;
        seed_bundle_routes(&manager, &bundle_id, "give-up__echo").await;
        // policy.max_retries = 1；seed 为 1 → 本次健康检查失败即 give-up。
        manager
            .retry_counts
            .write()
            .await
            .insert(bundle_id.clone(), 1);

        let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();
        manager.set_connection_sender(conn_tx).await;
        let (cap_tx, mut cap_rx) = mpsc::unbounded_channel();
        manager.set_capability_sender(cap_tx).await;

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");
        release.notify_one();

        let (emitted_bundle, connected) =
            tokio::time::timeout(Duration::from_secs(2), conn_rx.recv())
                .await
                .expect("connection-state event not emitted")
                .expect("connection-state channel closed");
        assert_eq!(emitted_bundle, bundle_id);
        assert!(!connected, "give-up 必须发 connected=false");

        let cap_bundle = tokio::time::timeout(Duration::from_secs(2), cap_rx.recv())
            .await
            .expect("capability signal not emitted")
            .expect("capability channel closed");
        assert_eq!(cap_bundle, bundle_id);

        assert!(
            !manager.active_clients.read().await.contains_key(&bundle_id),
            "give-up 必须 retire 活跃 client"
        );
        assert_eq!(
            client.state(),
            ClientState::Disconnected,
            "give-up 应尽力断开底层传输"
        );
        assert_bundle_routes_withdrawn(&manager, &bundle_id, "give-up__echo").await;
        assert!(
            manager.retry_counts.read().await.get(&bundle_id).is_none(),
            "give-up 必须清 retry 计数（否则每轮重复 give-up）"
        );
        assert_eq!(
            manager
                .connection_states
                .read()
                .await
                .get(&bundle_id)
                .copied(),
            Some(MCPServerConnectionState::Error)
        );
        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes.last().expect("give-up must publish status");
        assert_eq!(last.bundle_id, bundle_id);
        assert_eq!(last.activation, MCPServerActivationState::Started);
        assert_eq!(last.connection, MCPServerConnectionState::Error);
        manager.stop_health_monitor().await;
    }

    #[tokio::test]
    async fn health_give_up_stale_snapshot_does_not_retire_replacement() {
        let status = Arc::new(RuntimeStatus::new());
        let ready = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (manager, bundle_id, old_client) = health_ready_manager(
            &status,
            "give-up-stale",
            live_state_client(false, &ready, &release),
        )
        .await;
        seed_bundle_routes(&manager, &bundle_id, "give-up-stale__echo").await;
        manager
            .retry_counts
            .write()
            .await
            .insert(bundle_id.clone(), 1);

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");

        let replacement = fresh_live_state_client();
        let replacement_dyn: StdArc<dyn MCPClientProtocol> = replacement.clone();
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), replacement_dyn.clone());
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        release.notify_one();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if manager.retry_counts.read().await.get(&bundle_id).is_none() {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("give-up branch did not run");

        let active = manager
            .active_clients
            .read()
            .await
            .get(&bundle_id)
            .cloned()
            .unwrap();
        assert!(
            StdArc::ptr_eq(&active, &replacement_dyn),
            "stale give-up snapshot must not retire the replacement"
        );
        assert_eq!(old_client.state(), ClientState::Connected);
        assert_eq!(
            manager
                .connection_states
                .read()
                .await
                .get(&bundle_id)
                .copied(),
            Some(MCPServerConnectionState::Connected)
        );
        assert!(manager
            .tool_routes
            .read()
            .await
            .contains_key("give-up-stale__echo"));
        manager.stop_health_monitor().await;
    }

    #[tokio::test]
    async fn health_give_up_same_arc_reinsert_is_ignored() {
        // #322 review 🟡：同 Arc remove/reinsert（ABA）后 generation 已变——陈旧快照的 give-up
        // 不得退役“新代”的同 Arc 客户端。
        let status = Arc::new(RuntimeStatus::new());
        let ready = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (manager, bundle_id, client) = health_ready_manager(
            &status,
            "give-up-aba",
            live_state_client(false, &ready, &release),
        )
        .await;
        seed_bundle_routes(&manager, &bundle_id, "give-up-aba__echo").await;
        manager
            .retry_counts
            .write()
            .await
            .insert(bundle_id.clone(), 1);

        let inspected = ready.notified();
        manager.start_health_monitor().await;
        tokio::time::timeout(Duration::from_secs(2), inspected)
            .await
            .expect("health monitor did not inspect the client");

        // 同一 Arc 移除再插入，并 bump generation（模拟同 Arc 的新代）。
        {
            let same_arc: StdArc<dyn MCPClientProtocol> = client.clone();
            let mut clients = manager.active_clients.write().await;
            clients.remove(&bundle_id);
            clients.insert(bundle_id.clone(), same_arc);
            let mut generations = manager.active_client_generations.write().await;
            bump_active_client_generation(&mut generations, &bundle_id);
        }
        release.notify_one();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if manager.retry_counts.read().await.get(&bundle_id).is_none() {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stale give-up branch did not run");

        let active = manager
            .active_clients
            .read()
            .await
            .get(&bundle_id)
            .cloned()
            .expect("same-Arc reinserted client must remain active");
        let client_dyn: StdArc<dyn MCPClientProtocol> = client.clone();
        assert!(StdArc::ptr_eq(&active, &client_dyn));
        assert_eq!(client.state(), ClientState::Connected);
        assert_eq!(
            manager
                .connection_states
                .read()
                .await
                .get(&bundle_id)
                .copied(),
            Some(MCPServerConnectionState::Connected)
        );
        assert!(manager
            .tool_routes
            .read()
            .await
            .contains_key("give-up-aba__echo"));
        manager.stop_health_monitor().await;
    }

    #[tokio::test]
    async fn stop_all_partial_failure_reports_capability_changed() {
        let manager = MCPServerManager::new();
        let bundle_id = bid("stopall-fail");
        let client: StdArc<dyn MCPClientProtocol> = Arc::new(AuthErrClient {
            msg: "n/a".into(),
            disconnect_error: true,
        });
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), client);

        let (result, outcome) = manager.stop_all_with_outcome().await;
        assert!(result.is_err(), "forced disconnect failure must propagate");
        assert!(
            outcome.changed_bundles.contains(&bundle_id),
            "failed stop that retired the active client is a capability change"
        );
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
    }

    #[tokio::test]
    async fn start_after_health_reconnect_failure_really_reconnects() {
        // #254 S1：stale 早退必须改为「移除 + generation bump + 真实启动」。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, stale) = drive_health_reconnect_failure(
            &status,
            "health-restart",
            live_state_client(
                true,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        let fresh = fresh_live_state_client();
        let fresh_for_factory: StdArc<dyn MCPClientProtocol> = fresh.clone();
        manager
            .set_client_factory(Some(Arc::new(move |_, _| fresh_for_factory.clone())))
            .await;
        let generation_before = manager
            .active_client_generations
            .read()
            .await
            .get(&bundle_id)
            .copied()
            .unwrap_or_default();

        manager
            .start_client_by_id(&bundle_id)
            .await
            .expect("start after a failed reconnect must really reconnect");
        let active = manager
            .active_clients
            .read()
            .await
            .get(&bundle_id)
            .cloned()
            .expect("a fresh client must be inserted");
        let stale_dyn: StdArc<dyn MCPClientProtocol> = stale.clone();
        assert!(
            !StdArc::ptr_eq(&active, &stale_dyn),
            "the stale entry must be replaced, not silently reused"
        );
        assert_eq!(active.state(), ClientState::Connected);
        assert_eq!(
            fresh.connect_calls.load(Ordering::SeqCst),
            1,
            "start must issue a real connect (no false early exit)"
        );
        let generation_after = manager
            .active_client_generations
            .read()
            .await
            .get(&bundle_id)
            .copied()
            .unwrap_or_default();
        assert!(
            generation_after > generation_before,
            "retire + reinsert must bump the generation"
        );
    }

    #[tokio::test]
    async fn start_after_health_reconnect_failure_errors_and_keeps_error() {
        // #254 S1：stale 上的真实启动失败必须如实 Err；诊断保留为 Error，路由不得残留。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, _stale) = drive_health_reconnect_failure(
            &status,
            "health-err",
            live_state_client(
                true,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        seed_bundle_routes(&manager, &bundle_id, "health-err__echo").await;
        let factory: ClientFactory =
            Arc::new(|_, _| Arc::new(super::test_support::ConnectFailClient));
        manager.set_client_factory(Some(factory)).await;

        let result = manager.start_client_by_id(&bundle_id).await;
        assert!(result.is_err(), "start must not report a false success");
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
        let runtime = manager.get_server_runtime_statuses().await;
        let row = runtime.iter().find(|r| r.bundle_id == bundle_id).unwrap();
        assert_eq!(row.activation, MCPServerActivationState::Started);
        assert_eq!(
            row.connection,
            MCPServerConnectionState::Error,
            "a failed real start must keep an honest Error diagnostic"
        );
        assert_bundle_routes_withdrawn(&manager, &bundle_id, "health-err__echo").await;
    }

    #[tokio::test]
    async fn materialized_start_returns_ok_false_only_for_live_connected() {
        // #254 S1：materialized 早退只看 live state——Connected 才是幂等 Ok(false)。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, client) = health_ready_manager(
            &status,
            "mat-connected",
            live_state_client(
                false,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        assert_eq!(client.state(), ClientState::Connected);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_closure = calls.clone();
        let cfg = stdio_cfg_with_bundle("mat-connected", Some("mat-connected"));
        let started = manager
            .start_client_by_id_materialized(&bundle_id, false, move || async move {
                calls_for_closure.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ComputerError>(cfg)
            })
            .await
            .expect("idempotent materialized start must succeed");
        assert!(
            !started,
            "a live Connected entry is an idempotent Ok(false)"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "idempotent start must not materialize"
        );
    }

    #[tokio::test]
    async fn materialized_start_replaces_stale_client() {
        // #254 S1：stale entry 不是幂等命中——必须 materialize 并真实启动。
        let status = Arc::new(RuntimeStatus::new());
        let (manager, bundle_id, stale) = health_ready_manager(
            &status,
            "mat-stale",
            live_state_client(
                false,
                &Arc::new(tokio::sync::Notify::new()),
                &Arc::new(tokio::sync::Notify::new()),
            ),
        )
        .await;
        *stale.state.write().unwrap() = ClientState::Disconnected;
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Error);
        seed_bundle_routes(&manager, &bundle_id, "mat-stale__echo").await;

        let fresh = fresh_live_state_client();
        let fresh_for_factory: StdArc<dyn MCPClientProtocol> = fresh.clone();
        manager
            .set_client_factory(Some(Arc::new(move |_, _| fresh_for_factory.clone())))
            .await;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_closure = calls.clone();
        let cfg = stdio_cfg_with_bundle("mat-stale", Some("mat-stale"));
        let started = manager
            .start_client_by_id_materialized(&bundle_id, false, move || async move {
                calls_for_closure.fetch_add(1, Ordering::SeqCst);
                Ok::<_, ComputerError>(cfg)
            })
            .await
            .expect("materialized start on a stale entry must really start");
        assert!(
            started,
            "a stale entry must not be a false idempotent Ok(false)"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "materialize must run for a real start"
        );
        let active = manager
            .active_clients
            .read()
            .await
            .get(&bundle_id)
            .cloned()
            .expect("a fresh client must be active");
        let stale_dyn: StdArc<dyn MCPClientProtocol> = stale.clone();
        assert!(
            !StdArc::ptr_eq(&active, &stale_dyn),
            "the stale entry must be replaced"
        );
        assert_eq!(active.state(), ClientState::Connected);
        assert_eq!(
            fresh.connect_calls.load(Ordering::SeqCst),
            1,
            "materialized start must connect"
        );
    }

    #[tokio::test]
    async fn forced_disconnect_failure_still_errors() {
        // #254 S1：真实 disconnect 失败仍须上抛（不得被幂等/诚实化吞掉）。
        let manager = MCPServerManager::new();
        let bundle_id = bid("forced-stop");
        manager.servers_config.write().await.insert(
            bundle_id.clone(),
            stdio_cfg_with_bundle("forced-stop", Some("forced-stop")),
        );
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        manager.active_clients.write().await.insert(
            bundle_id.clone(),
            Arc::new(AuthErrClient {
                msg: "n/a".into(),
                disconnect_error: true,
            }),
        );

        let error = manager
            .stop_client_by_id(&bundle_id)
            .await
            .expect_err("a real disconnect failure must still surface as Err");
        assert!(
            error.to_string().contains("Failed to disconnect"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn forced_disconnect_failure_converges_remembered_before_early_return() {
        // #254 复审测试缺口：remembered 收敛位于 `disconnect_result?` 之前——强制 disconnect 失败时
        // 也必须已收敛为 Disconnected，下一次 start 的首个投影不得是假 `(Started, Connected)`。
        // （`restart_after_stop...` 只覆盖成功 stop，抓不住 disconnect Err 的提前返回回退。）
        let status = Arc::new(RuntimeStatus::new());
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        inject_mock_factory(&manager).await;
        let bundle_id = bid("forced-stop-seq");
        manager.servers_config.write().await.insert(
            bundle_id.clone(),
            stdio_cfg_with_bundle("forced-stop-seq", Some("forced-stop-seq")),
        );
        manager
            .activation_intents
            .write()
            .await
            .insert(bundle_id.clone());
        // 模拟「曾连接成功」的 remembered——它是 disconnect Err 提前返回后产生假 Connected 的来源。
        manager
            .connection_states
            .write()
            .await
            .insert(bundle_id.clone(), MCPServerConnectionState::Connected);
        manager.active_clients.write().await.insert(
            bundle_id.clone(),
            Arc::new(AuthErrClient {
                msg: "n/a".into(),
                disconnect_error: true,
            }),
        );

        let error = manager
            .stop_client_by_id(&bundle_id)
            .await
            .expect_err("a real disconnect failure must still surface as Err");
        assert!(error.to_string().contains("Failed to disconnect"));
        assert_eq!(
            manager
                .connection_states
                .read()
                .await
                .get(&bundle_id)
                .copied(),
            Some(MCPServerConnectionState::Disconnected),
            "remembered must converge before the early return on disconnect Err"
        );

        let mut rx = status.subscribe();
        manager
            .start_client_by_id(&bundle_id)
            .await
            .expect("start after a failed disconnect must succeed");
        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, first) = changes.first().expect("start must publish status events");
        assert_eq!(first.activation, MCPServerActivationState::Started);
        assert_ne!(
            first.connection,
            MCPServerConnectionState::Connected,
            "first event after a failed stop must not be a false (Started, Connected)"
        );
    }

    #[tokio::test]
    async fn restart_after_stop_does_not_publish_false_connected() {
        // #254 复审：stop 后 remembered 必须已收敛 Disconnected——下一次 start 的首个投影不得是
        // 未经真实连接的 (Started, Connected)。
        let status = Arc::new(RuntimeStatus::new());
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        inject_mock_factory(&manager).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("restart-seq", Some("restart-seq")))
            .await
            .unwrap();
        let bundle_id = bid("restart-seq");

        manager.start_client_by_id(&bundle_id).await.unwrap();
        manager.stop_client_by_id(&bundle_id).await.unwrap();

        let mut rx = status.subscribe();
        manager.start_client_by_id(&bundle_id).await.unwrap();
        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, first) = changes.first().expect("start must publish status events");
        assert_eq!(first.activation, MCPServerActivationState::Started);
        assert_ne!(
            first.connection,
            MCPServerConnectionState::Connected,
            "stop→start 的首个事件不得是未经真实连接的 Connected"
        );
    }

    #[tokio::test]
    async fn stop_unknown_bundle_does_not_create_connection_state() {
        // #254 复审：未知 bundle_id 的幂等 stop 不得凭空造 `connection_states` 条目。
        let manager = MCPServerManager::new();
        let unknown = bid("unknown-stop");
        let stopped = manager.stop_client_by_id(&unknown).await.unwrap();
        assert!(!stopped);
        assert!(!manager
            .connection_states
            .read()
            .await
            .contains_key(&unknown));
    }

    #[tokio::test]
    async fn add_or_update_stale_entry_does_not_block_when_auto_reconnect_disabled() {
        // #254 复审：门控看 live state——stale（Disconnected）entry 不得以「is started」阻止配置更新。
        let manager = MCPServerManager::new();
        manager.disable_auto_reconnect().await;
        let bundle_id = bid("stale-update");
        manager.servers_config.write().await.insert(
            bundle_id.clone(),
            stdio_cfg_with_bundle("stale-update", Some("stale-update")),
        );
        let stale = Arc::new(live_state_client(
            false,
            &Arc::new(tokio::sync::Notify::new()),
            &Arc::new(tokio::sync::Notify::new()),
        ));
        *stale.state.write().unwrap() = ClientState::Disconnected;
        manager
            .active_clients
            .write()
            .await
            .insert(bundle_id.clone(), stale);

        manager
            .add_or_update_server(stdio_cfg_with_bundle("stale-update", Some("stale-update")))
            .await
            .expect("a stale entry must not block config updates when auto-reconnect is disabled");
        assert!(!manager.active_clients.read().await.contains_key(&bundle_id));
    }

    /// #186 弱锚点路径端到端：真实 `BaseMCPClient` 传输客户端经 `update_state` 触发回调 →
    /// spawn 弱锚点 fire → 事件发布（Mock 桩走 trait 默认空回调，覆盖不到此路径）。
    #[tokio::test]
    async fn live_state_change_publishes_via_weak_anchors() {
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        let factory: ClientFactory =
            Arc::new(|_, _| Arc::new(super::super::base_client::BaseMCPClient::new("anchor-test")));
        manager.set_client_factory(Some(factory)).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("anchor", Some("anchor")))
            .await
            .unwrap();
        let bundle_id = bid("anchor");

        manager.start_client_by_id(&bundle_id).await.unwrap();

        // 回调任务与主路径 fire 并发，重复投影由去重吸收；末事件必为 live Connected 投影。
        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes
            .last()
            .expect("live 状态变化必须经弱锚点发布事件（#186）");
        assert_eq!(last.bundle_id, bundle_id);
        assert_eq!(last.activation, MCPServerActivationState::Started);
        assert_eq!(last.connection, MCPServerConnectionState::Connected);
    }

    /// #186 弱锚点断环形态：manager 已 drop 后回调仍触发 → spawn 任务 upgrade 失败 no-op，
    /// 不发布事件、不 panic。
    #[tokio::test]
    async fn state_change_callback_noops_after_manager_drop() {
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let client: StdArc<super::super::base_client::BaseMCPClient<&'static str>> =
            Arc::new(super::super::base_client::BaseMCPClient::new("drop-test"));
        let bundle_id = bid("dropped");
        {
            let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
            manager.servers_config.write().await.insert(
                bundle_id.clone(),
                stdio_cfg_with_bundle("dropped", Some("dropped")),
            );
            manager
                .activation_intents
                .write()
                .await
                .insert(bundle_id.clone());
            manager.active_clients.write().await.insert(
                bundle_id.clone(),
                client.clone() as StdArc<dyn MCPClientProtocol>,
            );
            // 与 `start_client_by_id_inner` 相同的接线（闭包只持弱锚点集）。
            let owner = bundle_id.clone();
            let anchors = manager.projection_anchors();
            client.set_state_change_callback(Box::new(move |_from, _to| {
                let anchors = anchors.clone();
                let owner = owner.clone();
                tokio::spawn(async move {
                    MCPServerManager::fire_projected(&anchors, &owner).await;
                });
            }));
        } // manager drop：锁锚点全部失效（status 由测试持强引用，单独存活）。

        client.update_state(ClientState::Connected).await;
        // 让 spawn 的任务有机会运行（锚点已亡 → no-op）。
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            rx.try_recv().is_err(),
            "manager 已 drop：弱锚点 fire 必须 no-op、不得发布事件（#186 断环）"
        );
    }

    /// #186：`register_raw_server`（Computer 层 add 的落点）与 `add_or_update_server` fire 语义对齐
    /// ——首个提交即投影 (Stopped, Disconnected)，纯事件订阅方能看到新增 server。
    #[tokio::test]
    async fn register_raw_server_publishes_stopped_disconnected() {
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));

        manager
            .register_raw_server(stdio_cfg_with_bundle("raw", Some("raw")))
            .await
            .unwrap();

        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes
            .last()
            .expect("register_raw_server 必须发布状态事件（#186）");
        assert_eq!(last.bundle_id, bid("raw"));
        assert_eq!(last.activation, MCPServerActivationState::Stopped);
        assert_eq!(last.connection, MCPServerConnectionState::Disconnected);
    }

    /// #186：首次连接即 OAuthRequired → (Started, AuthorizationRequired)（终态用户操作边界，
    /// 优先于 live/remembered 的投影规则直测；此前仅经 clear_oauth 路径间接覆盖）。
    struct OAuthRequiredConnectClient;

    #[async_trait::async_trait]
    impl MCPClientProtocol for OAuthRequiredConnectClient {
        fn state(&self) -> ClientState {
            ClientState::Initialized
        }
        async fn connect(&self) -> Result<(), MCPClientError> {
            Err(MCPClientError::HttpAuthentication(
                HttpAuthenticationError::OAuthRequired,
            ))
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
    }

    #[tokio::test]
    async fn first_connect_oauth_required_publishes_authorization_required() {
        let status = Arc::new(RuntimeStatus::new());
        let mut rx = status.subscribe();
        let manager = MCPServerManager::new().with_runtime_status(Arc::clone(&status));
        let factory: ClientFactory = Arc::new(|_, _| Arc::new(OAuthRequiredConnectClient));
        manager.set_client_factory(Some(factory)).await;
        manager
            .add_or_update_server(stdio_cfg_with_bundle("oauth", Some("oauth")))
            .await
            .unwrap();
        let bundle_id = bid("oauth");

        assert!(manager.start_client_by_id(&bundle_id).await.is_err());

        let changes = collect_status_changes(&mut rx, 300).await;
        let (_, last) = changes
            .last()
            .expect("首连 OAuthRequired 必须发布状态事件（#186）");
        assert_eq!(last.activation, MCPServerActivationState::Started);
        assert_eq!(
            last.connection,
            MCPServerConnectionState::AuthorizationRequired
        );
        let snapshot = manager.get_server_runtime_statuses().await;
        let row = snapshot.iter().find(|s| s.bundle_id == bundle_id).unwrap();
        assert_eq!(row, last, "resync：快照投影必须与事件一致");
    }
}
