/*!
* 文件名: recovery.rs
* 作者: JQQ
* 创建日期: 2026/06/30
* 最后修改日期: 2026/06/30
* 版权: 2023 JQQ. All rights reserved.
* 依赖: serde_json, crate::settings::store, crate::skills::{staging,manifest,registry,home}
* 描述: Computer 治理状态启动恢复（从持久化 ledger 重建边界内派生态）非 CLI 收口（#95）
*       Non-CLI governance boot recovery (rebuild within-boundary derived state from ledgers).
*/

//! 治理启动恢复核心（**非 CLI**、ledger 驱动、additive、离线复用/严格离线、enabled 门控）/ governance boot recovery。
//!
//! 协议依据 / Protocol: a2c-smcp-protocol §9.x（plugin 生命周期）/ §10.x（marketplace 物化）；父 epic #93
//! 三层划分（配置根=构造期固定不可变；治理账本 + 派生注册表=边界内可变）。子任务 #95：补齐一条**目前不
//! 存在、且失跟踪**的能力——冷启动从持久化 ledger 重建治理状态。
//!
//! ## 为什么 ledger 驱动（而非 [`reconcile`](crate::settings::reconciler::reconcile)）
//!
//! 体系内有两条并行模型：
//! - **声明式**（settings.json 的 `extraKnownMarketplaces` + `enabledPlugins=true`）→ 由
//!   [`reconcile`](crate::settings::reconciler::reconcile) additive 对账消费。**用户手编**意图层，Rust runtime
//!   目前无写入方。
//! - **命令式**（[`install_plugin`](crate::settings::installer::install_plugin) 写 `installed_plugins.json`、
//!   [`add_marketplace`](crate::settings::lifecycle::add_marketplace) 写 `known_marketplaces.json`）→ #94
//!   Computer 级 lifecycle API 与 CLI 实际走的路径。
//!
//! 关键事实（v0.3.0，协议 §2.4）：install 与 enable 分离——install 写 `installedPlugins` **全局安装意图** +
//! 物化，**不**写 `enabledPlugins`、**不**激活；enable 才写 `enabledPlugins=true` 并激活。故 boot 活跃集 =
//! 「已安装（`installedPlugins` 意图）」∧「`enabledPlugins` 合并为 `true`」，与
//! [`reconcile`](crate::settings::reconciler::reconcile) 侧 `enabled_plugin_names_for`（`== true`）语义一致。
//! 本模块 install-set 取自 `installedPlugins` 意图（账本 `installed_plugins.json` 仅供 `installPath` 等
//! materialization 细节），复用 reconcile 的**后端原语**（[`stage_marketplace_skills`](crate::skills::staging::stage_marketplace_skills) /
//! [`load_bundled_servers`] / store），**不**重写后端、**不**经 `reconcile()` 入口。
//!
//! ## 恢复语义（#95 范围）
//!
//! 1. **enabled 门控（v0.3.0 翻转）**：plugin 为「boot-active」⟺ 在 `installedPlugins` 意图 且
//!    `enabledPlugins[pid] == true`（absent / `false` 均**不**激活——install 不再装即活跃）。故仅 install 未
//!    enable 的 plugin 处于惰性 `installed_disabled`，boot **不**重挂其 skills / server。这条门控也承接「boot
//!    **不得**复活 Sub-A(#94) 中 hook 失败已回滚的半装 plugin」：enable-rollback 落定 `enabledPlugins=false`
//!    → 不复活。（#94 enable-rollback **窄残窗**：回写 false 也失败 → 账本残留 `true` → 据账本视其为启用重挂，
//!    与持久化态一致，属可容忍降级，见 [`installer`](crate::settings::installer) enable 回滚注释。）
//! 2. **additive-only**：只增不删（不 prune/gc 孤儿——那是 §7.3 显式入口）。重复调用幂等。
//! 3. **离线复用 / 严格离线（#326 五/六轮）**：阶段一已存在 clone 树经离线清单/baseline + git 根校验后
//!    复用、**不触网**；既有 clone 校验不合法 → fail-closed（不改写/不触网）；仅 clone 树缺失才经 **guarded**
//!    `refresh_marketplace_clone` 尝试 clone/fetch（每 marketplace 一次，baseline/§5.14 清单名校验；失败降级）。
//!    阶段一·五账本重建**严格离线**：仅复用既有 catalog/外部 plugin 树，缺失/损坏 fail-fast，**不触网、不阻塞启动**。
//! 4. **降级铁律**（§7.2）：marketplace 源不可达 / clone 树缺失且 clone 失败 → 该 marketplace 入
//!    `failed_marketplaces` + WARN，**不**阻断恢复其余、**不**抛。治理状态文件的 strict 读失败（损坏/畸形
//!    JSON/记录）不伪装为 marketplace/plugin 失败，统一记入
//!    [`GovernanceRecoveryReport::store_read_failures`]（按 file 去重、不注入哨兵），文件保持原字节供修复重试。
//!
//! ## 阶段划分（锁纪律）/ Phases (lock discipline)
//!
//! 本模块提供**独立**入口，由 [`Computer`](crate::computer::Computer) 编排以**断开**潜在 ABBA：
//! - 阶段一 [`recover_marketplace_skills`]（持 `skill_registry` 写锁）：重挂 marketplace skills。
//! - 阶段一·五 [`rematerialize_missing_ledger_records`]（**不**持任何锁，纯 FS/git）：账本被外部删除后从
//!   `installedPlugins` 意图重建缺失的账本派生缓存（`installPath`），使阶段二得以解析 bundled server（§63）。
//! - 阶段二 [`collect_enabled_bundled_servers`]（**不**持任何锁，纯读 ledger + 解析）：产出待重挂的 bundled
//!   server 配置；调用方在**释放 skill 写锁后**经 [`McpInstallHooks`](crate::settings::installer::McpInstallHooks)
//!   逐个 `register_server`（client 拥有「如何物化」，SDK 决定「哪些」）。阶段分离避免「持 skill 写锁 →
//!   经 hooks 取 mcp_manager 锁」的相反序死锁（见 computer.rs `restage_mcp_skills` 锁序注释）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::mcp_clients::bundle_id::resolve_bundle_id;
use crate::mcp_clients::model::{BundleId, MCPServerConfig};
use crate::settings::installer::{materialize_plugin_record, PluginInstallError};
use crate::settings::reconciler::{
    declared_marketplaces, source_for_log, InstalledPlugins, InstalledPluginsIntent,
    REASON_SOURCE_CONFLICT,
};
use crate::settings::schema::{
    sanitized_marketplace_error, split_enabled_plugin_key, SettingsScope, SettingsValidationError,
    FIELD_EXTRA_KNOWN_MARKETPLACES,
};
use crate::settings::scope::EnvMap;
use crate::settings::store::{
    installed_plugins_intent_path, installed_plugins_path, known_marketplaces_path,
    load_installed_plugins_intent_strict, load_installed_plugins_strict_gc,
    load_known_marketplaces_strict,
};
use crate::skills::home::marketplace_skill_dir;
use crate::skills::manifest::load_bundled_servers;
use crate::skills::registry::SkillRegistry;
use crate::skills::staging::{
    dir_resolves_within, format_manifest_advisory,
    stage_marketplace_offline_or_clone_guarded_with_mode, DEFAULT_GIT_TIMEOUT,
};
use crate::skills::{compare_marketplace_sources, MarketplaceSourceRelation};

/// 治理状态文件严格读取失败（不冒充真实 marketplace/pid，也不向失败 Vec 注入内部哨兵）。
///
/// #326 七轮 🟡5：recover/rematerialize 的 strict 读失败直接落入本结构，调用方据此呈现/降级。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GovernanceStoreReadFailure {
    /// 读取失败的状态文件名（如 `installed_plugins_intent.json`）。
    pub file: String,
    /// token 级脱敏 + 控制字符清洗后的错误原因（保留正常诊断内容，如畸形记录 key/字段名）。
    pub reason: String,
}

// ===========================================================================
// 恢复报告 / Recovery report
// ===========================================================================
/// 声明面 source 与已注册 source 冲突（§5.14「同名不同源」validation 拒绝）/ declared-vs-registered conflict。
///
/// boot 恢复检测到声明面给**已注册名**换源时产生：**声明变更被拒**（不静默沿用）、但恢复仍按**注册 source**
/// 重建（旧能力保留）。**已存在 clone 树不 wipe、不按声明源重 clone**；clone 缺失时仍从注册 source
/// clone。换源须显式 remove + re-add（§5.14 ④）。
///
/// ⚠️ 字段只存**脱敏展示值**（git URL 的 userinfo / query / fragment 已剥离；账本是不可信输入），
/// **不可**用于身份比较——同源判定以原始 `source` 值为准。展示走 `known_git_source_for_display`
/// 单一权威：scp-like → `host:path`（去 userinfo、剥 query/fragment；#327 收敛 #295 的占位符限制），
/// 畸形或凭据形态显示为 `<redacted-git-source>` 占位符。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MarketplaceSourceConflict {
    /// 冲突的 marketplace 注册名 / marketplace registration name.
    pub marketplace: String,
    /// 已注册（保留生效）source 的脱敏展示值；scp-like → `host:path`，畸形 / 凭据形态 →
    /// `<redacted-git-source>` / redacted display of the registered (kept) source.
    pub registered_source_display: String,
    /// 声明面声明但被拒绝的 source 的脱敏展示值；scp-like → `host:path`，畸形 / 凭据形态 →
    /// `<redacted-git-source>` / redacted display of the declared (rejected) source.
    pub declared_source_display: String,
}

/// 被 settings 校验整条丢弃的非法 `extraKnownMarketplaces` 声明（#295 残余 / python#293 语义）。
///
/// 校验语义不变（非法条目照旧丢弃、不阻断启动）；本结构只让「有声明但非法」在恢复报告中可见。
/// 与 [`MarketplaceSourceConflict`] 正交：后者是**合法声明**给已注册名换源被拒；本结构是声明自身不可用
/// （typo / 缺 `source` / 非 git URL），恢复仍按注册源，二者不重复计数。
///
/// ⚠️ `field` / `reason` 已经过脱敏（Git URL 凭据剥离）与控制字符清洗；`field` 保留
/// `extraKnownMarketplaces.` 前缀，便于用户定位配置。`source_path` 为产生该错误的 settings 文件（可空）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MarketplaceDeclarationError {
    /// 来源 scope（user / project / local / flag / policy）/ owning settings scope.
    pub scope: SettingsScope,
    /// 被丢弃声明的 marketplace 名（已脱敏）；顶层字段类型错误等无法定位单条时为 `None`。
    ///
    /// 与 python#293 的 `marketplace / scope / reason` 契约对齐，消费方无需解析 `field`。
    pub marketplace: Option<String>,
    /// 点路径（如 `extraKnownMarketplaces.my-mp.source.url`）；marketplace 名段已脱敏。
    pub field: String,
    /// 校验失败原因（已脱敏 + 控制字符清洗）/ sanitized validation reason.
    pub reason: String,
    /// 产生该错误的 settings 文件路径（可空）/ originating settings file, if known.
    pub source_path: Option<String>,
}

/// 一次 [`recover_marketplace_skills`] + MCP 重挂的结果（观测 + 测试信号）/ Boot recovery report。
///
/// `remounted_servers` 由编排方（[`Computer`](crate::computer::Computer)）在第二阶段填充——本模块的
/// [`recover_marketplace_skills`] 仅产出 skills 维度，`remounted_servers` 留空。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GovernanceRecoveryReport {
    /// **marketplace clone 树存在（可达）故已尝试重挂**的启用 plugin id（`<plugin>@<mp>`）/ attempted plugins。
    ///
    /// #325 六次复审 🟡7：recovery 使用结构化 stage 结果——**路径守卫拒绝 / clone 失败 / 清单不可读
    /// 均 fail-closed**（回滚本次 registry 快照、计入 [`failed_marketplaces`](Self::failed_marketplaces)、
    /// 不报 restored）。仅健康 stage（clone 可达且清单可读）的 pid 才计入此处；**`restored_skills` 才是
    /// 已注册 skill 的权威清单**（亦含合法但无 SKILL.md、仅带 bundled server 的 plugin → 不在 restored_skills
    /// 但在此）。
    pub restored_plugins: Vec<String>,
    /// 本次重新注册的全部 marketplace SKILL 名（**已注册 skill 的权威清单**）/ all SKILL names re-registered。
    pub restored_skills: Vec<String>,
    /// 经 hooks 成功重挂的 bundled MCP server 名（编排方第二阶段填充）/ bundled servers remounted via hooks。
    pub remounted_servers: Vec<String>,
    /// 源不可达 / clone 树缺失且 clone 失败的 marketplace（降级、未恢复其 skills）/ degraded marketplaces。
    pub failed_marketplaces: Vec<String>,
    /// 显式 `enabledPlugins=false` 故**刻意跳过**的已装 plugin id（不复活）/ deliberately-skipped disabled。
    pub skipped_disabled: Vec<String>,
    /// 声明面给已注册 marketplace 换源、**声明变更被拒**的冲突项（§5.14；#295）/ rejected declared source changes。
    ///
    /// 与 [`failed_marketplaces`](Self::failed_marketplaces) 正交，勿混用：`failed_marketplaces` 是「源不可达、
    /// skills 未恢复」的降级；本字段是「声明被拒、旧注册仍按注册源恢复（旧能力 active）」——**不进入 degraded**。
    pub marketplace_source_conflicts: Vec<MarketplaceSourceConflict>,
    /// settings 校验阶段被整条丢弃的非法 `extraKnownMarketplaces` 声明（#295 残余 / python#293 语义）。
    ///
    /// 与 [`marketplace_source_conflicts`](Self::marketplace_source_conflicts) 正交、不重复计数；
    /// 不改变校验丢弃语义、不进入 degraded。由编排方（`Computer::reconcile_governance`）从
    /// `ResolvedSettings.errors` 填充；直接调用 [`recover_marketplace_skills`] 时恒空（该入口拿到的
    /// `declared` 已过校验）。
    ///
    /// ⚠️ 语义为**实例解析视图**（user/project/local/flag/policy），但 **`SettingsScope::Flag` 的校验
    /// 错误不进本字段**（v0.5.1 #248 合入后）：CLI 启动边界已单独打印 flag 校验错误，此处过滤防重复；
    /// WARN 日志仍记录全量（含 Flag），非 CLI 嵌入方可直接调用 `resolve_settings` 取全量校验错误。
    /// `reconcile_governance(declared=Some(...))` 的 overlay 可能已过滤，本字段不据此重算。
    pub marketplace_declaration_errors: Vec<MarketplaceDeclarationError>,
    /// 账本缺记录、从 `installedPlugins` 意图**重物化派生缓存成功**的 enabled plugin id（§63）/ rebuilt from intent。
    pub rematerialized_plugins: Vec<String>,
    /// 账本缺记录但**重物化失败**（源不可达等）的 enabled plugin id（降级、未阻断其余）/ degraded rematerialize。
    pub failed_rematerialize: Vec<String>,
    /// recovery / rematerialize 严格读取治理状态文件失败（fail-closed；文件保持原字节不变）/
    /// strict governed-store read failures encountered during recovery.
    pub store_read_failures: Vec<GovernanceStoreReadFailure>,
    /// #165 Option B：project-origin `enabledPlugins=true` 激活、回落审批门 PENDING 故**未挂载**的 bundled
    /// server（编排方第二阶段填充）/ project-enabled bundled servers held PENDING (not auto-mounted).
    ///
    /// 仅 `enabledPlugins` **来源 scope = `Project`**（入 git、随仓库分发）的 bundled server 落此（协议 §5 item 10
    /// 条件化 / 指南 §2.2）；受信 scope（user/local/flag/policy）激活的保持免批准直挂。TOFU：用户批准一次 →
    /// 写 local scope → 下次 reconcile origin 变 local（受信）→ 直挂、不再入此列表。
    ///
    /// ⚠️ 仅 `reconcile_governance(Some(hooks), _)` 路径填充（阶段二执行）；boot_up（`hooks=None`）阶段二整段
    /// 跳过 → 此字段恒空。查询待批准列表请用
    /// [`Computer::list_pending_bundled_approvals`](crate::computer::Computer::list_pending_bundled_approvals)
    /// （独立现算）。
    pub pending_bundled_servers: Vec<BundledServerRecord>,
}

/// 记录一条治理状态 strict 读失败（按 file 去重；reason 走 token 级 `sanitize_settings_reason` 保留正常
/// 错误结构；不写入 failed_marketplaces/failed_rematerialize）。
fn push_store_read_failure(
    report: &mut GovernanceRecoveryReport,
    file: &str,
    error: &crate::settings::store::SettingsStoreError,
) {
    if report.store_read_failures.iter().any(|f| f.file == file) {
        return;
    }
    report.store_read_failures.push(GovernanceStoreReadFailure {
        file: file.to_string(),
        reason: crate::settings::redaction::sanitize_settings_reason(&error.to_string()),
    });
}

/// 存储错误路径 → 治理数据文件名（含 `.lock` 旁车映射回所属数据文件）。
fn store_file_name_for_path(home: &Path, env: Option<&EnvMap>, path: &Path) -> &'static str {
    let matches = |data: &Path| {
        if path == data {
            return true;
        }
        let Some(parent) = data.parent() else {
            return false;
        };
        let Some(name) = data.file_name() else {
            return false;
        };
        let mut lock_name = name.to_os_string();
        lock_name.push(".lock");
        path.parent() == Some(parent) && path.file_name() == Some(lock_name.as_os_str())
    };
    let candidates = [
        (
            "known_marketplaces.json",
            known_marketplaces_path(Some(home), env),
        ),
        (
            "installed_plugins_intent.json",
            installed_plugins_intent_path(Some(home), env),
        ),
        (
            "installed_plugins.json",
            installed_plugins_path(Some(home), env),
        ),
    ];
    for (file, data) in candidates {
        if matches(&data) {
            return file;
        }
    }
    "governance-state"
}

/// 记录来自 PluginInstallError::Store 的治理状态**读损坏**（按错误路径映射文件名，含 lock 旁车；
/// 不归因 plugin pid）。
fn push_store_failure_from_path(
    report: &mut GovernanceRecoveryReport,
    home: &Path,
    env: Option<&EnvMap>,
    error: &crate::settings::store::SettingsStoreError,
) {
    let path = match error {
        crate::settings::store::SettingsStoreError::Lock { path, .. }
        | crate::settings::store::SettingsStoreError::Io { path, .. } => path,
    };
    let file = store_file_name_for_path(home, env, path);
    push_store_read_failure(report, file, error);
}

/// 是否属于 strict 读损坏（decode/结构/schema InvalidData）；写失败/锁失败不算。
fn store_error_is_corrupt_read(error: &crate::settings::store::SettingsStoreError) -> bool {
    matches!(
        error,
        crate::settings::store::SettingsStoreError::Io { source, .. }
            if source.kind() == std::io::ErrorKind::InvalidData
    )
}

/// 从 settings 校验错误中筛出 `extraKnownMarketplaces` 声明错误并脱敏 / collect declaration errors.
///
/// 只读纯函数：不改变校验语义（非法条目仍在校验期被丢弃）。`validate_settings` 出口已对同类错误
/// 统一脱敏；本函数再经 [`sanitized_marketplace_error`] 处理一次（幂等），覆盖手工构造的错误。
pub(crate) fn marketplace_declaration_errors(
    errors: &[SettingsValidationError],
) -> Vec<MarketplaceDeclarationError> {
    errors
        .iter()
        .filter_map(sanitize_marketplace_declaration_error)
        .collect()
}

/// 单条 settings 校验错误 → 脱敏 DTO；非 `extraKnownMarketplaces` 字段返回 `None`。
///
/// CLI 的所有校验错误呈现面（`format_settings_errors`）也复用它，保证 `settings show/get`、
/// boot 批准流程、治理重挂 flag 错误打印与新恢复报告使用**同一脱敏口径**。
pub(crate) fn sanitize_marketplace_declaration_error(
    error: &SettingsValidationError,
) -> Option<MarketplaceDeclarationError> {
    let sanitized = sanitized_marketplace_error(error)?;
    Some(MarketplaceDeclarationError {
        scope: sanitized.scope,
        marketplace: declaration_marketplace(&sanitized.field, &sanitized.reason),
        field: sanitized.field,
        reason: sanitized.reason,
        source_path: sanitized.source_path,
    })
}

/// 从脱敏后的字段路径解析 marketplace 名（`extraKnownMarketplaces.<name>[.source*|.autoUpdate]`）。
///
/// 名称非法时校验器只记 `<name>`（无后缀），此时**整个剩余段**就是名称——不能按后缀启发式切分
/// （非法名本身可能是 `acme.source.url`）。合法名的字段才剥离已知完整后缀（最长优先）。
/// 无法解析（顶层字段类型错误）返回 `None`。
fn declaration_marketplace(field: &str, reason: &str) -> Option<String> {
    let rest = field
        .strip_prefix(FIELD_EXTRA_KNOWN_MARKETPLACES)?
        .strip_prefix('.')?;
    if reason.starts_with("marketplace name must be strict kebab") {
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    let name = [".source.url", ".source.type", ".source", ".autoUpdate"]
        .iter()
        .find_map(|suffix| rest.strip_suffix(suffix))
        .unwrap_or(rest);
    (!name.is_empty()).then(|| name.to_string())
}

// ===========================================================================
// enabled 门控 / Enabled gating
// ===========================================================================
/// plugin 启用维度门控：`enabledPlugins[pid] == true`（v0.3.0 翻转）/ enabled gate。
///
/// v0.3.0（协议 §2.4）：install 与 enable 分离后 install **不**写 `enabledPlugins`，故 **absent = 未启用**
/// （惰性 `installed_disabled`），`false` 亦不启用，仅显式 `true` 才激活——与 reconcile 侧
/// [`enabled_plugin_names_for`](crate::settings::reconciler) 的 `== true` 一致。boot 活跃集 =「已安装
/// （`installedPlugins` 意图）」∧ 本 gate。存量 v0.2.x 账本（无 flag）经 boot 一次性迁移回填
/// `enabledPlugins=true`，不受本翻转影响（见 [`Computer::boot_up`](crate::computer::Computer)）。
///
/// ⚠️ `declared` 的**完整性由调用方负责**：仅当启用旗所在 scope 已并入 `declared` 才生效。#98 后 project/local
/// 层来自**进程 cwd**——写在**非进程-cwd 的 project/local scope** 的 `enabledPlugins=true` 可能不在 `declared`
/// 内 → 此处误判为未启用。跨重启可靠启用应写 user scope（见
/// [`Computer::reconcile_governance`](crate::computer::Computer::reconcile_governance) 调用方须知）。
#[must_use]
fn plugin_enabled(declared: &Map<String, Value>, pid: &str) -> bool {
    matches!(
        declared
            .get("enabledPlugins")
            .and_then(|plugins| plugins.get(pid)),
        Some(Value::Bool(true))
    )
}

/// #165 Option B：激活该 plugin 的最高 scope（按优先级），用于 bundled server 审批门分叉 / enable origin scope.
///
/// `enabledPlugins` 三态合并（协议 §2.4）：absent=无意见、true=启用、false=显式禁用。逐 scope（低→高）
/// 检查**原始层**：遇 `false` → 被显式禁用 → 重置 origin=`None`；遇 `true` → 该 scope 是当前激活来源 → 继续
/// 查更高 scope 覆盖。返回**最后一个 `true` 的 scope**（即最高激活 scope）；全 absent / 最高非-absent 为 `false`
/// → `None`。镜像 Python `_plugin_enable_origin`（双端逐字一致）。
///
/// **审批门分叉**（协议 §5 item 10 条件化 / 指南 §2.2）：`Some(Project)` → bundled server 回落审批门 PENDING；
/// 受信 scope（`User`/`Local`/`Flag`/`Policy`）→ 免批准。**不读账本名集**（#131 F8 判据②）——判据纯来自
/// `enabledPlugins` 的 per-scope 原始层。
#[must_use]
pub fn plugin_enabled_origin(
    scope_layers: &[(SettingsScope, Map<String, Value>)],
    pid: &str,
) -> Option<SettingsScope> {
    let mut origin: Option<SettingsScope> = None;
    for (scope, layer) in scope_layers {
        let Some(enabled) = layer.get("enabledPlugins").and_then(Value::as_object) else {
            continue;
        };
        match enabled.get(pid) {
            Some(Value::Bool(false)) => origin = None, // 显式禁用覆盖一切（更高 scope 的 true 也会被再后的 false 清）
            Some(Value::Bool(true)) => origin = Some(*scope),
            _ => {} // absent / 非 bool → 无意见，保留当前 origin
        }
    }
    origin
}

// ===========================================================================
// 阶段一：marketplace skills 重挂 / Phase 1: restage marketplace skills
// ===========================================================================
/// 从 ledger 重挂**已装且启用**的 marketplace plugin skills（additive、离线复用优先、降级）/ Restage skills。
///
/// 读 `installedPlugins` 意图 + `known_marketplaces.json`（marketplace git 源）；按 marketplace 分组启用
/// plugin，逐 marketplace 经 `stage_marketplace_offline_or_clone_guarded`（已有 clone 离线校验合法则复用、
/// 不合法 fail-closed；仅缺失 clone 走 guarded `refresh_marketplace_clone`；`plugin_filter = 启用 plugin 名`、
/// `recorder = None`）重挂。enabled 门控见模块文档。
///
/// **声明面换源检测（#295，§5.14）**：`declared` 中的 `extraKnownMarketplaces` 与 `known_marketplaces`
/// 的注册 source 比对；给已注册名换源者**拒绝声明变更**、记入
/// [`GovernanceRecoveryReport::marketplace_source_conflicts`]，恢复仍按注册 source（旧能力保留）。
/// ⚠️ 调用方传入的 `declared` 需含 `extraKnownMarketplaces` 才会产生该诊断；只传 `enabledPlugins`
/// 时换源声明仍被忽略且不报告。
///
/// **持锁契约**：调用方持 `skill_registry` 写锁传入 `&mut SkillRegistry`；本函数内 stage 含 git await，写锁
/// 跨 await（与 install/enable/refresh 同构，boot 期无并发故安全）。MCP server 重挂**不**在此（见
/// [`collect_enabled_bundled_servers`]），以便调用方释放写锁后再经 hooks 重挂、断开 ABBA。
///
/// **幂等**：`stage_marketplace_skills` 以 register-or-update 重挂同名 skill；重复调用结果一致。
pub async fn recover_marketplace_skills(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    declared: &Map<String, Value>,
) -> GovernanceRecoveryReport {
    let (report, _) =
        recover_marketplace_skills_with_mode(registry, home, env, declared, false, true).await;
    report
}

/// 单条 marketplace 源冲突的结构化 WARN（`reason=marketplace_source_conflict`，#327）。
///
/// 直接调用 [`recover_marketplace_skills`] 时由恢复流程逐条发出；编排方
/// `Computer::reconcile_governance` 传入 `log_conflicts=false` 并经冲突集签名去重后调用本函数
/// （抑制 boot_up + remount 的重复 WARN）。
pub(crate) fn warn_marketplace_source_conflict(
    marketplace: &str,
    registered_source: &str,
    declared_source: &str,
) {
    tracing::warn!(
        marketplace = %marketplace,
        reason = REASON_SOURCE_CONFLICT,
        registered_source = %registered_source,
        declared_source = %declared_source,
        "recover: declared marketplace source rejected (§5.14, keeping registered source; \
         remove + re-add the marketplace to switch sources)"
    );
}

/// [`recover_marketplace_skills`] 内部模式（#326 十一轮 🟡2）：`offline_no_clone=true` 供 boot preflight
/// 失败后的只读 recovery 使用——缺 clone 直接记 `failed_marketplaces`，不触网 clone、不创建目录/写盘；
/// `log_conflicts` 控制源冲突 WARN 是否由本函数逐条发出（编排方去重场景传 `false`，#327）。
///
/// 返回 `(report, conflict_fingerprints)`：指纹含原始 source 哈希（userinfo/query 变化也算冲突变化），
/// 仅供编排方做 WARN 去重签名（不落入报告、不落日志，#327）。
pub(crate) async fn recover_marketplace_skills_with_mode(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    declared: &Map<String, Value>,
    offline_no_clone: bool,
    log_conflicts: bool,
) -> (GovernanceRecoveryReport, Vec<String>) {
    let mut report = GovernanceRecoveryReport::default();
    let mut conflict_fingerprints: Vec<String> = Vec::new();
    // install-set 取自 `installedPlugins` 意图（v0.3.0 权威）；#326 六轮：intent/known 均 strict 读，
    // 损坏不改名 `.corrupt-`、不静默空写——记入 store_read_failures + WARN，fail-closed。
    let intent = match load_installed_plugins_intent_strict(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            tracing::error!(
                error = %e,
                "recover: installed_plugins_intent.json strict read failed; skipping marketplace recovery"
            );
            push_store_read_failure(&mut report, "installed_plugins_intent.json", &e);
            return (report, Vec::new());
        }
    };
    let known = match load_known_marketplaces_strict(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            tracing::error!(
                error = %e,
                "recover: known_marketplaces.json strict read failed; skipping marketplace recovery"
            );
            push_store_read_failure(&mut report, "known_marketplaces.json", &e);
            return (report, Vec::new());
        }
    };
    // 按 marketplace 分组启用 plugin（保意图首见顺序）：mp → (启用 plugin 名集, 启用 pid 列表)。
    let mut by_marketplace: IndexMap<String, (HashSet<String>, Vec<String>)> = IndexMap::new();

    for pid in &intent.installed_plugins {
        let Some((plugin, marketplace)) = split_enabled_plugin_key(pid) else {
            // 非法 key / 本地-only → 非 marketplace plugin，恢复不涉及。
            continue;
        };
        if !plugin_enabled(declared, pid) {
            report.skipped_disabled.push(pid.clone());
            continue;
        }
        let bucket = by_marketplace.entry(marketplace.to_string()).or_default();
        bucket.0.insert(plugin.to_string());
        bucket.1.push(pid.clone());
    }

    // ==== §5.14 / #295：声明面换源检测 ==================================================
    // boot 恢复按**注册 source** 重建旧运行态（= 保留旧能力）；声明面给已注册名换源属 §5.14「同名不同源
    // 注册」→ **拒绝声明变更**并结构化报告（不静默沿用旧源），恢复动作保持不变。
    // 检测范围 = declared ∩ known **全量**（不只 enabled 分组——reconcile() 当前无生产调用点，
    // disabled-only 的声明冲突否则无人报告）。同源判定与 #272 注册面一致：`Same` 才算同源，
    // `Unverifiable`（含写法不同 / 形态非法）一律 fail-closed 视为冲突。`reconcile()` 已统一到
    // 同一谓词（#267），两条入口对「可证明等价写法」的裁决一致。
    for (name, decl) in &declared_marketplaces(declared) {
        let Some(record) = known.marketplaces.get(name) else {
            // 未注册的声明 → 非「同名不同源」，归 reconcile 的 missing 分支（boot 不 clone 新源）。
            continue;
        };
        let declared_source = decl.get("source").cloned().unwrap_or(Value::Null);
        if compare_marketplace_sources(&record.source, &declared_source)
            == MarketplaceSourceRelation::Same
        {
            continue;
        }
        let registered_display = source_for_log(&record.source);
        let declared_display = source_for_log(&declared_source);
        if log_conflicts {
            warn_marketplace_source_conflict(name, &registered_display, &declared_display);
        }
        // #327 去重指纹：展示值 + 原始 source 的哈希（仅内存比较，不落报告 / 日志 / Debug——
        // 原始值可能含 userinfo/query 凭据）。
        conflict_fingerprints.push(format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
            name,
            registered_display,
            declared_display,
            smcp::utils::hash::sha256_hex(record.source.to_string().as_bytes()),
            smcp::utils::hash::sha256_hex(declared_source.to_string().as_bytes()),
        ));
        report
            .marketplace_source_conflicts
            .push(MarketplaceSourceConflict {
                marketplace: name.clone(),
                registered_source_display: registered_display,
                declared_source_display: declared_display,
            });
    }

    for (marketplace, (plugin_names, pids)) in &by_marketplace {
        let Some(record) = known.marketplaces.get(marketplace) else {
            // 已装 plugin 但 marketplace 不在 known_marketplaces（账本失配 / 已 prune）→ 降级、不恢复。
            tracing::warn!(
                marketplace = %marketplace,
                "recover: installed plugin's marketplace missing from known_marketplaces, skipped"
            );
            report.failed_marketplaces.push(marketplace.clone());
            continue;
        };
        let auto_update = record
            .extra
            .get("autoUpdate")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let snapshot = registry.clone();
        // #326 五/六/十一/十二轮：已有 clone 统一离线校验（清单/baseline/git 根）；不合法 fail-closed；
        // 缺失 clone 仅非 offline_no_clone 时才走 guarded refresh_marketplace_clone。offline_no_clone
        // 模式下传 guarded stage 与 inner（防 TOCTOU/目录消失后仍 clone），缺失目录返回结构化失败。
        let staged = stage_marketplace_offline_or_clone_guarded_with_mode(
            marketplace,
            &record.source,
            record.manifest_name_baseline.as_deref(),
            auto_update,
            registry,
            home,
            plugin_names,
            DEFAULT_GIT_TIMEOUT,
            env,
            None,
            offline_no_clone,
        )
        .await;
        // #325 五次复审 🟡7：stage 守卫拒绝 / clone 失败 / 清单不可读必须 fail-closed——不得把空
        // 返回当健康上报 restored（不写账本/意图，recovery 报告 failed）；回滚部分注册。
        if let Some(failure) = &staged.failure {
            *registry = snapshot;
            tracing::error!(
                marketplace = %marketplace,
                error = %failure,
                "recover: marketplace staging guard/precondition failed; skipping (fail-closed)"
            );
            report.failed_marketplaces.push(marketplace.clone());
            continue;
        }
        if let Some(line) = format_manifest_advisory(
            "recover",
            marketplace,
            &staged.advisory,
            staged.applied_baseline.as_deref(),
        ) {
            tracing::warn!(
                marketplace = %marketplace,
                applied_baseline = ?staged.applied_baseline,
                advisory = %line,
                "recover: legacy manifest-name advisory"
            );
        }
        let names = staged.registered;
        let failed_plugins = staged.failed_plugins;

        // 降级判定（对齐 reconcile）：stage 吞错降级 → clone 树仍缺失即视为失败（源不可达 / 缺失且 clone 失败）。
        if !marketplace_skill_dir(home, marketplace, &[]).exists() {
            tracing::warn!(
                marketplace = %marketplace,
                "recover: marketplace clone unreachable/missing, degraded (boot not blocked)"
            );
            report.failed_marketplaces.push(marketplace.clone());
            continue;
        }
        // #326 十二轮 🟡5：per-plugin 失败不得计入 restored_plugins（并入 failed_rematerialize 诊断）。
        for pid in pids {
            let plugin = split_enabled_plugin_key(pid.as_str())
                .map(|(plugin, _)| plugin)
                .unwrap_or(pid.as_str());
            if failed_plugins.iter().any(|failed| failed == plugin) {
                report.failed_rematerialize.push(pid.clone());
            } else {
                report.restored_plugins.push(pid.clone());
            }
        }
        report.restored_skills.extend(names);
    }

    (report, conflict_fingerprints)
}

// ===========================================================================
// 阶段二输入：待重挂 bundled server 记录采集 / Phase 2 input: bundled servers to remount
// ===========================================================================
/// 一条**已启用 plugin 派生的 bundled MCP server** 恢复记录（携完整归属）/ one enabled bundled MCP server。
///
/// 对标 Python `a2c_smcp/computer/settings/recovery.py::BundledServerRecord`（严格同构：字段
/// `plugin_id` / `plugin` / `marketplace` / `install_path` / `config`）。既是 boot 第二阶段经 hooks 重挂的
/// 输入，也是 [`Computer::list_mcp_servers_with_metadata`](crate::computer::Computer::list_mcp_servers_with_metadata)
/// 归属推导的**唯一**来源：归属为 ledger + manifest 的纯函数输出（protocol v0.2.3 §4.8.3——意图 + resolved
/// location + manifest 重推导，每次 boot 可复现），**不**依赖任何调用方持有的内存 ownership map。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundledServerRecord {
    /// plugin id：`<plugin>@<marketplace>` / plugin id。
    pub plugin_id: String,
    /// plugin 名（pid `@` 前段；本地-only 记录 = 整个 pid）/ plugin name。
    pub plugin: String,
    /// marketplace 名（pid `@` 后段；本地-only 记录留空）/ marketplace name。
    pub marketplace: String,
    /// plugin 物化落点（bundled server 从此解析）/ install path。
    pub install_path: PathBuf,
    /// bundled MCP server 配置 / bundled MCP server config。
    pub config: MCPServerConfig,
}

/// 采集**已装且启用** plugin 的 bundled MCP server 记录（供调用方经 hooks 重挂 / 归属查询）/ Collect bundled servers。
///
/// 从每条 [`InstalledPluginRecord`](crate::settings::reconciler::InstalledPluginRecord) 的 `installPath`
/// 重解析 [`load_bundled_servers`]（与 [`enable_plugin`](crate::settings::installer::enable_plugin) 同源、
/// 不重 clone）。enabled 门控同 [`recover_marketplace_skills`]：`enabledPlugins=false` 的 plugin **不**采集
/// （其 server 保持下线，含已回滚的半装 plugin）。跨 plugin / scope 按 server 名去重（首见保留）。每条结果携
/// 完整归属（[`BundledServerRecord`]），供 `list_mcp_servers_with_metadata` 直接映射 `managedBy=plugin`。
///
/// **无锁、纯读**：不持任何 Registry / manager 锁；调用方在释放 skill 写锁后逐个 `register_server`，避免
/// 「skill 写锁 → mcp_manager 锁」相反序死锁。解析失败 → WARN 跳过该 plugin（降级、不阻断）。
///
/// 快照调用方应改用 `collect_enabled_bundled_servers_with_accounts`，复用同一次 strict 读取的
/// intent/ledger account（保证同一快照投影与诊断同源、不二次读文件）。
#[must_use]
pub fn collect_enabled_bundled_servers(
    home: &Path,
    env: Option<&EnvMap>,
    declared: &Map<String, Value>,
) -> Vec<BundledServerRecord> {
    // 权威 install-set = `installedPlugins` 意图；账本仅供 installPath / bundled 细节。
    // #326 六/七/八轮：intent/ledger strict 只读（known 不参与本采集）；ledger 用 strict_gc 允许手编非标准
    // key，但畸形记录值仍整文件 fail-closed（不逐 key 跳过）。
    let intent = match load_installed_plugins_intent_strict(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            tracing::error!(
                error = %e,
                "recover: installed_plugins_intent.json strict read failed; skipping bundled server collection"
            );
            return Vec::new();
        }
    };
    let installed = match load_installed_plugins_strict_gc(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            tracing::error!(
                error = %e,
                "recover: installed_plugins.json strict read failed; skipping bundled server collection"
            );
            return Vec::new();
        }
    };
    collect_enabled_bundled_servers_with_accounts(home, &intent, &installed, declared)
}

/// #326 十二轮 🟡7：用调用方已 strict 读取的 intent/ledger account 投影 bundled servers，
/// 避免 snapshot 二次读文件导致同一快照投影与诊断不一致。
pub(crate) fn collect_enabled_bundled_servers_with_accounts(
    home: &Path,
    intent: &InstalledPluginsIntent,
    installed: &InstalledPlugins,
    declared: &Map<String, Value>,
) -> Vec<BundledServerRecord> {
    let mut seen: HashSet<BundleId> = HashSet::new();
    let mut out: Vec<BundledServerRecord> = Vec::new();

    for (pid, records) in &installed.plugins {
        // 不在安装意图的账本记录 = 陈旧派生缓存（已 uninstall / 待 gc），忽略。
        if !intent.installed_plugins.contains(pid) {
            continue;
        }
        if !plugin_enabled(declared, pid) {
            continue;
        }
        // pid = `<plugin>@<marketplace>`；非法/手编非标准 key / 本地-only 记录**跳过**——与同文件
        // recover_marketplace_skills 及 Python `collect_enabled_bundled_servers` 一致；strict_gc 让单个非法
        // key 不致使整份账本失败（#326 六轮）。
        let Some((plugin, marketplace)) = split_enabled_plugin_key(pid) else {
            continue;
        };
        for rec in records {
            let Some(install_path) = rec.install_path.as_deref().filter(|s| !s.is_empty()) else {
                continue;
            };
            // #325 五次复审 🔴4：账本 installPath 读取前先过路径边界守卫（symlink/越界 → 拒绝读取
            // 盘外 bundled server 配置）。
            if !dir_resolves_within(Path::new(install_path), home) {
                tracing::warn!(
                    plugin = %pid,
                    "recover: installPath escapes SKILL Home or is symlink; skipping bundled servers"
                );
                continue;
            }
            match load_bundled_servers(Path::new(install_path)) {
                Ok(servers) => {
                    for cfg in servers {
                        // no-double-open：按 `bundle_id` first-wins 去重（协议 0.3.0，rust-sdk#117）。bundled
                        // config 未 render，无名 server 的 fallback 摘要基于未注入 inputs 的连接身份——对 collect
                        // 自身的去重内部自洽即可（manager 注册期会以 rendered config 再次按 bundle_id 去重兜底）。
                        if seen.insert(resolve_bundle_id(&cfg)) {
                            out.push(BundledServerRecord {
                                plugin_id: pid.clone(),
                                plugin: plugin.to_string(),
                                marketplace: marketplace.to_string(),
                                install_path: PathBuf::from(install_path),
                                config: cfg,
                            });
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        plugin = %pid,
                        error = %e,
                        "recover: failed to parse bundled servers, skipped"
                    );
                }
            }
        }
    }
    out
}

// ===========================================================================
// 阶段一·五：账本派生缓存补全（§63 账本删除无损）/ Phase 1.5: rebuild ledger from intent
// ===========================================================================
/// 账本删除/损坏后从 `installedPlugins` 意图**重物化缺失的账本派生缓存**（conformance §63）/ Rebuild missing ledger records。
///
/// v0.3.0 权威模型：`installedPlugins` 意图是「已安装」唯一权威，账本 `installed_plugins.json` 是可从意图重建的
/// 派生缓存。skills 恢复（[`recover_marketplace_skills`]）已不依赖账本，但 bundled MCP server 恢复
/// （[`collect_enabled_bundled_servers`]）仍需账本记录的 `installPath`。故账本被外部删除后，「意图有 enabled pid
/// 但账本无记录」的 plugin 其 bundled server 会静默丢失。本函数补齐这一步：遍历意图，为 enabled 且账本缺记录的
/// marketplace plugin 调 [`materialize_plugin_record`] 重建，之后 `collect` / 归属查询即可重现。
///
/// **门控**（与 phase 1 / phase 2 同构）：仅 `<plugin>@<marketplace>`（本地-only 无 bundled 归属恢复）且
/// `enabledPlugins[pid] == true` 才重建；账本已有**非空 `installPath`** 记录则跳过（幂等 + 自愈）。
///
/// **降级铁律**（§7.2）：单个 plugin 重物化失败（源不可达 / manifest 畸形）→ 记入
/// [`failed_rematerialize`](GovernanceRecoveryReport::failed_rematerialize) + WARN，**不 panic、不阻断其余**。
///
/// **无锁、严格离线（#326 五轮）**：不持任何 Registry / manager 锁；`materialize_plugin_record` 仅复用既有
/// catalog/外部 plugin 树并做离线清单/baseline 校验，**不 clone/fetch、不触网**；缺失/损坏 fail-fast 记入
/// `failed_rematerialize`（不逐 pid 阻塞启动）。编排方（[`Computer::reconcile_governance`](crate::computer::Computer::reconcile_governance)）
/// 在 phase 1 释放 skill 写锁后、phase 2 之前调用（断开 ABBA）。
pub async fn rematerialize_missing_ledger_records(
    home: &Path,
    env: Option<&EnvMap>,
    // #139：**不再** gate on `enabledPlugins`（保留形参仅为签名稳定，故 `_`）——见下方循环内注释。
    _declared: &Map<String, Value>,
    report: &mut GovernanceRecoveryReport,
) {
    // 权威 install-set = `installedPlugins` 意图；单次账本快照供「已有记录」判定（逐 pid 只写自身、pid 唯一 →
    // 快照跨迭代无 staleness）。#326 六/八/九轮：known/intent/ledger 严格只读（ledger strict_gc 允许手编非标准
    // key，但 malformed record value 仍整文件 fail-closed，不逐 key 跳过）——损坏不算「无记录」，也不得
    // loose 改名/空写；先一次性收集三文件 strict 读失败（按 file 去重）后直接返回，避免逐 pid 归因。
    let known_result = load_known_marketplaces_strict(Some(home), env);
    let intent_result = load_installed_plugins_intent_strict(Some(home), env);
    let installed_result = load_installed_plugins_strict_gc(Some(home), env);
    let mut store_read_failed = false;
    if let Err(e) = &known_result {
        tracing::error!(
            error = %e,
            "recover: known_marketplaces.json strict read failed; skipping ledger rematerialization"
        );
        push_store_read_failure(report, "known_marketplaces.json", e);
        store_read_failed = true;
    }
    if let Err(e) = &intent_result {
        tracing::error!(
            error = %e,
            "recover: installed_plugins_intent.json strict read failed; skipping ledger rematerialization"
        );
        push_store_read_failure(report, "installed_plugins_intent.json", e);
        store_read_failed = true;
    }
    if let Err(e) = &installed_result {
        tracing::error!(
            error = %e,
            "recover: installed_plugins.json strict read failed; skipping ledger rematerialization"
        );
        push_store_read_failure(report, "installed_plugins.json", e);
        store_read_failed = true;
    }
    if store_read_failed {
        return;
    }
    let (Ok(_known), Ok(intent), Ok(installed)) = (known_result, intent_result, installed_result)
    else {
        return;
    };
    let intent = intent.account;
    let installed = installed.account;

    for pid in &intent.installed_plugins {
        // 仅合法 marketplace plugin 恢复归属（非法 key / 本地-only 跳过，与 collect/recover 同构）。
        if split_enabled_plugin_key(pid).is_none() {
            continue;
        }
        // #139：**不** gate on enabled——`installed_disabled` 也重建账本**派生缓存**（物化 ≠ 激活：
        // `materialize_plugin_record` 只 clone + 读 manifest + 写账本，**不** stage skills、**不** mount server；
        // 激活仍由后续 enabled 门控的 skills/mount 路径负责）。对齐 python `recover_marketplace_skills`
        // （`needs_materialize` 按账本完好度、非 enabled 判定）+ 协议 §4.9「账本删除无损」（对 disabled 亦无损）。
        // ⚠️ 旧 gate 在 #139 whole-record-drop 迁移下会让「disabled + 旧格式 + bundled」插件账本永失、
        // `plugin enable` 谎报「未安装」不可复原（隔离复审逮到的回归）。
        // 账本已有非空 installPath 记录 → 派生缓存健在，无需重建（幂等）。
        let has_usable_record = installed.plugins.get(pid).is_some_and(|recs| {
            recs.iter()
                .any(|r| r.install_path.as_deref().is_some_and(|s| !s.is_empty()))
        });
        if has_usable_record {
            continue;
        }
        // 从意图重物化派生缓存（严格离线复用既有树；不触网；失败降级、不阻断其余）。
        match materialize_plugin_record(pid, home, env, DEFAULT_GIT_TIMEOUT).await {
            Ok(_) => {
                tracing::info!(plugin = %pid, "recover: rebuilt ledger record from installedPlugins intent (§63)");
                report.rematerialized_plugins.push(pid.clone());
            }
            Err(PluginInstallError::Store(e)) if store_error_is_corrupt_read(&e) => {
                // #326 八轮/九轮：仅读损坏归 store_read_failures（不伪装为 plugin 物化失败）；损坏 fail-closed
                // 停止后续 pid。
                tracing::error!(
                    plugin = %pid,
                    error = %e,
                    "recover: rematerialize hit governed state read corruption; recording store failure and stopping"
                );
                push_store_failure_from_path(report, home, env, &e);
                return;
            }
            Err(PluginInstallError::Store(e)) => {
                // #326 九轮 🟡9：写/锁失败归 rematerialize 失败（逐 pid 降级继续），不报 governance read failed。
                let file = match &e {
                    crate::settings::store::SettingsStoreError::Lock { path, .. }
                    | crate::settings::store::SettingsStoreError::Io { path, .. } => {
                        store_file_name_for_path(home, env, path)
                    }
                };
                tracing::warn!(
                    plugin = %pid,
                    file,
                    error = %e,
                    "recover: rematerialize write/lock failed (degraded, continuing)"
                );
                report.failed_rematerialize.push(pid.clone());
            }
            Err(e) => {
                tracing::warn!(plugin = %pid, error = %e, "recover: rematerialize ledger record failed (degraded, non-blocking)");
                report.failed_rematerialize.push(pid.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // 注意（#94 教训）：本模块是**非 CLI** 层，测试**不得**依赖 cli-gated 的 `crate::cli::commands::test_env`，
    // 否则 `cargo test-ws`（默认特性、无 cli）将无法编译，反噬「GUI 无需 cli feature」目标。ledger 落 `home`
    // 内、`enabledPlugins` 经显式构造的 `declared` map 注入，故全 hermetic（`env = None`）。
    use super::*;
    use crate::settings::installer::{install_plugin, InstallOptions};
    use crate::settings::store::update_known_marketplaces;
    use crate::skills::staging::stage_marketplace_skills as stage;
    use crate::skills::MarketplaceStageOptions;
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tracing::instrument::WithSubscriber;

    // ---- 日志捕获（结构化 WARN 断言）/ captured logs ---------------------------
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn contents(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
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

    /// `(捕获器, subscriber)`：`fut.with_subscriber(sub).await` 后读 [`CapturedLogs::contents`]。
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

    fn git(args: &[&str], cwd: &Path) {
        let out = Command::new("git")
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

    /// 构造 marketplace 源 git 仓库（audit plugin：1 skill + 1 bundled server）→ 返回 git source。
    fn build_source_repo(repo: &Path) -> Value {
        build_source_repo_with_desc(repo, "review code")
    }

    /// 指定 SKILL 描述的 marketplace 源仓库（多源用例区分内容归属）/ marketplace repo with custom desc。
    fn build_source_repo_with_desc(repo: &Path, desc: &str) -> Value {
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name": "acme", "plugins": [{"name": "audit", "source": "./plugins/audit"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: code-review\ndescription: {desc}\n---\nbody"),
        )
        .unwrap();
        let sd = repo.join("plugins/audit/mcp-servers");
        fs::create_dir_all(&sd).unwrap();
        fs::write(
            sd.join("audit-mcp.json"),
            r#"{"type":"stdio","name":"audit-mcp","server_parameters":{"command":"node"}}"#,
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        json!({"type": "git", "url": format!("file://{}", repo.display())})
    }

    /// 预 clone catalog + 写 known_marketplaces + install audit@acme（命令式 ledger 落盘）→ 返回 (home, source)。
    /// 模拟「重启前」治理态：ledger 已写，但**新进程 registry 为空**。
    async fn setup_installed(tmp: &TempDir) -> (PathBuf, Value) {
        let repo = tmp.path().join("repo");
        let source = build_source_repo(&repo);
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // 预 clone catalog（throwaway registry）：install 要求 catalog 已存在。
        let mut throwaway = SkillRegistry::new();
        stage(
            "acme",
            &source,
            &mut throwaway,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        let src_clone = source.clone();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: src_clone,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();

        // install audit@acme（ledger-only，hooks=None）：写 installed_plugins.json。
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions::default(),
            None,
        )
        .await
        .unwrap();
        (home, source)
    }

    // ---- 冷启动恢复 happy path（installed ∧ enabledPlugins==true）--------------------
    #[tokio::test]
    async fn recover_restages_enabled_installed_plugin() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;

        // 模拟重启：全新空 registry + declared 显式启用 audit@acme（v0.3.0：absent 不再默认启用）。
        let mut fresh = SkillRegistry::new();
        let declared = declared_enabled(&["audit@acme"]);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.restored_plugins, vec!["audit@acme".to_string()]);
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        assert!(report.failed_marketplaces.is_empty());
        assert!(report.skipped_disabled.is_empty());
        assert!(fresh.resolve("audit:code-review").is_some(), "skill 应恢复");

        // 幂等：再调一次结果一致、不重复。
        let report2 = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert_eq!(report2.restored_plugins, vec!["audit@acme".to_string()]);
        assert_eq!(
            report2.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        assert!(fresh.resolve("audit:code-review").is_some());
    }

    // ---- enabledPlugins=false → 不复活（含已回滚半装 plugin 的核心门控）-------------
    #[tokio::test]
    async fn recover_skips_disabled_plugin_does_not_revive() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;

        let mut fresh = SkillRegistry::new();
        let declared = json!({"enabledPlugins": {"audit@acme": false}})
            .as_object()
            .unwrap()
            .clone();
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert!(report.restored_plugins.is_empty(), "禁用 plugin 不恢复");
        assert!(report.restored_skills.is_empty());
        assert_eq!(report.skipped_disabled, vec!["audit@acme".to_string()]);
        assert!(
            fresh.resolve("audit:code-review").is_none(),
            "禁用 plugin 的 skill 不应被复活"
        );

        // bundled server 采集亦跳过禁用 plugin。
        let servers = collect_enabled_bundled_servers(&home, None, &declared);
        assert!(
            servers.is_empty(),
            "禁用 plugin 的 bundled server 不应被采集"
        );
    }

    // ---- bundled server 采集（启用）----------------------------------------------
    #[tokio::test]
    async fn collect_returns_enabled_bundled_servers() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;

        let declared = declared_enabled(&["audit@acme"]);
        let servers = collect_enabled_bundled_servers(&home, None, &declared);
        let names: Vec<&str> = servers.iter().map(|r| r.config.name()).collect();
        assert_eq!(names, vec!["audit-mcp"]);
        // 归属为 ledger 纯函数输出（§4.8.3）：pid `audit@acme` → plugin/marketplace 分段。
        let rec = &servers[0];
        assert_eq!(rec.plugin_id, "audit@acme");
        assert_eq!(rec.plugin, "audit");
        assert_eq!(rec.marketplace, "acme");
    }

    // ---- #165 Option B：plugin_enabled_origin（激活来源 scope 推回）------------------
    #[test]
    fn plugin_enabled_origin_picks_highest_activating_scope() {
        // 构造 per-scope 原始层（vec 序 = 低→高优先级 user<project<local<flag<policy）。
        fn layers(spec: &[(&str, &str)]) -> Vec<(SettingsScope, Map<String, Value>)> {
            spec.iter()
                .map(|(s, raw)| {
                    let mut m = Map::new();
                    m.insert(
                        "enabledPlugins".to_string(),
                        serde_json::from_str(raw).unwrap(),
                    );
                    (parse_scope(s), m)
                })
                .collect()
        }
        fn parse_scope(s: &str) -> SettingsScope {
            match s {
                "user" => SettingsScope::User,
                "project" => SettingsScope::Project,
                "local" => SettingsScope::Local,
                "flag" => SettingsScope::Flag,
                "policy" => SettingsScope::Policy,
                _ => unreachable!(),
            }
        }

        // 仅 project 启用 → Project（→ bundled 回落审批门 PENDING）。
        assert_eq!(
            plugin_enabled_origin(
                &layers(&[("project", r#"{"audit@acme":true}"#)]),
                "audit@acme"
            ),
            Some(SettingsScope::Project)
        );
        // user 启用 → User（受信，免批准）。
        assert_eq!(
            plugin_enabled_origin(&layers(&[("user", r#"{"audit@acme":true}"#)]), "audit@acme"),
            Some(SettingsScope::User)
        );
        // project=true 且更高 local=true 覆盖 → Local（受信，免批准）。
        // ⚠️ issue #165 正文曾误把 Local 归 PENDING——协议 §2.2 + Python #182 一致：Local 受信。以协议为准。
        assert_eq!(
            plugin_enabled_origin(
                &layers(&[
                    ("project", r#"{"audit@acme":true}"#),
                    ("local", r#"{"audit@acme":true}"#)
                ]),
                "audit@acme"
            ),
            Some(SettingsScope::Local)
        );
        // project=true 但更高 policy=false → None（显式禁用覆盖一切，plugin 不活跃）。
        assert_eq!(
            plugin_enabled_origin(
                &layers(&[
                    ("project", r#"{"audit@acme":true}"#),
                    ("policy", r#"{"audit@acme":false}"#)
                ]),
                "audit@acme"
            ),
            None
        );
        // project=false（显式禁用）→ None。
        assert_eq!(
            plugin_enabled_origin(
                &layers(&[("project", r#"{"audit@acme":false}"#)]),
                "audit@acme"
            ),
            None
        );
        // 全 absent → None（未启用）。
        assert_eq!(
            plugin_enabled_origin(&layers(&[("user", "{}")]), "audit@acme"),
            None
        );
    }

    // ---- §63：账本删除后从 installedPlugins 意图重建 bundled server（#104）----------
    #[tokio::test]
    async fn rematerialize_rebuilds_bundled_server_after_ledger_deleted() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let declared = declared_enabled(&["audit@acme"]);

        // 前置：账本在 → collect 有 audit-mcp。
        assert_eq!(
            collect_enabled_bundled_servers(&home, None, &declared).len(),
            1,
            "前置：账本在时应有 1 个 bundled server"
        );

        // 删账本（模拟外部删除/损坏）——`installedPlugins` 意图仍在。
        fs::remove_file(crate::settings::store::installed_plugins_path(
            Some(&home),
            None,
        ))
        .unwrap();
        // 缺口现状：collect 从（已删）账本取不到 installPath → 空。
        assert!(
            collect_enabled_bundled_servers(&home, None, &declared).is_empty(),
            "缺口现状：删账本后 collect 为空"
        );

        // §63 重建：从意图重物化账本派生缓存。
        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut report).await;
        assert_eq!(
            report.rematerialized_plugins,
            vec!["audit@acme".to_string()],
            "enabled plugin 的账本记录应被重建"
        );
        assert!(report.failed_rematerialize.is_empty());

        // 重建后 collect 重现 bundled server + 归属（恢复不受影响）。这三段归属字段正是
        // `Computer::list_mcp_servers_with_metadata` 的 `plugin_ownership` 纯映射输入（§4.8.3：
        // `managedBy=Plugin{marketplace,plugin,plugin_id}`），故归属重现由此确定性传递（inventory 层归属映射
        // 因 Computer 无 settings 注入 seam 无法 hermetic 断言，按项目惯例在 collect 层覆盖）。
        let servers = collect_enabled_bundled_servers(&home, None, &declared);
        let names: Vec<&str> = servers.iter().map(|r| r.config.name()).collect();
        assert_eq!(names, vec!["audit-mcp"], "重建后 bundled server 应重现");
        assert_eq!(servers[0].plugin_id, "audit@acme");
        assert_eq!(servers[0].plugin, "audit");
        assert_eq!(servers[0].marketplace, "acme");
    }

    // ---- §63 降级：catalog 从未 clone（严格离线 fail-fast，不 clone/不触网）→ failed_rematerialize、不 panic、不阻断（#104/#326）----
    #[tokio::test]
    async fn rematerialize_degrades_when_catalog_missing() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // 意图有 enabled pid，但无账本、无 catalog clone、known_marketplaces 指向不存在 repo。
        let bad = format!("file://{}/nonexistent-repo", tmp.path().display());
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": bad}),
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        seed_intent(&home, &["audit@acme"]);

        let declared = declared_enabled(&["audit@acme"]);
        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut report).await;

        assert_eq!(
            report.failed_rematerialize,
            vec!["audit@acme".to_string()],
            "不可达 → 降级记入 failed_rematerialize"
        );
        assert!(report.rematerialized_plugins.is_empty());
        // 未重建 → collect 仍空（不 panic、不阻断）。
        assert!(collect_enabled_bundled_servers(&home, None, &declared).is_empty());
    }

    // ---- §63 降级：catalog 在但 plugin 根缺失（locate 期失败，非缺失 catalog 前置）→ failed_rematerialize（#104）----
    #[tokio::test]
    async fn rematerialize_degrades_when_plugin_root_missing() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let declared = declared_enabled(&["audit@acme"]);

        // 删账本 + 删 catalog 内 plugin 源子树：catalog/known_marketplaces 仍在 → 过 catalog 前置 + manifest +
        // find_entry，但 `locate_plugin_root` 解析出的 plugin 根非目录 → 真正的 locate 期 Err（区别于 catalog 未 clone）。
        fs::remove_file(crate::settings::store::installed_plugins_path(
            Some(&home),
            None,
        ))
        .unwrap();
        let plugin_root = marketplace_skill_dir(&home, "acme", &[]).join("plugins/audit");
        fs::remove_dir_all(&plugin_root).unwrap();

        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut report).await;
        assert_eq!(
            report.failed_rematerialize,
            vec!["audit@acme".to_string()],
            "plugin 根缺失 → locate 期降级"
        );
        assert!(report.rematerialized_plugins.is_empty());
        assert!(collect_enabled_bundled_servers(&home, None, &declared).is_empty());
    }

    // ---- §63/#139：disabled plugin 账本删后**也重建派生缓存**（物化 ≠ 激活，对齐 python）--------------
    // 推翻旧 `rematerialize_skips_disabled_plugin`（#104 惰性 gate 与 python 分叉；#139 whole-record-drop
    // 迁移下该 gate 会让 disabled 旧格式插件账本永失、`plugin enable` 谎报「未安装」）。
    #[tokio::test]
    async fn rematerialize_rebuilds_disabled_plugin_ledger_but_not_active_139() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        fs::remove_file(crate::settings::store::installed_plugins_path(
            Some(&home),
            None,
        ))
        .unwrap();

        // declared 未启用 audit@acme（absent = 未启用）。
        let declared = Map::new();
        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut report).await;

        // 账本派生缓存**重建**（installed_disabled 也重建，§4.9 删除无损）——记录回来、可查询、可 enable。
        assert_eq!(
            report.rematerialized_plugins,
            vec!["audit@acme".to_string()],
            "disabled plugin 的账本记录 MUST 重建（物化 ≠ 激活）"
        );
        assert!(report.failed_rematerialize.is_empty());
        let installed = crate::settings::store::load_installed_plugins(Some(&home), None).account;
        assert!(
            installed.plugins.contains_key("audit@acme"),
            "重建后账本含该 pid（可查询/可 enable）"
        );
        // 但**未激活**：collect_enabled_bundled_servers 仍空（激活由 enabled 门控，rematerialize 不 stage/mount）。
        assert!(
            collect_enabled_bundled_servers(&home, None, &declared).is_empty(),
            "物化 ≠ 激活：disabled plugin 的 bundled server 不进活跃集"
        );
    }

    // ---- §63：重建幂等（已有非空 installPath 记录则跳过，#104）------------------------
    #[tokio::test]
    async fn rematerialize_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let declared = declared_enabled(&["audit@acme"]);
        fs::remove_file(crate::settings::store::installed_plugins_path(
            Some(&home),
            None,
        ))
        .unwrap();

        // 首次重建。
        let mut r1 = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut r1).await;
        assert_eq!(r1.rematerialized_plugins, vec!["audit@acme".to_string()]);

        // 再次调用：账本已有非空 installPath 记录 → 跳过、不重复重建。
        let mut r2 = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut r2).await;
        assert!(r2.rematerialized_plugins.is_empty(), "已有记录 → 幂等跳过");
        assert!(r2.failed_rematerialize.is_empty());
        // collect 仍正常。
        assert_eq!(
            collect_enabled_bundled_servers(&home, None, &declared).len(),
            1
        );
    }

    // ---- 降级铁律：marketplace 源不可达 / clone 树缺失 → failed、不 panic、不阻断 -----
    #[tokio::test]
    async fn recover_degrades_when_marketplace_unreachable() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // 写一个指向不存在 repo 的 known_marketplaces + installed_plugins（无 clone 树）。
        let bad = format!("file://{}/nonexistent-repo", tmp.path().display());
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": bad}),
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins(
            move |file| {
                file.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::reconciler::InstalledPluginRecord::default()],
                );
            },
            Some(&home),
            None,
        )
        .unwrap();

        seed_intent(&home, &["audit@acme"]);
        let mut fresh = SkillRegistry::new();
        let declared = declared_enabled(&["audit@acme"]);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.failed_marketplaces, vec!["acme".to_string()]);
        assert!(report.restored_plugins.is_empty());
        assert!(report.restored_skills.is_empty());
        assert!(fresh.is_empty(), "不可达源不入 registry");
    }

    // ---- 已装 plugin 的 marketplace 不在 known_marketplaces → 降级 ----------------
    #[tokio::test]
    async fn recover_degrades_when_marketplace_record_absent() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        // 仅写 installed_plugins，known_marketplaces 空（账本失配）。
        crate::settings::store::update_installed_plugins(
            move |file| {
                file.account.plugins.insert(
                    "audit@ghost".to_string(),
                    vec![crate::settings::reconciler::InstalledPluginRecord::default()],
                );
            },
            Some(&home),
            None,
        )
        .unwrap();

        seed_intent(&home, &["audit@ghost"]);
        let mut fresh = SkillRegistry::new();
        let declared = declared_enabled(&["audit@ghost"]);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert_eq!(report.failed_marketplaces, vec!["ghost".to_string()]);
        assert!(report.restored_plugins.is_empty());
    }

    // ---- 空 home（无 ledger）→ 空报告、不 panic ----------------------------------
    #[tokio::test]
    async fn recover_empty_home_is_noop() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let mut fresh = SkillRegistry::new();
        let declared = Map::new();
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert_eq!(report, GovernanceRecoveryReport::default());
        assert!(collect_enabled_bundled_servers(&home, None, &declared).is_empty());
    }

    // ==== #295：声明面换源 → 拒绝声明变更、仍按注册源恢复旧能力、结构化报告 ==========

    /// declared 视图附加 `extraKnownMarketplaces` 声明 / attach a marketplace declaration。
    fn declared_with_marketplace(
        mut declared: Map<String, Value>,
        name: &str,
        source: Value,
    ) -> Map<String, Value> {
        let mut entry = Map::new();
        entry.insert("source".to_string(), source);
        let mut mps = Map::new();
        mps.insert(name.to_string(), Value::Object(entry));
        declared.insert("extraKnownMarketplaces".to_string(), Value::Object(mps));
        declared
    }

    /// 期望的脱敏展示值 / expected redacted display for a source url。
    fn display_of(source: &Value) -> String {
        // #327：与生产冲突展示同口径（`source_for_log` → known display）。
        crate::settings::reconciler::source_for_log(source)
    }

    /// #267：只筛 `extraKnownMarketplaces` 声明错误；前缀保留、子串脱敏、控制字符清洗。
    #[test]
    fn marketplace_declaration_errors_filter_redact_and_scrub() {
        let secret = "https://user:PW_SECRET@example.com/repo.git";
        let errors = vec![
            SettingsValidationError {
                scope: SettingsScope::User,
                field: "enabledPlugins.good@mp".to_string(),
                reason: "unrelated".to_string(),
                source_path: None,
            },
            SettingsValidationError {
                scope: SettingsScope::Project,
                field: format!("extraKnownMarketplaces.{secret}.source.url"),
                reason: format!("malformed git url: {secret}"),
                source_path: Some("/tmp/settings.json".to_string()),
            },
            SettingsValidationError {
                scope: SettingsScope::User,
                field: "extraKnownMarketplaces.evil\u{202E}gnp.exe\u{2028}FAKE".to_string(),
                reason: "expected object, got array\nFAKE_LINE\u{1b}[31m\u{202E}REV".to_string(),
                source_path: None,
            },
        ];
        let got = marketplace_declaration_errors(&errors);
        assert_eq!(got.len(), 2, "非 marketplace 字段必须被过滤：{got:?}");
        assert_eq!(got[0].scope, SettingsScope::Project);
        assert!(
            got[0].field.starts_with("extraKnownMarketplaces."),
            "前缀必须保留：{:?}",
            got[0].field
        );
        assert!(!got[0].field.contains("PW_SECRET"), "{:?}", got[0].field);
        assert!(!got[0].reason.contains("PW_SECRET"), "{:?}", got[0].reason);
        assert_eq!(got[0].source_path.as_deref(), Some("/tmp/settings.json"));
        // 结构化 marketplace 名（python#293 契约）：已脱敏、无需消费方解析 field。
        let name = got[0].marketplace.as_deref().expect("marketplace name");
        assert!(name.contains("example.com"), "{name:?}");
        assert!(!name.contains("PW_SECRET"), "{name:?}");
        // 字段侧同样清洗：bidi 覆写 / 行分隔 / 换行 / ESC 全部替换为空格。
        assert!(
            got[1].field.starts_with("extraKnownMarketplaces."),
            "{:?}",
            got[1].field
        );
        let evil_name = got[1].marketplace.as_deref().expect("marketplace name");
        for needle in ['\u{202E}', '\u{2028}', '\n', '\u{1b}'] {
            assert!(
                !got[1].field.contains(needle),
                "field 未清洗 {needle:?}：{:?}",
                got[1].field
            );
            assert!(
                !got[1].reason.contains(needle),
                "reason 未清洗 {needle:?}：{:?}",
                got[1].reason
            );
            assert!(
                !evil_name.contains(needle),
                "marketplace 未清洗 {needle:?}：{evil_name:?}"
            );
        }
        // 单条入口与非 marketplace 返回 None 亦钉死（CLI 共享口径）。
        assert!(sanitize_marketplace_declaration_error(&errors[0]).is_none());
        assert!(sanitize_marketplace_declaration_error(&errors[2]).is_some());
        // 顶层字段类型错误无法定位单条 marketplace → None。
        let top_level = SettingsValidationError {
            scope: SettingsScope::User,
            field: "extraKnownMarketplaces".to_string(),
            reason: "expected object, got array".to_string(),
            source_path: None,
        };
        assert_eq!(
            sanitize_marketplace_declaration_error(&top_level)
                .expect("top-level declaration error")
                .marketplace,
            None
        );
        // 非法名恰好形如 `acme.source.url`：名称错误 reason 分支 → 整个剩余段是名称（不按后缀切分）。
        let dotted_invalid = SettingsValidationError {
            scope: SettingsScope::User,
            field: "extraKnownMarketplaces.acme.source.url".to_string(),
            reason: "marketplace name must be strict kebab (1-64)".to_string(),
            source_path: None,
        };
        assert_eq!(
            sanitize_marketplace_declaration_error(&dotted_invalid)
                .expect("invalid-name declaration error")
                .marketplace
                .as_deref(),
            Some("acme.source.url")
        );
        // 合法名的 source.url 错误仍剥离已知后缀。
        let valid_source = SettingsValidationError {
            scope: SettingsScope::User,
            field: "extraKnownMarketplaces.acme.source.url".to_string(),
            reason: "malformed git url".to_string(),
            source_path: None,
        };
        assert_eq!(
            sanitize_marketplace_declaration_error(&valid_source)
                .expect("valid-name declaration error")
                .marketplace
                .as_deref(),
            Some("acme")
        );
    }

    #[tokio::test]
    async fn recover_declared_source_change_keeps_registered_source() {
        let tmp = TempDir::new().unwrap();
        let (home, source_a) = setup_installed(&tmp).await;
        // 另一个可 clone 的仓库（不同 URL / 不同内容）：若被误用，clone 与描述都会变。
        let source_b = build_source_repo_with_desc(&tmp.path().join("repo-b"), "from B");

        // 哨兵：冲突不得 wipe 旧 clone 树（只读不删）。
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        fs::write(clone_dir.join("SENTINEL"), b"keep").unwrap();

        let mut fresh = SkillRegistry::new();
        let declared =
            declared_with_marketplace(declared_enabled(&["audit@acme"]), "acme", source_b.clone());
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        // 声明变更被拒 → 结构化冲突（脱敏展示值），不混入 failed（旧能力已恢复，非降级）。
        assert_eq!(
            report.marketplace_source_conflicts,
            vec![MarketplaceSourceConflict {
                marketplace: "acme".to_string(),
                registered_source_display: display_of(&source_a),
                declared_source_display: display_of(&source_b),
            }]
        );
        assert!(report.failed_marketplaces.is_empty());
        assert_eq!(report.restored_plugins, vec!["audit@acme".to_string()]);
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        // 旧能力：内容仍是注册源 A。
        assert_eq!(
            fresh.resolve("audit:code-review").unwrap().description,
            "review code"
        );
        // 旧物化：clone 树未被 wipe / 未换源（仍是 A 的内容；哨兵仍在）。
        assert!(
            clone_dir.join("SENTINEL").exists(),
            "声明冲突不得 wipe 旧 clone 树"
        );
        let skill_md = clone_dir.join("plugins/audit/skills/code-review/SKILL.md");
        assert!(fs::read_to_string(skill_md)
            .unwrap()
            .contains("review code"));
    }

    /// 关键变异杀：clone 丢失时恢复必须从**注册源**重 clone（而非声明源）。
    ///
    /// clone 存在时 `stage_marketplace_skills`（refresh=false）只复用旧树、不校验 source，
    /// 「stage 误用声明源」的变异在 clone 存在用例下不可见，故必须删树复跑。
    #[tokio::test]
    async fn recover_conflict_reclones_from_registered_source_when_clone_missing() {
        let tmp = TempDir::new().unwrap();
        let (home, _source_a) = setup_installed(&tmp).await;
        let source_b = build_source_repo_with_desc(&tmp.path().join("repo-b"), "from B");
        // 模拟旧物化丢失（clone 树被删）：恢复应从账本注册源重 clone。
        fs::remove_dir_all(marketplace_skill_dir(&home, "acme", &[])).unwrap();

        let mut fresh = SkillRegistry::new();
        let declared =
            declared_with_marketplace(declared_enabled(&["audit@acme"]), "acme", source_b);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
        // 来自注册源 A（不是被拒绝的声明源 B）。
        assert_eq!(
            fresh.resolve("audit:code-review").unwrap().description,
            "review code"
        );
        let skill_md = marketplace_skill_dir(&home, "acme", &[])
            .join("plugins/audit/skills/code-review/SKILL.md");
        let content = fs::read_to_string(skill_md).unwrap();
        assert!(content.contains("review code"));
        assert!(!content.contains("from B"), "不得从被拒声明源 clone");
    }

    #[tokio::test]
    async fn recover_same_declared_source_reports_no_conflict() {
        let tmp = TempDir::new().unwrap();
        let (home, source_a) = setup_installed(&tmp).await;

        let mut fresh = SkillRegistry::new();
        let declared =
            declared_with_marketplace(declared_enabled(&["audit@acme"]), "acme", source_a);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert!(report.marketplace_source_conflicts.is_empty());
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
    }

    /// 检测范围含「已注册但从未安装」：intent 无任何 pid 也须报告声明冲突、且零恢复。
    #[tokio::test]
    async fn recover_known_but_uninstalled_marketplace_reports_source_conflict() {
        let tmp = TempDir::new().unwrap();
        let source_a = build_source_repo(&tmp.path().join("repo"));
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        // catalog 物化 + 写 known（**不** install：installedPlugins 意图为空）。
        let mut throwaway = SkillRegistry::new();
        stage(
            "acme",
            &source_a,
            &mut throwaway,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        let src_clone = source_a.clone();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: src_clone,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        let source_b = build_source_repo_with_desc(&tmp.path().join("repo-b"), "from B");

        let mut fresh = SkillRegistry::new();
        let declared = declared_with_marketplace(Map::new(), "acme", source_b);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        assert!(report.failed_marketplaces.is_empty());
        assert!(report.restored_plugins.is_empty());
        assert!(report.restored_skills.is_empty());
        assert!(fresh.is_empty());
    }

    /// 同源判定经 canonicalize（trim）：等价写法不报冲突——钉 #272 谓词（杀「严格 JSON 相等」变异）。
    #[tokio::test]
    async fn recover_equivalent_declared_source_reports_no_conflict() {
        let tmp = TempDir::new().unwrap();
        let (home, source_a) = setup_installed(&tmp).await;
        let padded = json!({
            "type": "git",
            "url": format!("  {}  ", source_a["url"].as_str().unwrap()),
        });

        let mut fresh = SkillRegistry::new();
        let declared = declared_with_marketplace(declared_enabled(&["audit@acme"]), "acme", padded);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert!(report.marketplace_source_conflicts.is_empty());
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
    }

    #[tokio::test]
    async fn recover_undeclared_marketplace_reports_no_conflict() {
        let tmp = TempDir::new().unwrap();
        let (home, _source_a) = setup_installed(&tmp).await;

        let mut fresh = SkillRegistry::new();
        // 无 `extraKnownMarketplaces` 键（纯命令式 add 的常态）→ 无从冲突。
        let declared = declared_enabled(&["audit@acme"]);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert!(report.marketplace_source_conflicts.is_empty());
        assert_eq!(
            report.restored_skills,
            vec!["audit:code-review".to_string()]
        );
    }

    /// 检测范围为 declared ∩ known 全量：plugin 全 disabled（不 stage）也须报告声明冲突。
    #[tokio::test]
    async fn recover_disabled_only_marketplace_still_reports_source_conflict() {
        let tmp = TempDir::new().unwrap();
        let (home, _source_a) = setup_installed(&tmp).await;
        let source_b = build_source_repo_with_desc(&tmp.path().join("repo-b"), "from B");

        let mut fresh = SkillRegistry::new();
        // 无 enabledPlugins → pid 落 skipped_disabled，不 stage；但声明冲突仍须可见。
        let declared = declared_with_marketplace(Map::new(), "acme", source_b);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        assert_eq!(
            report.marketplace_source_conflicts[0].marketplace,
            "acme".to_string()
        );
        assert_eq!(report.skipped_disabled, vec!["audit@acme".to_string()]);
        assert!(report.restored_skills.is_empty());
        assert!(fresh.is_empty());
    }

    /// 声明条目缺 `source` 键 → 声明 = Null，无法证明同源 → fail-closed 记冲突（对齐 #294）。
    #[tokio::test]
    async fn recover_conflict_fail_closed_when_declared_source_missing() {
        let tmp = TempDir::new().unwrap();
        let (home, _source_a) = setup_installed(&tmp).await;

        let mut fresh = SkillRegistry::new();
        let mut declared = declared_enabled(&["audit@acme"]);
        declared.insert("extraKnownMarketplaces".to_string(), json!({ "acme": {} }));
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.marketplace_source_conflicts.len(), 1);
    }

    /// 报告字段只存脱敏展示值：URL 内嵌 userinfo 不得经字段 / Debug 泄露。
    #[tokio::test]
    async fn recover_conflict_display_is_redacted() {
        let tmp = TempDir::new().unwrap();
        let (home, _source_a) = setup_installed(&tmp).await;

        let mut fresh = SkillRegistry::new();
        let secret = json!({"type": "git", "url": "https://user:sekret@example.com/acme.git"});
        let declared = declared_with_marketplace(declared_enabled(&["audit@acme"]), "acme", secret);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        let conflict = &report.marketplace_source_conflicts[0];
        for shown in [
            &conflict.declared_source_display,
            &conflict.registered_source_display,
        ] {
            assert!(!shown.contains("sekret"), "凭据泄露：{shown}");
            assert!(!shown.contains('@'), "userinfo 未剥离：{shown}");
        }
        assert!(
            !format!("{report:?}").contains("sekret"),
            "Debug 输出不得含凭据"
        );
    }

    /// #327：冲突展示对 scp-like 源恢复 `host:path`（去 userinfo/query/fragment；畸形或凭据形态
    /// 仍占位符），外部可区分不同 scp-like 源（收敛 #295 残留 3）。
    #[tokio::test]
    async fn recover_conflict_scp_like_display_shows_host_and_path() {
        let tmp = TempDir::new().unwrap();
        let (home, _source_a) = setup_installed(&tmp).await;

        let mut fresh = SkillRegistry::new();
        let declared = declared_with_marketplace(
            declared_enabled(&["audit@acme"]),
            "acme",
            json!({"type": "git", "url": "deploy-token@example.com:acme/other.git?token=QUERY#FRAG"}),
        );
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        let conflict = &report.marketplace_source_conflicts[0];
        assert_eq!(
            conflict.declared_source_display, "example.com:acme/other.git",
            "scp-like 展示应去 userinfo/query/fragment 并保留 host:path"
        );
        assert!(!conflict.declared_source_display.contains("deploy-token"));
        assert!(conflict.registered_source_display.starts_with("file://"));

        // 嵌凭据形态的 scp-like 仍 fail-closed 占位。
        let mut fresh = SkillRegistry::new();
        let declared = declared_with_marketplace(
            declared_enabled(&["audit@acme"]),
            "acme",
            json!({"type": "git", "url": "git@example.com:acme/alice:pw@host/repo.git"}),
        );
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        assert_eq!(
            report.marketplace_source_conflicts[0].declared_source_display,
            crate::settings::redaction::REDACTED_GIT_SOURCE
        );
    }

    /// 双侧脱敏 + 结构化 WARN：注册侧（账本，不可信输入）与声明侧带凭据 URL 都必须脱敏；
    /// WARN 必须携 `reason=marketplace_source_conflict` 供统一检索。
    #[tokio::test]
    async fn recover_conflict_redacts_both_sides_and_warn_is_structured() {
        let tmp = TempDir::new().unwrap();
        let (home, _source_a) = setup_installed(&tmp).await;
        // 覆盖账本：注册侧（不可信输入）与声明侧都带 userinfo 凭据。
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({
                            "type": "git",
                            "url": "https://reg-user:reg-sekret@example.com/acme.git"
                        }),
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();

        let mut fresh = SkillRegistry::new();
        let declared = declared_with_marketplace(
            declared_enabled(&["audit@acme"]),
            "acme",
            json!({"type": "git", "url": "https://dec-user:dec-sekret@example.com/other.git"}),
        );
        let (logs, subscriber) = capture_subscriber();
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared)
            .with_subscriber(subscriber)
            .await;

        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        let conflict = &report.marketplace_source_conflicts[0];
        for shown in [
            &conflict.registered_source_display,
            &conflict.declared_source_display,
        ] {
            assert!(!shown.contains("sekret"), "凭据泄露：{shown}");
            assert!(!shown.contains('@'), "userinfo 未剥离：{shown}");
        }
        assert!(!format!("{report:?}").contains("sekret"), "Debug 泄露");

        let text = logs.contents();
        assert!(
            text.contains("marketplace_source_conflict"),
            "WARN 缺结构化 reason：{text}"
        );
        assert!(text.contains("recover:"), "WARN 消息前缀缺失：{text}");
        assert!(!text.contains("sekret"), "tracing 日志不得含凭据：{text}");
    }

    /// 冲突 + 注册源不可达（clone 丢失且源仓库已删）→ conflict 与 failed 并存、不 panic。
    #[tokio::test]
    async fn recover_conflict_when_registered_source_unreachable() {
        let tmp = TempDir::new().unwrap();
        let (home, source_a) = setup_installed(&tmp).await;
        let source_b = build_source_repo_with_desc(&tmp.path().join("repo-b"), "from B");
        // 删旧物化 + 删源仓库 → 注册源不可达。
        fs::remove_dir_all(marketplace_skill_dir(&home, "acme", &[])).unwrap();
        let repo_path = PathBuf::from(
            source_a["url"]
                .as_str()
                .unwrap()
                .trim_start_matches("file://"),
        );
        fs::remove_dir_all(repo_path).unwrap();

        let mut fresh = SkillRegistry::new();
        let declared =
            declared_with_marketplace(declared_enabled(&["audit@acme"]), "acme", source_b);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;

        assert_eq!(report.marketplace_source_conflicts.len(), 1);
        assert_eq!(report.failed_marketplaces, vec!["acme".to_string()]);
        assert!(report.restored_plugins.is_empty());
        assert!(fresh.is_empty());
    }

    /// 建启用意图 declared map：`{"enabledPlugins": {pid: true, ...}}`（v0.3.0：absent 不再默认启用）/ enabled declared。
    fn declared_enabled(pids: &[&str]) -> Map<String, Value> {
        let mut inner = Map::new();
        for pid in pids {
            inner.insert((*pid).to_string(), Value::Bool(true));
        }
        let mut m = Map::new();
        m.insert("enabledPlugins".to_string(), Value::Object(inner));
        m
    }

    /// 写 `installedPlugins` 全局安装意图（v0.3.0：boot install-set 权威来源）/ seed the install intent。
    fn seed_intent(home: &Path, pids: &[&str]) {
        let owned: Vec<String> = pids.iter().map(|s| (*s).to_string()).collect();
        crate::settings::store::update_installed_plugins_intent(
            move |file| {
                for pid in owned {
                    file.account.installed_plugins.insert(pid);
                }
            },
            Some(home),
            None,
        )
        .unwrap();
    }

    // ---- 直接写 installed_plugins 记录（绕过 install）/ seed an install record -------
    fn seed_install_record(home: &Path, pid: &str, install_path: Option<&Path>) {
        seed_intent(home, &[pid]); // v0.3.0：同时登记安装意图，否则 recover/collect 的 install-set 取不到。
        let pid_owned = pid.to_string();
        let ip = install_path.map(|p| p.to_string_lossy().into_owned());
        crate::settings::store::update_installed_plugins(
            move |file| {
                file.account.plugins.insert(
                    pid_owned,
                    vec![crate::settings::reconciler::InstalledPluginRecord {
                        install_path: ip,
                        mcp_servers: Vec::new(),
                        extra: Map::new(),
                    }],
                );
            },
            Some(home),
            None,
        )
        .unwrap();
    }

    /// 造一个含单个 bundled server 文件的 plugin 根 / a plugin root with one bundled server file。
    fn plugin_root_with_server(root: &Path, server_name: &str) -> PathBuf {
        plugin_root_with_server_bid(root, server_name, None)
    }

    /// 同上，但可注入**显式** `bundle_id`（#142 / R5②）——令 display 名与身份**可控地分叉**。
    ///
    /// 缺省（`None`）走 `derive_bundle_id` ⇒ `bundle_id == normalize_name(name)`：同 display 名必同 id，
    /// 于是「按 name 去重」与「按 bundle_id 去重」两种实现在该夹具下**双双通过**（零鉴别力）。要让去重键
    /// 的语义真正可被断言分辨，必须至少一方**显式声明** `bundle_id`（conformance §2.0-2）。
    fn plugin_root_with_server_bid(
        root: &Path,
        server_name: &str,
        bundle_id: Option<&str>,
    ) -> PathBuf {
        let sd = root.join("mcp-servers");
        fs::create_dir_all(&sd).unwrap();
        let bid_field = bundle_id.map_or_else(String::new, |b| format!(r#","bundle_id":"{b}""#));
        fs::write(
            sd.join(format!("{server_name}.json")),
            format!(
                r#"{{"type":"stdio","name":"{server_name}"{bid_field},"server_parameters":{{"command":"node"}}}}"#
            ),
        )
        .unwrap();
        root.to_path_buf()
    }

    // ---- 六次复审 🟡7：clone 存在但 manifest 损坏 → fail-closed（failed_marketplaces，不报 restored）----
    #[tokio::test]
    async fn recover_present_clone_broken_manifest_fails_closed_325() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        // 损坏 clone 的 marketplace.json（保留 clone 树存在）。
        let manifest = crate::skills::home::marketplace_skill_dir(&home, "acme", &[])
            .join(".tfrobot-plugin/marketplace.json");
        fs::write(&manifest, b"{ not valid json").unwrap();

        let mut fresh = SkillRegistry::new();
        let report =
            recover_marketplace_skills(&mut fresh, &home, None, &declared_enabled(&["audit@acme"]))
                .await;
        assert!(
            report.restored_plugins.is_empty(),
            "manifest 损坏必须 fail-closed，不报 restored_plugins: {report:?}"
        );
        assert_eq!(
            report.failed_marketplaces,
            vec!["acme".to_string()],
            "manifest 损坏归 failed_marketplaces: {report:?}"
        );
        assert!(report.restored_skills.is_empty());
        assert!(fresh.all_refs().is_empty());
    }

    // ---- 🟡8a：显式 enabledPlugins=true → 恢复（三态之 true）----------------------
    #[tokio::test]
    async fn recover_respects_explicit_enabled_true() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let declared = json!({"enabledPlugins": {"audit@acme": true}})
            .as_object()
            .unwrap()
            .clone();
        let mut fresh = SkillRegistry::new();
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert_eq!(report.restored_plugins, vec!["audit@acme".to_string()]);
        assert!(fresh.resolve("audit:code-review").is_some());
    }

    // ---- 🟡8b：无 '@' 的本地-only pid → 跳过（非 marketplace plugin，不 restored 不 skipped）----
    #[tokio::test]
    async fn recover_skips_local_only_pid_without_at() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        seed_install_record(&home, "local-only", None);
        let mut fresh = SkillRegistry::new();
        let report = recover_marketplace_skills(&mut fresh, &home, None, &Map::new()).await;
        assert!(report.restored_plugins.is_empty());
        assert!(
            report.skipped_disabled.is_empty(),
            "无 '@' 非禁用、不计 skipped"
        );
        assert!(report.failed_marketplaces.is_empty());
    }

    // ---- 🟡8c/8d：collect 跳过损坏 bundled JSON + install_path None ----------------
    #[tokio::test]
    async fn collect_skips_broken_json_and_none_install_path() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let good = plugin_root_with_server(&home.join("good"), "good-mcp");
        // 损坏 bundled JSON：mcp-servers/bad.json 非法。
        let bad = home.join("bad");
        fs::create_dir_all(bad.join("mcp-servers")).unwrap();
        fs::write(bad.join("mcp-servers/bad.json"), b"{ not json").unwrap();

        seed_install_record(&home, "good@acme", Some(&good));
        seed_install_record(&home, "bad@acme", Some(&bad));
        seed_install_record(&home, "nopath@acme", None);

        let servers = collect_enabled_bundled_servers(
            &home,
            None,
            &declared_enabled(&["good@acme", "bad@acme", "nopath@acme"]),
        );
        let names: Vec<&str> = servers.iter().map(|r| r.config.name()).collect();
        assert_eq!(
            names,
            vec!["good-mcp"],
            "损坏 JSON + 无 install_path 均跳过"
        );
    }

    // ---- #97：collect 跳过无 '@' 的本地-only pid（与 recover_marketplace_skills / Python 一致）--------
    #[tokio::test]
    async fn collect_skips_local_only_pid_without_at() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        // 本地-only pid（无 '@'）虽带 bundled server，亦不采集——非 marketplace plugin，归属不涉及。
        let local = plugin_root_with_server(&home.join("local"), "local-mcp");
        seed_install_record(&home, "local-only", Some(&local));
        // 对照：正常 marketplace pid 仍采集。
        let good = plugin_root_with_server(&home.join("good"), "good-mcp");
        seed_install_record(&home, "good@acme", Some(&good));

        let servers =
            collect_enabled_bundled_servers(&home, None, &declared_enabled(&["good@acme"]));
        let names: Vec<&str> = servers.iter().map(|r| r.config.name()).collect();
        assert_eq!(
            names,
            vec!["good-mcp"],
            "无 '@' 本地-only pid 的 bundled server 不采集（归属恢复不涉及）"
        );
    }

    // ---- 🟡8e：跨 plugin **同 bundle_id** 的 bundled server 去重（首见保留）------------------------
    /// 两 plugin 声明同 display 名且**均走缺省派生** ⇒ 同 `bundle_id` ⇒ no-double-open 去重为一条。
    ///
    /// **#142 命名订正**：原名 `collect_dedups_same_named_servers_across_plugins` 描述的是 **name-keyed**
    /// 语义，与生产实现（`seen: HashSet<BundleId>` + `resolve_bundle_id`）正好相反。此夹具下 name 与
    /// bundle_id 恰好重合，两种键法都过——它守的其实是「同 **id** ⇒ 去重」，故按 id 更名。真正能分辨去重键
    /// 的用例是下面的 `collect_keeps_same_name_distinct_bundle_id`。
    #[tokio::test]
    async fn collect_dedups_same_bundle_id_servers_across_plugins() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let a = plugin_root_with_server(&home.join("a"), "shared-mcp");
        let b = plugin_root_with_server(&home.join("b"), "shared-mcp");
        seed_install_record(&home, "a@acme", Some(&a));
        seed_install_record(&home, "b@acme", Some(&b));

        let servers =
            collect_enabled_bundled_servers(&home, None, &declared_enabled(&["a@acme", "b@acme"]));
        let names: Vec<&str> = servers.iter().map(|r| r.config.name()).collect();
        assert_eq!(
            names,
            vec!["shared-mcp"],
            "同 bundle_id server 跨 plugin 去重"
        );
    }

    // ---- #142 / R5②：跨 plugin 同 display 名 + **显式异 bundle_id** → 两条各自保留 --------------
    /// 去重键是 **bundle_id（身份）而非 display name**：同 display 名但显式异 `bundle_id` 是两个**不同身份**
    /// 的 server，MUST 各自保留（协议 data-structures.md §BundleID no-double-open 同键）。
    ///
    /// English: same display name but explicitly distinct bundle_id ⇒ both kept (dedup key is bundle_id, not name).
    ///
    /// **本用例是「假绿」修复的核心**：上面那条同名用例走缺省派生 ⇒ 同名必同 id ⇒ 无论按 name 还是按
    /// bundle_id 去重都通过，对真实契约零覆盖。此处显式注入异 `bundle_id` 令两识别空间分叉，去重键一旦
    /// 退回 `config.name()` 本用例即红（变异验证已实测）。
    ///
    /// 双端对拍：python-sdk `test_collect_keeps_same_name_distinct_bundle_id`（`2fc8428`）逐条同构。
    /// 注：python 侧此用例曾是**真红灯**（其 `collect_enabled_bundled_servers` 当时按 `config.name` 去重，
    /// 随该提交一并根治）；rust 侧生产实现自 #117 起即按 `resolve_bundle_id` 去重，故本用例是**回归栅栏**。
    #[tokio::test]
    async fn collect_keeps_same_name_distinct_bundle_id() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        // 同 display 名 "shared"，两 plugin 根不同 ⇒ 文件名不碰撞；显式异 bundle_id ⇒ 两个不同身份的 server。
        let a = plugin_root_with_server_bid(&home.join("a"), "shared", Some("shared-a"));
        let b = plugin_root_with_server_bid(&home.join("b"), "shared", Some("shared-b"));
        seed_install_record(&home, "a@acme", Some(&a));
        seed_install_record(&home, "b@acme", Some(&b));

        let servers =
            collect_enabled_bundled_servers(&home, None, &declared_enabled(&["a@acme", "b@acme"]));

        assert_eq!(
            servers.len(),
            2,
            "同 display 名 + 异 bundle_id MUST 各自保留（去重键 = 身份，非 name）"
        );
        let bids: HashSet<String> = servers
            .iter()
            .map(|r| resolve_bundle_id(&r.config).into_string())
            .collect();
        assert_eq!(
            bids,
            ["shared-a".to_string(), "shared-b".to_string()]
                .into_iter()
                .collect::<HashSet<String>>()
        );
        // display 名碰撞合法、非身份——两条的 name 本就该相同。
        assert!(servers.iter().all(|r| r.config.name() == "shared"));
    }

    // ---- 🟡8f：单 marketplace 下多 plugin 分组恢复 --------------------------------
    #[tokio::test]
    async fn recover_groups_multiple_plugins_one_marketplace() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // 两 plugin（audit/lint）的源仓 → stage catalog + 写 known_marketplaces。
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"},{"name":"lint","source":"./plugins/lint"}]}"#,
        )
        .unwrap();
        for p in ["audit", "lint"] {
            let skill = repo.join(format!("plugins/{p}/skills/{p}-skill"));
            fs::create_dir_all(&skill).unwrap();
            fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: {p}-skill\ndescription: d\n---\nbody"),
            )
            .unwrap();
        }
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let source = json!({"type":"git","url":format!("file://{}",repo.display())});
        let mut throwaway = SkillRegistry::new();
        stage(
            "acme",
            &source,
            &mut throwaway,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        let src_clone = source.clone();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: src_clone,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        seed_install_record(&home, "audit@acme", None);
        seed_install_record(&home, "lint@acme", None);

        let mut fresh = SkillRegistry::new();
        let report = recover_marketplace_skills(
            &mut fresh,
            &home,
            None,
            &declared_enabled(&["audit@acme", "lint@acme"]),
        )
        .await;
        assert_eq!(
            report.restored_plugins,
            vec!["audit@acme".to_string(), "lint@acme".to_string()]
        );
        assert!(fresh.resolve("audit:audit-skill").is_some());
        assert!(fresh.resolve("lint:lint-skill").is_some());
    }

    // ---- 🟡9：v0.3.0 翻转——enable 旗不在 declared（absent）→ 不激活（installed_disabled 惰性）----
    #[tokio::test]
    async fn recover_skips_when_enable_flag_absent_from_declared() {
        // v0.3.0（协议 §2.4）：absent enabledPlugins = 未启用。仅 install 未 enable、或 enable 旗写在**未并入
        // declared** 的 scope（如非进程-cwd 的 project/local）→ plugin 处于惰性 installed_disabled，boot **不**
        // 复活其 skills。跨重启可靠启用须写 user scope（与旧 v0.2.x「absent=启用默认复活」相反）。
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let declared = Map::new(); // 无 enabledPlugins → 未启用
        let mut fresh = SkillRegistry::new();
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert!(
            report.restored_plugins.is_empty(),
            "absent enable 旗 → 不激活（installed_disabled 惰性）"
        );
        assert_eq!(report.skipped_disabled, vec!["audit@acme".to_string()]);
        assert!(fresh.resolve("audit:code-review").is_none());
    }

    /// #325 五次复审 🟡7/🔴4：home/marketplace 为逃逸 symlink → stage 守卫拒绝结构化 failure →
    /// recovery fail-closed：不报 restored_plugins/skills，marketplace 入 failed，盘外树不动。
    #[cfg(unix)]
    #[tokio::test]
    async fn recover_marketplace_skills_symlink_home_fails_closed_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let outside = tmp.path().join("outside-marketplace");
        fs::rename(home.join("marketplace"), &outside).unwrap();
        symlink(&outside, home.join("marketplace")).unwrap();

        let mut fresh = SkillRegistry::new();
        let declared = declared_enabled(&["audit@acme"]);
        let report = recover_marketplace_skills(&mut fresh, &home, None, &declared).await;
        assert!(
            report.restored_plugins.is_empty(),
            "守卫拒绝不得报告 restored_plugins: {report:?}"
        );
        assert!(
            report.restored_skills.is_empty(),
            "守卫拒绝不得报告 restored_skills: {report:?}"
        );
        assert_eq!(
            report.failed_marketplaces,
            vec!["acme".to_string()],
            "marketplace 必须计入 failed: {report:?}"
        );
        assert!(fresh.all_refs().is_empty(), "不得注册盘外 SKILL");
        assert!(outside.join("acme").exists(), "盘外 clone 不得被改动");
    }

    // ── #326 五轮：recovery guarded clone / 严格离线账本重建 ───────────────────────────────────
    #[tokio::test]
    async fn recover_rejects_missing_catalog_guarded_clone_on_manifest_rename_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo(&repo);
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        let renamed = fs::read_to_string(&manifest)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        fs::write(&manifest, renamed).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "rename"], &repo);
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let src = source.clone();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: src,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        let known_path = crate::settings::store::known_marketplaces_path(Some(&home), None);
        let known_before = fs::read(&known_path).unwrap();
        seed_intent(&home, &["audit@acme"]);
        let declared = declared_enabled(&["audit@acme"]);
        let mut reg = SkillRegistry::new();
        let report = recover_marketplace_skills(&mut reg, &home, None, &declared).await;
        assert_eq!(
            report.failed_marketplaces,
            vec!["acme".to_string()],
            "baseline 改名必须拒绝（而非 unguarded clone 后恢复）"
        );
        assert!(report.restored_plugins.is_empty());
        assert!(report.restored_skills.is_empty());
        assert!(reg.is_empty());
        assert!(
            !home.join("marketplace/acme").exists(),
            "改名拒绝不得留下 clone"
        );
        assert_eq!(fs::read(&known_path).unwrap(), known_before);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rematerialize_offline_never_invokes_git_or_blocks_326() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let fakebin = tmp.path().join("fakebin");
        fs::create_dir_all(&fakebin).unwrap();
        let git_shim = fakebin.join("git");
        fs::write(
            &git_shim,
            "#!/bin/sh\necho \"$@\" >> \"$GIT_CALL_LOG\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&git_shim, fs::Permissions::from_mode(0o755)).unwrap();
        let git_log = tmp.path().join("git.log");
        let env: EnvMap = [
            (
                "PATH".to_string(),
                format!(
                    "{}:{}",
                    fakebin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            ),
            (
                "GIT_CALL_LOG".to_string(),
                git_log.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": "ssh://example.invalid/repo"}),
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        seed_intent(&home, &["audit@acme", "lint@acme"]);
        // 全部未 enabled（含 disabled）：仍重建账本缓存，但严格离线不得触网/调用 git。
        let declared = Map::new();
        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, Some(&env), &declared, &mut report).await;
        let failed: std::collections::HashSet<_> =
            report.failed_rematerialize.iter().cloned().collect();
        assert_eq!(
            failed,
            ["audit@acme".to_string(), "lint@acme".to_string()]
                .into_iter()
                .collect(),
            "缺失 catalog → 对所有 pid（含 disabled）快速降级"
        );
        assert!(report.rematerialized_plugins.is_empty());
        assert!(!git_log.exists(), "严格离线账本重建不得调用 git（不触网）");
        assert!(!home.join("marketplace/acme").exists());
        assert!(!crate::settings::store::installed_plugins_path(Some(&home), Some(&env)).exists());
    }

    /// #326 六轮：recovery strict 读损坏 intent/known → 不改名、无备份、零写入；报告 fail + 空恢复。
    #[tokio::test]
    async fn recover_corrupt_intent_and_known_left_untouched_326() {
        for (case, filename) in [
            ("intent", "installed_plugins_intent.json"),
            ("known", "known_marketplaces.json"),
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let target = home.join(filename);
            let corrupt = b"{ definitely not valid json";
            fs::write(&target, corrupt).unwrap();
            let mut reg = SkillRegistry::new();
            let report = recover_marketplace_skills(
                &mut reg,
                &home,
                None,
                &declared_enabled(&["audit@acme"]),
            )
            .await;
            assert!(
                report.failed_marketplaces.is_empty(),
                "{case}: strict store read failure must not be reported as a marketplace failure"
            );
            assert_eq!(
                report.store_read_failures.len(),
                1,
                "{case}: should report store read failure"
            );
            assert_eq!(
                report.store_read_failures[0].file, filename,
                "{case}: failure should name the corrupt state file"
            );
            assert!(report.restored_plugins.is_empty());
            assert!(reg.is_empty());
            assert_eq!(
                fs::read(&target).unwrap(),
                corrupt,
                "{case}: corrupt file bytes unchanged"
            );
            let names: Vec<String> = fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
                "{case}: no backup: {names:?}"
            );
            if case == "known" {
                assert!(
                    !home.join("installed_plugins_intent.json").exists(),
                    "known corrupt: no empty intent marker"
                );
            }
        }
    }

    /// #326 六轮：hand-edited 非标准 pid key 存在时 strict_gc 不整份失败——合法 pid 仍可 collect/重建。
    #[tokio::test]
    async fn recovery_strict_gc_tolerates_nonstandard_key_and_restores_valid_pid_326() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let ledger_path = crate::settings::store::installed_plugins_path(Some(&home), None);
        // collect：在合法账本上叠加手编非标准 key（#314 允许）→ strict_gc 整体可读、合法 pid 恢复。
        let raw_text = fs::read_to_string(&ledger_path).unwrap();
        let body = raw_text
            .lines()
            .skip_while(|l| l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut raw: Value = serde_json::from_str(&body).unwrap();
        raw["plugins"]["bad key@mp"] =
            json!([{"installPath": "/definitely/outside", "mcpServers": []}]);
        fs::write(&ledger_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
        let declared = declared_enabled(&["audit@acme"]);
        let collected = collect_enabled_bundled_servers(&home, None, &declared);
        assert_eq!(
            collected
                .iter()
                .map(|r| r.config.name())
                .collect::<Vec<_>>(),
            vec!["audit-mcp"],
            "非法 key 行不得使整份账本失败：合法 pid 仍 collect"
        );

        // rematerialize：账本仅剩非法 key 记录（合法 pid 缺记录）→ 仅按 intent 重建合法 pid。
        let raw_only_bad = json!({
            "version": 1,
            "plugins": {"bad key@mp": [{"installPath": "/definitely/outside", "mcpServers": []}]}
        });
        fs::write(
            &ledger_path,
            serde_json::to_string_pretty(&raw_only_bad).unwrap(),
        )
        .unwrap();
        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut report).await;
        assert_eq!(
            report.rematerialized_plugins,
            vec!["audit@acme".to_string()],
            "手编非法 key 不应阻断合法 pid 账本重建: {report:?}"
        );
        assert!(report.failed_rematerialize.is_empty());
        let rebuilt = fs::read_to_string(&ledger_path).unwrap();
        let rebuilt_body = rebuilt
            .lines()
            .skip_while(|l| l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let rebuilt: Value = serde_json::from_str(&rebuilt_body).unwrap();
        assert!(rebuilt["plugins"].get("audit@acme").is_some(), "{rebuilt}");
    }

    /// #326 六轮：legacy baseline=None 改名 → recovery advisory 日志含 applied_baseline，known 字节/基线不变。
    #[tokio::test]
    async fn recover_legacy_rename_logs_advisory_with_applied_baseline_no_pin_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo(&repo);
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        let renamed = fs::read_to_string(&manifest)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        fs::write(&manifest, renamed).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "rename"], &repo);
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        git(
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                home.join("marketplace/acme").to_str().unwrap(),
            ],
            tmp.path(),
        );
        git(
            &[
                "remote",
                "set-url",
                "origin",
                source["url"].as_str().unwrap(),
            ],
            &home.join("marketplace/acme"),
        );
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        let known_path = crate::settings::store::known_marketplaces_path(Some(&home), None);
        let known_before = fs::read(&known_path).unwrap();
        seed_intent(&home, &["audit@acme"]);
        let (logs, subscriber) = capture_subscriber();
        let mut reg = SkillRegistry::new();
        let report =
            recover_marketplace_skills(&mut reg, &home, None, &declared_enabled(&["audit@acme"]))
                .with_subscriber(subscriber)
                .await;
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("legacy manifest-name advisory")
                && logs_text.contains("applied_baseline")
                && logs_text.contains("acme-v2"),
            "recovery advisory 须含 advisory+applied_baseline: {logs_text}"
        );
        assert_eq!(report.restored_plugins, vec!["audit@acme".to_string()]);
        assert_eq!(fs::read(&known_path).unwrap(), known_before);
        assert!(
            load_known_marketplaces_strict(Some(&home), None)
                .unwrap()
                .account
                .marketplaces["acme"]
                .manifest_name_baseline
                .is_none(),
            "recovery 不隐式 pin baseline"
        );
    }

    /// #326 六轮：非 git 既有 catalog → recovery 与 rematerialize 均 fail-closed（不半恢复）。
    #[tokio::test]
    async fn recovery_and_rematerialize_reject_non_git_catalog_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo(&repo);
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let clone = home.join("marketplace/acme");
        git(
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
            tmp.path(),
        );
        fs::remove_dir_all(clone.join(".git")).unwrap();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        seed_intent(&home, &["audit@acme"]);
        let declared = declared_enabled(&["audit@acme"]);

        let mut reg = SkillRegistry::new();
        let report = recover_marketplace_skills(&mut reg, &home, None, &declared).await;
        assert_eq!(report.failed_marketplaces, vec!["acme".to_string()]);
        assert!(report.restored_plugins.is_empty());
        assert!(reg.is_empty());
        assert!(clone.join(".tfrobot-plugin/marketplace.json").is_file());

        let mut report2 = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &declared, &mut report2).await;
        assert_eq!(
            report2.failed_rematerialize,
            vec!["audit@acme".to_string()],
            "非 git catalog 不得重建账本半恢复: {report2:?}"
        );
        assert!(report2.rematerialized_plugins.is_empty());
        assert!(!crate::settings::store::installed_plugins_path(Some(&home), None).exists());
    }
    /// #326 七轮 🟡8：recovery 离线复用既有 clone 时缺失外部 Git plugin 树不得 clone（逐 plugin 降级）。
    #[tokio::test]
    async fn recover_offline_does_not_clone_missing_external_git_plugin_326() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let skill = plugin_repo.join("skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: from git plugin\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "init"], &plugin_repo);

        let repo = tmp.path().join("repo");
        let source = build_source_repo(&repo);
        let manifest_path = repo.join(".tfrobot-plugin/marketplace.json");
        let mut manifest: Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest["plugins"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name": "gitplug",
                "source": {
                    "source": "url",
                    "url": format!("file://{}", plugin_repo.display())
                }
            }));
        fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "add git plugin"], &repo);

        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        git(
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                home.join("marketplace/acme").to_str().unwrap(),
            ],
            tmp.path(),
        );
        git(
            &[
                "remote",
                "set-url",
                "origin",
                source["url"].as_str().unwrap(),
            ],
            &home.join("marketplace/acme"),
        );
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        seed_intent(&home, &["audit@acme", "gitplug@acme"]);
        let declared = declared_enabled(&["audit@acme", "gitplug@acme"]);

        let mut reg = SkillRegistry::new();
        let report = recover_marketplace_skills(&mut reg, &home, None, &declared).await;
        assert!(report.failed_marketplaces.is_empty(), "{report:?}");
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "本地源 plugin 仍应恢复: {:?}",
            reg.all_refs()
        );
        assert!(
            reg.resolve("gitplug:code-review").is_none(),
            "缺失外部 Git 树离线不得 clone 注册: {:?}",
            reg.all_refs()
        );
        assert!(
            !home.join("marketplace/.plugins/acme/gitplug").exists(),
            "offline recovery must not create/clone external plugin tree"
        );
    }

    /// #326 七轮 🟡14：rematerialize/collect 遇损坏 intent/ledger（含 malformed record）严格失败，
    /// store_read_failures 显式记录（不再哨兵进 failed_*），文件字节不变、无备份。
    #[tokio::test]
    async fn rematerialize_and_collect_corrupt_stores_leave_bytes_and_report_326() {
        for (case, corrupt_file) in [
            ("intent", "installed_plugins_intent.json"),
            ("ledger", "installed_plugins.json"),
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            // 构造另一侧有效状态，单独损坏目标文件。
            if corrupt_file == "installed_plugins.json" {
                seed_intent(&home, &["audit@acme"]);
            } else {
                fs::write(
                    home.join("installed_plugins.json"),
                    serde_json::to_string(&serde_json::json!({
                        "version": 1,
                        "plugins": {"audit@acme": [{"installPath": "/tmp/a", "mcpServers": []}]}
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
            let target = home.join(corrupt_file);
            let corrupt = if case == "ledger" {
                br#"{"version":1,"plugins":{"bad key@mp":"malformed"}}"#.to_vec()
            } else {
                b"{ definitely not valid json".to_vec()
            };
            fs::write(&target, &corrupt).unwrap();
            let declared = declared_enabled(&["audit@acme"]);

            let mut report = GovernanceRecoveryReport::default();
            rematerialize_missing_ledger_records(&home, None, &declared, &mut report).await;
            assert!(
                report.failed_rematerialize.is_empty(),
                "{case}: strict read failure must not masquerade as plugin failure"
            );
            assert_eq!(
                report.store_read_failures.len(),
                1,
                "{case}: should report store read failure: {report:?}"
            );
            assert_eq!(report.store_read_failures[0].file, corrupt_file, "{case}");

            let servers = collect_enabled_bundled_servers(&home, None, &declared);
            assert!(
                servers.is_empty(),
                "{case}: corrupt store must degrade to empty"
            );
            assert_eq!(
                fs::read(&target).unwrap(),
                corrupt,
                "{case}: corrupt file bytes unchanged"
            );
            let names: Vec<String> = fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
                "{case}: no backup: {names:?}"
            );
        }
    }
    /// #326 八轮 🟡5/🟡6：corrupt known 在 rematerialize 开头拦截（不逐 pid 归因 failed_rematerialize）；
    /// corrupt intent 经 recover + rematerialize 按 file 去重仅 1 条 store_read_failures。
    #[tokio::test]
    async fn rematerialize_corrupt_known_and_duplicate_intent_failures_326() {
        // corrupt known: valid intent + missing ledger → only known store failure, no pid failures
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            fs::write(
                home.join("installed_plugins_intent.json"),
                r#"{"version":1,"installedPlugins":["audit@acme"]}"#,
            )
            .unwrap();
            let known = home.join("known_marketplaces.json");
            let corrupt = b"{ definitely not valid json";
            fs::write(&known, corrupt).unwrap();
            let mut report = GovernanceRecoveryReport::default();
            rematerialize_missing_ledger_records(&home, None, &Map::new(), &mut report).await;
            assert_eq!(report.store_read_failures.len(), 1, "{report:?}");
            assert_eq!(
                report.store_read_failures[0].file,
                "known_marketplaces.json"
            );
            assert!(
                report.failed_rematerialize.is_empty(),
                "corrupt known must not be attributed per-pid: {report:?}"
            );
            assert!(report.rematerialized_plugins.is_empty());
            assert_eq!(fs::read(&known).unwrap(), corrupt);
            assert!(!home.join("installed_plugins.json").exists());
        }
        // corrupt intent: recover + rematerialize same report → dedup to 1 entry
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let intent = home.join("installed_plugins_intent.json");
            let corrupt = b"{ definitely not valid json";
            fs::write(&intent, corrupt).unwrap();
            let declared = declared_enabled(&["audit@acme"]);
            let mut reg = SkillRegistry::new();
            let mut report = recover_marketplace_skills(&mut reg, &home, None, &declared).await;
            assert_eq!(report.store_read_failures.len(), 1, "{report:?}");
            rematerialize_missing_ledger_records(&home, None, &declared, &mut report).await;
            assert_eq!(
                report.store_read_failures.len(),
                1,
                "duplicate corrupt intent must be deduped by file: {report:?}"
            );
            assert!(report.failed_rematerialize.is_empty());
            assert_eq!(fs::read(&intent).unwrap(), corrupt);
        }
    }

    /// #326 八轮 🟡3：store_read_failures.reason 用 token 级脱敏保留 malformed record 正常诊断。
    #[tokio::test]
    async fn store_read_failure_reason_preserves_malformed_record_detail_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("installed_plugins_intent.json"),
            r#"{"version":1,"installedPlugins":["audit@acme"]}"#,
        )
        .unwrap();
        let ledger = home.join("installed_plugins.json");
        let raw = br#"{"version":1,"plugins":{"audit@acme":"not-an-array"}}"#;
        fs::write(&ledger, raw).unwrap();
        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &Map::new(), &mut report).await;
        assert_eq!(report.store_read_failures.len(), 1, "{report:?}");
        let failure = &report.store_read_failures[0];
        assert_eq!(failure.file, "installed_plugins.json");
        assert!(
            failure.reason.contains("plugins entry")
                && failure.reason.contains("audit@acme")
                && failure.reason.contains("is invalid"),
            "malformed record reason must stay readable: {}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("<redacted-git-source>"),
            "normal record diagnostic must not be whole-redacted: {}",
            failure.reason
        );
        assert_eq!(fs::read(&ledger).unwrap(), raw);
    }
    /// #326 九轮 🟡9：rematerialize 写/锁失败归 failed_rematerialize（不误报 store_read_failures、
    /// 不提前停止后续 pid）；`.lock` 旁车路径映射回数据文件名。
    #[tokio::test]
    async fn rematerialize_write_lock_failure_classified_as_pid_failure_326() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = setup_installed(&tmp).await;
        let ledger = crate::settings::store::installed_plugins_path(Some(&home), None);
        fs::remove_file(&ledger).unwrap();
        let lock = home.join("installed_plugins.json.lock");
        let _ = fs::remove_file(&lock);
        fs::create_dir_all(&lock).unwrap();

        let mut report = GovernanceRecoveryReport::default();
        rematerialize_missing_ledger_records(&home, None, &Map::new(), &mut report).await;
        assert!(
            report.store_read_failures.is_empty(),
            "write/lock failure must not be reported as governance read failure: {report:?}"
        );
        assert_eq!(report.failed_rematerialize, vec!["audit@acme".to_string()]);
        assert!(report.rematerialized_plugins.is_empty());
        assert!(!ledger.exists());
    }

    /// #326 九轮 🟡9：lock 旁车路径映射回数据文件名（不落入 governance-state 占位）。
    #[test]
    fn store_file_name_for_path_maps_lock_sidecar_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let lock_of = |data: std::path::PathBuf| {
            data.with_file_name(format!(
                "{}.lock",
                data.file_name().unwrap().to_string_lossy()
            ))
        };
        assert_eq!(
            store_file_name_for_path(
                home,
                None,
                &lock_of(known_marketplaces_path(Some(home), None))
            ),
            "known_marketplaces.json"
        );
        assert_eq!(
            store_file_name_for_path(
                home,
                None,
                &lock_of(installed_plugins_intent_path(Some(home), None))
            ),
            "installed_plugins_intent.json"
        );
        assert_eq!(
            store_file_name_for_path(
                home,
                None,
                &lock_of(installed_plugins_path(Some(home), None))
            ),
            "installed_plugins.json"
        );
    }

    /// #326 十轮 🟡13：分类器直接覆盖真实 `SettingsStoreError::Lock`（非仅 `.lock` 目录经 Io 路径）：
    /// 锁失败不是读损坏；decode InvalidData 才是；Lock 路径映射回数据文件名。
    #[test]
    fn store_error_is_corrupt_read_distinguishes_lock_and_decode_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let known = known_marketplaces_path(Some(home), None);
        let lock_path = known.with_file_name(format!(
            "{}.lock",
            known.file_name().unwrap().to_string_lossy()
        ));
        let lock_err = crate::settings::store::SettingsStoreError::Lock {
            path: lock_path.clone(),
            retries: 5,
        };
        assert!(
            !store_error_is_corrupt_read(&lock_err),
            "Lock failure must be classified as write/lock failure, not corrupt read"
        );
        let mut report = GovernanceRecoveryReport::default();
        push_store_failure_from_path(&mut report, home, None, &lock_err);
        assert_eq!(report.store_read_failures.len(), 1, "{report:?}");
        assert_eq!(
            report.store_read_failures[0].file,
            "known_marketplaces.json"
        );
        assert_eq!(
            store_file_name_for_path(home, None, &lock_path),
            "known_marketplaces.json"
        );

        let io_err = crate::settings::store::SettingsStoreError::Io {
            path: installed_plugins_path(Some(home), None),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, "corrupt JSON"),
        };
        assert!(
            store_error_is_corrupt_read(&io_err),
            "InvalidData decode failure must be classified as corrupt read"
        );
    }

    /// #326 十二轮 🟡5：离线恢复缺失外部 Git plugin 树时逐 plugin 降级跳过——该 pid 不得计入
    /// restored_plugins，而归入 failed_rematerialize；同 marketplace 的本地 plugin 正常恢复。
    #[tokio::test]
    async fn recover_offline_missing_external_git_plugin_tree_attributed_failed_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let plugin_skill = plugin_repo.join("skills/code-review");
        fs::create_dir_all(&plugin_skill).unwrap();
        fs::write(
            plugin_skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: external\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "init"], &plugin_repo);

        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            serde_json::json!({
                "name": "acme",
                "plugins": [
                    {"name": "audit", "source": "./plugins/audit"},
                    {"name": "gitplug", "source": {
                        "source": "url",
                        "url": format!("file://{}", plugin_repo.display())
                    }}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let local_skill = repo.join("plugins/audit/skills/code-review");
        fs::create_dir_all(&local_skill).unwrap();
        fs::write(
            local_skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: local\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        let source = json!({"type": "git", "url": url});
        let clone = home.join("marketplace/acme");
        fs::create_dir_all(clone.parent().unwrap()).unwrap();
        git(
            &["clone", "-q", url.as_str(), clone.to_str().unwrap()],
            &home,
        );
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        seed_intent(&home, &["audit@acme", "gitplug@acme"]);
        let declared = declared_enabled(&["audit@acme", "gitplug@acme"]);
        let mut reg = SkillRegistry::new();
        let report = recover_marketplace_skills(&mut reg, &home, None, &declared).await;
        assert!(
            report.restored_plugins.contains(&"audit@acme".to_string()),
            "{report:?}"
        );
        assert!(
            !report
                .restored_plugins
                .contains(&"gitplug@acme".to_string()),
            "per-plugin failed must not be reported restored: {report:?}"
        );
        assert_eq!(
            report.failed_rematerialize,
            vec!["gitplug@acme".to_string()],
            "missing external git plugin tree must be attributed failed: {report:?}"
        );
        assert!(report.failed_marketplaces.is_empty(), "{report:?}");
        assert!(reg.resolve("audit:code-review").is_some());
        assert!(reg.resolve("gitplug:code-review").is_none());
        assert!(!home.join("marketplace/.plugins/acme/gitplug").exists());
        assert!(!home.join("marketplace/.staging").exists());
    }

    /// #326 十二轮 🟡6：offline_no_clone recovery 对缺失 clone 由 guarded stage 返回结构化失败
    /// （不经 outer exists 预检），不触网/不调用 git、不创建任何目录/写盘。
    #[cfg(unix)]
    #[tokio::test]
    async fn recover_offline_no_clone_missing_clone_structured_failure_no_git_326() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo(&repo);
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source,
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        seed_intent(&home, &["audit@acme"]);
        let fakebin = tmp.path().join("fakebin");
        fs::create_dir_all(&fakebin).unwrap();
        let shim = fakebin.join("git");
        fs::write(
            &shim,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GIT_CALL_LOG\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let log = tmp.path().join("git.log");
        let env: EnvMap = [
            (
                "PATH".to_string(),
                format!(
                    "{}:{}",
                    fakebin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            ),
            (
                "GIT_CALL_LOG".to_string(),
                log.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let mut reg = SkillRegistry::new();
        let (report, _) = recover_marketplace_skills_with_mode(
            &mut reg,
            &home,
            Some(&env),
            &declared_enabled(&["audit@acme"]),
            true,
            true,
        )
        .await;
        assert_eq!(report.failed_marketplaces, vec!["acme".to_string()]);
        assert!(report.restored_plugins.is_empty());
        assert!(report.restored_skills.is_empty());
        assert!(reg.is_empty());
        assert!(!home.join("marketplace/acme").exists());
        assert!(!home.join("marketplace/.staging").exists());
        assert!(
            !log.exists(),
            "offline_no_clone missing clone must not invoke git: {:?}",
            log.exists().then(|| fs::read_to_string(&log).unwrap())
        );
    }
}
