//! #308 —— MCP 源 SKILL 生命周期刷新引擎 / MCP-source SKILL lifecycle refresh engine.
//!
//! 契约（协议 develop @be080ac，v0.5.2）：
//! - `skill.md` §5/§7/§8.4/§8.5：首装 = 连接 eager **或** 任一 `client:get_skills` 遇到「已连接但该
//!   source 尚未枚举」（per-source lazy）；枚举失败（连接存活）保留既有 active refs；**成功完成的全量
//!   列表**是该 source 移除的权威（缺席 → unregister，非孤儿）；孤儿仅由**确认断开**触发，SDK 文档化
//!   去抖窗口内完成；重连恢复孤儿。
//! - `events.md` `client:get_skills` / `computer-management/protocol.md` §2.1 / `conformance-tests.md` §4.4。
//!
//! 并发/锁纪律：
//! - 刷新以 [`Mutex`] 串行；同一 source 的并发惰性首装合并到单个 in-flight 任务（#318，leader 唯一，
//!   所有调用方等待同一完成信号），锁内二次检查避免重复枚举。
//! - 物化失败的 source 以指数退避（1s→60s）限制惰性重试频率；显式刷新 / 资源变更 / 重连清退避（#318）。
//! - 枚举/物化**不持** lifecycle gate、不持 `mcp_manager` 读锁；仅 finalize/对账短持 `skill_registry` 写锁。
//! - per-bundle generation 在 start/stop/restart/remove/unmount/连接确认变化时 bump；finalize 在写锁内
//!   同步校验，旧代结果丢弃（`Superseded`），不回写、不复活已撤销来源。
//! - 后台刷新与孤儿计时器响应 Computer shutdown 取消（#318，独立 `skill_refresh_shutdown` 令牌）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use smcp::A2CSkillRef;
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::diagnostics::{
    DiagnosticCode, DiagnosticOperation, DiagnosticSeverity, DiagnosticSource, DiagnosticTarget,
    RuntimeDiagnostic,
};
use crate::mcp_clients::manager::MCPServerManager;
use crate::mcp_clients::model::{
    BundleId, SkillEnumerationErrorCategory, SkillServerEnumerationOutcome,
};
use crate::skills::debouncer::{SkillEventDebouncer, DEFAULT_DEBOUNCE_MS};
use crate::skills::registry::SkillRegistry;
use crate::skills::staging::{
    has_materializable_skill_roots, stage_mcp_skills_from_resources,
    sweep_stale_mcp_staging_artifacts, McpResource, SkillStaleGate,
};
use crate::status::RuntimeStatus;

/// `client:get_skills` 惰性首装总等待预算 / total wait budget for lazy first-install（协议要求 SDK 自选
/// 并**文档化**）。与 start/restart eager 回执的等待预算一致（#308 UX 决策：有界等待约 3s）。
pub const MCP_SKILL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// 确认断开后标记孤儿的文档化去抖窗口 / documented debounce window for orphan marking（协议 §5 MUST
/// 文档化）。派生自既有 SKILL 去抖 [`DEFAULT_DEBOUNCE_MS`]（单一来源，避免两处常量漂移）。
pub const MCP_SKILL_ORPHAN_DEBOUNCE: Duration = Duration::from_millis(DEFAULT_DEBOUNCE_MS);

/// 单轮物化总超时 / total materialization timeout：防止 provider 对 `resources/read` 永不响应时，
/// 刷新串行链路被无限拖住（进而阻塞 stop_all/shutdown 等生命周期调用）。
pub const MCP_SKILL_STAGING_TIMEOUT: Duration = Duration::from_secs(15);

/// 崩溃遗留物回收的最小年龄 / minimum age before sweeping stale staging artifacts.
/// 保护其它进程在途的 `.staging-*` / `.bak-*` 目录。
pub const MCP_SKILL_STAGING_ARTIFACT_MAX_AGE: Duration = Duration::from_secs(3600);

/// 物化失败惰性重试的退避基数（#318，私有策略，可经测试接缝覆盖）。
const MCP_SKILL_MATERIALIZATION_RETRY_BASE: Duration = Duration::from_secs(1);

/// 物化失败惰性重试的退避上限（#318）。
const MCP_SKILL_MATERIALIZATION_RETRY_MAX: Duration = Duration::from_secs(60);

/// 指数退避：`base * 2^(attempts-1)`，封顶 [`MCP_SKILL_MATERIALIZATION_RETRY_MAX`]。
/// `attempts` 从 1 起（首次失败为 base）。
fn retry_delay(base: Duration, attempts: u32) -> Duration {
    let exponent = attempts.saturating_sub(1).min(16);
    base.saturating_mul(1u32 << exponent)
        .min(MCP_SKILL_MATERIALIZATION_RETRY_MAX.max(base))
}

/// 刷新作用域 / refresh scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum McpSkillRefreshScope {
    /// 全部活跃 source / all active sources.
    All,
    /// 单一 server（bundle_id）/ one server by bundle_id.
    Bundle(BundleId),
}

/// 刷新整体状态 / overall refresh status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum McpSkillRefreshStatus {
    /// 完整成功且集合非空 / complete success with a non-empty set.
    Success,
    /// 完整成功且集合为空 / complete success with an empty set.
    SuccessEmpty,
    /// 部分失败（≥1 source 权威成功 + 失败/物化失败）/ partial failure.
    PartialSuccess,
    /// 所有尝试的 source 均失败 / every attempted source failed.
    AllServersFailed,
    /// manager / SKILL Home 未就绪，或作用域未知 / manager or SKILL home unavailable.
    Unavailable,
    /// 结果因代际过期被丢弃 / result discarded as stale (a newer lifecycle state won).
    Superseded,
}

/// 单 server 的结果 / per-server outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum McpSkillServerOutcome {
    /// 成功完成的全量枚举（`resources` = 枚举到的 skill:// 资源条数）/ successful full enumeration.
    Success { resources: usize },
    /// 未声明 `resources` capability（权威空集）/ capability absent (authoritative empty).
    NoResourcesCapability,
    /// 该 server 已知（已配置/已声明）但不活跃（未启动 / 已停止）/ known but inactive.
    Inactive,
    /// 未知 bundle_id（语法合法但既未配置也未声明；典型为拼写错误）/ unknown bundle id.
    ///
    /// #318：与 [`Self::Inactive`] 区分——宿主可据此把「刷新成功空集」与「id 不存在」分开处理；
    /// 整份报告状态为 [`McpSkillRefreshStatus::Unavailable`]，且**不**标孤儿。
    UnknownBundle,
    /// 枚举失败 / enumeration failed.
    Failed {
        category: SkillEnumerationErrorCategory,
        message: String,
    },
    /// 枚举结果因代际过期被丢弃 / stale result discarded.
    Superseded,
}

/// 单 SKILL 物化失败（该 URI 的既有版本保留）/ per-SKILL materialization failure (old version retained).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct McpSkillMaterializationFailure {
    pub bundle_id: BundleId,
    pub uri: String,
    pub message: String,
}

/// 单 server 刷新明细 / per-server refresh detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct McpSkillServerRefresh {
    pub bundle_id: BundleId,
    pub outcome: McpSkillServerOutcome,
    pub skills_registered: Vec<String>,
    pub skills_removed: Vec<String>,
    pub skills_orphaned: Vec<String>,
    pub materialization_failures: Vec<McpSkillMaterializationFailure>,
}

/// 一轮刷新报告（等待完成后返回）/ one refresh report (returned after completion).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct McpSkillRefreshReport {
    pub scope: McpSkillRefreshScope,
    pub status: McpSkillRefreshStatus,
    pub servers: Vec<McpSkillServerRefresh>,
    pub skills_registered: Vec<String>,
    pub skills_removed: Vec<String>,
    pub skills_orphaned: Vec<String>,
    pub registry_changed: bool,
}

impl McpSkillRefreshReport {
    fn empty(scope: McpSkillRefreshScope, status: McpSkillRefreshStatus) -> Self {
        Self {
            scope,
            status,
            servers: Vec::new(),
            skills_registered: Vec::new(),
            skills_removed: Vec::new(),
            skills_orphaned: Vec::new(),
            registry_changed: false,
        }
    }
}

/// 物化失败退避状态（#318）：`attempts` 连续失败次数，`next_attempt_at` 下次允许惰性重试的时刻。
struct MaterializationRetry {
    attempts: u32,
    next_attempt_at: Instant,
}

/// per-source 惰性首装 in-flight 记录（#318）：`done` 为 level-triggered 完成信号。
struct InflightRefresh {
    done: CancellationToken,
    /// 加入该 in-flight 的等待方数量（测试接缝；不参与判定）。
    waiters: AtomicUsize,
}

/// per-source 惰性首装 in-flight 守卫：任务结束（正常 / panic / abort）时移除登记并兑现完成信号。
struct InflightGuard {
    refresher: Arc<McpSkillRefresher>,
    bundle_id: String,
    entry: Arc<InflightRefresh>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        {
            let mut state = self
                .refresher
                .state
                .lock()
                .expect("skill refresh state poisoned");
            let ours = state
                .inflight
                .get(&self.bundle_id)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.entry));
            if ours {
                state.inflight.remove(&self.bundle_id);
            }
        }
        // 兑现完成信号：`CancellationToken` 是 level-triggered，完成之后才注册的等待方也会
        // 立即返回，不存在 `Notify` 式丢失唤醒窗口。
        self.entry.done.cancel();
    }
}

/// 刷新器短锁状态（#318）：`enumerated` / 物化失败退避 / 惰性 in-flight 合并。
///
/// 纪律：只做内存读写、**绝不跨 await**；与 `generations` 分锁（`GenerationGate` 在 registry
/// 写锁内同步查代际，禁止嵌套持锁）。
#[derive(Default)]
struct RefreshState {
    /// 已**权威枚举成功**（含 no-capability）的活跃 source；断开即移除。
    enumerated: HashSet<String>,
    materialization_retry: HashMap<String, MaterializationRetry>,
    inflight: HashMap<String, Arc<InflightRefresh>>,
}

/// MCP 源 SKILL 刷新引擎 / MCP-source SKILL refresh engine.
pub(crate) struct McpSkillRefresher {
    manager: Weak<RwLock<Option<MCPServerManager>>>,
    registry: Arc<RwLock<SkillRegistry>>,
    home: Arc<StdRwLock<Option<PathBuf>>>,
    /// 仅持 `Weak`：去抖器强持 socketio 槽，refresher 若强持会经 handler clone 形成
    /// client → ops → refresher → debouncer → socketio → client 的强引用环。
    debouncer: Weak<SkillEventDebouncer>,
    /// SDK-local 诊断出口（惰性/后台/生命周期路径的失败均在此落诊断）。
    status: Arc<RuntimeStatus>,
    /// 单轮物化总超时（毫秒；默认 [`MCP_SKILL_STAGING_TIMEOUT`]，测试可注入更短预算）。
    staging_timeout_ms: AtomicU64,
    /// 物化失败退避基数（毫秒；默认 [`MCP_SKILL_MATERIALIZATION_RETRY_BASE`]，测试可注入）。
    materialization_retry_base_ms: AtomicU64,
    /// per-bundle 代际（生命周期变化 bump）/ per-bundle generation.
    generations: StdMutex<HashMap<String, u64>>,
    /// 已枚举 / 物化退避 / 惰性 in-flight（短锁，见 [`RefreshState`]）。
    state: StdMutex<RefreshState>,
    /// Computer shutdown 取消：后台刷新与孤儿计时器在停机时快速退出。
    shutdown: CancellationToken,
    /// 刷新串行化（single-flight 的串行形态）/ refresh serialization.
    refresh_lock: Mutex<()>,
}

impl McpSkillRefresher {
    pub(crate) fn new(
        manager: Weak<RwLock<Option<MCPServerManager>>>,
        registry: Arc<RwLock<SkillRegistry>>,
        home: Arc<StdRwLock<Option<PathBuf>>>,
        debouncer: Weak<SkillEventDebouncer>,
        status: Arc<RuntimeStatus>,
        staging_timeout: Duration,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            manager,
            registry,
            home,
            debouncer,
            status,
            staging_timeout_ms: AtomicU64::new(staging_timeout.as_millis() as u64),
            materialization_retry_base_ms: AtomicU64::new(
                MCP_SKILL_MATERIALIZATION_RETRY_BASE.as_millis() as u64,
            ),
            generations: StdMutex::new(HashMap::new()),
            state: StdMutex::new(RefreshState::default()),
            shutdown,
            refresh_lock: Mutex::new(()),
        }
    }

    /// 覆盖单轮物化超时（测试接缝；须在首次刷新前设置）。
    pub(crate) fn set_staging_timeout(&self, timeout: Duration) {
        self.staging_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    /// 覆盖物化失败退避基数（测试接缝；须在首次刷新前设置）。
    pub(crate) fn set_materialization_retry_base(&self, base: Duration) {
        self.materialization_retry_base_ms
            .store(base.as_millis() as u64, Ordering::Relaxed);
    }

    fn materialization_retry_base(&self) -> Duration {
        Duration::from_millis(self.materialization_retry_base_ms.load(Ordering::Relaxed))
    }

    /// bump 该 bundle 的代际（start/stop/restart/remove/unmount/连接确认变化时调用）。
    pub(crate) fn bump_generation(&self, bundle_id: &str) {
        let mut generations = self.generations.lock().expect("skill generations poisoned");
        *generations.entry(bundle_id.to_string()).or_insert(0) += 1;
    }

    fn generation_of(&self, bundle_id: &str) -> u64 {
        self.generations
            .lock()
            .expect("skill generations poisoned")
            .get(bundle_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn mark_enumerated(&self, bundle_id: &str) {
        let mut state = self.state.lock().expect("skill refresh state poisoned");
        state.enumerated.insert(bundle_id.to_string());
        state.materialization_retry.remove(bundle_id);
    }

    pub(crate) fn clear_enumerated(&self, bundle_id: &str) {
        let mut state = self.state.lock().expect("skill refresh state poisoned");
        state.enumerated.remove(bundle_id);
        state.materialization_retry.remove(bundle_id);
    }

    /// 只清「已枚举」位、**保留**退避 attempts（#318）：物化失败时惰性路径需在退避到期后
    /// 继续重试，且失败次数要连续累计（否则指数退避退化为固定 base）。
    fn unmark_enumerated(&self, bundle_id: &str) {
        self.state
            .lock()
            .expect("skill refresh state poisoned")
            .enumerated
            .remove(bundle_id);
    }

    /// 惰性触发面：未枚举，且物化失败退避已到期（或从未失败）。
    fn lazy_candidate(&self, bundle_id: &str, now: Instant) -> bool {
        let state = self.state.lock().expect("skill refresh state poisoned");
        !state.enumerated.contains(bundle_id)
            && state
                .materialization_retry
                .get(bundle_id)
                .is_none_or(|retry| now >= retry.next_attempt_at)
    }

    /// 记录一次物化失败并推进退避（指数退避，见 [`retry_delay`]）。
    fn record_materialization_failure(&self, bundle_id: &str) {
        let base = self.materialization_retry_base();
        let mut state = self.state.lock().expect("skill refresh state poisoned");
        let attempts = state
            .materialization_retry
            .get(bundle_id)
            .map_or(0, |retry| retry.attempts)
            + 1;
        let next_attempt_at = Instant::now() + retry_delay(base, attempts);
        state.materialization_retry.insert(
            bundle_id.to_string(),
            MaterializationRetry {
                attempts,
                next_attempt_at,
            },
        );
    }

    /// 清除物化退避（`None` = 全部）：显式刷新 / 新代际 / 成功枚举时调用。
    fn clear_materialization_retry(&self, bundle_id: Option<&str>) {
        let mut state = self.state.lock().expect("skill refresh state poisoned");
        match bundle_id {
            Some(bundle_id) => {
                state.materialization_retry.remove(bundle_id);
            }
            None => state.materialization_retry.clear(),
        }
    }

    /// 登记/加入 per-source 惰性首装：返回（完成信号, 是否 leader）。
    fn register_lazy(&self, bundle_id: &str) -> (Arc<InflightRefresh>, bool) {
        let mut state = self.state.lock().expect("skill refresh state poisoned");
        if let Some(existing) = state.inflight.get(bundle_id) {
            existing.waiters.fetch_add(1, Ordering::Relaxed);
            return (Arc::clone(existing), false);
        }
        let entry = Arc::new(InflightRefresh {
            done: CancellationToken::new(),
            waiters: AtomicUsize::new(0),
        });
        state
            .inflight
            .insert(bundle_id.to_string(), Arc::clone(&entry));
        (entry, true)
    }

    /// 当前 in-flight 惰性首装数（测试接缝）。
    pub(crate) fn inflight_count(&self) -> usize {
        self.state
            .lock()
            .expect("skill refresh state poisoned")
            .inflight
            .len()
    }

    /// 当前 in-flight 惰性首装的等待方总数（测试接缝；消除固定 sleep）。
    pub(crate) fn inflight_waiter_count(&self) -> usize {
        let state = self.state.lock().expect("skill refresh state poisoned");
        state
            .inflight
            .values()
            .map(|entry| entry.waiters.load(Ordering::Relaxed))
            .sum()
    }

    /// 物化退避状态探针（测试接缝）：`(attempts, 距下次允许重试的剩余时间)`。
    pub(crate) fn materialization_retry_probe(&self, bundle_id: &str) -> Option<(u32, Duration)> {
        let state = self.state.lock().expect("skill refresh state poisoned");
        let retry = state.materialization_retry.get(bundle_id)?;
        Some((
            retry.attempts,
            retry
                .next_attempt_at
                .saturating_duration_since(Instant::now()),
        ))
    }

    /// 活跃但尚未权威枚举、且不在物化退避窗口内的 source（惰性首装触发面）。
    pub(crate) async fn missing_active_sources(&self) -> Vec<BundleId> {
        let Some(manager_cell) = self.manager.upgrade() else {
            return Vec::new();
        };
        let manager = { manager_cell.read().await.clone() };
        let Some(manager) = manager else {
            return Vec::new();
        };
        let now = Instant::now();
        manager
            .connected_bundle_ids()
            .await
            .into_iter()
            .filter(|bundle_id| self.lazy_candidate(bundle_id.as_str(), now))
            .collect()
    }

    /// 惰性首装：对缺失 source 各自 scoped 刷新，总等待预算 `budget`；超时返回 false（后台继续，
    /// 完成后经 `server:update_skills` 补齐）。
    ///
    /// #318：同一 source 的并发触发合并到单个 in-flight 刷新（leader 唯一），所有调用方等待同一
    /// 完成信号；shutdown 取消时立即返回。
    pub(crate) async fn ensure_lazy_discovered(self: &Arc<Self>, budget: Duration) -> bool {
        if self.shutdown.is_cancelled() {
            return false;
        }
        let missing = self.missing_active_sources().await;
        if missing.is_empty() {
            return true;
        }
        let mut completions = Vec::with_capacity(missing.len());
        for bundle_id in missing {
            let bundle_id = bundle_id.to_string();
            let (entry, leader) = self.register_lazy(&bundle_id);
            if leader {
                let this = Arc::clone(self);
                let guard_entry = Arc::clone(&entry);
                tokio::spawn(async move {
                    let _guard = InflightGuard {
                        refresher: Arc::clone(&this),
                        bundle_id: bundle_id.clone(),
                        entry: guard_entry,
                    };
                    tokio::select! {
                        _ = this.shutdown.cancelled() => {}
                        _ = this.refresh_impl(Some(bundle_id.as_str()), true) => {}
                    }
                });
            }
            completions.push(entry.done.clone());
        }
        // `CancellationToken::cancelled()` 借令牌；async move 让每个 future 自己持有令牌，
        // 避免 join_all 的 future 引用已 drop 的临时值。
        let waits = completions
            .into_iter()
            .map(|done| async move { done.cancelled().await });
        tokio::select! {
            _ = self.shutdown.cancelled() => false,
            result = tokio::time::timeout(budget, futures::future::join_all(waits)) => result.is_ok(),
        }
    }

    /// 全量/定向刷新（等待完成）/ full or scoped refresh（awaits completion）。
    pub(crate) async fn refresh(&self, scope: Option<&str>) -> McpSkillRefreshReport {
        self.refresh_impl(scope, false).await
    }

    /// 刷新并最多等待 `budget`；超时返回 `None`（后台任务继续，不阻塞调用方回执）。
    pub(crate) async fn refresh_wait(
        self: &Arc<Self>,
        scope: Option<&str>,
        budget: Duration,
    ) -> Option<McpSkillRefreshReport> {
        let mut handle = self.spawn_refresh(scope.map(str::to_string));
        match tokio::time::timeout(budget, &mut handle).await {
            // `None` = shutdown 取消了后台刷新。
            Ok(Ok(report)) => report,
            Ok(Err(error)) => {
                debug!(error = %error, "MCP SKILL refresh task failed");
                None
            }
            // 超时：JoinHandle drop = detach，后台继续枚举；完成后按代际校验写回。
            Err(_) => None,
        }
    }

    /// 后台刷新统一入口（#318）：detached 任务在 Computer shutdown 时被取消。
    ///
    /// 返回值 `None` 表示被 shutdown 取消；`Some(report)` 为正常完成的结果。
    pub(crate) fn spawn_refresh(
        self: &Arc<Self>,
        scope: Option<String>,
    ) -> tokio::task::JoinHandle<Option<McpSkillRefreshReport>> {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::select! {
                _ = this.shutdown.cancelled() => None,
                report = this.refresh(scope.as_deref()) => Some(report),
            }
        })
    }

    async fn refresh_impl(
        &self,
        scope: Option<&str>,
        skip_if_enumerated: bool,
    ) -> McpSkillRefreshReport {
        let _guard = self.refresh_lock.lock().await;
        if skip_if_enumerated {
            if let Some(bundle_id) = scope {
                let now = Instant::now();
                let skip = {
                    let state = self.state.lock().expect("skill refresh state poisoned");
                    state.enumerated.contains(bundle_id)
                        || state
                            .materialization_retry
                            .get(bundle_id)
                            .is_some_and(|retry| now < retry.next_attempt_at)
                };
                if skip {
                    return McpSkillRefreshReport::empty(
                        McpSkillRefreshScope::Bundle(
                            BundleId::try_from(bundle_id.to_string())
                                .unwrap_or_else(|_| BundleId::try_from("unknown").unwrap()),
                        ),
                        McpSkillRefreshStatus::Success,
                    );
                }
            }
        } else {
            // 显式/生命周期触发的刷新：清退避，保证用户可立即强制重试；惰性重试保留 attempts
            // 以继续指数增长。
            self.clear_materialization_retry(scope);
        }
        self.refresh_locked(scope).await
    }

    async fn refresh_locked(&self, scope: Option<&str>) -> McpSkillRefreshReport {
        let scope_enum = match scope {
            Some(bundle_id) => match BundleId::try_from(bundle_id.to_string()) {
                Ok(bundle_id) => McpSkillRefreshScope::Bundle(bundle_id),
                Err(_) => {
                    return McpSkillRefreshReport::empty(
                        McpSkillRefreshScope::All,
                        McpSkillRefreshStatus::Unavailable,
                    )
                }
            },
            None => McpSkillRefreshScope::All,
        };

        let Some(manager_cell) = self.manager.upgrade() else {
            return McpSkillRefreshReport::empty(scope_enum, McpSkillRefreshStatus::Unavailable);
        };
        let manager = { manager_cell.read().await.clone() };
        let Some(manager) = manager else {
            return McpSkillRefreshReport::empty(scope_enum, McpSkillRefreshStatus::Unavailable);
        };
        let home = { self.home.read().expect("skill_home poisoned").clone() };
        let Some(home) = home else {
            return McpSkillRefreshReport::empty(scope_enum, McpSkillRefreshStatus::Unavailable);
        };
        // #318：shutdown 已开始 → 不再启动新的枚举/物化工作。
        if self.shutdown.is_cancelled() {
            return McpSkillRefreshReport::empty(scope_enum, McpSkillRefreshStatus::Superseded);
        }
        // 回收崩溃遗留的 `.staging-*` / `.bak-*`（年龄阈值保护其它进程在途目录）。
        sweep_stale_mcp_staging_artifacts(&home, MCP_SKILL_STAGING_ARTIFACT_MAX_AGE);

        let active: HashSet<String> = manager
            .active_bundle_ids()
            .await
            .into_iter()
            .map(|bundle_id| bundle_id.to_string())
            .collect();

        // 定向刷新一个不活跃 source：确认不可用 → 标孤儿（文件保留），不枚举。
        if let Some(bundle_id) = scope {
            if !active.contains(bundle_id) {
                let bundle = BundleId::try_from(bundle_id.to_string())
                    .unwrap_or_else(|_| BundleId::try_from("unknown").unwrap());
                // #318：未知 bundle（拼写错误 / 已移除）与「已知但未启动」区分——前者报告
                // Unavailable + UnknownBundle，不标孤儿；后者维持 SuccessEmpty + Inactive。
                if !manager.is_known_bundle(&bundle).await {
                    self.clear_enumerated(bundle_id);
                    let mut report = McpSkillRefreshReport::empty(
                        scope_enum,
                        McpSkillRefreshStatus::Unavailable,
                    );
                    report.servers.push(McpSkillServerRefresh {
                        bundle_id: bundle,
                        outcome: McpSkillServerOutcome::UnknownBundle,
                        skills_registered: Vec::new(),
                        skills_removed: Vec::new(),
                        skills_orphaned: Vec::new(),
                        materialization_failures: Vec::new(),
                    });
                    record_refresh_report_diagnostics(&self.status, &report);
                    return report;
                }
                let orphaned = self.orphan_bundle_and_notify(bundle_id).await;
                self.clear_enumerated(bundle_id);
                let mut report =
                    McpSkillRefreshReport::empty(scope_enum, McpSkillRefreshStatus::SuccessEmpty);
                report.registry_changed = !orphaned.is_empty();
                report.skills_orphaned = orphaned.clone();
                report.servers.push(McpSkillServerRefresh {
                    bundle_id: bundle,
                    outcome: McpSkillServerOutcome::Inactive,
                    skills_registered: Vec::new(),
                    skills_removed: Vec::new(),
                    skills_orphaned: orphaned,
                    materialization_failures: Vec::new(),
                });
                record_refresh_report_diagnostics(&self.status, &report);
                return report;
            }
        }

        let generation_snapshot = self
            .generations
            .lock()
            .expect("skill generations poisoned")
            .clone();

        // 变更检测快照（仅 mcp 源；作用域内）——通知只在 registry 实际变化后发出。
        let before = self.snapshot_mcp_refs(scope).await;

        // 全量刷新前记录已知 mcp source，用于把「已不活跃/已移除」来源标孤儿。
        let known_sources: HashSet<String> = {
            let registry = self.registry.read().await;
            registry
                .all_refs()
                .into_iter()
                .filter(|(skill_ref, _)| skill_ref.source.starts_with("mcp:"))
                .map(|(skill_ref, _)| skill_ref.source)
                .collect()
        };

        let enumeration = manager
            .enumerate_skill_resources_with_diagnostics(scope)
            .await;

        let mut authoritative: HashSet<String> = HashSet::new();
        let mut resources_by_bundle: HashMap<String, Vec<McpResource>> = HashMap::new();
        let mut servers: Vec<McpSkillServerRefresh> = Vec::new();
        for server in enumeration.servers {
            let bundle_id = server.bundle_id.to_string();
            let outcome = match server.outcome {
                SkillServerEnumerationOutcome::Resources(resources) => {
                    authoritative.insert(bundle_id.clone());
                    let count = resources.len();
                    resources_by_bundle
                        .entry(bundle_id.clone())
                        .or_default()
                        .extend(resources.into_iter().map(|resource| McpResource {
                            uri: resource.uri,
                            meta: resource.meta.map(|meta| meta.0).unwrap_or_default(),
                        }));
                    McpSkillServerOutcome::Success { resources: count }
                }
                SkillServerEnumerationOutcome::NoResourcesCapability => {
                    authoritative.insert(bundle_id.clone());
                    McpSkillServerOutcome::NoResourcesCapability
                }
                SkillServerEnumerationOutcome::Failed { category, message } => {
                    McpSkillServerOutcome::Failed { category, message }
                }
            };
            servers.push(McpSkillServerRefresh {
                bundle_id: server.bundle_id,
                outcome,
                skills_registered: Vec::new(),
                skills_removed: Vec::new(),
                skills_orphaned: Vec::new(),
                materialization_failures: Vec::new(),
            });
        }

        // 全量：为「registry 有 mcp 技能但已不活跃」的来源补 Inactive 明细。
        if scope.is_none() {
            for source in &known_sources {
                let bundle_id = source.trim_start_matches("mcp:").to_string();
                if active.contains(&bundle_id)
                    || servers
                        .iter()
                        .any(|server| server.bundle_id.as_str() == bundle_id)
                {
                    continue;
                }
                if let Ok(bundle_id) = BundleId::try_from(bundle_id) {
                    servers.push(McpSkillServerRefresh {
                        bundle_id,
                        outcome: McpSkillServerOutcome::Inactive,
                        skills_registered: Vec::new(),
                        skills_removed: Vec::new(),
                        skills_orphaned: Vec::new(),
                        materialization_failures: Vec::new(),
                    });
                }
            }
        }

        // #318：本轮实际有待物化 SKILL **根**的 source（与 staging 的 root/leaf 判定同源）。
        // staging 超时只归因/退避这些 source——无资源、仅有被覆盖子资源或非法 leaf 的健康
        // source 不受牵连。
        let materializing_bundles: HashSet<String> = resources_by_bundle
            .iter()
            .filter(|(_, resources)| has_materializable_skill_roots(resources))
            .map(|(bundle_id, _)| bundle_id.clone())
            .collect();
        let pairs: Vec<(String, McpResource)> = resources_by_bundle
            .into_iter()
            .flat_map(|(bundle_id, resources)| {
                resources
                    .into_iter()
                    .map(move |resource| (bundle_id.clone(), resource))
            })
            .collect();
        let gate = GenerationGate {
            refresher: self,
            snapshot: generation_snapshot.clone(),
        };
        let staging_timeout =
            Duration::from_millis(self.staging_timeout_ms.load(Ordering::Relaxed));
        let staging = match tokio::time::timeout(
            staging_timeout,
            stage_mcp_skills_from_resources(
                &manager,
                &self.registry,
                &home,
                pairs,
                Some(&gate),
                None,
            ),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => {
                // 物化超时：不再新增写入、不标孤儿、不标记已枚举；已提交的部分注册以快照差分报告，
                // 既有 refs 保留。
                warn!(
                    ?scope,
                    "MCP SKILL materialization timed out; keeping existing refs"
                );
                // 超时可能已提交部分技能：以快照差分重建真实结果，并在集合变化时补发通知
                // （协议 MUST：两路径集合变化均发 server:update_skills）。
                let after = self.snapshot_mcp_refs(scope).await;
                let changed = before != after;
                let mut registered = Vec::new();
                let mut removed = Vec::new();
                let mut orphaned = Vec::new();
                for (name, (skill_ref, is_orphaned)) in &after {
                    match before.get(name) {
                        None => {
                            if !*is_orphaned {
                                registered.push(name.clone());
                            }
                        }
                        Some((old_ref, old_orphaned)) => {
                            if skill_ref != old_ref && !*is_orphaned {
                                registered.push(name.clone());
                            }
                            if *is_orphaned && !*old_orphaned {
                                orphaned.push(name.clone());
                            }
                        }
                    }
                }
                for name in before.keys() {
                    if !after.contains_key(name) {
                        removed.push(name.clone());
                    }
                }
                if changed {
                    self.mark_dirty();
                }
                // #318：物化未完成（超时）同样进入退避——否则每次 `get_skills` 都会再触发一轮
                // 长物化。只归因/退避**本轮有待物化根**的权威 source（无资源/仅有子资源/非法
                // leaf 的健康 source 不受牵连），且仅限生成代际未变的 source（旧代失败不污染新代）。
                for bundle_id in authoritative.intersection(&materializing_bundles) {
                    if generation_snapshot.get(bundle_id).copied().unwrap_or(0)
                        == self.generation_of(bundle_id)
                    {
                        // 只清枚举位（保留 attempts），退避才能继续指数增长。
                        self.unmark_enumerated(bundle_id);
                        self.record_materialization_failure(bundle_id);
                    }
                }
                let mut servers: Vec<McpSkillServerRefresh> = servers
                    .into_iter()
                    .map(|mut server| {
                        let bundle_id = server.bundle_id.as_str();
                        // 代际已变（stop/remove/restart 在途）→ 旧代结果不得回写诊断/outcome。
                        if generation_snapshot.get(bundle_id).copied().unwrap_or(0)
                            != self.generation_of(bundle_id)
                        {
                            server.outcome = McpSkillServerOutcome::Superseded;
                            return server;
                        }
                        if materializing_bundles.contains(bundle_id)
                            && matches!(
                                server.outcome,
                                McpSkillServerOutcome::Success { .. }
                                    | McpSkillServerOutcome::NoResourcesCapability
                            )
                        {
                            // 物化阶段超时（枚举本身已完成）：使用独立 category，诊断落
                            // McpSkillMaterializationFailed，避免误报枚举失败。
                            server.outcome = McpSkillServerOutcome::Failed {
                                category: SkillEnumerationErrorCategory::MaterializationTimeout,
                                message: "SKILL materialization timed out".to_string(),
                            };
                        }
                        server
                    })
                    .collect();
                // 按 source 前缀把差分归因到 bundle（servers 为空时仅保留全局差分）。
                for server in &mut servers {
                    let prefix = format!("mcp:{}:", server.bundle_id);
                    server.skills_registered = registered
                        .iter()
                        .filter(|name| name.starts_with(&prefix))
                        .cloned()
                        .collect();
                    server.skills_removed = removed
                        .iter()
                        .filter(|name| name.starts_with(&prefix))
                        .cloned()
                        .collect();
                    server.skills_orphaned = orphaned
                        .iter()
                        .filter(|name| name.starts_with(&prefix))
                        .cloned()
                        .collect();
                }
                let active_after = after.values().filter(|(_, orphaned)| !*orphaned).count();
                // #318：与主路径同构——按最终 outcome 多重集推导（健康 source 成功 + 他人超时
                // = PartialSuccess，而非 AllServersFailed）。
                let success = servers
                    .iter()
                    .filter(|server| {
                        matches!(
                            server.outcome,
                            McpSkillServerOutcome::Success { .. }
                                | McpSkillServerOutcome::NoResourcesCapability
                        )
                    })
                    .count();
                let failed = servers
                    .iter()
                    .filter(|server| matches!(server.outcome, McpSkillServerOutcome::Failed { .. }))
                    .count();
                let superseded = servers
                    .iter()
                    .filter(|server| matches!(server.outcome, McpSkillServerOutcome::Superseded))
                    .count();
                let status = if success == 0 && superseded > 0 {
                    McpSkillRefreshStatus::Superseded
                } else if success == 0 && failed > 0 {
                    McpSkillRefreshStatus::AllServersFailed
                } else if success == 0 && active_after > 0 {
                    // 无 per-server 成功明细但 registry 仍有活跃 ref：结果不完整，不可报 SuccessEmpty。
                    McpSkillRefreshStatus::Superseded
                } else if success == 0 {
                    McpSkillRefreshStatus::SuccessEmpty
                } else if failed > 0 || superseded > 0 || changed {
                    McpSkillRefreshStatus::PartialSuccess
                } else if active_after == 0 {
                    McpSkillRefreshStatus::SuccessEmpty
                } else {
                    McpSkillRefreshStatus::Success
                };
                let report = McpSkillRefreshReport {
                    scope: scope_enum,
                    status,
                    servers,
                    skills_registered: registered,
                    skills_removed: removed,
                    skills_orphaned: orphaned,
                    registry_changed: changed,
                };
                record_refresh_report_diagnostics(&self.status, &report);
                return report;
            }
        };

        // 过期 bundle：outcome 改 Superseded，且不参与对账。
        for server in &mut servers {
            if staging
                .skipped_stale_bundles
                .contains(server.bundle_id.as_str())
            {
                server.outcome = McpSkillServerOutcome::Superseded;
            }
        }

        let mut removed: Vec<String> = Vec::new();
        let mut orphaned: Vec<String> = Vec::new();
        {
            let mut registry = self.registry.write().await;
            // 成功完成的全量列表 = 该 source 移除权威：缺席的技能 unregister（非孤儿）。
            for bundle_id in &authoritative {
                if staging.skipped_stale_bundles.contains(bundle_id.as_str()) {
                    continue;
                }
                // 代际二次校验（覆盖「成功空集合、未进入 staging gate」的 bundle）。
                if generation_snapshot.get(bundle_id).copied().unwrap_or(0)
                    != self.generation_of(bundle_id)
                {
                    continue;
                }
                let keep: HashSet<String> = staging
                    .registered_by_bundle
                    .get(bundle_id)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let failed_uris: HashSet<String> = staging
                    .materialization_failures
                    .iter()
                    .filter(|failure| failure.bundle_id == *bundle_id)
                    .map(|failure| failure.uri.clone())
                    .collect();
                let source = format!("mcp:{bundle_id}");
                let entries: Vec<(String, Option<String>)> = registry
                    .all_refs()
                    .into_iter()
                    .filter(|(skill_ref, _)| skill_ref.source == source)
                    .map(|(skill_ref, _)| (skill_ref.name, skill_ref.uri))
                    .collect();
                for (name, uri) in entries {
                    if keep.contains(&name) {
                        continue;
                    }
                    // 物化/注册失败的 URI 保留既有版本（不参与移除）。
                    if uri.as_ref().is_some_and(|uri| failed_uris.contains(uri)) {
                        continue;
                    }
                    if registry.unregister(&name) {
                        removed.push(name);
                    }
                }
            }

            // 全量：已不活跃 / 已移除的 mcp source → 孤儿（确认断开语义；文件保留）。
            if scope.is_none() {
                let sources: HashSet<String> = registry
                    .all_refs()
                    .into_iter()
                    .filter(|(skill_ref, _)| skill_ref.source.starts_with("mcp:"))
                    .map(|(skill_ref, _)| skill_ref.source)
                    .collect();
                for source in sources {
                    let bundle_id = source.trim_start_matches("mcp:").to_string();
                    if active.contains(&bundle_id) {
                        continue;
                    }
                    // 代际变化（start/stop 在途）→ 本轮的「不活跃」快照已过期，不据此标孤儿。
                    if generation_snapshot.get(&bundle_id).copied().unwrap_or(0)
                        != self.generation_of(&bundle_id)
                    {
                        continue;
                    }
                    for name in registry.names_for_source(&source, "", false) {
                        if registry.mark_orphan(&name) {
                            orphaned.push(name);
                        }
                    }
                }
            }
        }

        // 权威成功的 source：无物化失败 → 标记已枚举；有失败 → 进入惰性重试退避（#318）。
        // 失败必须保持「未枚举」：静态 provider 不会补发 list_changed，必须让后续触发继续重试该
        // source；退避只限制重试频率，不阻断恢复窗口（到期后的下一次 `get_skills` 会重试）。
        // 注意：已枚举 source 的后续物化失败也要清枚举，否则惰性路径短路、退避成为死状态。
        for bundle_id in &authoritative {
            if staging.skipped_stale_bundles.contains(bundle_id.as_str())
                || generation_snapshot.get(bundle_id).copied().unwrap_or(0)
                    != self.generation_of(bundle_id)
            {
                continue;
            }
            let has_materialization_failure = staging
                .materialization_failures
                .iter()
                .any(|failure| failure.bundle_id == *bundle_id);
            if has_materialization_failure {
                // 只清枚举位（保留 attempts）→ 退避继续指数增长；成功枚举才由 mark_enumerated 清退避。
                self.unmark_enumerated(bundle_id);
                self.record_materialization_failure(bundle_id);
            } else {
                self.mark_enumerated(bundle_id);
            }
        }

        let after = self.snapshot_mcp_refs(scope).await;
        let changed = before != after;
        if changed {
            self.mark_dirty();
        }

        // 填充 per-server 明细。
        let materialization_failures: Vec<McpSkillMaterializationFailure> = staging
            .materialization_failures
            .iter()
            .map(|failure| McpSkillMaterializationFailure {
                bundle_id: BundleId::try_from(failure.bundle_id.clone())
                    .unwrap_or_else(|_| BundleId::try_from("unknown").unwrap()),
                uri: failure.uri.clone(),
                message: failure.message.clone(),
            })
            .collect();
        for server in &mut servers {
            let bundle_id = server.bundle_id.to_string();
            server.skills_registered = staging
                .registered_by_bundle
                .get(&bundle_id)
                .cloned()
                .unwrap_or_default();
            server.skills_removed = removed
                .iter()
                .filter(|name| name.starts_with(&format!("mcp:{bundle_id}:")))
                .cloned()
                .collect();
            server.skills_orphaned = orphaned
                .iter()
                .filter(|name| name.starts_with(&format!("mcp:{bundle_id}:")))
                .cloned()
                .collect();
            server.materialization_failures = materialization_failures
                .iter()
                .filter(|failure| failure.bundle_id.as_str() == bundle_id)
                .cloned()
                .collect();
        }

        let active_skill_count = {
            let registry = self.registry.read().await;
            registry
                .active_refs()
                .into_iter()
                .filter(|skill_ref| {
                    skill_ref.source.starts_with("mcp:")
                        && scope
                            .is_none_or(|bundle_id| skill_ref.source == format!("mcp:{bundle_id}"))
                })
                .count()
        };

        // 状态由**最终 outcome 多重集**推导（不混用枚举前快照）：
        // 有 Superseded 即不完整；成功 + 任意失败/过期/物化失败 = 部分成功。
        let success = servers
            .iter()
            .filter(|server| {
                matches!(
                    server.outcome,
                    McpSkillServerOutcome::Success { .. }
                        | McpSkillServerOutcome::NoResourcesCapability
                )
            })
            .count();
        let failed = servers
            .iter()
            .filter(|server| matches!(server.outcome, McpSkillServerOutcome::Failed { .. }))
            .count();
        let superseded = servers
            .iter()
            .filter(|server| matches!(server.outcome, McpSkillServerOutcome::Superseded))
            .count();
        let materialization_failed = !staging.materialization_failures.is_empty();

        let status = if success == 0 && superseded > 0 {
            McpSkillRefreshStatus::Superseded
        } else if success == 0 && failed > 0 {
            McpSkillRefreshStatus::AllServersFailed
        } else if success == 0 && active_skill_count > 0 {
            // 无 per-server 成功明细但 registry 仍有活跃 ref：结果不完整，不报 SuccessEmpty。
            McpSkillRefreshStatus::Superseded
        } else if success == 0 {
            McpSkillRefreshStatus::SuccessEmpty
        } else if failed > 0 || superseded > 0 || materialization_failed {
            McpSkillRefreshStatus::PartialSuccess
        } else if active_skill_count == 0 {
            McpSkillRefreshStatus::SuccessEmpty
        } else {
            McpSkillRefreshStatus::Success
        };

        let report = McpSkillRefreshReport {
            scope: scope_enum,
            status,
            servers,
            skills_registered: staging.registered,
            skills_removed: removed,
            skills_orphaned: orphaned,
            registry_changed: changed,
        };
        record_refresh_report_diagnostics(&self.status, &report);
        report
    }

    /// 作用域内 `mcp:` 源 ref 快照（含孤儿位）——变更检测用 / snapshot for change detection.
    async fn snapshot_mcp_refs(
        &self,
        scope: Option<&str>,
    ) -> BTreeMap<String, (A2CSkillRef, bool)> {
        let scope_source = scope.map(|bundle_id| format!("mcp:{bundle_id}"));
        let registry = self.registry.read().await;
        registry
            .all_refs()
            .into_iter()
            .filter(|(skill_ref, _)| {
                skill_ref.source.starts_with("mcp:")
                    && scope_source
                        .as_ref()
                        .is_none_or(|source| &skill_ref.source == source)
            })
            .map(|(skill_ref, orphaned)| (skill_ref.name.clone(), (skill_ref, orphaned)))
            .collect()
    }

    /// 标该 bundle 全部既有 `mcp:` 技能为孤儿（不删文件）；返回新变为孤儿的 name。
    pub(crate) async fn orphan_bundle(&self, bundle_id: &str) -> Vec<String> {
        let source = format!("mcp:{bundle_id}");
        let mut registry = self.registry.write().await;
        let mut changed = Vec::new();
        for name in registry.names_for_source(&source, "", false) {
            if registry.mark_orphan(&name) {
                changed.push(name);
            }
        }
        changed
    }

    async fn orphan_bundle_and_notify(&self, bundle_id: &str) -> Vec<String> {
        let changed = self.orphan_bundle(bundle_id).await;
        if !changed.is_empty() {
            self.mark_dirty();
        }
        changed
    }

    /// 去抖器仅 `Weak` 持有：Computer drop 后不再尝试 emit。
    fn mark_dirty(&self) {
        if let Some(debouncer) = self.debouncer.upgrade() {
            debouncer.mark_dirty();
        }
    }

    /// 确认断开后按文档化去抖窗口标孤儿；窗口内若代际变化（重连/新生命周期）则放弃。
    pub(crate) fn schedule_orphan(self: &Arc<Self>, bundle_id: BundleId) {
        let this = Arc::clone(self);
        let generation = self.generation_of(bundle_id.as_str());
        tokio::spawn(async move {
            tokio::select! {
                _ = this.shutdown.cancelled() => return,
                _ = tokio::time::sleep(MCP_SKILL_ORPHAN_DEBOUNCE) => {}
            }
            if this.generation_of(bundle_id.as_str()) != generation {
                return;
            }
            let _ = this.orphan_bundle_and_notify(bundle_id.as_str()).await;
        });
    }
}

/// #308/#318：刷新报告 → SDK-local 诊断（成功清除、失败按 bundle 记 Degraded）。
///
/// 枚举失败与物化失败是两个互斥的诊断码（同 target 只留一条）；同一失败集重复刷新由
/// [`RuntimeStatus::record_diagnostic`] 全等去重，不重复 bump。
pub(crate) fn record_refresh_report_diagnostics(
    status: &RuntimeStatus,
    report: &McpSkillRefreshReport,
) {
    for server in &report.servers {
        let target = DiagnosticTarget::Bundle(server.bundle_id.clone());
        let failure = match &server.outcome {
            McpSkillServerOutcome::Failed {
                category: SkillEnumerationErrorCategory::MaterializationTimeout,
                message,
            } => Some((
                DiagnosticCode::McpSkillMaterializationFailed,
                format!("MCP SKILL materialization timed out: {message}"),
                true, // retryable：下一次触发/显式刷新可重试
                true, // transient：慢 provider 可能恢复
            )),
            McpSkillServerOutcome::Failed { category, message } => Some((
                DiagnosticCode::McpSkillRefreshFailed,
                format!("MCP SKILL enumeration failed ({category:?}): {message}"),
                true, // retryable：下一次触发可重试
                true, // transient：连接/超时类可自愈
            )),
            McpSkillServerOutcome::Success { .. }
            | McpSkillServerOutcome::NoResourcesCapability
                if !server.materialization_failures.is_empty() =>
            {
                Some((
                    DiagnosticCode::McpSkillMaterializationFailed,
                    materialization_failure_message(&server.materialization_failures),
                    true,  // retryable：下一次触发/显式刷新可重试
                    false, // transient：畸形 frontmatter 等不会自愈
                ))
            }
            McpSkillServerOutcome::Success { .. }
            | McpSkillServerOutcome::NoResourcesCapability
            | McpSkillServerOutcome::Inactive
            | McpSkillServerOutcome::UnknownBundle => None,
            // 结果过期：既有诊断保持不动（不代表本轮成功或失败）。
            McpSkillServerOutcome::Superseded => continue,
        };
        match failure {
            Some((code, message, retryable, transient)) => {
                // 两个技能码互斥：先清另一个，再记录（同码全等去重由 record_diagnostic 负责）。
                status.clear_diagnostics_where(|d| {
                    d.target == target && d.code.is_mcp_skill_refresh() && d.code != code
                });
                status.record_diagnostic(
                    RuntimeDiagnostic::new(
                        code,
                        DiagnosticSeverity::Degraded,
                        DiagnosticSource::Mcp,
                        DiagnosticOperation::RefreshMcpSkills,
                        target,
                        message,
                    )
                    .with_recovery(retryable, transient),
                );
            }
            None => status
                .clear_diagnostics_where(|d| d.target == target && d.code.is_mcp_skill_refresh()),
        }
    }
}

/// 物化失败聚合文案（确定性：按 URI/message 排序，最多列 3 条 + 总数）。
///
/// 注意：`RuntimeDiagnostic::new` 的脱敏 choke point 会把**未知 scheme** 的 `scheme://...`
/// 整体替换为占位符（`git_url_for_display` 仅放行 ssh/git/http/https/file），因此这里只列
/// **去掉 `skill://` 前缀**的资源路径——精确 URI 由报告 `McpSkillServerRefresh.materialization_failures`
/// 承载，诊断文案只做摘要。
fn materialization_failure_message(failures: &[McpSkillMaterializationFailure]) -> String {
    let mut sorted: Vec<&McpSkillMaterializationFailure> = failures.iter().collect();
    sorted.sort_by(|a, b| (&a.uri, &a.message).cmp(&(&b.uri, &b.message)));
    let total = sorted.len();
    let shown = sorted
        .iter()
        .take(3)
        .map(|failure| {
            format!(
                "{}: {}",
                skill_uri_for_diagnostic(&failure.uri),
                failure.message
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let more = if total > 3 {
        format!(" (+{} more)", total - 3)
    } else {
        String::new()
    };
    format!(
        "MCP SKILL materialization failed for {total} resource(s); \
         existing versions (if any) retained: {shown}{more}"
    )
}

/// 诊断文案中的 skill 资源展示串（#318）：
///
/// - 去掉 `skill://` scheme（`RuntimeDiagnostic::new` 的脱敏只放行 git 类 scheme，未知 scheme
///   会被整体替换为占位符，无法定位）；
/// - authority 含 `@`（userinfo 形态）→ fail-closed 为 `<redacted>`；
/// - 剥离 query / fragment，避免 `?token=…` 原样进入诊断（去 scheme 后不再经过 URL 脱敏）。
///
/// 精确 URI 仍由报告 `McpSkillServerRefresh.materialization_failures` 承载。
fn skill_uri_for_diagnostic(uri: &str) -> String {
    let rest = uri.strip_prefix("skill://").unwrap_or(uri);
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let authority = if authority.contains('@') {
        "<redacted>"
    } else {
        authority
    };
    let path = path.split(['?', '#']).next().unwrap_or(path);
    if path.is_empty() {
        authority.to_string()
    } else {
        format!("{authority}/{path}")
    }
}

/// 代际守卫：finalize 写锁内同步比较快照 / generation gate checked synchronously under registry write.
struct GenerationGate<'a> {
    refresher: &'a McpSkillRefresher,
    snapshot: HashMap<String, u64>,
}

impl SkillStaleGate for GenerationGate<'_> {
    fn is_current(&self, bundle_id: &str) -> bool {
        let current = self.refresher.generation_of(bundle_id);
        let snapshot = self.snapshot.get(bundle_id).copied().unwrap_or(0);
        current == snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphan_debounce_derives_from_default_debounce() {
        assert_eq!(
            MCP_SKILL_ORPHAN_DEBOUNCE,
            Duration::from_millis(DEFAULT_DEBOUNCE_MS)
        );
    }

    #[test]
    fn materialization_retry_delay_is_exponential_and_capped() {
        let base = Duration::from_secs(1);
        assert_eq!(retry_delay(base, 1), Duration::from_secs(1));
        assert_eq!(retry_delay(base, 2), Duration::from_secs(2));
        assert_eq!(retry_delay(base, 3), Duration::from_secs(4));
        assert_eq!(retry_delay(base, 4), Duration::from_secs(8));
        // 2^6 = 64s → 60s 封顶。
        assert_eq!(retry_delay(base, 7), MCP_SKILL_MATERIALIZATION_RETRY_MAX);
        assert_eq!(retry_delay(base, 32), MCP_SKILL_MATERIALIZATION_RETRY_MAX);
        assert_eq!(
            retry_delay(base, u32::MAX),
            MCP_SKILL_MATERIALIZATION_RETRY_MAX
        );
    }

    #[test]
    fn skill_uri_for_diagnostic_strips_scheme_and_strips_query_fragment_userinfo() {
        assert_eq!(
            skill_uri_for_diagnostic("skill://eshop/greeter"),
            "eshop/greeter"
        );
        // query/fragment 不得进入诊断（脱敏 choke point 对去 scheme 文本不再处理）。
        assert_eq!(
            skill_uri_for_diagnostic("skill://eshop/greeter?token=SECRET#frag"),
            "eshop/greeter"
        );
        // userinfo 形态 fail-closed。
        assert_eq!(
            skill_uri_for_diagnostic("skill://alice:pw@host/greeter"),
            "<redacted>/greeter"
        );
        // 非 skill scheme：只剥离 query/fragment；残留 `://` 仍由脱敏 choke point 兜底。
        assert_eq!(skill_uri_for_diagnostic("other://x/y?z=1"), "other://x/y");
    }
}
