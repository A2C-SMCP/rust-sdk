/*!
* 文件名: installer.rs
* 作者: JQQ
* 创建日期: 2026/06/05
* 最后修改日期: 2026/06/05
* 版权: 2023 JQQ. All rights reserved.
* 依赖: serde_json, chrono, async-trait, smcp (utils::path), crate::settings::{schema,scope,store,reconciler}, crate::skills::{home,manifest,registry,staging}
* 描述: Plugin 显式生命周期 install / uninstall / enable / disable（SET-05 #69）
*       Plugin explicit lifecycle install / uninstall / enable / disable.
*/

//! Plugin 显式生命周期：install / uninstall / enable / disable / Plugin explicit lifecycle。
//!
//! 协议依据 / Protocol: a2c-smcp-protocol §9.x（plugin 生命周期 / MCP 外来同名冲突 / uninstall 级联），
//! marketplace-v1 §4（plugin entry / strict / version）/ §7.2 / §10.6（MCP 同名硬抛、无逃生口）。
//! 对标 Python `a2c_smcp/computer/settings/installer.py`。
//!
//! 本模块是 [`crate::settings::reconciler`] 的**兄弟**——reconciler 做 additive-only 对账 + 孤儿
//! gc/prune（[`crate::settings::reconciler::gc_plugins`]），本模块做**显式单 plugin** 增删启停，写
//! `installed_plugins.json`（正是 `gc_plugins` 读取的账本）。复用
//! [`stage_marketplace_skills`](crate::skills::staging::stage_marketplace_skills)（skill 注册）+ [`locate_plugin_root`](crate::skills::staging)（plugin 根
//! 定位/clone）+ [`crate::skills::manifest`]（marketplace.json / plugin.json / mcp-servers 解析）。
//!
//! ## 与 Python 的设计对齐 / Design alignment（忠实对标 + 习惯化适配）
//!
//! Python 用 4 个独立可选回调（`existing_server_names` / `register_server` / `remove_server` /
//! `inject_inputs`）+ `_require_existing_names_guard` 强制「给了 register 必给 existing」（否则冲突闸门以
//! `existing=∅` 静默旁路，违 §10.6）。Rust 收敛为**单一注入 trait** [`McpInstallHooks`]：四操作同属一对象，
//! `existing_server_names` 与 `register_server` 在类型层即成对——**结构性地**杜绝 §10.6 静默旁路（Python 运行时
//! 护栏在此变为编译期保证，故无需移植该护栏函数）。`hooks = None` ⇒ **ledger-only**（`existing=∅`、不注册/不摘除/
//! 不注入；单测 / 无 server 场景）。回调真正接线由 CLI 集成层（#48）承担——挂载经运行期
//! `Computer::mount_server_with_scope`、停摘经运行期 `Computer::unmount_server`（**非** durable 的
//! `Computer::remove_server`；见 [`McpInstallHooks::remove_server`] 契约）。
//!
//! 另一差异：Rust [`stage_marketplace_skills`](crate::skills::staging::stage_marketplace_skills) 公开 wrapper 返回 `Vec`
//! （保留 plugin 级降级语义）；installer 使用内部结构化 stage（守卫/清单失败 fail-closed，返回错误并补偿回滚）。
//! 注入回调 `inject_inputs` / `register_server` 失败同样驱动补偿回滚（与 Python 的回滚路径同语义）。
//!
//! ## 边界（文档化，非缺陷）/ Documented boundaries
//! - 操作 **live session**：跨重启重挂 bundled server + `installed × enabled` 交集归 reconcile 接线层。
//! - disable 的 skill orphan 为**内存态**（Registry 不落盘），同会话廉价复原；跨重启靠 reconcile 重建。
//!   uninstall 自 #257 起连**孤儿**一并注销；#284 起**仅当该 pid 账本记录全部移除时**注销——指定 scope
//!   卸载且其余 scope 记录仍在（retained）时 registry 完全不动（python#262 同口径）。
//! - **非原子的 disable**：先写 settings 再摘 server / orphan skill；`remove_server` 抛错留半态——靠 reconcile 兜底。

use std::collections::{HashMap, HashSet};
use std::io;
#[cfg(feature = "cli")]
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value};

use crate::mcp_clients::bundle_id::resolve_bundle_id;
use crate::mcp_clients::model::{BundleId, MCPServerConfig, ServerName};
use crate::settings::raw_write;
use crate::settings::reconciler::{
    is_external_plugin_install_path, remove_plugin_install_path, InstalledPluginRecord,
};
use crate::settings::schema::{split_enabled_plugin_key, SettingsScope, FIELD_ENABLED_PLUGINS};
use crate::settings::scope::{
    load_settings_file, user_settings_path, workdir_local_settings_path,
    workdir_project_settings_path, EnvMap,
};
use crate::settings::store::{
    self, load_installed_plugins_intent_strict, load_installed_plugins_strict_gc,
    load_known_marketplaces_strict, preflight_governance_stores_strict,
    try_update_installed_plugins_intent_strict, update_installed_plugins_checked_strict_gc,
    update_installed_plugins_intent_strict, update_known_marketplaces_checked_strict,
    SettingsStoreError,
};
#[cfg(test)]
use crate::settings::store::{
    load_installed_plugins, load_installed_plugins_intent, update_installed_plugins,
    update_installed_plugins_intent, InstalledPluginsFile,
};
use crate::skills::home::{marketplace_skill_dir, SOURCE_MARKETPLACE};
use crate::skills::manifest::{
    check_strict_conflict, entry_declares_component, entry_is_strict, find_plugin_entry,
    load_bundled_servers, manifest_declared_components, plugin_root_base,
    read_marketplace_manifest, read_plugin_metadata_checked, resolve_plugin_version,
    PluginManifestError,
};
use crate::skills::registry::{SkillRegistry, SkillSourceConflict};
use crate::skills::staging::{
    dir_resolves_within, format_manifest_advisory, has_projectable_skill, locate_plugin_root_tx,
    plugin_skill_container_dirs, refresh_marketplace_clone,
    refresh_marketplace_working_copy_classified, stage_marketplace_skills_checked,
    validate_marketplace_clone_offline_reuse, ExternalPluginTx, MarketplaceFailureClass,
    MarketplaceStageOptions, MarketplaceWorkingCopy, SkillStagingError, DEFAULT_GIT_TIMEOUT,
};

// ---------------------------------------------------------------------------
// 错误 / Errors
// ---------------------------------------------------------------------------
/// 注入的 MCP 回调失败（register / remove / inject_inputs）/ An injected MCP hook failed。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("mcp hook failed: {0}")]
pub struct McpHookError(pub String);

/// bundled MCP server 与**外来**同名 server 冲突（§7.2/§10.6）/ Foreign MCP server name conflict。
///
/// **硬抛、原子失败、无 rename/force 逃生口**（name 即身份）。判定排除 plugin 自有（命中其
/// `bundledMcpServers` 记录）→ 幂等再物化不算冲突。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("MCP server name conflict: {0}")]
pub struct McpServerNameConflictError(pub String);

/// 同名 plugin 跨 marketplace 冲突 / Cross-marketplace plugin-name conflict。
///
/// 协议依据 skill.md §1.5 / conformance-tests.md:365：安装层按 `<plugin>` 裸名跨 marketplace 全局唯一，
/// 拒绝第二个；已装集合与先到 SKILL 的 `source` 保持不变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginNameConflictError {
    /// 本次被拒绝的 `<plugin>@<marketplace>` / requested pid。
    pub requested_pid: String,
    /// 裸 plugin 名（身份）/ bare plugin name。
    pub plugin: String,
    /// 冲突类别 / conflict kind。
    pub kind: PluginNameConflictKind,
}

/// 同名 plugin 冲突类别 / Kind of plugin-name conflict。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginNameConflictKind {
    /// 已装集合（`installedPlugins` 意图）内已存在同名 plugin。
    Installed {
        /// 已安装的冲突 pid（`<plugin>@<marketplace>`）。
        installed_pid: String,
    },
    /// Skill Registry 中同名 SKILL 已被其它 source 占用（保留先到者）。
    SkillSource {
        /// 冲突明细 / conflict details。
        conflicts: Vec<SkillSourceConflict>,
    },
}

impl std::error::Error for PluginNameConflictError {}

impl std::fmt::Display for PluginNameConflictError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            PluginNameConflictKind::Installed { installed_pid } => write!(
                f,
                "plugin name conflict: cannot use plugin {:?}: plugin name {:?} is already \
                 installed as {:?} (plugin names are unique across marketplaces). Run \
                 'plugin uninstall {}' first if you want to switch marketplaces.",
                self.requested_pid, self.plugin, installed_pid, installed_pid
            ),
            PluginNameConflictKind::SkillSource { conflicts } => {
                let mut names: Vec<&str> = conflicts.iter().map(|c| c.name.as_str()).collect();
                names.sort_unstable();
                names.dedup();
                let shown = names.iter().take(3).copied().collect::<Vec<_>>().join(", ");
                let more = names.len().saturating_sub(3);
                let kept = conflicts
                    .first()
                    .map(|c| c.kept_source.as_str())
                    .unwrap_or("another source");
                write!(
                    f,
                    "plugin name conflict: cannot register skills of plugin {:?}: skill(s) {} \
                     already owned by source {:?} (first registrant wins). Remove the conflicting \
                     marketplace or plugin (e.g. 'marketplace remove <marketplace>' or \
                     'plugin uninstall <plugin>@<marketplace>') and retry.",
                    self.requested_pid,
                    if more > 0 {
                        format!("{shown} (+{more} more)")
                    } else {
                        shown
                    },
                    kept
                )
            }
        }
    }
}

/// plugin install/enable/uninstall/disable 失败 / Plugin lifecycle failure。
///
/// [`PluginInstallError::Conflict`] 单独建模 §10.6「外来 MCP 同名硬抛」——调用方可 `matches!` 精确识别
/// （对标 Python 的独立 `MCPServerNameConflictError` 异常类型，无逃生口）。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PluginInstallError {
    /// 前置失败（marketplace 未添加 / catalog 未 clone / entry 缺失 / 非法 id / 非法 scope）。
    #[error("{0}")]
    Precondition(String),
    /// 同名 plugin 跨 marketplace 冲突（安装层拒绝、零配置变更）。
    #[error(transparent)]
    NameConflict(#[from] PluginNameConflictError),
    /// 外来 MCP server 同名冲突（硬抛、无逃生口，§10.6）。
    #[error(transparent)]
    Conflict(#[from] McpServerNameConflictError),
    /// enable 时 plugin 可投影内容不可用（安装根缺失 / 声明内容无法投影 / 预检期望 SKILL 但零注册）；
    /// 失败按 runtime-contract §2.4 恢复到**操作前状态**（#274/#286 follow-up；Discussion #82 裁决 C）。
    #[error("plugin {plugin_id:?} cannot be enabled: {detail}")]
    ContentUnavailable {
        /// plugin id（`<plugin>@<marketplace>`）
        plugin_id: String,
        /// 稳定原因码 + 细节（`install_path_missing:` / `declared_server_missing:` /
        /// `no_projectable_content:` / `skills_not_staged:`）
        detail: String,
    },
    /// enable 失败后**既有启用状态（合并视图）仍为 enabled**：原错误经 `#[source]` 完整保留，
    /// 外层明示既有能力未被关停（Discussion #82 裁决 C / protocol#83 / runtime-contract §2.4）。
    ///
    /// 仅当**回滚前与回滚后** `enabledPlugins` 的有效合并视图均为 `true` 时包装；prior-false / absent
    /// 失败（或 restore 失败导致语义不成立）返回原变体。调用方按变体分类时先用
    /// [`Self::retained_source_deep`] 剥壳。
    #[error("{source} (enable failed; existing enabled state retained)")]
    EnableFailedRetained {
        /// 原始 enable 失败（不吞原异常；`source()` 可追溯）。
        #[source]
        source: Box<PluginInstallError>,
    },
    /// manifest / mcp-servers 解析或 strict 冲突（注册前畸形即抛）。
    #[error(transparent)]
    Manifest(#[from] PluginManifestError),
    /// plugin 根定位 / clone 失败。
    #[error(transparent)]
    Staging(#[from] SkillStagingError),
    /// 账本持久化失败（锁 / I/O）。
    #[error(transparent)]
    Store(#[from] SettingsStoreError),
    /// 注入 MCP 回调失败（已补偿回滚后上抛）。
    #[error(transparent)]
    Hook(#[from] McpHookError),
    /// 独占外部 clone 删除失败（#325）：残留树仍在；账本 / intent / registry / MCP 均未改动（fail-closed）。
    #[error(
        "failed to remove exclusive plugin clone for {plugin_id:?} at {:?}",
        crate::settings::redaction::sanitize_source_path(.path)
    )]
    InstallPathRemovalFailed {
        /// plugin id（`<plugin>@<marketplace>`）。
        plugin_id: String,
        /// 独占外部 clone 根路径（构造时经展示漏斗脱敏）。
        path: String,
    },
    /// settings.json 持锁写 I/O 失败。
    #[error("settings write io error: {0}")]
    Io(#[from] io::Error),
}

impl PluginInstallError {
    /// [`Self::EnableFailedRetained`] 的内层原因；非包装 → `None`。
    #[must_use]
    pub fn retained_source(&self) -> Option<&PluginInstallError> {
        match self {
            Self::EnableFailedRetained { source } => Some(source.as_ref()),
            _ => None,
        }
    }

    /// 剥到最内层错误（多层包装也回到原始变体）；非包装 → 自身。
    ///
    /// 调用方按变体分类（如 CLI 的 `mcp_server_name_conflict` / `plugin_name_conflict` error_code）
    /// **MUST** 先经本方法剥壳，避免被 `EnableFailedRetained` 包装遮住。
    #[must_use]
    pub fn retained_source_deep(&self) -> &PluginInstallError {
        match self {
            Self::EnableFailedRetained { source } => source.retained_source_deep(),
            other => other,
        }
    }
}

// ---------------------------------------------------------------------------
// MCP 注入接缝 / Injected MCP interface（沿用 reconciler `McpTeardown` 的 async-trait 注入风格）
// ---------------------------------------------------------------------------
/// install/enable/uninstall/disable 期 MCP server + inputs 注入接缝 / MCP injection seam。
///
/// CLI 集成层（#48）包 `Computer.aadd_or_aupdate_server`（含 `${input:}` 渲染）/ `aremove_server` /
/// `get_server_status` / `load_plugin_inputs`。`existing_server_names` 与 `register_server` 同属本 trait ⇒
/// **结构性成对**，杜绝 §10.6 冲突闸门静默旁路。`hooks = None` ⇒ ledger-only（见模块文档）。
#[async_trait]
pub trait McpInstallHooks: Send + Sync {
    /// 当前已注册 server：`bundle_id → display 名`（冲突闸门/依赖预检输入）/ registered servers by bundle_id。
    ///
    /// #139/R4：由 `existing_server_names() -> HashSet<String>` 改按 **bundle_id 寻址**（display 名仅供
    /// 「依赖已满足」诊断呈现，非身份键）。`register_server` 与本方法结构性成对，杜绝 §10.6 静默旁路。
    ///
    /// ⚠️ 语义边界（#286 复审 🔴1）：本方法供**诊断/预检**，**不是** existing-wins 的挂载权威——部分 client
    /// hook（如声明面 hook）会把 disabled / 待审批未挂载的声明也返回。跳过挂载的唯一权威是
    /// [`mounted_servers`](Self::mounted_servers)。
    fn existing_servers(&self) -> HashMap<BundleId, ServerName>;

    /// 运行期**已挂载**的 bundle_id 集（existing-wins 的挂载权威，§2.5-1；#286 复审 🔴1）。
    ///
    /// 默认退化为 [`existing_servers`](Self::existing_servers) 的键集（兼容旧 hook，但要求其返回的是**实时
    /// 已挂载实例**）。若本 hook 的 `existing_servers` 含声明面（disabled / 待审批等），**MUST** 覆盖本方法
    /// 只返回已挂载者；`Computer::enable_plugin` 亦会直接注入 manager 活跃集，不依赖本方法。
    ///
    /// 声明面 hook 示例：
    /// ```text
    /// fn existing_servers(&self) -> HashMap<BundleId, ServerName> {
    ///     self.declared.clone()            // 声明面（含未挂载）
    /// }
    /// fn mounted_servers(&self) -> HashSet<BundleId> {
    ///     self.live_mounted.keys().cloned().collect()   // 运行期已挂载
    /// }
    /// ```
    fn mounted_servers(&self) -> HashSet<BundleId> {
        self.existing_servers().into_keys().collect()
    }
    /// 注册 / 更新一个 server（含 `${input:}` 渲染）/ register or update a server。
    ///
    /// # Errors
    /// 注册失败 → [`McpHookError`]（触发 install 补偿回滚）。
    async fn register_server(&self, cfg: MCPServerConfig) -> Result<(), McpHookError>;
    /// 注册一个 server，携带它归属的 plugin_id（`<plugin>@<marketplace>`；`None` = 非 plugin-bound）/
    /// register with the owning plugin id.
    ///
    /// §5.11（a2c-smcp-protocol v0.3.1）：plugin-bound server 配置里的裸 `${input:<id>}` 须按
    /// `<plugin>@<marketplace>/<id>` → 全局 `<id>`（同 kind）序解析。`plugin_id` 即该归属，由 enable/reconcile
    /// （已知 plugin）透传；SDK 据此派生 `PluginScope`（`crate::inputs::plugin_pool::PluginScope`，内部类型）注入渲染路径。
    ///
    /// **默认实现忽略 `plugin_id`**、退化为 [`register_server`](Self::register_server)（外部 hook 未覆盖时维持
    /// 旧行为：plugin 裸 input 仅按全局解析）。SDK 自带 hook 覆盖此方法以启用 scoped 解析；外部 client 欲启用，
    /// 覆盖此方法、在内部把 `plugin_id` 交给 scope-aware mount 路径即可，无需新建公开 API（分叉二裁决）。
    ///
    /// # Errors
    /// 同 [`register_server`](Self::register_server)。
    async fn register_server_with_input_scope(
        &self,
        cfg: MCPServerConfig,
        plugin_id: Option<&str>,
    ) -> Result<(), McpHookError> {
        let _ = plugin_id;
        self.register_server(cfg).await
    }
    /// 停止并摘除一个**运行期** server 实例（按 **bundle_id** 寻址）/ stop & remove a runtime server by bundle_id。
    ///
    /// # 契约（MUST）/ Contract
    /// 本方法 MUST 仅卸载 / 停止运行期实例，**MUST NOT** 修改 durable settings、mcp.json、账本记录或
    /// plugin 意图——治理层单独管理 durable 声明；enable/install 失败回滚与 disable/uninstall 的级联停摘
    /// 都只回滚运行期贡献。把本方法接到会删 durable 声明的实现（如 `Computer::remove_server`，它持久化
    /// 删除 mcp.json）会违反 runtime-contract §2.4「用户声明 / 其他 plugin 依赖条目只移除本 plugin 贡献、
    /// 不回收条目本身」。生产 CLI hook 的正确实现是 `Computer::unmount_server`。
    ///
    /// #139/R4：由 `name: &str` 改 `id: &BundleId`——非对称合理（register 需完整 cfg 才能挂；remove 只需身份
    /// 就能摘）。同名两 server（显式异 bundle_id）从此可精确停摘，不再字典序最小误摘。
    ///
    /// # Errors
    /// 摘除失败 → [`McpHookError`]（uninstall/disable 上抛；install/enable 回滚中仅 WARN）。
    async fn remove_server(&self, id: &BundleId) -> Result<(), McpHookError>;
    /// 注入 plugin-scoped inputs 入池（在 register 之前，使裸 id 经 D2 前缀回退命中，§9.3）/ inject inputs。
    ///
    /// 默认 no-op（`inputs.json` 缺失 / 无需注入时）/ defaults to no-op。
    ///
    /// # Errors
    /// 注入失败 → [`McpHookError`]（触发 install 补偿回滚；已注入的 inputs 不回滚——悬空前缀 def 无害）。
    async fn inject_inputs(&self, _plugin_root: &Path) -> Result<(), McpHookError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 选项 / Options
// ---------------------------------------------------------------------------
/// [`install_plugin`] 选项 / install options。
#[derive(Default)]
pub struct InstallOptions<'a> {
    /// 物化记录 scope（`user|project|local`，默认 `user`）/ install-record scope。
    pub scope: Option<&'a str>,
    /// project/local scope 的锚定目录（#98：进程 cwd；`user` scope 不需要）/ anchor dir for project/local。
    pub project_path: Option<&'a str>,
    /// 仅记录账本版本覆盖（`--version`）；缺省按 entry > plugin.json > commitSha 解析。**不锁定/不改变**
    /// source/ref 或 materialize 内容（内容锁定须在源仓库侧固定 commit/ref）/ ledger-only version metadata.
    pub version: Option<&'a str>,
    /// `true` → catalog 先经守卫 refresh（fetch → 来料清单名预校验 → ff / staged swap，#267），再解析
    /// plugin 根；独立 Git plugin 源重 clone（sha-pin 例外）。清单改名 → `Staging` 错误且零变更。
    pub refresh: bool,
    /// 单次 git 操作超时（`None` → [`DEFAULT_GIT_TIMEOUT`]）/ per-op git timeout。
    pub timeout: Option<Duration>,
    /// `$A2C_SKILL_HOME` 等环境覆盖（`None` → 进程环境）/ env overrides。
    pub env: Option<&'a EnvMap>,
}

/// [`uninstall_plugin`] 选项 / uninstall options。
#[derive(Default)]
pub struct UninstallOptions<'a> {
    /// `None` 删该 id 全部记录；指定则仅删该 scope 记录 / scope filter (None = all)。
    pub scope: Option<&'a str>,
    /// 跳过 bundled server 摘除（保留 config）/ keep bundled servers mounted。
    pub keep_servers: bool,
    /// env 覆盖 / env overrides。
    pub env: Option<&'a EnvMap>,
}

/// [`enable_plugin`] 选项 / enable options。
#[derive(Default)]
pub struct EnableOptions<'a> {
    /// 写 `enabledPlugins` 的 scope（须与安装 scope 一致；默认 `user`）/ scope for enabledPlugins write。
    pub scope: Option<&'a str>,
    /// project/local scope 的锚定目录（#98：进程 cwd；`user` scope 不需要）/ anchor dir for project/local。
    pub project_path: Option<&'a str>,
    /// 单次 git 操作超时（`None` → [`DEFAULT_GIT_TIMEOUT`]）/ per-op git timeout。
    pub timeout: Option<Duration>,
    /// env 覆盖 / env overrides。
    pub env: Option<&'a EnvMap>,
}

/// [`disable_plugin`] 选项 / disable options。
#[derive(Default)]
pub struct DisableOptions<'a> {
    /// 写 `enabledPlugins` 的 scope（须与安装 scope 一致；默认 `user`）/ scope for enabledPlugins write。
    pub scope: Option<&'a str>,
    /// project/local scope 的锚定目录（#98：进程 cwd；`user` scope 不需要）/ anchor dir for project/local。
    pub project_path: Option<&'a str>,
    /// env 覆盖 / env overrides。
    pub env: Option<&'a EnvMap>,
}

// ---------------------------------------------------------------------------
// 内部辅助 / Internal helpers
// ---------------------------------------------------------------------------
/// `<plugin>@<marketplace>` → `(plugin, marketplace)`；非法 key → [`PluginInstallError::Precondition`]。
fn split_plugin_id(plugin_id: &str) -> Result<(String, String), PluginInstallError> {
    let Some((plugin, marketplace)) = split_enabled_plugin_key(plugin_id) else {
        return Err(PluginInstallError::Precondition(
            crate::settings::schema::invalid_plugin_id_message(plugin_id),
        ));
    };
    Ok((plugin.to_string(), marketplace.to_string()))
}

/// 解析 enable/disable 写入的 settings.json 路径与 scope 枚举 / Resolve the settings.json path + scope。
///
/// 可写 scope：`user`（默认）/ `project` / `local`；`managed`/`policy`/未知 → 拒（policy 只读，§5.1）。
fn settings_path_for_scope(
    scope: &str,
    project_path: Option<&str>,
    env: Option<&EnvMap>,
) -> Result<(PathBuf, SettingsScope), PluginInstallError> {
    match scope {
        "user" => Ok((user_settings_path(env), SettingsScope::User)),
        "project" | "local" => {
            let wd = project_path.filter(|s| !s.is_empty()).ok_or_else(|| {
                PluginInstallError::Precondition(format!(
                    "scope {scope:?} requires project_path (process cwd anchor)"
                ))
            })?;
            let wd = Path::new(wd);
            if scope == "project" {
                Ok((workdir_project_settings_path(wd), SettingsScope::Project))
            } else {
                Ok((workdir_local_settings_path(wd), SettingsScope::Local))
            }
        }
        _ => Err(PluginInstallError::Precondition(format!(
            "cannot write enabledPlugins to scope {scope:?} (writable: user|project|local)"
        ))),
    }
}

/// 对指定 scope 的 `enabledPlugins[<plugin_id>]` 施加一次写更新（持锁原子 RMW）/ apply one enabledPlugins write。
///
/// 经 `raw_write::update_raw_settings` 做 strict raw RMW：只改该 key、不毁兄弟、不回写校验视图；
/// corrupt / `enabledPlugins` 非对象 → fail-closed。settings.json 是人编意图层 → 无写保护头。
fn apply_enabled_plugin_write(
    plugin_id: &str,
    value: bool,
    scope: &str,
    project_path: Option<&str>,
    env: Option<&EnvMap>,
) -> Result<bool, PluginInstallError> {
    let (path, scope_enum) = settings_path_for_scope(scope, project_path, env)?;
    // #253：strict raw RMW（共享 helper）——corrupt fail-closed、只改 enabledPlugins[pid]；
    // project scope 的 readRoots 保留 + WARN（A+，不主动删除）。返回的 `changed` 仍是
    // 「enabledPlugins 内容真变」，供 Computer 层只在真变时 bump config revision（#115 R1，方案 A）。
    let outcome =
        raw_write::update_raw_settings(&path, scope_enum == SettingsScope::Project, |map| {
            let plugins = raw_write::object_field_mut(map, FIELD_ENABLED_PLUGINS, &path)?;
            plugins.insert(plugin_id.to_string(), Value::Bool(value));
            Ok(())
        })
        .map_err(|e| PluginInstallError::Store(e.into_store()))?;
    tracing::debug!(
        plugin = plugin_id,
        changed = outcome.changed,
        wrote = outcome.wrote,
        "enabledPlugins raw write"
    );
    Ok(outcome.changed)
}

/// 写 `enabledPlugins[<plugin_id>] = value`（enable/disable 用）/ Write the enable flag。
fn write_enabled_plugin(
    plugin_id: &str,
    value: bool,
    scope: &str,
    project_path: Option<&str>,
    env: Option<&EnvMap>,
) -> Result<bool, PluginInstallError> {
    apply_enabled_plugin_write(plugin_id, value, scope, project_path, env)
}

/// 删除 `enabledPlugins[<plugin_id>]` 键（uninstall 清启用意图条目，协议 §2.4）/ Delete the enable flag key。
///
/// 清除后避免「uninstall → reinstall」残留 `true` 令新装绕过 `installed_disabled` 直接激活。**仅当该键实际存在
/// 才写盘**——从未 enable 的 plugin 卸载时不触碰 settings.json（保 Computer 层 `env=None` 卸载对 `~/.config`
/// 无副作用，见 computer.rs enabledPlugins 测试约定）。project scope 的 `readRoots` 保留 + WARN（A+）。
fn clear_enabled_plugin(
    plugin_id: &str,
    scope: &str,
    project_path: Option<&str>,
    env: Option<&EnvMap>,
) -> Result<(), PluginInstallError> {
    let (path, scope_enum) = settings_path_for_scope(scope, project_path, env)?;
    // #253：strict raw RMW；enabledPlugins 容器畸形 → fail-closed（不再静默覆盖）。
    // 键不存在 / 从未 enable → 不触碰 settings.json；project readRoots 保留 + WARN（A+）。
    raw_write::update_raw_settings(&path, scope_enum == SettingsScope::Project, |map| {
        let Some(plugins) = raw_write::object_field_opt_mut(map, FIELD_ENABLED_PLUGINS, &path)?
        else {
            return Ok(());
        };
        plugins.remove(plugin_id);
        Ok(())
    })
    .map_err(|e| PluginInstallError::Store(e.into_store()))?;
    Ok(())
}

/// 写 `enabledPlugins[<plugin_id>] = true`**仅当该键在该 scope 缺席**（迁移用；不覆盖用户显式 true/false）/ set-if-absent。
fn set_enabled_true_if_absent(
    plugin_id: &str,
    scope: &str,
    project_path: Option<&str>,
    env: Option<&EnvMap>,
) -> Result<(), PluginInstallError> {
    let (path, scope_enum) = settings_path_for_scope(scope, project_path, env)?;
    // #253：strict raw RMW；已有显式值（true / 用户 disable 的 false / 非法兄弟值）一律不覆盖。
    raw_write::update_raw_settings(&path, scope_enum == SettingsScope::Project, |map| {
        let plugins = raw_write::object_field_mut(map, FIELD_ENABLED_PLUGINS, &path)?;
        plugins
            .entry(plugin_id.to_string())
            .or_insert(Value::Bool(true));
        Ok(())
    })
    .map_err(|e| PluginInstallError::Store(e.into_store()))?;
    Ok(())
}

/// 某 plugin 当前**活跃**的 marketplace SKILL name / A plugin's currently-active marketplace SKILL names。
///
/// 过滤 `source == "marketplace:<mp>"` 且 `name` 以 `<plugin>:` 起；仅枚举活跃集（排除孤儿）。
fn plugin_skill_names(registry: &SkillRegistry, marketplace: &str, plugin: &str) -> Vec<String> {
    let want_source = format!("{SOURCE_MARKETPLACE}:{marketplace}");
    let prefix = format!("{plugin}:");
    registry.names_for_source(&want_source, &prefix, false)
}

/// 某 plugin 的 marketplace SKILL name（**含孤儿**，uninstall 清名用）/ All SKILL names incl. orphans。
///
/// **#284**：uninstall 仅在「该 pid 账本记录**全部移除**」时才以含孤儿枚举做注销；retained 记录仍在时
/// registry 完全不动——新增拆除路径切勿照抄「必须清孤儿」而无此门控（python#262 同口径）。
fn plugin_skill_names_all(
    registry: &SkillRegistry,
    marketplace: &str,
    plugin: &str,
) -> Vec<String> {
    let want_source = format!("{SOURCE_MARKETPLACE}:{marketplace}");
    let prefix = format!("{plugin}:");
    registry.names_for_source(&want_source, &prefix, true)
}

/// #326 八轮 🔴1：公开治理写入口 strict preflight（known/intent/ledger）——损坏 fail-closed，零写入、
/// 不触发 loose `.corrupt-*` 改名。
fn strict_preflight_governance_stores(
    home: &Path,
    env: Option<&EnvMap>,
) -> Result<(), PluginInstallError> {
    preflight_governance_stores_strict(Some(home), env)?;
    Ok(())
}

/// 安装层唯一性前置（协议 skill.md §1.5 / conformance-tests.md:365）：已装集合
/// （`installedPlugins` 意图）中不得存在同裸名、不同 marketplace 的 pid。
///
/// 仅读意图文件——失败零变更（不 clone / 不 staging / 不写 intent/ledger/settings、不改 registry）。
fn ensure_bare_plugin_not_installed(
    plugin: &str,
    requested_pid: &str,
    home: &Path,
    env: Option<&EnvMap>,
) -> Result<(), PluginInstallError> {
    let intent = load_installed_plugins_intent_strict(Some(home), env)?;
    for pid in &intent.account.installed_plugins {
        if pid == requested_pid {
            continue;
        }
        if let Some((installed_plugin, _)) = split_enabled_plugin_key(pid) {
            if installed_plugin == plugin {
                return Err(PluginNameConflictError {
                    requested_pid: requested_pid.to_string(),
                    plugin: plugin.to_string(),
                    kind: PluginNameConflictKind::Installed {
                        installed_pid: pid.clone(),
                    },
                }
                .into());
            }
        }
    }
    Ok(())
}

/// #275：清除「未安装 marketplace 源」对目标 plugin 的 SKILL 占名（installed intent 优先）。
///
/// 仅在已装集合内无同裸名冲突（前置门已过）时调用：此时其他 marketplace 源的同名 SKILL 必来自
/// 未安装/仅添加的 plugin，可安全让位给本次安装/启用的源（修复 CLI 离线重建把 add-only 源当 owner）。
fn clear_uninstalled_marketplace_skill_names(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    requested_source: &str,
    skill_prefix: &str,
) {
    let intent = match load_installed_plugins_intent_strict(Some(home), env) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "clear_uninstalled_marketplace_skill_names: strict intent read failed; preserving registry"
            );
            return;
        }
    };
    // pid 粒度保护：只有「该 skill 所属 plugin 的 pid 确在 installedPlugins」才保留占名。
    // marketplace 粒度会把同源其它已装 plugin（如 mp-a 的 beta）误当保护伞，挡住 alpha@mp-b。
    let installed_pids: HashSet<String> =
        intent.account.installed_plugins.iter().cloned().collect();
    let marketplace_prefix = format!("{SOURCE_MARKETPLACE}:");
    let stale: Vec<String> = registry
        .all_refs()
        .into_iter()
        .filter(|(r, _)| {
            if !r.name.starts_with(skill_prefix) || r.source == requested_source {
                return false;
            }
            let Some(mp) = r.source.strip_prefix(&marketplace_prefix) else {
                return false;
            };
            let Some((plugin, _)) = r.name.split_once(':') else {
                return false;
            };
            !installed_pids.contains(&format!("{plugin}@{mp}"))
        })
        .map(|(r, _)| r.name)
        .collect();
    for name in stale {
        registry.unregister(&name);
    }
}

/// #275：清除某 plugin × marketplace 的跨 source 冲突记录（uninstall 后 stale 不应再发诊断）。
fn clear_source_conflicts_for_plugin(
    registry: &mut SkillRegistry,
    plugin: &str,
    marketplace_source: &str,
) {
    let prefix = format!("{plugin}:");
    registry.clear_source_conflicts_where(|c| {
        c.name.starts_with(&prefix)
            && (c.kept_source == marketplace_source || c.rejected_source == marketplace_source)
    });
}

/// 是否属于「本 plugin × 本 source」的跨 source 冲突 / Whether a conflict belongs to this plugin+source。
fn is_own_source_conflict(conflict: &SkillSourceConflict, want_source: &str, prefix: &str) -> bool {
    conflict.rejected_source == want_source && conflict.name.starts_with(prefix)
}

/// 取走「本 plugin × 本 source」的跨 source 冲突（清旧 + 供 stage 后归因）/ Take this plugin's conflicts。
fn take_own_source_conflicts(
    registry: &mut SkillRegistry,
    want_source: &str,
    prefix: &str,
) -> Vec<SkillSourceConflict> {
    let conflicts: Vec<SkillSourceConflict> = registry
        .source_conflicts()
        .iter()
        .filter(|c| is_own_source_conflict(c, want_source, prefix))
        .cloned()
        .collect();
    registry.clear_source_conflicts_where(|c| is_own_source_conflict(c, want_source, prefix));
    conflicts
}

// ---------------------------------------------------------------------------
// enable 内容预检与回滚 / enable content preflight & rollback（#274）
// ---------------------------------------------------------------------------
/// enable 预检结果 / enable content preflight result。
#[derive(Default)]
struct EnablePreflight {
    /// 跨可用记录合并（按 bundle_id 去重）的 bundled server 配置
    servers: Vec<MCPServerConfig>,
    /// 任一可用记录存在可投影 SKILL 包 → staging 必须至少注册一个
    expect_skills: bool,
    /// 可用安装根（诊断用）
    usable_roots: Vec<PathBuf>,
    /// 跨记录 bundle_id 去重：仅**同根 + 同配置**（多 scope 指向同一根）允许合并；异根/异配置仍按
    /// 身份坍缩硬错（保留 base 语义）。
    seen: HashMap<BundleId, (PathBuf, MCPServerConfig)>,
}

/// enable 前置内容检查（纯读、零写盘）：**∀ 记录**安装根存在 ∧ 声明内容可投影。
///
/// 任一记录不可物化其声明内容 → 整体 [`PluginInstallError::ContentUnavailable`]（#274；与 Python
/// `ledger_entry_fully_materialized` 的 ∀ 语义对齐——enable 聚合全部记录的 bundled servers 进同一投影）。
/// **声明态判据**：entry / plugin.json 声明 `skills`/`mcpServers`，或账本记录声明 `mcpServers`，而实际零投影
/// → 失败；真正未声明任何内容的空插件 → 放行（无内容可投影不是失败）。catalog manifest 不可读时回退
/// plugin.json（strict=true）。
fn preflight_enable_content(
    plugin_id: &str,
    plugin: &str,
    marketplace: &str,
    home: &Path,
    records: &[InstalledPluginRecord],
    existing: &HashMap<BundleId, ServerName>,
) -> Result<EnablePreflight, PluginInstallError> {
    // catalog entry 供 skills 覆写目录发现；catalog/manifest 不可读 → 回退 plugin.json。
    // #325 五次复审 🔴4：catalog / install root 读取前过路径边界守卫（symlink/逃逸 → 不读盘外）。
    let catalog_dir = marketplace_skill_dir(home, marketplace, &[]);
    let manifest = if dir_resolves_within(&catalog_dir, home) {
        read_marketplace_manifest(&catalog_dir).ok()
    } else {
        tracing::error!(
            marketplace = %marketplace,
            plugin = plugin_id,
            "enable preflight: catalog path escapes SKILL Home or is symlink; ignoring catalog manifest"
        );
        None
    };
    let entry = manifest
        .as_ref()
        .and_then(|m| find_plugin_entry(m, plugin))
        .cloned();
    let empty_entry = Map::new();

    let mut preflight = EnablePreflight::default();
    let mut reasons: Vec<String> = Vec::new();
    for rec in records {
        let Some(root) = rec
            .install_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(Path::new)
        else {
            reasons.push("install_path_missing: record has no installPath".to_string());
            continue;
        };
        if !dir_resolves_within(root, home) {
            tracing::error!(
                plugin = plugin_id,
                "enable preflight: installPath escapes SKILL Home or is symlink; refusing"
            );
            reasons.push(
                "install_path_outside_home: recorded install root escapes SKILL Home or is symlink"
                    .to_string(),
            );
            continue;
        }
        if !root.is_dir() {
            reasons.push(format!(
                "install_path_missing: recorded install root does not exist: {}",
                root.display()
            ));
            continue;
        }
        let loaded = load_bundled_servers(root)?;
        let actual: HashSet<BundleId> = loaded.iter().map(resolve_bundle_id).collect();
        let plugin_manifest = read_plugin_metadata_checked(root)?;
        let strict = entry.as_ref().is_none_or(entry_is_strict);
        // #274 复审 🟡6：strict=false + plugin.json 声明组件 = 畸形（§4.4），预检与 staging 同口径硬错，
        // 不得把它误判成「真空白插件」。
        if let Some(entry_map) = entry.as_ref() {
            check_strict_conflict(entry_map, &plugin_manifest)?;
        }
        let declared_components = manifest_declared_components(&plugin_manifest);
        // strict=false → entry 为权威组件集，plugin.json 的组件声明不参与（§4.4）。
        let declared_skills = entry
            .as_ref()
            .is_some_and(|e| entry_declares_component(e, "skills"))
            || (strict && declared_components.contains(&"skills"));
        // server 声明只有两条真实来源：账本记录 `mcpServers` 与（strict）plugin.json 的 `mcpServers`
        // 组件；entry 级 `mcpServers` 无加载路径（bundled server 仅从 `<root>/mcp-servers/*.json` 读），
        // 不计为声明。
        let declared_servers =
            !rec.mcp_servers.is_empty() || (strict && declared_components.contains(&"mcpServers"));
        if let Some(missing) = rec.mcp_servers.iter().find(|b| !actual.contains(*b)) {
            reasons.push(format!(
                "declared_server_missing: recorded bundled server {:?} not projectable under {}",
                missing.as_str(),
                root.display()
            ));
            continue;
        }
        if declared_servers && loaded.is_empty() {
            reasons.push(format!(
                "declared_server_missing: declared bundled servers not projectable under {}",
                root.display()
            ));
            continue;
        }
        let entry_ref = entry.as_ref().unwrap_or(&empty_entry);
        let skill_dirs = plugin_skill_container_dirs(entry_ref, &plugin_manifest, root, strict)?;
        let has_skills = has_projectable_skill(&skill_dirs, root)?;
        if declared_skills && !has_skills {
            reasons.push(format!(
                "no_projectable_content: declared SKILL packages not projectable under {}",
                root.display()
            ));
            continue;
        }
        // 真空白插件（未声明任何组件、也无文件）→ 放行：无内容可投影不是失败。
        // 单记录内 bundle_id 身份坍缩仍硬错；跨记录重复由下方按 bundle_id 去重。
        conflict_check(&loaded, existing, plugin_id)?;
        for cfg in loaded {
            let bid = resolve_bundle_id(&cfg);
            match preflight.seen.get(&bid) {
                None => {
                    preflight
                        .seen
                        .insert(bid, (root.to_path_buf(), cfg.clone()));
                    preflight.servers.push(cfg);
                }
                Some((seen_root, seen_cfg)) if seen_root.as_path() == root && seen_cfg == &cfg => {
                    // 多 scope 指向同一根 + 同一配置：同一 server 的重复加载 → 去重（非身份坍缩）。
                }
                Some(_) => {
                    return Err(McpServerNameConflictError(format!(
                        "bundled server {:?} appears in multiple install records with different \
                         install root or config (identity collapse across records)",
                        bid.as_str()
                    ))
                    .into());
                }
            }
        }
        preflight.expect_skills |= has_skills;
        preflight.usable_roots.push(root.to_path_buf());
    }

    // ∀ 记录：任一记录不可物化其声明内容 → 整体失败（不留部分投影；对齐 Python 全量物化判据）。
    if !reasons.is_empty() {
        return Err(PluginInstallError::ContentUnavailable {
            plugin_id: plugin_id.to_string(),
            detail: reasons.join("; "),
        });
    }
    Ok(preflight)
}

/// 把该 plugin 当前活跃 SKILL 重新置 orphan（enable 失败回滚的一致性末态）。
fn orphan_plugin_skills(registry: &mut SkillRegistry, marketplace: &str, plugin: &str) {
    for name in plugin_skill_names(registry, marketplace, plugin) {
        registry.mark_orphan(&name);
    }
}

/// 读目标 scope 的 `enabledPlugins[<id>]` 原始布尔值（缺失/损坏 → `None`）。
fn enabled_plugin_raw_value(
    plugin_id: &str,
    scope: &str,
    project_path: Option<&str>,
    env: Option<&EnvMap>,
) -> Option<bool> {
    let (path, scope_enum) = settings_path_for_scope(scope, project_path, env).ok()?;
    let (map, _) = load_settings_file(&path, scope_enum);
    map.get(FIELD_ENABLED_PLUGINS)?.get(plugin_id)?.as_bool()
}

/// 已写 `enabledPlugins=true` 后的失败：恢复**调用前原值**（absent → 删键；true/false 原样回写），
/// 不得把原 absent 升级成显式 false（会反向覆盖其他 scope 的 true，§2.4 / #274 复审 🟡2）。
fn restore_enabled_plugin(
    plugin_id: &str,
    scope: &str,
    project_path: Option<&str>,
    env: Option<&EnvMap>,
    prior: Option<bool>,
) {
    let res = match prior {
        Some(v) => write_enabled_plugin(plugin_id, v, scope, project_path, env).map(|_| ()),
        None => clear_enabled_plugin(plugin_id, scope, project_path, env),
    };
    if let Err(e) = res {
        tracing::warn!(plugin = plugin_id, error = %e, "enable rollback: restore enabledPlugins failed (ledger may 残留 true)");
    }
}

/// enable 失败诊断的五层合并视图 provider：参数 = 诊断锚点（operation 的 project/local 目录；
/// `None` 用宿主默认锚），返回合并后的 settings。
///
/// 公开别名（`settings::ResolvedSettingsProvider`）：下游实现 `plugin_enable_with_paths` 的
/// provider 参数时可直接命名，无需展开 `dyn Fn` 类型。
pub type ResolvedSettingsProvider<'a> = dyn Fn(Option<&str>) -> Map<String, Value> + 'a;

/// enable 回滚的上下文（内部 seam，`#286`）：承载 existing-wins 与诊断所需的**运行期权威**。
///
/// 全部字段缺省 = 不可用（公开 `enable_plugin` 路径）——existing-wins 退回 hook 的
/// [`mounted_servers`](McpInstallHooks::mounted_servers)、诊断只看文件三层（不读 flag/policy 层，见
/// `plugin_effectively_enabled`）。
#[derive(Default)]
pub(crate) struct EnableReclaimContext<'a> {
    /// 运行期锚点（CLI cwd / `Computer::config_dir`）：无五层解析结果时的 project/local 文件合并锚点。
    pub gate_project_path: Option<&'a str>,
    /// 运行期五层 settings 合并视图的 **provider**（user<project<local<flag<policy），供失败诊断判定
    /// 「回滚前后有效状态是否均为 enabled」。
    ///
    /// 参数 = **诊断锚点**（操作 scope 的 project/local 解析目录；`None` 用宿主默认锚）。provider MUST
    /// 以该锚点解析 project/local 层——固定读宿主 `config_dir` 会在「操作 projectPath != config_dir」时
    /// 误报/漏报 retained。
    ///
    /// **MUST 现算**（不得在 enable 开始前缓存快照）：写后失败需在恢复写盘后求值；pre-state 诊断在写前
    /// 求值。两时点分别取值，禁止用同一旧快照推断（#286 复审 🔴1）。
    pub resolved_settings: Option<&'a ResolvedSettingsProvider<'a>>,
    /// 运行期**已挂载** bundle_id 集（existing-wins 权威）。`None` ⇒ 回退 `hooks.mounted_servers()`。
    pub mounted_bundle_ids: Option<&'a HashSet<BundleId>>,
    /// §4.9.1-2 回收判据「非用户声明」集，用于写后失败时对**本次新挂**做三档判定
    /// （回收 / 只移除本 plugin 贡献）。`None` ⇒ 无法分类，按「只移除本 plugin 贡献」处理
    /// （集合已收窄到本次尝试新挂，不会连坐操作前实例）。
    pub non_plugin_bundle_ids: Option<&'a HashSet<BundleId>>,
}

/// 失败回滚后**合并视图**是否仍为 enabled（诊断判据，不驱动破坏性动作）。
///
/// provider（运行期五层，含 flag/policy）优先且 **MUST 在回滚写盘后求值**；无 provider 时回退
/// 运行期锚点（`gate_project_path`）上的 `user < project < local` 文件三层合并。账本记录不参与——
/// 「有效状态」锚定本次操作锚点，别的 project 锚点的 true 不应让诊断过度报告。
///
/// 注：公开 `enable_plugin`（ctx 缺省）不读 flag/policy 层；嵌入方/CLI 经 [`EnableReclaimContext`] 提供
/// `resolved_settings` 后完整覆盖五层（#286 复审 🟡4）。
fn plugin_effectively_enabled(
    plugin_id: &str,
    gate_project_path: Option<&str>,
    resolved_settings: Option<&ResolvedSettingsProvider<'_>>,
    env: Option<&EnvMap>,
) -> bool {
    if let Some(provider) = resolved_settings {
        // 以**操作锚点**解析 project/local 层（provider 内部不得固定用宿主 config_dir）。
        return provider(gate_project_path)
            .get(FIELD_ENABLED_PLUGINS)
            .and_then(|m| m.get(plugin_id))
            .and_then(Value::as_bool)
            == Some(true);
    }
    let mut effective: Option<bool> = None;
    if let Some(v) = enabled_plugin_raw_value(plugin_id, "user", None, env) {
        effective = Some(v);
    }
    if let Some(pp) = gate_project_path.filter(|s| !s.is_empty()) {
        for scope in ["project", "local"] {
            if let Some(v) = enabled_plugin_raw_value(plugin_id, scope, Some(pp), env) {
                effective = Some(v);
            }
        }
    }
    effective == Some(true)
}

/// 包装 prior-true 失败诊断：用 [`PluginInstallError::EnableFailedRetained`] 保留原错误并明示
/// 「既有启用状态已保留」（Discussion #82 裁决 C）。
///
/// 协议条件是「回滚**前**与回滚**后**有效状态均为 enabled」：调用方须传
/// `prior_effectively_enabled && plugin_effectively_enabled(post)`，不得只看回滚后——否则
/// prior-absent 写入 true 后回滚失败（restore 仅 WARN）会被误报为「既有状态保留」。
/// prior-false / absent 失败返回原变体，不制造「仍启用」的错误暗示。
fn wrap_enable_failure(
    err: PluginInstallError,
    plugin_id: &str,
    scope: &str,
    retained_enabled: bool,
) -> PluginInstallError {
    if !retained_enabled {
        return err;
    }
    tracing::warn!(
        plugin = plugin_id,
        scope,
        prior_enabled_retained = true,
        error = %err,
        "enable failed; existing enabled state retained (rollback restored pre-operation state)"
    );
    PluginInstallError::EnableFailedRetained {
        source: Box::new(err),
    }
}

/// 写后失败：撤销**本次尝试新挂**的 server（runtime-contract §2.4 写后失败 ④ / §4.9.1-2）。
///
/// 回滚基线 = 操作前快照：只处理 `attempt_ids`（`remounted` ∪ 失败者 `bundle_id`），绝不触碰
/// 操作前已存在的实例。三档判定：
/// - 可回收（无其他 plugin 依赖 ∧ 非用户声明）→ **回收**；
/// - 用户声明 / 其他 plugin 依赖 → **只移除本 plugin 贡献**（durable 声明保留）。
///
/// rust 生产 hook 的 `remove_server` 是**运行期 unmount**（`CliMcpHooks::remove_server` →
/// `Computer::unmount_server`），不删 durable settings / mcp.json / 账本记录，因此后两档的可观测
/// 差异落在 durable 声明保留上，而非是否调用 remove——**两档动作相同**（都卸载本次运行期实例），
/// `mode` 只作结构化日志分类。`non_plugin_bundle_ids == None`（公开 `enable_plugin` 缺省）时无法
/// 判定归属，按「只移除本 plugin 贡献」处理（mode 标记 `unknown_owner`）；集合已收窄到本次尝试，
/// 不会连坐操作前实例。
///
/// 摘除失败仅 WARN——best-effort；boot reconcile 是 additive-only，**不会**卸载残留运行期实例，
/// 需进程重启或显式 teardown 清理。不得吞原始失败原因。
async fn cleanup_attempt_servers(
    attempt_ids: &HashSet<BundleId>,
    plugin_id: &str,
    home: &Path,
    non_plugin_bundle_ids: Option<&HashSet<BundleId>>,
    env: Option<&EnvMap>,
    hooks: Option<&dyn McpInstallHooks>,
) {
    let Some(h) = hooks else {
        return;
    };
    if attempt_ids.is_empty() {
        return;
    }
    let mut ids: Vec<BundleId> = attempt_ids.iter().cloned().collect();
    ids.sort();
    // 仅当提供「非用户声明」判据时才需要账本/他 plugin 依赖做三档分类；否则按
    // 「只移除本 plugin 贡献」处理（mode 仅日志），避免无谓读账本。
    let reclaimable = match non_plugin_bundle_ids {
        Some(non_plugin) => {
            let installed = match load_installed_plugins_strict_gc(Some(home), env) {
                Ok(file) => file,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "cleanup_attempt_servers: strict ledger read failed; skipping reclaim classification"
                    );
                    return;
                }
            };
            let other =
                crate::settings::reconciler::other_plugin_mcp_deps(&installed.account, plugin_id);
            crate::settings::reconciler::reclaimable_mcp_deps(&ids, &other, non_plugin)
        }
        None => Vec::new(),
    };
    for id in &ids {
        let mode = if reclaimable.contains(id) {
            "reclaim"
        } else if non_plugin_bundle_ids.is_some() {
            // 用户声明 / 其他 plugin 依赖：只移除本 plugin 贡献（运行期实例），durable 条目保留。
            "remove_plugin_contribution"
        } else {
            "remove_plugin_contribution_unknown_owner"
        };
        match h.remove_server(id).await {
            Ok(()) => tracing::info!(
                bundle_id = %id.as_str(),
                plugin = plugin_id,
                mode,
                "enable rollback: attempt server cleaned"
            ),
            Err(e) => tracing::warn!(
                bundle_id = %id.as_str(),
                plugin = plugin_id,
                mode,
                error = %e,
                "enable rollback: remove_server failed (best-effort; runtime instance may persist until process restart or explicit teardown)"
            ),
        }
    }
}

/// 该 plugin 物化记录里全部声明依赖 **bundle_id**（跨 scope 记录并集）/ All declared dependency bundle_ids。
fn bundled_servers_of(home: &Path, plugin_id: &str, env: Option<&EnvMap>) -> HashSet<BundleId> {
    let installed = match load_installed_plugins_strict_gc(Some(home), env) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "bundled_servers_of: strict ledger read failed; treating as no bundled servers"
            );
            return HashSet::new();
        }
    };
    let mut out: HashSet<BundleId> = HashSet::new();
    if let Some(records) = installed.account.plugins.get(plugin_id) {
        for rec in records {
            out.extend(rec.mcp_servers.iter().cloned());
        }
    }
    out
}

/// 从 `known_marketplaces.json` 解析的 marketplace 身份 / resolved marketplace identity。
struct ResolvedMarketplaceSource {
    /// marketplace git source。
    source: Value,
    /// 账本 `commitSha`（version fallback）。
    commit_sha: Option<String>,
    /// 账本 `manifestNameBaseline`（#267 refresh 改名守卫；legacy = `None`）。
    manifest_name_baseline: Option<String>,
}

/// 从 `known_marketplaces.json` 取 marketplace 的 git source + commitSha + baseline；未添加 → 拒。
fn resolve_marketplace_source(
    marketplace: &str,
    home: &Path,
    env: Option<&EnvMap>,
) -> Result<ResolvedMarketplaceSource, PluginInstallError> {
    // #326 七轮 🔴1：strict 只读——损坏 known 不得被 loose 读取改名 `.corrupt-*` 或静默清空。
    let known = load_known_marketplaces_strict(Some(home), env)?;
    let record = known.account.marketplaces.get(marketplace).ok_or_else(|| {
        PluginInstallError::Precondition(format!(
            "marketplace {marketplace:?} not added (run 'marketplace add' first)"
        ))
    })?;
    if !record.source.is_object() {
        return Err(PluginInstallError::Precondition(format!(
            "marketplace {marketplace:?} has no valid source record"
        )));
    }
    let commit_sha = record
        .extra
        .get("commitSha")
        .and_then(Value::as_str)
        .map(String::from);
    Ok(ResolvedMarketplaceSource {
        source: record.source.clone(),
        commit_sha,
        manifest_name_baseline: record.manifest_name_baseline.clone(),
    })
}

/// 共享「目标 marketplace catalog 物化/校验」helper（#326 五轮）：install/enable/recovery 同源，不再由
/// CLI 私有 `rebuild_registry` 兜底。
///
/// - catalog 已存在且路径守卫通过 → 共享离线复用校验（[`validate_marketplace_clone_offline_reuse`]：清单/baseline
///   + git 根 + origin 同源 + 非破坏性 gitfile 策略）。
/// - 既有目录合法（校验通过且托管同源 clone）→ 复用不触网；空目录/损坏 clone/非 git 根/baseline 改名
///   → guarded repair（staged swap，swap 自身仍按严格 `.git` 目录策略校验）。
/// - 缺失 → 经 guarded [`refresh_marketplace_clone`] 物化 catalog（`plugin_filter` 空集只 clone 不注册 SKILL；§5.14 校验复用该路径）。
/// - `recorder=None` 不写 known/ledger/intent/settings；legacy baseline=None 改名/advisory 仅记录 WARN，不持久化 baseline。
/// - 需要钉住 legacy baseline 请显式 `marketplace refresh` / `install --refresh`；任何失败（离线/改名/路径守卫/未添加）均可见错误上抛。
async fn ensure_marketplace_catalog_present_with_resolved(
    marketplace: &str,
    resolved: &ResolvedMarketplaceSource,
    home: &Path,
    env: Option<&EnvMap>,
    timeout: Duration,
) -> Result<(), PluginInstallError> {
    let catalog_dir = marketplace_skill_dir(home, marketplace, &[]);
    if !dir_resolves_within(&catalog_dir, home) {
        tracing::error!(
            marketplace = %marketplace,
            "catalog ensure: catalog path escapes SKILL Home or is symlink; refusing"
        );
        return Err(PluginInstallError::Precondition(format!(
            "marketplace {marketplace:?} catalog escapes SKILL Home or is symlink"
        )));
    }
    if catalog_dir.is_dir() {
        match validate_marketplace_clone_offline_reuse(
            marketplace,
            resolved.manifest_name_baseline.as_deref(),
            &resolved.source,
            &catalog_dir,
            home,
            timeout,
            env,
        )
        .await
        {
            Ok(decision) => {
                if let Some(line) = format_manifest_advisory(
                    "catalog ensure",
                    marketplace,
                    &decision.advisory,
                    decision.applied_baseline.as_deref(),
                ) {
                    tracing::warn!(
                        marketplace = %marketplace,
                        applied_baseline = ?decision.applied_baseline,
                        advisory = %line,
                        "catalog ensure: legacy manifest-name advisory (baseline not persisted; run marketplace refresh to pin)"
                    );
                }
                return Ok(());
            }
            Err(failure) => {
                tracing::warn!(
                    marketplace = %marketplace,
                    error = %failure,
                    "catalog ensure: existing catalog failed offline reuse validation (manifest/baseline/git identity); attempting guarded repair"
                );
            }
        }
    }
    let empty_filter: HashSet<String> = HashSet::new();
    let mut scratch = SkillRegistry::new();
    let outcome = refresh_marketplace_clone(
        marketplace,
        &resolved.source,
        &mut scratch,
        home,
        resolved.manifest_name_baseline.as_deref(),
        false,
        timeout,
        env,
        None,
        Some(&empty_filter),
        false,
    )
    .await;
    if let Some(failure) = outcome.failure {
        tracing::error!(
            marketplace = %marketplace,
            error = %failure,
            "catalog ensure: guarded marketplace clone/refresh failed"
        );
        return Err(PluginInstallError::Staging(SkillStagingError(format!(
            "marketplace {marketplace:?} catalog ensure failed: {failure}"
        ))));
    }
    if let Some(line) = format_manifest_advisory(
        "catalog ensure",
        marketplace,
        &outcome.advisory,
        outcome.applied_baseline.as_deref(),
    ) {
        tracing::warn!(
            marketplace = %marketplace,
            applied_baseline = ?outcome.applied_baseline,
            advisory = %line,
            "catalog ensure: legacy manifest-name advisory (baseline not persisted; run marketplace refresh to pin)"
        );
    }
    if !catalog_dir.is_dir() || !dir_resolves_within(&catalog_dir, home) {
        tracing::error!(
            marketplace = %marketplace,
            "catalog ensure: catalog missing after guarded materialize"
        );
        return Err(PluginInstallError::Precondition(format!(
            "marketplace {marketplace:?} catalog missing after ensure"
        )));
    }
    Ok(())
}

/// 解析 known source + 共享 catalog ensure（调用方尚未解析 source 时使用）。
async fn ensure_marketplace_catalog_present(
    marketplace: &str,
    home: &Path,
    env: Option<&EnvMap>,
    timeout: Duration,
) -> Result<(), PluginInstallError> {
    let catalog_dir = marketplace_skill_dir(home, marketplace, &[]);
    if !dir_resolves_within(&catalog_dir, home) {
        tracing::error!(
            marketplace = %marketplace,
            "catalog ensure: catalog path escapes SKILL Home or is symlink; refusing"
        );
        return Err(PluginInstallError::Precondition(format!(
            "marketplace {marketplace:?} catalog escapes SKILL Home or is symlink"
        )));
    }
    let resolved = resolve_marketplace_source(marketplace, home, env)?;
    ensure_marketplace_catalog_present_with_resolved(marketplace, &resolved, home, env, timeout)
        .await
}

/// bundled server 依赖模型预检（#139/D3，§7.2/§10.6）/ Bundled-server dependency-model precheck。
///
/// **心智转变（D3）**：plugin ↔ MCP server 是**依赖关系**（以 bundle_id 声明），非所有关系。故：
/// - **硬错误 fail-fast**：同一 plugin manifest 内两 server 归一**同 bundle_id**（身份坍缩，不可自动消歧
///   ——须显式设不同 `bundleId`）。这是唯一保留的硬门（协议 §身份正交性）。
/// - **不再阻止**：声明的 bundle_id 本地已有（`existing` 命中）= **依赖已满足** → 仅诊断提示、交 reconcile，
///   **不**抛错、**不**阻止安装（推翻旧「外来同名硬抛」——name 允许碰撞、永不做键）。
fn conflict_check(
    servers: &[MCPServerConfig],
    existing: &HashMap<BundleId, ServerName>,
    plugin_id: &str,
) -> Result<(), McpServerNameConflictError> {
    let mut seen: HashSet<BundleId> = HashSet::new();
    for cfg in servers {
        let bid = resolve_bundle_id(cfg);
        if !seen.insert(bid.clone()) {
            return Err(McpServerNameConflictError(format!(
                "two servers in plugin {plugin_id:?} resolve to the same bundle_id {:?} (identity \
                 collapse); set an explicit distinct bundleId to disambiguate.",
                bid.as_str()
            )));
        }
        // D3：同 bundle_id 本地已有 = 依赖已满足，非冲突——仅提示（不阻止、交 reconcile）。
        if let Some(existing_name) = existing.get(&bid) {
            tracing::info!(
                plugin = plugin_id,
                bundle_id = %bid.as_str(),
                existing = %existing_name,
                "#139/D3: declared MCP dependency already present in the declaration set; remount decision uses the runtime mounted set (§2.5-1)"
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 物化原语（install 与账本重建共享）/ shared materialization primitives
// ---------------------------------------------------------------------------
/// 物化前置产物（install 与账本重建 [`materialize_plugin_record`] 共享）/ shared materialization output。
///
/// 由 [`materialize_plugin`] 产出：解析 marketplace 源 → 定位 plugin root（可 git clone）→ 载入 bundled
/// servers → 解析版本。承载 install 下游（冲突闸 / 注册 / 账本）与账本重建所需的全部字段；`entry` / `manifest`
/// / `plugin_manifest` 等 prologue-only 中间态不逃逸（`resolved_version` 已在 [`materialize_plugin`] 内先算）。
struct MaterializedPlugin {
    /// plugin 名（pid `@` 前段）/ plugin name。
    plugin: String,
    /// marketplace 名（pid `@` 后段）/ marketplace name。
    marketplace: String,
    /// marketplace git source（供 skills staging 复用）/ marketplace source。
    source: Value,
    /// plugin 物化落点（bundled server 从此解析 + 账本 `installPath`）/ install path。
    plugin_root: PathBuf,
    /// 解析出的 bundled MCP server 配置 / bundled MCP server configs。
    servers: Vec<MCPServerConfig>,
    /// 版本回退（git HEAD / catalog sha，账本 `commitSha`）/ version fallback sha。
    version_fallback: Option<String>,
    /// 最终解析版本（账本 `version`）/ resolved version。
    resolved_version: Option<String>,
    /// 外部 plugin 树事务（#325 八次复审 🟡8）：install / 账本重建全成功才 `commit` 丢弃旧树备份；
    /// 后续校验/写账失败提前返回时 Drop 自动回滚还原旧树。
    external_tx: ExternalPluginTx,
}

impl MaterializedPlugin {
    /// 外部 plugin 树变更提交（删除旧树备份 + marker）。
    fn commit_external_tx(&mut self) {
        self.external_tx.commit();
    }
}

/// 物化 plugin 前置：解析源 → catalog 物化/离线校验 → 定位 root（必要时 clone）→ 载入 bundled servers →
/// 解析版本 / Resolve source, materialize/validate catalog, locate root, load bundled servers, resolve version。
///
/// install 与账本重建（[`materialize_plugin_record`]）复用此原语，**杜绝两条物化路径漂移**——重建出的
/// `installPath` / bundled 名集必与 install 当初写入的一致。`strict_check=true` 时执行 §4.4 strict 冲突门
/// （install 用；账本重建免检，见 [`materialize_plugin_record`]）。
///
/// **catalog 模式（#326 五轮）**：`ensure_catalog=true`（install）→ 共享 guarded ensure（已有目录离线
/// 清单/baseline+git root 校验，合法复用；否则 guarded staged-swap 自愈/缺失 clone）；`ensure_catalog=false`
/// （账本重建）→ **严格离线**，仅复用既有 catalog/外部 plugin 树并做离线校验，缺失/损坏 fail-fast 不触网。
///
/// # Errors
/// marketplace 未添加 / catalog 缺失/损坏/改名（离线模式不自愈不 clone）/ manifest 畸形 / plugin 不在清单 /
/// 定位失败（源不可达）/ bundled server JSON 畸形 / strict 冲突 → [`PluginInstallError`]。
#[allow(clippy::too_many_arguments)]
async fn materialize_plugin(
    plugin_id: &str,
    home: &Path,
    env: Option<&EnvMap>,
    refresh: bool,
    timeout: Duration,
    version_override: Option<&str>,
    strict_check: bool,
    ensure_catalog: bool,
) -> Result<MaterializedPlugin, PluginInstallError> {
    let (plugin, marketplace) = split_plugin_id(plugin_id)?;
    let resolved = resolve_marketplace_source(&marketplace, home, env)?;
    let catalog_dir = marketplace_skill_dir(home, &marketplace, &[]);
    if ensure_catalog {
        // #326：install / enable 共享 guarded catalog ensure（已有目录离线校验+自愈；缺失 clone 经
        // `refresh_marketplace_clone` 按 known baseline 物化；失败可见、不写 known/ledger/recorder）。
        ensure_marketplace_catalog_present_with_resolved(
            &marketplace,
            &resolved,
            home,
            env,
            timeout,
        )
        .await?;
    } else {
        // #326 五轮：账本重建严格离线——仅复用既有 catalog（离线清单/baseline 校验），缺失/损坏/改名
        // fail-fast 不触网、不 clone；外部 plugin 源缺失同样不 clone。
        if !dir_resolves_within(&catalog_dir, home) {
            tracing::error!(
                marketplace = %marketplace,
                "offline materialize: catalog path escapes SKILL Home or is symlink; refusing"
            );
            return Err(PluginInstallError::Precondition(format!(
                "marketplace {marketplace:?} catalog escapes SKILL Home or is symlink"
            )));
        }
        if !catalog_dir.is_dir() {
            return Err(PluginInstallError::Precondition(format!(
                "marketplace {marketplace:?} catalog not cloned at {} (offline ledger rebuild does not clone)",
                catalog_dir.display()
            )));
        }
        let decision = validate_marketplace_clone_offline_reuse(
            &marketplace,
            resolved.manifest_name_baseline.as_deref(),
            &resolved.source,
            &catalog_dir,
            home,
            timeout,
            env,
        )
        .await
        .map_err(|failure| {
            PluginInstallError::Staging(SkillStagingError(format!(
                "marketplace {marketplace:?} offline catalog validation failed: {failure}"
            )))
        })?;
        if let Some(line) = format_manifest_advisory(
            "offline materialize",
            &marketplace,
            &decision.advisory,
            decision.applied_baseline.as_deref(),
        ) {
            tracing::warn!(
                marketplace = %marketplace,
                applied_baseline = ?decision.applied_baseline,
                advisory = %line,
                "offline materialize: legacy manifest-name advisory (baseline not persisted)"
            );
        }
    }
    let (source, commit_sha) = (resolved.source, resolved.commit_sha);

    // #325 五次复审 🔴4：物化入口先守卫 catalog 路径（catalog 自身/中间段 symlink/逃逸 → fail-closed；
    // 不读盘外清单、不写账本/意图、不注册 SKILL）。
    if !dir_resolves_within(&catalog_dir, home) {
        tracing::error!(
            marketplace = %marketplace,
            "install: catalog path escapes SKILL Home or is symlink; refusing materialize"
        );
        return Err(PluginInstallError::Precondition(format!(
            "marketplace {marketplace:?} catalog escapes SKILL Home or is symlink"
        )));
    }
    if !catalog_dir.is_dir() {
        return Err(PluginInstallError::Precondition(format!(
            "marketplace {marketplace:?} catalog not cloned at {} (run 'marketplace add/refresh' first)",
            catalog_dir.display()
        )));
    }

    let manifest = read_marketplace_manifest(&catalog_dir)?;
    let entry = find_plugin_entry(&manifest, &plugin).ok_or_else(|| {
        PluginInstallError::Precondition(format!(
            "plugin {plugin:?} not found in marketplace {marketplace:?} manifest"
        ))
    })?;

    // ①-④：定位 + 解析（注册前，畸形即抛 → 原子前置）
    let root_base = plugin_root_base(&manifest);
    let mut external_tx = ExternalPluginTx::new(home);
    let (plugin_root, version_fallback) = locate_plugin_root_tx(
        &marketplace,
        &plugin,
        entry,
        &catalog_dir,
        &root_base,
        home,
        commit_sha.as_deref(),
        refresh,
        timeout,
        env,
        &mut external_tx,
        ensure_catalog,
    )
    .await?;
    // plugin.json 读一次复用（strict 检测 + version 解析共用）/ read once, reuse。
    let plugin_manifest = read_plugin_metadata_checked(&plugin_root)?;
    if strict_check {
        // strict mode 冲突检测（§4.4）：早检——挂 server / 注册 skill 前拦截，保证原子失败。
        check_strict_conflict(entry, &plugin_manifest)?;
    }
    let servers = load_bundled_servers(&plugin_root)?;
    // entry 借用自 manifest、不可逃逸 → 在此算 resolved_version（借用检查强制，非仅风格）。
    let resolved_version = version_override
        .map(String::from)
        .or_else(|| resolve_plugin_version(entry, &plugin_manifest, version_fallback.as_deref()));

    Ok(MaterializedPlugin {
        plugin,
        marketplace,
        source,
        plugin_root,
        servers,
        version_fallback,
        resolved_version,
        external_tx,
    })
}

/// 由物化产物构造账本派生记录 + 写入（同 scope 替换、异 scope 保留数组合并）/ Build & upsert the ledger record.
///
/// install 与账本重建复用。`extra` 组装 scope/projectPath?/version?/commitSha?/installedAt/lastUpdated；
/// `installedAt` 取当前时刻（账本重建时即重建时刻，原值不可复原）。返回写入的记录。
///
/// # Errors
/// 账本写失败（锁 / I/O）→ [`PluginInstallError`]。
fn write_ledger_record(
    home: &Path,
    plugin_id: &str,
    scope: &str,
    project_path: Option<&str>,
    m: &MaterializedPlugin,
    env: Option<&EnvMap>,
) -> Result<InstalledPluginRecord, PluginInstallError> {
    // #139：账本存 bundle_id（身份键），非 display 名——防 drift（显式 bundleId 的 server 改名后账本不过期）。
    let bundled: Vec<BundleId> = m.servers.iter().map(resolve_bundle_id).collect();
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

    let mut extra: Map<String, Value> = Map::new();
    extra.insert("scope".into(), Value::String(scope.to_string()));
    if let Some(pp) = project_path.filter(|s| !s.is_empty()) {
        extra.insert(
            "projectPath".into(),
            Value::String(Path::new(pp).to_string_lossy().into_owned()),
        );
    }
    if let Some(v) = &m.resolved_version {
        extra.insert("version".into(), Value::String(v.clone()));
    }
    if let Some(sha) = &m.version_fallback {
        extra.insert("commitSha".into(), Value::String(sha.clone()));
    }
    extra.insert("installedAt".into(), Value::String(now.clone()));
    extra.insert("lastUpdated".into(), Value::String(now));

    let record = InstalledPluginRecord {
        install_path: Some(m.plugin_root.to_string_lossy().into_owned()),
        mcp_servers: bundled,
        extra,
    };

    let pid = plugin_id.to_string();
    let scope_owned = scope.to_string();
    let put_record = record.clone();
    // 多 scope 数组：替换同 scope 记录、保留其它 scope（v0.2.1 常见单元素）。strict RMW（损坏 fail-closed）。
    update_installed_plugins_checked_strict_gc(Some(home), env, move |data| {
        let plugins = &mut data.account.plugins;
        let mut kept: Vec<InstalledPluginRecord> = plugins
            .get(&pid)
            .map(|recs| {
                recs.iter()
                    .filter(|r| {
                        r.extra.get("scope").and_then(Value::as_str) != Some(scope_owned.as_str())
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        kept.push(put_record);
        plugins.insert(pid, kept);
        ((), true)
    })?;
    Ok(record)
}

/// 从 `installedPlugins` 意图为单个 plugin **重物化账本派生缓存**（`installPath` + `bundledMcpServers`）/ rebuild ledger record from intent.
///
/// v0.3.0 conformance §63（账本删除无损）：账本 `installed_plugins.json` 被外部删除/损坏后，boot / reconcile
/// 据 `installedPlugins` 意图重建其派生缓存，使 enabled plugin 的 bundled server 与归属重现。复用
/// `materialize_plugin`（`refresh=false` 离线复用既有 clone）+ `write_ledger_record`，故重建的 `installPath`
/// / bundled 名集与 install 当初一致。
///
/// **只写账本**：不写 `installedPlugins` 意图（本就是重建依据）、不写 `enabledPlugins`、不 stage skills（phase 1
/// [`recover_marketplace_skills`](crate::settings::recovery::recover_marketplace_skills) 负责）、不挂 server
/// （phase 2 经 hooks 负责）。**不得**以 `install_plugin(hooks=None)` 实现——install 末尾 `mark_orphan` 会反向
/// orphan phase 1 刚复活的 enabled skill。
///
/// **两条 intent-inherent 降级**：① 记录固定写 `scope="user"`（意图是扁平集、无 scope，原 project/local scope
/// 不可复原——与「跨重启可靠启用写 user scope」指引一致）；② `installedAt` 为重建时刻（原值丢失）。
/// **`strict_check=false`**（与 phase 1 `stage_one_plugin` 的再检查不对称是刻意）：pid 已在装机时过 strict，
/// `refresh=false` 复用同一 manifest，重建期不重复门控（避免 catalog 漂移令恢复误失败）。
/// **严格离线（#326 五轮）**：仅复用既有 catalog 并做离线清单/baseline 校验；catalog/外部 plugin 树缺失
/// 或损坏时 fail-fast（不 clone/fetch、不触网、不阻塞启动），调用方按降级记录处理。
///
/// # Errors
/// 见 `materialize_plugin` / `write_ledger_record`（catalog 未 clone/损坏、manifest 畸形、外部树缺失、账本写失败）。
/// 调用方（boot 恢复 [`rematerialize_missing_ledger_records`](crate::settings::recovery::rematerialize_missing_ledger_records)）
/// 遇 `Err` 应降级记录、不阻断其余恢复。
pub async fn materialize_plugin_record(
    plugin_id: &str,
    home: &Path,
    env: Option<&EnvMap>,
    timeout: Duration,
) -> Result<InstalledPluginRecord, PluginInstallError> {
    strict_preflight_governance_stores(home, env)?;
    let mut m =
        materialize_plugin(plugin_id, home, env, false, timeout, None, false, false).await?;
    let record = write_ledger_record(home, plugin_id, "user", None, &m, env)?;
    m.commit_external_tx();
    Ok(record)
}

// ---------------------------------------------------------------------------
// install / uninstall / enable / disable
// ---------------------------------------------------------------------------
/// 显式安装单个 plugin = **物化 + 登记 `installed_disabled`，不激活**（v0.3.0，协议 §2.4）/ Install (staged, inactive)。
///
/// v0.3.0：install 与 enable 分离。install **只**物化并写声明式安装意图，**不**激活能力——其 SKILL 注册后即
/// `orphan`（不进 `get_skills`），bundled MCP server **不**挂、inputs **不**注入、**不**写 `enabledPlugins`
/// （absent = 未启用 → `installed_disabled`）。激活全部交给 [`enable_plugin`]。
///
/// 顺序：⓪ **★安装层唯一性闸门**（#275：`installedPlugins` 意图内同裸名 `<plugin>` 跨 marketplace 唯一；
/// 命中即拒绝、零变更，且先于 materialize）→ ⓪' `refresh` 时**先刷新/校验 catalog 工作副本**
/// （`refresh_marketplace_working_copy_classified`：来料清单改名/缺失/非法/损坏在**任何物化之前**以 `Staging` 拒绝；
/// 网络失败降级为保留旧 catalog，见 #267）→ ① 解析 id + mp source；② 要求 catalog 已 clone、读
/// marketplace.json 定位 entry；③ `locate_plugin_root` 定位 plugin 根（必要时 clone）；④ strict 冲突检测 +
/// [`load_bundled_servers`]（注册前畸形即抛）；⑤ **★冲突闸门**（外来 MCP 同名硬抛、零变更——满足
/// 「install 拒绝 foreign name conflict」，虽本步不挂载）；⑥ stage skills → 立即 `mark_orphan`（不投影；
/// 若本 plugin 的 SKILL 已被其它 source 占名则恢复 registry 快照并拒绝，add-first 边界 fail-closed）；
/// ⑦ **config-first 写 `installedPlugins` 全局安装意图**（权威，锁内二次同名复核）→ ⑧ 写账本（派生缓存）。
///
/// **失败原子性（#325 九次复审 🟡1）**：`snapshot` 之后所有可失败步骤（intent/ledger 写等）统一在
/// tail 结果中收口，失败时恢复 registry 快照；外部 plugin 树由 `ExternalPluginTx` Drop 回滚。若 intent
/// 已写而 ledger 写失败，尽力移除本次新插入的 intent 以保持意图/账本一致；若该回滚也失败或进程崩溃
/// 遗留 dangling intent，则由启动恢复 [`rematerialize_missing_ledger_records`](crate::settings::recovery::rematerialize_missing_ledger_records)
/// 从 intent 重建账本收敛（intent 为权威）。
///
/// # Errors
/// 见 [`PluginInstallError`]（冲突 / 前置 / manifest / 定位 / 意图 / 账本）。
pub async fn install_plugin(
    plugin_id: &str,
    registry: &mut SkillRegistry,
    home: &Path,
    options: InstallOptions<'_>,
    hooks: Option<&dyn McpInstallHooks>,
) -> Result<InstalledPluginRecord, PluginInstallError> {
    // #326 八轮 🔴1：公开 install 入口 strict preflight（known/intent/ledger）——损坏 fail-closed、零写入。
    strict_preflight_governance_stores(home, options.env)?;
    let mut refreshed_working_copy: Option<MarketplaceWorkingCopy> = None;
    let result = install_plugin_inner(
        plugin_id,
        registry,
        home,
        options,
        hooks,
        &mut refreshed_working_copy,
    )
    .await;
    // #325 八次复审 🟡9：仅正常返回（成功或明确 Err）显式丢弃 swap 旧备份+marker；取消/panic 时
    // future 被 drop 不会到达此处，`MarketplaceWorkingCopy` 无 Drop 清理 → 旧树+marker 保留供恢复。
    if let Some(copy) = &refreshed_working_copy {
        copy.discard_trash();
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn install_plugin_inner(
    plugin_id: &str,
    registry: &mut SkillRegistry,
    home: &Path,
    options: InstallOptions<'_>,
    hooks: Option<&dyn McpInstallHooks>,
    refreshed_working_copy: &mut Option<MarketplaceWorkingCopy>,
) -> Result<InstalledPluginRecord, PluginInstallError> {
    let scope = options.scope.unwrap_or("user");
    let timeout = options.timeout.unwrap_or(DEFAULT_GIT_TIMEOUT);
    let env = options.env;

    // ⓪ #275 安装层唯一性前置（协议 skill.md §1.5 / conformance-tests.md:365）：已装集合内同一裸名
    //    `<plugin>` 只能来自一个 marketplace。必须在 [`materialize_plugin`] 之前，保证拒绝时零变更。
    let (plugin, marketplace) = split_plugin_id(plugin_id)?;
    ensure_bare_plugin_not_installed(&plugin, plugin_id, home, env)?;

    // ⓪' #267 / §5.14：`refresh=true` 时若 catalog 已存在，先刷新/校验工作副本（来料清单名），身份失败在
    //    **任何**物化（含外部 plugin clone）与 registry 变更之前返回；catalog 缺失时跳过本预检，交
    //    materialize_plugin 的共享 guarded ensure 按 known baseline 物化/校验（失败可见、零写）。
    //
    //    `refreshed_working_copy` 由外层包装器在正常返回（成功/明确失败）时显式 `discard_trash`；
    //    panic/取消不走清理，旧 `.trash` 备份+marker 保留供恢复（#325 八次复审 🟡7/🟡9）。
    if options.refresh && marketplace_skill_dir(home, &marketplace, &[]).is_dir() {
        let resolved = resolve_marketplace_source(&marketplace, home, env)?;
        match refresh_marketplace_working_copy_classified(
            &marketplace,
            &resolved.source,
            home,
            resolved.manifest_name_baseline.as_deref(),
            timeout,
            env,
        )
        .await
        {
            Ok(copy) => {
                // legacy（baseline None）首次观测：钉住来料清单名，否则改名永远不被后续 refresh 检测
                // （与 `marketplace refresh` / reconcile 的 `record_with_baseline` 同语义，#267 审查 🔴）。
                if resolved.manifest_name_baseline.is_none() {
                    if let Some(baseline) = copy.applied_baseline.as_deref() {
                        let mp = marketplace.clone();
                        let new_baseline = baseline.to_string();
                        if let Err(e) =
                            update_known_marketplaces_checked_strict(Some(home), env, move |file| {
                                if let Some(entry) = file.account.marketplaces.get_mut(&mp) {
                                    if entry.manifest_name_baseline.is_none() {
                                        entry.manifest_name_baseline = Some(new_baseline);
                                    }
                                }
                                ((), true)
                            })
                        {
                            tracing::warn!(
                                marketplace = %marketplace,
                                error = %e,
                                "install: failed to pin manifestNameBaseline (degraded)"
                            );
                        }
                    }
                }
                if let Some(line) = crate::skills::staging::format_manifest_advisory(
                    "install",
                    &marketplace,
                    &copy.advisory,
                    copy.applied_baseline.as_deref(),
                ) {
                    tracing::warn!(
                        marketplace = %marketplace,
                        advisory = ?copy.advisory,
                        applied_baseline = copy.applied_baseline.as_deref(),
                        message = %line,
                        "install: legacy manifest-name advisory"
                    );
                }
                *refreshed_working_copy = Some(copy);
            }
            Err(classified) => {
                let failure = classified.error;
                // #326 九/十轮 🔴3/🟡9：换目录 unmanaged / 真路径守卫 WorkDirIo 必须硬失败上抛，不能降级继续
                // （后续 ensure 不校验 origin，会从异源无关仓物化并写 intent/ledger）；但 untracked 保全碰撞/
                // 复制失败只是本轮 refresh 未完成（旧 catalog 完整保留可用），按可恢复 I/O 降级，旧树继续服务。
                let preserve_only =
                    classified.class == Some(MarketplaceFailureClass::UntrackedPreservationFailed);
                if !preserve_only
                    && matches!(
                        failure,
                        crate::skills::MarketplaceStageError::SwapTargetUnmanaged { .. }
                            | crate::skills::MarketplaceStageError::WorkDirIo { .. }
                    )
                {
                    tracing::error!(
                        marketplace = %marketplace,
                        error = %failure,
                        "install: marketplace refresh rejected by work-dir guard; aborting without fallback"
                    );
                    return Err(PluginInstallError::Staging(SkillStagingError(
                        failure.to_string(),
                    )));
                }
                // §5.14 refresh 改名 / 清单坏：validation 拒绝（稳定 reason 日志 + 结构化错误），旧注册/
                // 内容/能力保持 active。
                if let Some(reason) = failure.manifest_identity_reason() {
                    tracing::error!(
                        marketplace = %marketplace,
                        reason = reason,
                        error = %failure,
                        "install: rejected marketplace refresh by manifest identity pre-check \
                         (existing registration/content kept)"
                    );
                    return Err(PluginInstallError::Staging(SkillStagingError(
                        failure.to_string(),
                    )));
                }
                // 网络 / I-O：失败降级铁律——保留旧 catalog 继续（不应用未校验内容）。
                tracing::error!(
                    marketplace = %marketplace,
                    error = %failure,
                    "install: marketplace refresh failed; continuing with the existing catalog (degraded)"
                );
            }
        }
    }

    // ①-④：解析 mp source + 定位 plugin 根（必要时 clone）+ strict 冲突检测 + 载入 bundled servers（注册前
    // 畸形即抛 → 原子前置）。install 与账本重建 [`materialize_plugin_record`] 共享此原语，杜绝物化路径漂移。
    let mut m = materialize_plugin(
        plugin_id,
        home,
        env,
        options.refresh,
        timeout,
        options.version,
        true,
        true,
    )
    .await?;

    // ⑤：★依赖预检（零变更，#139/D3）。existing = 现注册 `bundle_id → display 名`（仅供「依赖已满足」诊断）。
    let existing = hooks
        .map(McpInstallHooks::existing_servers)
        .unwrap_or_default();
    conflict_check(&m.servers, &existing, plugin_id)?;

    // —— 过闸：物化但**不激活**（v0.3.0，协议 §2.4：install 落 `installed_disabled`）——
    // 不挂 server、不注入 inputs（延到 [`enable_plugin`]）；skills 注册后立即 orphan（不进 `get_skills`）。
    let filter: HashSet<String> = std::iter::once(m.plugin.clone()).collect();
    // #275：stage 前快照 + 让未安装 marketplace 源让位（installed intent 优先）+ 清本 plugin/source
    // 旧冲突记录；stage 后仍出现的跨源冲突（如 user/mcp 占名或并发抢跑）fail-closed，恢复快照。
    let want_source = format!("{SOURCE_MARKETPLACE}:{}", m.marketplace);
    let skill_prefix = format!("{}:", m.plugin);
    // 快照成本 O(n)（registry 条目数）；管理面低频操作，可接受。
    let snapshot = registry.clone();
    // #325 九次复审 🟡1：snapshot 之后所有可失败步骤统一走下方 tail Result，失败时一次性恢复 registry
    // 快照（新增步骤只要放进 tail 即自动收口；不再散落 `*registry = snapshot`）。
    let tail: Result<(InstalledPluginRecord, Vec<String>), PluginInstallError> = async {
        clear_uninstalled_marketplace_skill_names(
            &mut *registry,
            home,
            env,
            &want_source,
            &skill_prefix,
        );
        let _ = take_own_source_conflicts(&mut *registry, &want_source, &skill_prefix);
        // skills 注册：catalog（预校验路径）与外部 plugin clone（materialize_plugin）均已刷新 → 此处只登记，
        // 不再重复 pull；plugin 级失败降级，但守卫/预检失败（🟡7）fail-closed。
        let staged_result = stage_marketplace_skills_checked(
            &m.marketplace,
            &m.source,
            &mut *registry,
            home,
            MarketplaceStageOptions {
                plugin_filter: Some(&filter),
                refresh: false,
                timeout: Some(timeout),
                env,
                ..Default::default()
            },
        )
        .await;
        if let Some(failure) = &staged_result.failure {
            tracing::error!(
                marketplace = %m.marketplace,
                plugin = plugin_id,
                error = %failure,
                "install: marketplace staging guard/precondition failed; aborting before intent/ledger writes"
            );
            return Err(PluginInstallError::Staging(SkillStagingError(
                failure.to_string(),
            )));
        }
        let staged_skills = staged_result.registered;
        let source_conflicts = take_own_source_conflicts(&mut *registry, &want_source, &skill_prefix);
        if !source_conflicts.is_empty() {
            return Err(PluginNameConflictError {
                requested_pid: plugin_id.to_string(),
                plugin: m.plugin.clone(),
                kind: PluginNameConflictKind::SkillSource {
                    conflicts: source_conflicts,
                },
            }
            .into());
        }
        // installed_disabled 末态：本 plugin 全部 skill 置 orphan（镜像 [`disable_plugin`]；enable 再翻活）。
        for name in plugin_skill_names(&*registry, &m.marketplace, &m.plugin) {
            registry.mark_orphan(&name);
        }

        // ⑦：★config-first 先写 `installedPlugins` 全局安装意图（权威）。
        //    #275 TOCTOU 硬化：锁内再查一次同裸名（前置门在 materialize 之前，防另一进程在窗口内抢先安装）；
        //    命中则**放弃落盘**（intent 逐字节不变），返回后恢复 registry 快照并报冲突（账本尚未写）。
        let pid_intent = plugin_id.to_string();
        let bare_for_intent = plugin.clone();
        let mut raced_with: Option<String> = None;
        let mut intent_inserted = false;
        try_update_installed_plugins_intent_strict(
            |file| {
                for other in &file.account.installed_plugins {
                    if other != &pid_intent {
                        if let Some((installed_plugin, _)) = split_enabled_plugin_key(other) {
                            if installed_plugin == bare_for_intent.as_str() {
                                raced_with = Some(other.clone());
                                return false;
                            }
                        }
                    }
                }
                intent_inserted = file.account.installed_plugins.insert(pid_intent.clone());
                true
            },
            Some(home),
            env,
        )?;
        if let Some(installed_pid) = raced_with {
            return Err(PluginNameConflictError {
                requested_pid: plugin_id.to_string(),
                plugin,
                kind: PluginNameConflictKind::Installed { installed_pid },
            }
            .into());
        }

        // ⑧：★再写账本（派生缓存，仅全成功；与账本重建复用 [`write_ledger_record`]）
        let record = match write_ledger_record(home, plugin_id, scope, options.project_path, &m, env) {
            Ok(record) => record,
            Err(e) => {
                // #325 九次复审 🟡1：intent 已落盘而 ledger 写失败 → 尽力移除本次新插入的 intent（保持
                // 意图/账本一致）；若回滚也失败，残留意向由启动恢复 rematerialize_missing_ledger_records
                // 从 intent 重建账本收敛（intent 为权威）。
                if intent_inserted {
                    let pid_rollback = plugin_id.to_string();
                    if let Err(rb) = try_update_installed_plugins_intent_strict(
                        |file| file.account.installed_plugins.shift_remove(&pid_rollback),
                        Some(home),
                        env,
                    ) {
                        tracing::error!(
                            plugin = plugin_id,
                            error = %rb,
                            "install: failed to roll back install intent after ledger write failure;                              dangling intent will converge on boot recovery (rematerialize_missing_ledger_records)"
                        );
                    }
                }
                return Err(e);
            }
        };
        Ok((record, staged_skills))
    }
    .await;
    let (record, staged_skills) = match tail {
        Ok(done) => done,
        Err(e) => {
            *registry = snapshot;
            return Err(e);
        }
    };
    // #325 八次复审 🟡8：外部 plugin 树事务仅在全部校验 + 意图 + 账本成功后提交；此前任何失败
    // 提前返回时 `MaterializedPlugin::external_tx` Drop 回滚还原旧外部树。
    m.commit_external_tx();
    tracing::info!(
        plugin = plugin_id,
        skills_staged = staged_skills.len(),
        "installed plugin"
    );
    Ok(record)
}

/// 卸载单个 plugin（删 plugin 独占外部 clone + 注销 skills（**仅该 pid 账本记录全部移除时**）+ **按 retained
/// 判据**回收 bundled server + 删账本记录）/ Uninstall。
///
/// `scope=None` 删该 id 全部记录；指定 scope 仅删该 scope 记录。未安装 / 无匹配 → `false`（no-op）。
///
/// ⚠️ **文件归属（#271 方案 A）**：只有 **plugin 独占的外部 clone** `<home>/marketplace/.plugins/<mp>/<plugin>`
/// 会被删除（`remove_plugin_install_path`），且仅在**无 retained 账本记录**的 installPath 仍引用该 clone 时
/// （指定 scope 卸载保留其余 scope 仍依赖的 clone）。相对源（`source: "./plugins/x"`）的 `installPath` 位于
/// **共享 catalog clone**
/// `<home>/marketplace/<mp>/...`——该树是 marketplace 级缓存，兄弟插件、剩余 scope 与重装都依赖它，MUST NOT 在此删除；
/// 归 `marketplace remove` / reconcile / prune 清理。
///
/// 协议 §4.9.1-3 的「停摘自足」指停摘名单在账本移除**之前**取得且仅依赖账本字段，与 installPath 树是否删除无关。
///
/// **#284 多 scope retained 语义**：文件（本单 §271）、server（§4.9.1-2）、skills 三者同源于 `retained`
/// 记录集合，但粒度不同——文件看「retained 的 installPath 是否仍引用该 clone」、server 看「retained 声明的
/// 依赖」、skills 看「是否还有 retained 记录」。故 retained 记录 installPath 缺失/损坏时文件侧会删 clone 而
/// skills 仍保留，是**有意分叉**，勿把一侧改成另一侧。skills（含孤儿）与 source 冲突诊断仅在该 pid 账本记录
/// **全部移除**时注销/清除；判据是「有无 retained 记录」而非「是否指定了 scope」（只装一个 scope 时指定该
/// scope 卸载，记录即全部移除，照常注销）。server 回收把 retained 记录计入「仍有依赖者」，只有最后一份声明
/// 该依赖的记录被移除时才回收。
///
/// [`uninstall_plugin_detailed`] 成功结果（#325 五次复审）/ detailed uninstall outcome.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UninstallOutcome {
    /// 旧 `Ok(true)`（实际移除；`false` = no-op）。
    pub removed: bool,
    /// 是否已发生任何本地副作用（clone 删除 / hook 停摘尝试 / 账本或 intent 写入 / SKILL 注销）。
    pub mutated: bool,
}

/// [`uninstall_plugin_detailed`] 失败明细：保留公开错误 + 失败前是否已发生部分变更 / detailed failure.
#[derive(Debug)]
pub(crate) struct UninstallFailure {
    /// 公开结构化错误（Display 与 `uninstall_plugin` 完全一致）。
    pub error: PluginInstallError,
    /// 失败前是否已发生副作用（调用方据此标脏/广播/`changed=true`）。
    pub mutated: bool,
}

/// # Errors
/// id 非法 / `remove_server` 失败 / 账本写失败 → [`PluginInstallError`]。
pub async fn uninstall_plugin(
    plugin_id: &str,
    registry: &mut SkillRegistry,
    home: &Path,
    options: UninstallOptions<'_>,
    non_plugin_bundle_ids: &HashSet<BundleId>,
    hooks: Option<&dyn McpInstallHooks>,
) -> Result<bool, PluginInstallError> {
    match uninstall_plugin_detailed(
        plugin_id,
        registry,
        home,
        options,
        non_plugin_bundle_ids,
        hooks,
    )
    .await
    {
        Ok(outcome) => Ok(outcome.removed),
        Err(failure) => Err(failure.error),
    }
}

/// [`uninstall_plugin`] 的 crate 内部细化入口：返回 [`UninstallOutcome`] 或携带 `mutated` 的
/// [`UninstallFailure`]，供 Computer/CLI/REPL/remove_marketplace 在「失败但已部分变更」时标脏/广播。
pub(crate) async fn uninstall_plugin_detailed(
    plugin_id: &str,
    registry: &mut SkillRegistry,
    home: &Path,
    options: UninstallOptions<'_>,
    non_plugin_bundle_ids: &HashSet<BundleId>,
    hooks: Option<&dyn McpInstallHooks>,
) -> Result<UninstallOutcome, UninstallFailure> {
    let (plugin, marketplace) = split_plugin_id(plugin_id).map_err(|error| UninstallFailure {
        error,
        mutated: false,
    })?;
    let marketplace_source = format!("{SOURCE_MARKETPLACE}:{marketplace}");
    let env = options.env;
    strict_preflight_governance_stores(home, env).map_err(|error| UninstallFailure {
        error,
        mutated: false,
    })?;
    let installed =
        load_installed_plugins_strict_gc(Some(home), env).map_err(|e| UninstallFailure {
            error: e.into(),
            mutated: false,
        })?;
    let records = match installed.account.plugins.get(plugin_id) {
        Some(r) if !r.is_empty() => r.clone(),
        _ => {
            // 账本无记录：正常即「未安装」no-op。但若 `installedPlugins` 意图仍残留该 pid（config-first 下 install
            // 写意图后写账本失败留下的悬挂条目）→ 收敛：从意图移除 + 清 enabledPlugins（否则 list/info 会永久显示
            // 「已安装但无详情」，仅重装同 pid 才自愈；且 gc 的孤儿判定=账本∉意图，与此相反、清不掉）。
            let dangling = load_installed_plugins_intent_strict(Some(home), env)
                .map_err(|e| UninstallFailure {
                    error: e.into(),
                    mutated: false,
                })?
                .account
                .installed_plugins
                .contains(plugin_id);
            if dangling {
                let pid_intent = plugin_id.to_string();
                if let Err(e) = update_installed_plugins_intent_strict(
                    move |file| {
                        file.account.installed_plugins.shift_remove(&pid_intent);
                    },
                    Some(home),
                    env,
                ) {
                    return Err(UninstallFailure {
                        error: e.into(),
                        mutated: false,
                    });
                }
                // best-effort 清 user scope 残留旗（存在性守卫：无旗则不触碰文件）。
                if let Err(e) = clear_enabled_plugin(plugin_id, "user", None, env) {
                    tracing::warn!(plugin = plugin_id, error = %e, "uninstall: clear dangling enabledPlugins failed");
                    // #253：CLI 未安装 tracing subscriber——best-effort 清理失败必须对用户可见，
                    // 否则 stale flag 会静默残留（下次重装继承 true）。
                    #[cfg(feature = "cli")]
                    let _ = writeln!(
                        std::io::stderr(),
                        "warning: failed to clear enabledPlugins[{plugin_id}] in user scope: {e}; settings file left unchanged"
                    );
                }
                // #275 复审 🔴：dangling-intent 路径同样须注销 registry 条目（含 install stage 后留下
                // 的 orphan），否则「按 uninstall 指引换源」在本进程内仍是死路（跨源守卫会拒绝新源）。
                for name in plugin_skill_names_all(registry, &marketplace, &plugin) {
                    registry.unregister(&name);
                }
                clear_source_conflicts_for_plugin(registry, &plugin, &marketplace_source);
                tracing::info!(
                    plugin = plugin_id,
                    "uninstall: converged dangling install-intent (no ledger record)"
                );
                return Ok(UninstallOutcome {
                    removed: true,
                    mutated: true,
                });
            }
            tracing::info!(plugin = plugin_id, "uninstall: not installed (no-op)");
            return Ok(UninstallOutcome::default());
        }
    };

    let in_scope = |r: &InstalledPluginRecord| {
        options.scope.is_none() || r.extra.get("scope").and_then(Value::as_str) == options.scope
    };
    let targeted: Vec<&InstalledPluginRecord> = records.iter().filter(|r| in_scope(r)).collect();
    if targeted.is_empty() {
        tracing::info!(plugin = plugin_id, scope = ?options.scope, "uninstall: no record in scope (no-op)");
        return Ok(UninstallOutcome::default());
    }
    let retained: Vec<&InstalledPluginRecord> = records.iter().filter(|r| !in_scope(r)).collect();

    // #271：按「引用」判定而非记录数——仅当**没有 retained 记录**的 installPath 仍落在该 plugin 独占外部
    // clone `<home>/marketplace/.plugins/<mp>/<plugin>` 内时才删除。跨 scope 源类型变化（如 user 为 Git 源、
    // project 为相对源）下，按记录数门控会在先卸 user 时误保留 ext clone，随后卸 project 又不再命中 → 永久泄漏。
    let ext_clone_still_referenced = retained.iter().any(|r| {
        r.install_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some_and(|ip| {
                is_external_plugin_install_path(Path::new(ip), home, &marketplace, &plugin)
            })
    });

    // 停摘自足：依赖名单在账本记录移除**之前**取得，且仅依赖账本自身字段（与 installPath 树是否删除无关）。
    let mut mutated = false;
    let mut deps: Vec<BundleId> = Vec::new();
    for rec in &targeted {
        if let Some(ip) = rec.install_path.as_deref().filter(|s| !s.is_empty()) {
            if !ext_clone_still_referenced {
                // #271：只删 plugin 独占外部 clone；共享 catalog 树保留（归 marketplace 级清理）。
                // #325：删除失败必须在任何 registry 注销 / MCP 停摘 / 账本与 intent 写入之前 fail-closed
                //（对齐 python `InstallPathRemovalError`；保持账本+intent+skills 不变，可重试）。
                match remove_plugin_install_path(Path::new(ip), home, &marketplace, &plugin) {
                    crate::settings::reconciler::InstallPathRemoval::Removed => mutated = true,
                    crate::settings::reconciler::InstallPathRemoval::NotExclusive => {}
                    crate::settings::reconciler::InstallPathRemoval::Failed => {
                        tracing::error!(
                            plugin = %plugin_id,
                            path = %crate::settings::redaction::sanitize_source_path(ip),
                            "uninstall: failed to remove exclusive plugin clone; keeping ledger, intent and skills"
                        );
                        return Err(UninstallFailure {
                            error: PluginInstallError::InstallPathRemovalFailed {
                                plugin_id: plugin_id.to_string(),
                                path: crate::settings::redaction::sanitize_source_path(ip),
                            },
                            mutated,
                        });
                    }
                }
            }
        }
        for id in &rec.mcp_servers {
            if !deps.contains(id) {
                deps.push(id.clone());
            }
        }
    }

    // hooks 停摘移到 ledger/intent 与 registry 注销之前/之后的顺序权衡：hook 可能失败，先处理它并在每次
    // 调用前置位 mutated（五次复审：失败 victim 也可能已部分变更）；registry 注销移到可失败写入之后以缩小
    // 部分态窗口。
    if !options.keep_servers {
        if let Some(h) = hooks {
            // #139/§4.9.1-2 回收判据：无其他 plugin 依赖 ∧ 非用户声明。用户/宿主自有 server 永不连坐。
            // #284：同 pid 的 retained 记录（本次未移除的其他 scope）仍声明依赖 ⇒ 计入「仍有依赖者」，
            // 只有最后一份声明该依赖的记录被移除时才回收。
            let retained_records: Vec<InstalledPluginRecord> =
                retained.iter().map(|r| (*r).clone()).collect();
            let other = crate::settings::reconciler::other_plugin_mcp_deps_with_retained(
                &installed.account,
                plugin_id,
                &retained_records,
            );
            let mut reclaim = crate::settings::reconciler::reclaimable_mcp_deps(
                &deps,
                &other,
                non_plugin_bundle_ids,
            );
            reclaim.sort();
            for id in &reclaim {
                if let Err(e) = h.remove_server(id).await {
                    return Err(UninstallFailure {
                        error: e.into(),
                        mutated,
                    });
                }
                // 仅成功停摘后计为真实副作用（失败调用不计 mutated，零副作用 Err 不得标脏/广播）。
                mutated = true;
            }
        }
    }

    // 清启用意图前先收集 targeted scope（§2.4：uninstall 清 `enabledPlugins` 条目，避免 reinstall 残留旗）。
    let scopes_to_clear: Vec<(String, Option<String>)> = targeted
        .iter()
        .map(|r| {
            (
                r.extra
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("user")
                    .to_string(),
                r.extra
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            )
        })
        .collect();

    // 账本写入仅在成功后才计为真实副作用（写失败时 mutated 只反映之前真实发生的 clone/hook 变更）。
    let pid = plugin_id.to_string();
    let pid_check = pid.clone();
    let scope_owned = options.scope.map(String::from);
    let ledger_has_pid_after =
        match update_installed_plugins_checked_strict_gc(Some(home), env, move |data| {
            let plugins = &mut data.account.plugins;
            match &scope_owned {
                None => {
                    plugins.shift_remove(&pid);
                }
                Some(sc) => {
                    let remaining: Vec<InstalledPluginRecord> = plugins
                        .get(&pid)
                        .map(|recs| {
                            recs.iter()
                                .filter(|r| {
                                    r.extra.get("scope").and_then(Value::as_str)
                                        != Some(sc.as_str())
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    if remaining.is_empty() {
                        plugins.shift_remove(&pid);
                    } else {
                        plugins.insert(pid, remaining);
                    }
                }
            }
            (data.account.plugins.contains_key(&pid_check), true)
        }) {
            Ok(v) => {
                mutated = true;
                v
            }
            Err(e) => {
                return Err(UninstallFailure {
                    error: e.into(),
                    mutated,
                })
            }
        };

    // 该 pid 已无任何 scope 账本记录 → 从全局安装意图 `installedPlugins` 移除（config-first 权威随之收敛）。
    if !ledger_has_pid_after {
        let pid_intent = plugin_id.to_string();
        if let Err(e) = update_installed_plugins_intent_strict(
            move |file| {
                file.account.installed_plugins.shift_remove(&pid_intent);
            },
            Some(home),
            env,
        ) {
            return Err(UninstallFailure {
                error: e.into(),
                mutated,
            });
        }
    }

    // #275：注销 active **与 orphan**（installed_disabled）条目——按 uninstall 指引换源后，名字须在本进程
    // 内立即释放，否则后续 install/enable 仍被 registry 守卫拒绝。
    //
    // #284（mirror python#262 裁决 A）：拆除按「该 pid 账本记录是否全部移除」门控——指定 scope 卸载且其余
    // scope 记录仍在（`retained` 非空）时 registry **完全不动**（active + orphan 原样、冲突诊断保留）。判据是
    // 「有无 retained 记录」而**非**「是否指定了 scope」；否则同进程内技能消失、重启 boot 又按 retained 记录
    // 重 stage——同一操作前后矛盾。全部记录移除时才连孤儿一并注销（#257 闭环）：disable → uninstall 的残留
    // 孤儿会被跨 source 守卫当作「先到者」，令后续换源 install/enable 永久失败。
    if retained.is_empty() {
        for name in plugin_skill_names_all(registry, &marketplace, &plugin) {
            registry.unregister(&name);
        }
        // 冲突诊断同理：plugin 仍在其他 scope 安装时，本 plugin × 本 source 的冲突仍成立。
        clear_source_conflicts_for_plugin(registry, &plugin, &marketplace_source);
    }

    // 清 targeted scope 的 `enabledPlugins[id]` 残留旗（best-effort：清理性，失败不回退已完成的卸载）。
    for (scope, project_path) in &scopes_to_clear {
        if let Err(e) = clear_enabled_plugin(plugin_id, scope, project_path.as_deref(), env) {
            tracing::warn!(plugin = plugin_id, scope = %scope, error = %e, "uninstall: clear enabledPlugins failed (stale flag may 残留)");
            #[cfg(feature = "cli")]
            let _ = writeln!(
                std::io::stderr(),
                "warning: failed to clear enabledPlugins[{plugin_id}] in {scope} scope: {e}; settings file left unchanged"
            );
        }
    }

    tracing::info!(plugin = plugin_id, "uninstalled plugin");
    Ok(UninstallOutcome {
        removed: true,
        mutated: true,
    })
}

/// 禁用单个 plugin = 整 plugin 下线（§4.3 决策 #6）/ Disable = take the whole plugin offline。
///
/// ① 写 `enabledPlugins[id]=false`；② 停并摘除其 bundled MCP server；③ 隐藏 skills（mark_orphan，物化层不动）。
/// 区别于 [`uninstall_plugin`]：disable 留 installed 记录、可经 [`enable_plugin`] 一键回滚。
///
/// ⚠️ **scope 契约**：`scope` 须与安装 scope 一致（调用方从上下文传），否则 `enabledPlugins[id]=false` 写错层、
/// 与 live 态背离。真值已在账本 `installed_plugins.json` 每条 record 的 `scope` 内——**CLI 接线层（#48）应据
/// `record.scope` 解析后再传**消除 footgun。本层刻意**不**自动回查（账本可含多 scope 记录、回查有歧义；保 Python
/// parity，由调用方决策）。⚠️ **非原子**：先写 settings 再摘 server / orphan skill；`remove_server` 抛错留半态——靠
/// reconcile 兜底。
///
/// # Returns
/// `Ok(changed)`＝`enabledPlugins[id]` 是否真的从 true→false（#115 R1）；已禁用再禁用 → `Ok(false)`。
///
/// # Errors
/// id 非法 / settings 写失败 / `remove_server` 失败 → [`PluginInstallError`]。
pub async fn disable_plugin(
    plugin_id: &str,
    registry: &mut SkillRegistry,
    home: &Path,
    options: DisableOptions<'_>,
    non_plugin_bundle_ids: &HashSet<BundleId>,
    hooks: Option<&dyn McpInstallHooks>,
) -> Result<bool, PluginInstallError> {
    let (plugin, marketplace) = split_plugin_id(plugin_id)?;
    strict_preflight_governance_stores(home, options.env)?;
    let scope = options.scope.unwrap_or("user");
    // `changed`＝enabledPlugins 真的从 true→false（#115 R1）；已 disable 再 disable → false。server 停摘 /
    // skill orphan 幂等、仍无条件执行（不因 no-op 而漏兜底），仅**配置内容**变化由 `changed` 表达上抛。
    let changed = write_enabled_plugin(plugin_id, false, scope, options.project_path, options.env)?;
    if let Some(h) = hooks {
        // #139/§4.9.1-2 回收判据：只停摘无其他 plugin 依赖 ∧ 非用户声明者（用户/宿主自有 server 永不连坐）。
        let deps: Vec<BundleId> = bundled_servers_of(home, plugin_id, options.env)
            .into_iter()
            .collect();
        let installed = load_installed_plugins_strict_gc(Some(home), options.env)?;
        let other =
            crate::settings::reconciler::other_plugin_mcp_deps(&installed.account, plugin_id);
        let mut reclaim =
            crate::settings::reconciler::reclaimable_mcp_deps(&deps, &other, non_plugin_bundle_ids);
        reclaim.sort();
        for id in &reclaim {
            h.remove_server(id).await?;
        }
    }
    orphan_plugin_skills(registry, &marketplace, &plugin);
    tracing::info!(
        plugin = plugin_id,
        scope,
        "disabled plugin (servers detached, skills orphaned)"
    );
    Ok(changed)
}

/// 启用单个 plugin（复用既有内容；缺失 marketplace catalog 时经共享 guarded ensure 物化，不重装 plugin）/
/// Enable = restore existing materialization; missing catalog is healed by guarded ensure (no plugin reinstall)。
///
/// ① 已确认 installed + bare-name 唯一性后，缺失目标 marketplace catalog 经共享 guarded ensure 物化
/// （已有目录离线校验+自愈；缺失 clone 按 baseline 校验；失败 fail-closed、不写 known/ledger/recorder）；
/// ① **∀ 记录内容预检（零写盘）**：每条记录的 `installPath` 存在、其**声明内容**（entry / plugin.json /
/// 账本声明的 skills·mcpServers）可投影；任一记录不可物化 → 整体
/// [`PluginInstallError::ContentUnavailable`] 且按 §2.4 恢复操作前状态（#274；Discussion #82）。
/// 真空白插件（未声明任何组件）放行——无内容可投影不是失败。② 写 `enabledPlugins[id]=true`；
/// ③ 复活 skills（re-stage：register_or_update 翻活孤儿，refresh=false 复用 clone）——预检期望有 SKILL
/// 但本次零注册（staging 被吞的失败）同样回滚为失败；④ 重挂 servers（失败原子回滚）。未安装 → 拒（零网络）。
///
/// **不做 plugin 内容自动恢复**：plugin 自身内容缺失不触发 re-materialize / 重新安装（仍由预检报
/// [`PluginInstallError::ContentUnavailable`]）；仅 marketplace catalog clone 缺失/不合法由共享 ensure
/// 按 known baseline guarded 修复/物化。
///
/// **失败回滚（#274/#286 follow-up；Discussion #82 裁决 C / runtime-contract §2.4）**：
/// - **预检失败（零写）**：不写 settings、不动 registry / hook——回滚基线 = 操作前快照；
///   有效 prior-true 时返回 [`PluginInstallError::EnableFailedRetained`]（既有启用状态保留）。
/// - **写后失败**：目标 scope raw **精确恢复调用前原值**（absent → 删键，不升级成显式 `false`；
///   false / true 原样回写）；registry 回填 staging 前快照；server 仅清理**本次尝试新挂**集合
///   （含 register 部分成功的失败者），按 §4.9.1-2 三档判定（可回收 / 只移除本 plugin 贡献）。
///   操作前已存在的 orphan / 活跃条目保持 pre-state。
/// - 公开入口缺省不带运行期权威：existing-wins 退回 hook 的 [`McpInstallHooks::mounted_servers`]、
///   诊断只看文件三层——完整权威（manager 挂载集 / 五层含 flag·policy 的 settings / 运行期锚点）须经
///   `enable_plugin_with_reclaim` 供给。
///
/// ⚠️ **scope 契约**：同 [`disable_plugin`]。
///
/// # Returns
/// `Ok(changed)`＝`enabledPlugins[id]` 是否真的从非-true→true（#115 R1）；幂等 re-enable → `Ok(false)`。
///
/// # Errors
/// id 非法 / 未安装 / 内容不可投影（[`PluginInstallError::ContentUnavailable`]）/ manifest 畸形 / 冲突 /
/// settings 写失败 / 注入失败 → [`PluginInstallError`]；失败按上述阶段语义回滚。
pub async fn enable_plugin(
    plugin_id: &str,
    registry: &mut SkillRegistry,
    home: &Path,
    options: EnableOptions<'_>,
    hooks: Option<&dyn McpInstallHooks>,
) -> Result<bool, PluginInstallError> {
    enable_plugin_with_reclaim(
        plugin_id,
        registry,
        home,
        options,
        EnableReclaimContext::default(),
        hooks,
    )
    .await
}

/// [`enable_plugin`] 的内部 seam（#286）：额外携带运行期权威（[`EnableReclaimContext`]）。
///
/// - `non_plugin_bundle_ids`：写后失败对**本次新挂**做 §4.9.1-2 三档判定的「非用户声明」集。
///   `None` ⇒ 无法分类，按「只移除本 plugin 贡献」处理（仍撤本次新挂；集合已收窄，不会连坐操作前实例）。
/// - `resolved_settings` / `gate_project_path`：失败回滚后的合并视图诊断（是否包装
///   [`PluginInstallError::EnableFailedRetained`]）。
///
/// **existing-wins（§2.5-1）**：remount 对**运行期已挂载**的 bundle_id 跳过（不覆盖既有实例）——权威 =
/// `ctx.mounted_bundle_ids`，缺省回退 [`McpInstallHooks::mounted_servers`]；**不得**用 `existing_servers()`
/// 的声明面判定（#286 复审 🔴1）。register 失败只清理**本次真实新增**（含失败者）。
pub(crate) async fn enable_plugin_with_reclaim(
    plugin_id: &str,
    registry: &mut SkillRegistry,
    home: &Path,
    options: EnableOptions<'_>,
    ctx: EnableReclaimContext<'_>,
    hooks: Option<&dyn McpInstallHooks>,
) -> Result<bool, PluginInstallError> {
    let (plugin, marketplace) = split_plugin_id(plugin_id)?;
    let scope = options.scope.unwrap_or("user");
    let timeout = options.timeout.unwrap_or(DEFAULT_GIT_TIMEOUT);
    let env = options.env;
    strict_preflight_governance_stores(home, env)?;
    // 门控锚点：调用方运行期锚点优先；未提供 → 回退本次写盘锚（`options.project_path`），兼容 installer
    // 直接调用与既有测试（Computer/CLI 恒显式传运行期锚点）。
    let mut ctx = ctx;
    ctx.gate_project_path = ctx.gate_project_path.or(options.project_path);
    let installed = load_installed_plugins_strict_gc(Some(home), env)?;
    let records = match installed.account.plugins.get(plugin_id) {
        Some(r) if !r.is_empty() => r.clone(),
        _ => {
            return Err(PluginInstallError::Precondition(format!(
                "plugin {plugin_id:?} not installed; cannot enable (run 'plugin install' first)"
            )))
        }
    };

    // ⓪ #275 enable 防御：存量双装下同裸名已存在其它已装 pid → 写 enabledPlugins 之前拒绝（fail-closed，
    //    不自动挑选赢家；指引用户 uninstall 其中一个）。零写失败；有效 prior-true 时包装诊断。
    if let Err(e) = ensure_bare_plugin_not_installed(&plugin, plugin_id, home, env) {
        let retained = plugin_effectively_enabled(
            plugin_id,
            ctx.gate_project_path,
            ctx.resolved_settings,
            env,
        );
        return Err(wrap_enable_failure(e, plugin_id, scope, retained));
    }

    // ①' #326：已确认 installed 后再确保目标 marketplace catalog 已物化（缺失 clone 经共享 guarded
    //    ensure 路径重建；失败 fail-closed、不写 known/ledger/recorder）。未安装不会触达此处（零网络）。
    if let Err(e) = ensure_marketplace_catalog_present(&marketplace, home, env, timeout).await {
        let retained = plugin_effectively_enabled(
            plugin_id,
            ctx.gate_project_path,
            ctx.resolved_settings,
            env,
        );
        return Err(wrap_enable_failure(e, plugin_id, scope, retained));
    }

    // ① 内容预检（纯读、零写盘）：∀ 记录安装根存在 ∧ 声明内容可投影；任一记录不可物化 → 整体失败
    //    （#274：不得留 `enabled=true` 空投影，runtime-contract §2.4）。
    //    **预检失败零写**：raw pre-state 未被触碰、registry / hook 均未动——按 §2.4「回滚基线 = 操作前
    //    快照」保持原状：不得强制写 false，也不得回收 / 注销既有 server 与 SKILL（Discussion #82 裁决 C）。
    let existing = hooks
        .map(McpInstallHooks::existing_servers)
        .unwrap_or_default();
    let preflight =
        match preflight_enable_content(plugin_id, &plugin, &marketplace, home, &records, &existing)
        {
            Ok(p) => p,
            Err(e) => {
                let retained = plugin_effectively_enabled(
                    plugin_id,
                    ctx.gate_project_path,
                    ctx.resolved_settings,
                    env,
                );
                return Err(wrap_enable_failure(e, plugin_id, scope, retained));
            }
        };
    let EnablePreflight {
        servers,
        expect_skills,
        usable_roots,
        ..
    } = preflight;

    // 回滚基线：本 scope `enabledPlugins` **调用前原值**（absent / true / false），失败时精确还原
    // （#274 复审 🟡2：原 absent 不得被升级成显式 false）。
    let prior_enabled = enabled_plugin_raw_value(plugin_id, scope, options.project_path, env);
    // 诊断条件「回滚前后有效状态均为 enabled」：写前捕获操作前合并视图；写后失败要求 pre ∧ post
    // 同时为 true。仅看回滚后会把「prior-absent 写入 true 后 restore 失败（仅 WARN）」误报为
    // 「既有启用状态已保留」——那时 pre 实际是 disabled。
    let prior_effectively_enabled =
        plugin_effectively_enabled(plugin_id, ctx.gate_project_path, ctx.resolved_settings, env);
    let retained_after_write_failure = || {
        prior_effectively_enabled
            && plugin_effectively_enabled(
                plugin_id,
                ctx.gate_project_path,
                ctx.resolved_settings,
                env,
            )
    };

    // ② 写 enabledPlugins[id]=true（预检 + 冲突通过后）。`changed`＝真的从非-true→true（#115 R1）；
    //    幂等 re-enable（已 true）→ false。skill 复活 / server 重挂幂等、仍无条件跑（半态修复），仅
    //    **配置内容**变化由 `changed` 上抛供 Computer 决定是否 bump config revision + 通知 robot。
    //    写失败（I/O）→ 零净写入（raw RMW 原子），按 pre-state 保持并给诊断。
    let changed = match write_enabled_plugin(plugin_id, true, scope, options.project_path, env) {
        Ok(c) => c,
        Err(e) => {
            let retained = retained_after_write_failure();
            return Err(wrap_enable_failure(e, plugin_id, scope, retained));
        }
    };

    // ③ 复活 skills（re-stage：register_or_update 翻活孤儿；复用既有 clone）。resolve/staging 失败均回滚，
    //    避免「标记已启用但零投影」。staging 的返回值＝本次实际注册的 SKILL 数——用于捕获被吞的 per-plugin 失败。
    let source = match resolve_marketplace_source(&marketplace, home, env) {
        Ok(v) => v.source,
        Err(e) => {
            restore_enabled_plugin(plugin_id, scope, options.project_path, env, prior_enabled);
            let retained = retained_after_write_failure();
            return Err(wrap_enable_failure(e, plugin_id, scope, retained));
        }
    };
    let filter: HashSet<String> = std::iter::once(plugin.clone()).collect();
    // #275：让未安装 marketplace 源让位（installed intent 优先）；stage 后仍出现的跨源冲突
    // （如 user/mcp 占名或并发抢跑）→ fail-closed，恢复快照并回滚 enabledPlugins。
    let want_source = format!("{SOURCE_MARKETPLACE}:{marketplace}");
    let skill_prefix = format!("{plugin}:");
    let snapshot = registry.clone();
    clear_uninstalled_marketplace_skill_names(registry, home, env, &want_source, &skill_prefix);
    let _ = take_own_source_conflicts(registry, &want_source, &skill_prefix);
    let staged_result = stage_marketplace_skills_checked(
        &marketplace,
        &source,
        registry,
        home,
        MarketplaceStageOptions {
            plugin_filter: Some(&filter),
            refresh: false,
            timeout: Some(timeout),
            env,
            ..Default::default()
        },
    )
    .await;
    if let Some(failure) = &staged_result.failure {
        *registry = snapshot;
        restore_enabled_plugin(plugin_id, scope, options.project_path, env, prior_enabled);
        let retained = retained_after_write_failure();
        let err = PluginInstallError::Staging(SkillStagingError(failure.to_string()));
        return Err(wrap_enable_failure(err, plugin_id, scope, retained));
    }
    let staged = staged_result.registered;
    let source_conflicts = take_own_source_conflicts(registry, &want_source, &skill_prefix);
    if !source_conflicts.is_empty() {
        // registry 回填 staging 前快照；raw 无条件恢复调用前原值（absent → 删键 / false / true 精确回写）。
        // 写后失败阶段尚未 mount，server 无需处理。
        *registry = snapshot;
        restore_enabled_plugin(plugin_id, scope, options.project_path, env, prior_enabled);
        let retained = retained_after_write_failure();
        let err: PluginInstallError = PluginNameConflictError {
            requested_pid: plugin_id.to_string(),
            plugin: plugin.clone(),
            kind: PluginNameConflictKind::SkillSource {
                conflicts: source_conflicts,
            },
        }
        .into();
        return Err(wrap_enable_failure(err, plugin_id, scope, retained));
    }
    if expect_skills && staged.is_empty() {
        // 恢复 staging 前的 registry 快照（#274 复审 🟡4）；raw 精确恢复。写后失败阶段尚未 mount。
        *registry = snapshot;
        restore_enabled_plugin(plugin_id, scope, options.project_path, env, prior_enabled);
        let retained = retained_after_write_failure();
        let err = PluginInstallError::ContentUnavailable {
            plugin_id: plugin_id.to_string(),
            detail: format!(
                "skills_not_staged: declared SKILL packages under {usable_roots:?} produced zero registered skills"
            ),
        };
        return Err(wrap_enable_failure(err, plugin_id, scope, retained));
    }

    // ④ 重挂 servers——**原子回滚**（#94 点 4 / §10.6 回滚契约）：与 install 把账本写在最后不同，enable 先写
    //    `enabledPlugins=true`（步骤 ②）再挂 server，故 `register_server` 失败会留"标记已启用但 server 未挂"的
    //    半态——Sub-B 的 boot 恢复会据此复活半装 plugin。失败回滚（§2.4 / Discussion #82 裁决 C）：
    //    registry 回填 staging 前快照 + raw 精确恢复 pre-state + 仅清理**本次新挂**（含失败者，按 §4.9.1-2
    //    三档判定）；操作前既有实例与 orphan/活跃条目保持 pre-state。
    if let Some(h) = hooks {
        // #286 复审 🔴1：existing-wins 的权威 = **运行期已挂载集**（`ctx.mounted_bundle_ids`，缺省回退
        // `hooks.mounted_servers()`）。`existing_servers()` 可能是**声明面**（disabled / 待审批未挂载）——
        // 用它跳过会把「声明了但没挂」误当「已满足」，插件 enabled=true 却零 server 投影。
        // 以 ④ 时点取（活集 hook 可见前序记录刚挂的 server；🟡3）。
        let mounted: HashSet<BundleId> = match ctx.mounted_bundle_ids {
            Some(m) => m.clone(),
            None => h.mounted_servers(),
        };
        // #139：回滚按 **bundle_id** 寻址——挂前取身份（cfg 随后 move 入 register_server）。同 plugin 内两个
        // 同名、显式异 bundle_id 的 server，回滚时精确摘本次已挂那条，不再字典序最小误摘（消解回滚破原子性）。
        let mut remounted: Vec<BundleId> = Vec::new();
        for cfg in servers {
            let bid = resolve_bundle_id(&cfg);
            // #286/§2.5-1 existing-wins：运行期已有挂载实例 → 复用、**不重挂**（不覆盖用户/宿主实例；
            // 回滚集合也因此天然只含本次真实新增）。
            if mounted.contains(&bid) {
                tracing::info!(
                    bundle_id = %bid.as_str(),
                    plugin = plugin_id,
                    "enable: bundled server already mounted at runtime; keeping existing instance (skip remount)"
                );
                continue;
            }
            if let Err(e) = h
                .register_server_with_input_scope(cfg, Some(plugin_id))
                .await
            {
                // 本次尝试新挂集合：已成功挂载的 `remounted` ∪ 失败者 `bid`（`register_server` 可能已部分
                // 注册后报错）。existing-wins 已把操作前实例排除在集合外——回滚基线 = 操作前快照。
                let mut attempt: HashSet<BundleId> = remounted.iter().cloned().collect();
                attempt.insert(bid.clone());
                cleanup_attempt_servers(
                    &attempt,
                    plugin_id,
                    home,
                    ctx.non_plugin_bundle_ids,
                    env,
                    hooks,
                )
                .await;
                // registry 回填 staging 前快照：撤销本次 stage 的 skill；既有 orphan/活跃条目保持 pre-state。
                *registry = snapshot;
                // ⚠️ 已知窄边界：若**这一步**回写也失败（settings I/O 在回滚中途再挂），账本可能停在步骤 ② 的
                //    `enabledPlugins=true`，server 已清理 + skills 已回快照——属"降级之上的再降级"，不再有更可靠
                //    的兜底；Sub-B 的 boot reconcile 须容此残窗（勿假设回滚后账本必为原值）。原 hook 错（`e`）
                //    优先上抛；回写错仅 WARN（避免淹没根因）。
                restore_enabled_plugin(plugin_id, scope, options.project_path, env, prior_enabled);
                let retained = retained_after_write_failure();
                return Err(wrap_enable_failure(e.into(), plugin_id, scope, retained));
            }
            remounted.push(bid);
        }
    }
    tracing::info!(
        plugin = plugin_id,
        scope,
        "enabled plugin (skills recovered, servers remounted)"
    );
    Ok(changed)
}

// ---------------------------------------------------------------------------
// v0.3.0 一次性迁移 / one-time migration
// ---------------------------------------------------------------------------
/// 把 v0.2.x「装即活跃」账本迁移到 v0.3.0 模型（`installedPlugins` 意图 + `enabledPlugins=true`）/ one-time migration。
///
/// **幂等靠 `installed_plugins_intent.json` 是否存在**：缺失 → 迁移（① 从账本 keys 回填 `installedPlugins` 意图；
/// ② 每条记录按其 scope 写 `enabledPlugins=true`，**仅 absent 处**，不覆盖用户显式 `false`）→ 落意图文件即标记
/// 完成；存在 → 跳过（返回 `false`）。boot 首步调用（reconcile 之前，见 `Computer::boot_up`），保住存量用户「升级
/// 前 active」的 plugin 在 v0.3.0（absent = 未启用）下不熄灯。返回是否执行了迁移。
///
/// # Errors
/// 意图 / settings 写失败（锁 / I/O）→ [`PluginInstallError`]。逐记录的 enabledPlugins 写为 best-effort（非法
/// scope 等仅 WARN 跳过、不中断整体迁移）。
/// #139 迁移：检测并**丢弃**旧格式 `bundledMcpServers`（display-name 数组）/ discard the legacy name array。
///
/// 账本字段 `bundledMcpServers`（`Vec<String>` 名）已换为 `mcpServers`（`Vec<BundleId>`，F1 纯 bundle_id 数组）。
/// 旧键会被 [`InstalledPluginRecord`] 的 `#[serde(flatten)] extra` **静默吸收、并在下次写盘时原样回写**——本函数
/// 显式丢弃之，避免过期的 name 数组永久寄生。
///
/// **MUST NOT 写 name→bundle_id 映射**（那正是本 Epic 在拆的 name-join；依据协议 §4.9「删除它无损」）：丢弃后由
/// [`rematerialize_missing_ledger_records`](super::recovery::rematerialize_missing_ledger_records) 从
/// `installedPlugins` **意图**重建。旧名可能根本不是合法 `BundleId`（含 `.`/CJK/`__`），映射亦不可能可靠。
///
/// 每条被丢弃的记录发一条 WARN（静默丢弃盘上数据会让人措手不及）。返回被丢弃的记录数（幂等：再跑返回 0）。
///
/// **协议 §4.9.1-4：检测到旧格式 MUST 整条丢弃**（**非**仅剥 `bundledMcpServers` 键）。若只剥键、保留
/// `installPath`，[`rematerialize_missing_ledger_records`](super::recovery::rematerialize_missing_ledger_records)
/// 会因「派生缓存健在」（installPath 非空）**跳过**该记录，`mcpServers` 永空 ⇒ 此后 uninstall/disable/gc 的
/// teardown reclaim 恒空、已挂 bundled server **永不停摘（泄漏至进程重启）**。整条丢弃后，reconcile 对启用
/// plugin 从 `installedPlugins` 意图重物化派生缓存（含正确的 `mcpServers` bundle_id）。与 python
/// `store.py::_drop_legacy_mcp_dep_records` 逐字同构（判据取「**含** `bundledMcpServers` 键」）。
pub fn discard_legacy_bundled_mcp_servers(home: &Path, env: Option<&EnvMap>) -> usize {
    const LEGACY_KEY: &str = "bundledMcpServers";
    // #326 五轮：严格只读——损坏 legacy 账本不得被 loose 改名 `.corrupt-*.bak`；跳过清理、零写入。
    // 允许手编非标准 pid key（#314），同时损坏 JSON/结构仍 fail-closed、零改名零写（#326 六轮）。
    let installed = match load_installed_plugins_strict_gc(Some(home), env) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "skip legacy bundledMcpServers cleanup: installed_plugins.json strict read failed"
            );
            return 0;
        }
    };
    let stale: Vec<(String, Value)> = installed
        .account
        .plugins
        .iter()
        .flat_map(|(pid, recs)| {
            recs.iter()
                .filter_map(move |r| r.extra.get(LEGACY_KEY).map(|v| (pid.clone(), v.clone())))
        })
        .collect();
    if stale.is_empty() {
        return 0;
    }
    for (pid, v) in &stale {
        // #326 七轮 🟡9：strict_gc 允许手编/凭据形态 pid key，日志同样必须经展示脱敏漏斗。
        let shown_pid = crate::settings::redaction::redact_plugin_id_for_display(pid);
        let shown_value = legacy_bundled_servers_for_log(v);
        tracing::warn!(
            plugin = %shown_pid, discarded = %shown_value,
            "#139 migration: discarding legacy 'bundledMcpServers' ledger record (display-name array); the ledger \
             now stores 'mcpServers' as bundle_ids. No name→bundle_id mapping is performed by design — the whole \
             record is dropped and rebuilt from the installedPlugins intent (§4.9.1-4)."
        );
    }
    let n = stale.len();
    let _ = update_installed_plugins_checked_strict_gc(Some(home), env, move |data| {
        // 整条丢弃含旧键的记录；丢空的 pid 整个移除 ⇒ rematerialize 判「账本缺记录」→ 从意图重建。
        data.account.plugins.retain(|_pid, recs| {
            recs.retain(|r| !r.extra.contains_key(LEGACY_KEY));
            !recs.is_empty()
        });
        ((), true)
    });
    n
}

/// 旧 `bundledMcpServers` 数组的安全日志呈现（逐字符串经展示脱敏；非字符串不打印原值）。
fn legacy_bundled_servers_for_log(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let shown: Vec<String> = items
                .iter()
                .map(|item| match item.as_str() {
                    Some(s) => format!(
                        "{:?}",
                        crate::settings::redaction::untrusted_name_for_display(s)
                    ),
                    None => "<non-string>".to_string(),
                })
                .collect();
            format!("[{}]", shown.join(", "))
        }
        Value::String(s) => format!(
            "{:?}",
            crate::settings::redaction::untrusted_name_for_display(s)
        ),
        _ => "<non-string>".to_string(),
    }
}

pub fn migrate_ledger_to_intent_once(
    home: &Path,
    env: Option<&EnvMap>,
) -> Result<bool, PluginInstallError> {
    // 已有意图文件 → 迁移已跑过（或本就是 v0.3.0 新装）；先 strict 校验内容（损坏 → Err，零写入，
    // 不因「文件存在」短路掩盖损坏；#326 六轮）。
    if store::installed_plugins_intent_path(Some(home), env).exists() {
        store::load_installed_plugins_intent_strict(Some(home), env)?;
        return Ok(false);
    }
    // #326：严格只读——损坏账本不得经 loose loader 改名 `.corrupt-*.bak` 后落空 intent 标记（那会
    // 永久跳过迁移）；损坏 → Err（调用方告警、零写入），修复/可写后下次重试。
    let ledger = store::load_installed_plugins_strict(Some(home), env)?.account;
    let pids: Vec<String> = ledger.plugins.keys().cloned().collect();

    // ① 回填意图（即使账本为空，也落一个空意图文件以标记「迁移已跑」，避免下次 boot 重判）。
    let pids_for_intent = pids.clone();
    update_installed_plugins_intent_strict(
        move |file| {
            for pid in pids_for_intent {
                file.account.installed_plugins.insert(pid);
            }
        },
        Some(home),
        env,
    )?;

    // ② 每记录 scope 写 enabledPlugins=true（仅 absent；保用户 disable）。best-effort。
    for (pid, records) in &ledger.plugins {
        for rec in records {
            let scope = rec
                .extra
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("user");
            let project_path = rec.extra.get("projectPath").and_then(Value::as_str);
            if let Err(e) = set_enabled_true_if_absent(pid, scope, project_path, env) {
                tracing::warn!(plugin = %pid, scope = %scope, error = %e, "migration: set enabledPlugins=true failed (skipped)");
            }
        }
    }
    if !pids.is_empty() {
        tracing::info!(
            migrated = pids.len(),
            "migrated v0.2.x ledger → installedPlugins intent + enabledPlugins=true"
        );
    }
    // true 表示实际迁移了 ≥1 存量 plugin；空账本仍落意图文件标记完成，但返回 false。
    Ok(!pids.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::sync::Mutex;
    use tempfile::TempDir;

    use crate::settings::store::{
        installed_plugins_path, known_marketplaces_path, update_known_marketplaces,
    };
    use crate::skills::staging::{stage_marketplace_skills, stage_marketplace_skills_unguarded};
    use tracing::instrument::WithSubscriber;

    /// tracing 捕获器（断言失败日志不泄露凭据形态 installPath）。
    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<Mutex<Vec<u8>>>);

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

    // ---- 纯单元 / pure ------------------------------------------------------
    #[test]
    fn split_plugin_id_valid_and_invalid() {
        assert_eq!(
            split_plugin_id("audit@acme").unwrap(),
            ("audit".to_string(), "acme".to_string())
        );
        assert!(matches!(
            split_plugin_id("no-at-sign"),
            Err(PluginInstallError::Precondition(_))
        ));
        assert!(split_plugin_id("Bad_Name@acme").is_err());
    }

    #[test]
    fn settings_path_for_scope_maps_and_rejects() {
        let env: EnvMap =
            std::iter::once(("XDG_CONFIG_HOME".to_string(), "/tmp/x".to_string())).collect();
        let (_p, s) = settings_path_for_scope("user", None, Some(&env)).unwrap();
        assert_eq!(s, SettingsScope::User);
        let (_p, s) = settings_path_for_scope("project", Some("/wd"), Some(&env)).unwrap();
        assert_eq!(s, SettingsScope::Project);
        let (_p, s) = settings_path_for_scope("local", Some("/wd"), Some(&env)).unwrap();
        assert_eq!(s, SettingsScope::Local);
        // project/local 缺 workdir → 拒。
        assert!(settings_path_for_scope("project", None, Some(&env)).is_err());
        // managed/policy/未知 → 拒。
        assert!(settings_path_for_scope("policy", None, Some(&env)).is_err());
        assert!(settings_path_for_scope("managed", None, Some(&env)).is_err());
    }

    #[test]
    fn conflict_check_foreign_vs_owned() {
        let servers = vec![
            serde_json::from_value::<MCPServerConfig>(serde_json::json!({
                "type": "stdio", "name": "dup", "server_parameters": {"command": "go"}
            }))
            .unwrap(),
        ];
        // #139：conflict_check 契约变更——`existing` 命中不再是冲突，而是「依赖已满足」（仅诊断、放行）；
        // 唯一保留的硬门 = 同一 plugin manifest 内两 server 塌成同一 bundle_id（身份坍缩）。
        let bid = resolve_bundle_id(&servers[0]);
        // 本地已有同 bundle_id（依赖已满足）→ 放行（推翻旧「外来同名硬抛」）。
        let existing: HashMap<BundleId, ServerName> =
            std::iter::once((bid.clone(), "dup".to_string())).collect();
        assert!(conflict_check(&servers, &existing, "audit@acme").is_ok());
        // 本地无该 bundle_id → 放行。
        assert!(conflict_check(&servers, &HashMap::new(), "audit@acme").is_ok());
        // 同一 manifest 内两 server 塌成同一 bundle_id → 硬抛（唯一保留硬门）。
        let collided = vec![servers[0].clone(), servers[0].clone()];
        assert!(conflict_check(&collided, &HashMap::new(), "audit@acme").is_err());
    }

    // ---- 集成：fake catalog 构造 / integration fixtures ---------------------
    // staging 测试同款 git 子进程；测试需本机 git（与既有 staging marketplace 测试一致假设）。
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

    /// 取 `git rev-parse HEAD`（#278 refresh 锚点：证明 pull 真执行）。
    fn git_head(dir: &Path) -> String {
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .output()
            .expect("git available");
        assert!(
            out.status.success(),
            "git rev-parse HEAD: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// 构造源 git 仓库（marketplace.json + audit plugin：1 skill + 给定 bundled server 名集合），返回 git
    /// source。`servers` 空 = 无 server；文件名即挂载序（见 [`enumerate_bundled_server_files`](crate::skills::manifest)
    /// 的 `sort`）/ build a source repo with the given bundled server names。
    fn build_source_repo_with_servers(repo: &Path, servers: &[&str]) -> Value {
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
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        if !servers.is_empty() {
            let sd = repo.join("plugins/audit/mcp-servers");
            fs::create_dir_all(&sd).unwrap();
            for name in servers {
                fs::write(
                    sd.join(format!("{name}.json")),
                    format!(
                        r#"{{"type":"stdio","name":"{name}","server_parameters":{{"command":"node"}}}}"#
                    ),
                )
                .unwrap();
            }
        }
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())})
    }

    /// 读 user settings 的 `enabledPlugins[<pid>]` 布尔值（解析 JSON，避免脆弱的子串断言）/ read the enabled flag。
    fn enabled_flag(env: &EnvMap, pid: &str) -> Option<bool> {
        let txt = fs::read_to_string(user_settings_path(Some(env))).ok()?;
        let v: Value = serde_json::from_str(&txt).ok()?;
        v.get("enabledPlugins")?.get(pid)?.as_bool()
    }

    /// 预 clone catalog 进 home + 写 known_marketplaces.json；返回 (home, env, source)。
    async fn setup_installed_catalog(tmp: &TempDir, with_server: bool) -> (PathBuf, EnvMap, Value) {
        setup_installed_catalog_servers(tmp, if with_server { &["audit-mcp"] } else { &[] }).await
    }

    /// 同上但显式给定 bundled server 名集合 / same but with explicit bundled server names。
    async fn setup_installed_catalog_servers(
        tmp: &TempDir,
        servers: &[&str],
    ) -> (PathBuf, EnvMap, Value) {
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, servers);
        let (home, env) = setup_home_with_catalog(tmp, source.clone()).await;
        (home, env, source)
    }

    /// 用给定 marketplace 源仓库建 home（预 clone catalog + 写 known_marketplaces.json），返回 (home, env)。
    ///
    /// `env` 恒注入 `XDG_CONFIG_HOME=<tmp>/cfg`：uninstall 的 `clear_enabled_plugin` 会经
    /// `raw_write::update_raw_settings` 创建父目录/锁文件——不隔离会落到开发者真实 `$HOME/.config`。
    async fn setup_home_with_catalog(tmp: &TempDir, source: Value) -> (PathBuf, EnvMap) {
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        ))
        .collect();
        // 预 clone catalog（throwaway registry）：install 要求 catalog 已存在。
        let mut throwaway = SkillRegistry::new();
        stage_marketplace_skills(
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
        // 写 known_marketplaces.json（install 经此解析 mp source）。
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
            Some(&env),
        )
        .unwrap();
        (home, env)
    }

    /// 构造自定义 marketplace 源仓库：`entries` = (plugin 名, source Value)。字符串 source（相对路径）会自动
    /// 在 `<repo>/<rel>/skills/<plugin>-skill/SKILL.md` 落一份技能；返回 `{"type":"git","url":"file://…"}`。
    fn build_marketplace_repo_with_entries(repo: &Path, entries: &[(&str, Value)]) -> Value {
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        let plugins: Vec<Value> = entries
            .iter()
            .map(|(name, source)| serde_json::json!({"name": name, "source": source}))
            .collect();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            serde_json::to_string(&serde_json::json!({"name": "acme", "plugins": plugins}))
                .unwrap(),
        )
        .unwrap();
        for (name, source) in entries {
            if let Some(rel) = source.as_str() {
                let rel = rel.trim_start_matches("./");
                let skill = repo.join(rel).join("skills").join(format!("{name}-skill"));
                fs::create_dir_all(&skill).unwrap();
                fs::write(
                    skill.join("SKILL.md"),
                    format!("---\nname: {name}-skill\ndescription: {name}\n---\nbody"),
                )
                .unwrap();
            }
        }
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())})
    }

    /// 构造独立 plugin git 仓库（Git 源插件），返回 `file://…` URL。
    fn build_plugin_git_repo(repo: &Path) -> String {
        let skill = repo.join("skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    // ---- 注入回调替身 / hook fakes ------------------------------------------
    struct RecordingHooks {
        existing: HashSet<String>,
        registered: Mutex<Vec<String>>,
        removed: Mutex<Vec<String>>,
        fail_register: Option<String>,
        fail_remove: Option<String>,
    }
    impl RecordingHooks {
        fn new() -> Self {
            Self {
                existing: HashSet::new(),
                registered: Mutex::new(Vec::new()),
                removed: Mutex::new(Vec::new()),
                fail_register: None,
                fail_remove: None,
            }
        }
        fn with_existing(mut self, names: &[&str]) -> Self {
            self.existing = names.iter().map(|s| s.to_string()).collect();
            self
        }
        fn failing_register(mut self, name: &str) -> Self {
            self.fail_register = Some(name.to_string());
            self
        }
        fn failing_remove(mut self, name: &str) -> Self {
            self.fail_remove = Some(name.to_string());
            self
        }
    }
    #[async_trait]
    impl McpInstallHooks for RecordingHooks {
        fn existing_servers(&self) -> HashMap<BundleId, ServerName> {
            self.existing
                .iter()
                .filter_map(|n| BundleId::try_from(n.clone()).ok().map(|b| (b, n.clone())))
                .collect()
        }
        async fn register_server(&self, cfg: MCPServerConfig) -> Result<(), McpHookError> {
            if self.fail_register.as_deref() == Some(cfg.name()) {
                return Err(McpHookError(format!("boom on {}", cfg.name())));
            }
            self.registered.lock().unwrap().push(cfg.name().to_string());
            Ok(())
        }
        async fn remove_server(&self, id: &BundleId) -> Result<(), McpHookError> {
            self.removed.lock().unwrap().push(id.as_str().to_string());
            if self.fail_remove.as_deref() == Some(id.as_str()) {
                return Err(McpHookError(format!("remove boom on {}", id.as_str())));
            }
            Ok(())
        }
    }

    /// 测试用回滚上下文（`non_plugin` = 写后失败三档分类集；gate/mounted/resolved 缺省）。
    fn reclaim_ctx(non_plugin: Option<&HashSet<BundleId>>) -> EnableReclaimContext<'_> {
        EnableReclaimContext {
            non_plugin_bundle_ids: non_plugin,
            ..Default::default()
        }
    }

    fn ledger_records(home: &Path, env: &EnvMap, pid: &str) -> Vec<InstalledPluginRecord> {
        load_installed_plugins(Some(home), Some(env))
            .account
            .plugins
            .get(pid)
            .cloned()
            .unwrap_or_default()
    }

    // ---- install ------------------------------------------------------------
    #[tokio::test]
    async fn install_only_disabled_inactive_and_records_intent() {
        // v0.3.0：install = installed_disabled——skills orphan（不进 get_skills）、server 不挂、不写
        // enabledPlugins，但登记 installedPlugins 意图 + 写账本（派生缓存）。
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let mut env = env;
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );

        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        let record = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        // 不激活：skill orphan（resolve 排除孤儿）+ server 不挂。
        assert!(
            reg.resolve("audit:code-review").is_none(),
            "install 不激活 skills（orphan）"
        );
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "install 不挂 bundled server（延到 enable）"
        );
        // 不写 enabledPlugins（absent = 未启用）。
        assert_eq!(enabled_flag(&env, "audit@acme"), None);
        // installedPlugins 意图登记该 id（权威 install-set）。
        let intent = crate::settings::store::load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins;
        assert!(
            intent.contains("audit@acme"),
            "install config-first 写 installedPlugins 意图"
        );
        // 账本记录（派生缓存）：scope/installPath/bundledMcpServers/installedAt。
        assert_eq!(
            record.mcp_servers,
            vec![BundleId::try_from("audit-mcp".to_string()).unwrap()]
        );
        assert!(record.install_path.is_some());
        assert_eq!(
            record.extra.get("scope").and_then(Value::as_str),
            Some("user")
        );
        assert!(record.extra.contains_key("installedAt"));
        assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 1);
        assert!(installed_plugins_path(Some(&home), Some(&env)).is_file());
    }

    #[tokio::test]
    async fn enable_after_install_activates_skills_and_servers() {
        // v0.3.0：install 惰性；enable 才把 skills 与 bundled server 一并点亮。
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let mut env = env;
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );

        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(
            reg.resolve("audit:code-review").is_none(),
            "install 后 orphan"
        );

        let hooks = RecordingHooks::new();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "enable 后 skill 活跃"
        );
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()],
            "enable 挂 bundled server"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    /// #139/D3 **心智转变**（推翻旧「外来同名硬抛」）：plugin ↔ MCP server 是**依赖关系**、非所有关系。
    /// 同 `bundle_id` 本地已有 =「**依赖已满足**」⇒ **不阻止安装**、仅诊断提示、交 reconcile。
    /// 依据：协议 §身份正交性——name 允许碰撞、永不做键；旧硬门把「撞名」误判为「冲突」。
    ///
    /// （原测 `install_foreign_name_conflict_is_hard_fail_zero_change` 断言的正是被本 Issue 废止的契约。）
    #[tokio::test]
    async fn install_with_existing_same_bundle_id_is_dependency_satisfied_139() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let mut reg = SkillRegistry::new();
        // existing 已有同 bundle_id 的 audit-mcp（非本 plugin 带入）→ 依赖已满足，**不再**硬抛。
        let hooks = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let res = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await;
        assert!(
            res.is_ok(),
            "同 bundle_id 本地已有 = 依赖已满足，MUST NOT 阻止安装（D3）：{res:?}"
        );
        // 装成即落账本（v0.3.0：install 物化但不激活——不挂 server、不注入 inputs）。
        assert!(!ledger_records(&home, &env, "audit@acme").is_empty());
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "install 不激活：不挂 server（延到 enable）"
        );
    }

    /// #139：**唯一保留的硬门**——同一 plugin manifest 内两 server 归一**同 bundle_id**（身份坍缩，
    /// 不可自动消歧，须显式设不同 `bundleId`）。与「同 bundle_id 本地已有 → 放行」正交。
    #[test]
    fn conflict_check_hard_fails_on_intra_manifest_bundle_id_collapse_139() {
        let mk = |name: &str, bid: &str| -> MCPServerConfig {
            serde_json::from_value(serde_json::json!({
                "type": "stdio",
                "name": name,
                "bundle_id": bid,
                "server_parameters": {"command": "c"},
            }))
            .unwrap()
        };
        // 两条显式同 bundle_id → 身份坍缩 → fail-fast。
        let err = conflict_check(
            &[mk("alpha", "same"), mk("beta", "same")],
            &HashMap::new(),
            "p@mp",
        )
        .unwrap_err();
        assert!(
            err.0.contains("same bundle_id"),
            "身份坍缩 MUST fail-fast，实际: {}",
            err.0
        );
        // 反面：同 display 名、**异** bundle_id → 合法共存（name 非身份），MUST NOT 报错。
        assert!(
            conflict_check(
                &[mk("dup", "id-a"), mk("dup", "id-b")],
                &HashMap::new(),
                "p@mp"
            )
            .is_ok(),
            "同名异 bundle_id 是合法共存，不得误判冲突"
        );
    }

    /// #139/§4.9.1-4 迁移：旧格式记录（含 `bundledMcpServers` 键 + 非空 installPath）MUST **整条丢弃**
    /// （非仅剥键）——否则 `rematerialize_missing_ledger_records` 因「派生缓存健在」跳过、`mcpServers` 永空、
    /// teardown reclaim 永久失效。整条丢弃后 rematerialize 判「账本缺记录」→ 从意图重建。幂等。
    #[tokio::test]
    async fn discard_legacy_drops_whole_record_not_just_key_139() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let env = EnvMap::new();
        // seed 旧格式记录：installPath 非空 + extra 含 bundledMcpServers（name 数组）。
        update_installed_plugins(
            |data| {
                let mut extra = Map::new();
                extra.insert("scope".into(), serde_json::json!("user"));
                extra.insert(
                    "bundledMcpServers".into(),
                    serde_json::json!(["Legacy.Name", "another"]),
                );
                data.account.plugins.insert(
                    "audit@acme".into(),
                    vec![InstalledPluginRecord {
                        install_path: Some("/p".into()),
                        mcp_servers: vec![],
                        extra,
                    }],
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();

        // #326 八轮 🟡9：共享 discard tracing callsite，统一挂 capture 防并行 interest 缓存 flaky。
        let (_logs, subscriber) = capture_subscriber();
        let n = tracing::subscriber::with_default(subscriber, || {
            discard_legacy_bundled_mcp_servers(home, Some(&env))
        });
        assert_eq!(n, 1, "命中一条旧格式记录");
        let after = load_installed_plugins(Some(home), Some(&env)).account;
        assert!(
            after.plugins.get("audit@acme").is_none(),
            "含旧键的记录 MUST 整条丢弃（pid 移除）——仅剥键会让 rematerialize 跳过、mcpServers 永空"
        );
        // 幂等：无旧键 → 0。
        assert_eq!(discard_legacy_bundled_mcp_servers(home, Some(&env)), 0);
    }

    // 注：v0.3.0 起 install **不**挂 server（延到 enable），故原 `install_rollback_on_register_failure` 已移除；
    // server 挂载失败的原子回滚由 `enable_rollback_on_register_failure_redisables_and_reorphans` 覆盖。

    // ---- uninstall ----------------------------------------------------------
    #[tokio::test]
    async fn uninstall_removes_skills_ledger_servers_intent_and_enabled() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let mut env = env;
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );

        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        let record = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        let install_path = PathBuf::from(record.install_path.clone().unwrap());
        // enable 激活（skill 活跃 + server 挂），再卸载验证全链摘除。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:code-review").is_some());

        let removed = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(removed);
        assert!(reg.resolve("audit:code-review").is_none());
        assert!(ledger_records(&home, &env, "audit@acme").is_empty());
        assert!(
            install_path.exists(),
            "相对源 installPath（共享 catalog）MUST 在卸载后保留（#271 方案 A）"
        );
        // installedPlugins 意图移除 + enabledPlugins 条目清除（避免 reinstall 残留旗）。
        assert!(
            !crate::settings::store::load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme")
        );
        assert_eq!(
            enabled_flag(&env, "audit@acme"),
            None,
            "uninstall 清 enabledPlugins 条目"
        );
        assert_eq!(
            *hooks.removed.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
        // no-op 再卸载。
        let again = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(!again);
    }

    #[tokio::test]
    async fn uninstall_keep_servers_skips_remove() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                keep_servers: true,
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(hooks.removed.lock().unwrap().is_empty());
    }

    // ---- #284：多 scope 卸载的 retained 语义（mirror python#262）--------------
    /// 构造一条 marketplace 源 SKILL ref（`path` 须绝对）。
    fn mk_skill_ref(name: &str, source: &str, path: &Path) -> smcp::A2CSkillRef {
        smcp::A2CSkillRef {
            name: name.to_string(),
            source: source.to_string(),
            uri: None,
            path: path.to_string_lossy().into_owned(),
            description: "d".to_string(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: None,
            skill_metadata: None,
        }
    }

    /// #284：预置**非空** registry（活跃 + 孤儿）与一条命中本 plugin × 本 source 的跨 source 冲突。
    ///
    /// 「保留」断言必须建立在非空 registry 上——空 registry 下 `unregister` 天然 no-op，回归会完全失明
    /// （python#262 验收同款要求）。`register` 失败不抛、只返回 `false`，故必须断言返回值，否则 seed 静默
    /// 失败时 `is_none` 型断言会假绿。
    fn seed_registry_284(
        reg: &mut SkillRegistry,
        plugin: &str,
        home: &Path,
    ) -> SkillSourceConflict {
        let source = format!("{SOURCE_MARKETPLACE}:acme");
        assert!(
            reg.register(mk_skill_ref(&format!("{plugin}:lint"), &source, home)),
            "seed 失败：活跃技能未入册"
        );
        assert!(
            reg.register(mk_skill_ref(&format!("{plugin}:old"), &source, home)),
            "seed 失败：孤儿技能未入册"
        );
        assert!(
            reg.mark_orphan(&format!("{plugin}:old")),
            "seed 失败：孤儿标记未生效"
        );
        let conflict = SkillSourceConflict {
            name: format!("{plugin}:clash"),
            kept_source: "marketplace:other".to_string(),
            rejected_source: source,
        };
        reg.record_source_conflicts([conflict.clone()]);
        conflict
    }

    /// #284（mirror python#262 裁决 A）：指定 scope 卸载后 retained 记录仍声明依赖 → skills（active + 孤儿）
    /// 与 source 冲突诊断原样保留、bundled server 不停摘；最后一份记录移除时才完整拆除。
    #[tokio::test]
    async fn uninstall_scoped_keeps_skills_servers_and_conflicts_284() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();

        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                scope: Some("project"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 2);
        let conflict = seed_registry_284(&mut reg, "audit", &home);

        // 只卸 project：retained（user）仍声明 audit-mcp → 技能与冲突原样、server 不回收。
        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                scope: Some("project"),
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(
            reg.resolve("audit:lint").is_some(),
            "retained 记录仍在 → 活跃技能保留"
        );
        assert!(
            reg.is_orphan("audit:old"),
            "retained 记录仍在 → 孤儿原样保留（既不注销也不复活）"
        );
        assert!(
            reg.source_conflicts().contains(&conflict),
            "retained 记录仍在 → 本 plugin × 本 source 的冲突诊断不得清除"
        );
        assert!(
            hooks.removed.lock().unwrap().is_empty(),
            "retained 记录仍声明依赖 → server 按 retained 判据保留"
        );
        assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 1);

        // 卸最后一份记录：技能（含孤儿）完整注销、冲突清除、server 按 §4.9.1-2 回收。
        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                scope: Some("user"),
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(
            reg.all_refs()
                .iter()
                .all(|(r, _)| !r.name.starts_with("audit:")),
            "全部 scope 移除 → active + 孤儿一并注销（#257 闭环）"
        );
        assert!(
            reg.source_conflicts().is_empty(),
            "全部 scope 移除 → 冲突诊断清除"
        );
        assert_eq!(
            *hooks.removed.lock().unwrap(),
            vec!["audit-mcp".to_string()],
            "最后一个依赖者卸载 → server 回收"
        );
    }

    /// #284：判据是「账本记录全部移除」而**非**「未指定 scope」——单 scope 账本指定该 scope 卸载也要清。
    #[tokio::test]
    async fn uninstall_specified_scope_last_record_clears_skills_284() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        seed_registry_284(&mut reg, "audit", &home);

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                scope: Some("user"),
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();

        assert!(reg.resolve("audit:lint").is_none());
        assert!(!reg.is_orphan("audit:old"));
        assert!(reg.source_conflicts().is_empty());
    }

    /// #284 回归锁（#257 闭环不因保留语义失效）：全量卸载（`scope=None`）连孤儿一并注销。
    #[tokio::test]
    async fn uninstall_full_clears_orphans_nonempty_registry_284() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        seed_registry_284(&mut reg, "audit", &home);

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();

        assert!(
            reg.all_refs()
                .iter()
                .all(|(r, _)| !r.name.starts_with("audit:")),
            "全量卸载 → 技能（含孤儿）完整注销"
        );
        assert!(reg.source_conflicts().is_empty());
    }

    // ---- #271：相对源卸载保留共享 catalog / 多 scope / 可重装 -------------------
    /// 父子/同源目录：卸载 alpha 不得删除 beta（`./plugin/nested`）与 gamma（同 `./plugin`）依赖的文件。
    #[tokio::test]
    async fn uninstall_relative_source_keeps_shared_catalog_siblings_271() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[
                ("alpha", serde_json::json!("./plugin")),
                ("beta", serde_json::json!("./plugin/nested")),
                ("gamma", serde_json::json!("./plugin")),
            ],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let mut reg = SkillRegistry::new();
        let mut paths = HashMap::new();
        for pid in ["alpha@acme", "beta@acme", "gamma@acme"] {
            let rec = install_plugin(
                pid,
                &mut reg,
                &home,
                InstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
            paths.insert(pid.to_string(), PathBuf::from(rec.install_path.unwrap()));
        }
        assert_eq!(
            paths["alpha@acme"], paths["gamma@acme"],
            "alpha/gamma 同源 → 同一 installPath"
        );
        assert!(
            paths["beta@acme"].starts_with(&paths["alpha@acme"]),
            "beta 位于 alpha 子树"
        );

        let removed = uninstall_plugin(
            "alpha@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(removed);

        assert!(
            paths["alpha@acme"].exists(),
            "共享 catalog 树 MUST NOT 被卸载删除（#271 方案 A）"
        );
        assert!(
            paths["beta@acme"]
                .join("skills/beta-skill/SKILL.md")
                .exists(),
            "父子目录：beta 文件必须保留"
        );
        assert!(!ledger_records(&home, &env, "beta@acme").is_empty());
        assert!(!ledger_records(&home, &env, "gamma@acme").is_empty());
        assert!(ledger_records(&home, &env, "alpha@acme").is_empty());
    }

    /// 不相交目录对照：卸载 alpha 后 beta 文件保留；alpha 的 catalog 树同样保留（归 marketplace 级清理）。
    #[tokio::test]
    async fn uninstall_relative_source_disjoint_control_271() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[
                ("alpha", serde_json::json!("./plugins/alpha")),
                ("beta", serde_json::json!("./plugins/beta")),
            ],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let mut reg = SkillRegistry::new();
        let mut paths = HashMap::new();
        for pid in ["alpha@acme", "beta@acme"] {
            let rec = install_plugin(
                pid,
                &mut reg,
                &home,
                InstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
            paths.insert(pid.to_string(), PathBuf::from(rec.install_path.unwrap()));
        }

        uninstall_plugin(
            "alpha@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();

        assert!(paths["alpha@acme"].exists());
        assert!(paths["beta@acme"]
            .join("skills/beta-skill/SKILL.md")
            .exists());
        assert!(!ledger_records(&home, &env, "beta@acme").is_empty());
    }

    /// 多 scope：仅卸 user 时，project 记录与其依赖的 catalog 文件必须保留（能力面拆除不在本单）。
    #[tokio::test]
    async fn uninstall_user_scope_keeps_project_record_and_catalog_271() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source =
            build_marketplace_repo_with_entries(&repo, &[("audit", serde_json::json!("./plugin"))]);
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();

        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                scope: Some("project"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 2);

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                scope: Some("user"),
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();

        let recs = ledger_records(&home, &env, "audit@acme");
        assert_eq!(recs.len(), 1, "仅 user scope 记录被移除");
        assert_eq!(
            recs[0].extra.get("scope").and_then(Value::as_str),
            Some("project")
        );
        let ip = recs[0].install_path.as_deref().unwrap();
        assert!(
            Path::new(ip).exists(),
            "剩余 project scope 依赖的 catalog 文件 MUST 保留"
        );
        assert!(
            load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme"),
            "仍有账本记录 → 安装意图保留"
        );
        assert!(
            reg.is_orphan("audit:audit-skill"),
            "#284：retained project 记录仍在 → 技能（installed_disabled 孤儿态）原样保留"
        );
    }

    /// 卸载相对源插件后可重装（默认 refresh=false 与 refresh=true 两路）。
    #[tokio::test]
    async fn reinstall_after_uninstall_relative_source_succeeds_271() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let mut reg = SkillRegistry::new();

        let first = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let install_path = PathBuf::from(first.install_path.unwrap());
        let removed = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(removed, "首次卸载应实际移除");
        assert!(
            ledger_records(&home, &env, "audit@acme").is_empty(),
            "卸载后账本已清"
        );
        assert!(
            install_path.exists(),
            "共享 catalog installPath 保留（旧实现此处已被删除）"
        );
        // 旧实现：catalog 子树被删 → "plugin root not found after source resolution"。
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("默认重装应成功");
        let removed_again = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(removed_again, "二次卸载应实际移除");
        assert!(ledger_records(&home, &env, "audit@acme").is_empty());
        assert!(install_path.exists(), "二次卸载后 catalog 仍保留");
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("refresh=true 重装应成功");
    }

    /// #278：0.5.1 之前版本卸载已删的 catalog 子树无法可靠自愈——重装失败错误必须携带恢复指引
    /// （B 方案：不自动迁移，只给命令 + 文档）。install 在 materialize 阶段即失败（不会走到 staging
    /// 的 git pull），`refresh` 标志只影响 staging，不改变本入口错误——这里验证两条入口都报同一提示。
    #[tokio::test]
    async fn install_missing_catalog_subtree_reports_recovery_hint_278() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        // 精确复现 0.5.0 破坏态：旧卸载同时删除账本/安装意图与共享 catalog 子树。
        // 0.5.1 的 uninstall 已不再删共享子树（#271），故先 uninstall 再手删子树。
        let removed = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(removed, "首次卸载应实际移除账本记录");
        let rel = home.join("marketplace/acme/plugins/audit");
        assert!(
            rel.exists(),
            "#271 之后 uninstall 不得再删共享 catalog 子树"
        );
        fs::remove_dir_all(&rel).unwrap();

        for refresh in [false, true] {
            let err = install_plugin(
                "audit@acme",
                &mut reg,
                &home,
                InstallOptions {
                    refresh,
                    env: Some(&env),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect_err("catalog 子树缺失时重装应失败");
            let msg = err.to_string();
            assert!(
                msg.contains("marketplace remove <name>"),
                "refresh={refresh} 须给级联移除命令: {msg}"
            );
            assert!(
                msg.contains("marketplace add <git-url> --trust"),
                "refresh={refresh} 须给重加命令（注册名取清单 name）: {msg}"
            );
            assert!(
                msg.contains("plugin enable <plugin>@<name>"),
                "refresh={refresh} 须提醒 re-enable（install 不激活）: {msg}"
            );
            assert!(
                msg.contains(
                    "https://github.com/A2C-SMCP/rust-sdk/blob/v0.5.1/docs/computer/marketplace-0.5.1-migration.md"
                ),
                "refresh={refresh} 须给出可打开的文档 URL: {msg}"
            );
        }
    }

    /// #278 文档论断锚点：`marketplace refresh`（stage refresh=true）**不恢复**被本地删除的
    /// catalog 子树——`git pull --ff-only` 保留本地删除。为排除「refresh 根本没跑」的假绿，
    /// 上游推进一个不触碰被删路径的 commit：断言 clone HEAD 前进到该 commit（证明 pull 执行），
    /// 且被删子树仍缺失。（仅 pull 失败触发全量 re-clone 时才可能恢复，故文档写「无法可靠自愈」。）
    /// 此用例直接驱动 staging 层，不依赖 install 的 materialize 失败路径。
    #[tokio::test]
    async fn refresh_true_pulls_upstream_but_keeps_deleted_catalog_subtree_278() {
        let tmp = TempDir::new().unwrap();
        let (home, env, source) = setup_installed_catalog(&tmp, false).await;
        let catalog = home.join("marketplace/acme");
        let rel = catalog.join("plugins/audit");
        fs::remove_dir_all(&rel).unwrap();
        let head_before = git_head(&catalog);

        // 上游推进：新增与 plugins/audit 无关的文件并提交（pull 可成功且不触碰被删路径）。
        let src_repo = tmp.path().join("repo");
        fs::write(src_repo.join("UPSTREAM_CHANGELOG.md"), "advance\n").unwrap();
        git(&["add", "-A"], &src_repo);
        git(&["commit", "-qm", "upstream advance"], &src_repo);
        let upstream_head = git_head(&src_repo);
        assert_ne!(head_before, upstream_head, "夹具应制造上游新提交");

        let mut reg = SkillRegistry::new();
        let skills = stage_marketplace_skills_unguarded(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            git_head(&catalog),
            upstream_head,
            "refresh 必须真实执行 git pull（clone HEAD 前进到上游），否则本用例为假绿"
        );
        assert!(
            !rel.exists(),
            "pull 成功后本地删除仍保留——refresh 不得恢复被删 catalog 子树（文档论断锚点）"
        );
        assert!(
            !skills.iter().any(|s| s.starts_with("audit:")),
            "缺失子树不应注册技能: {skills:?}"
        );
    }

    /// #325：低层 `refresh=true` 在 clone 已存在时必须显式 opt-in；否则拒绝原地 pull。
    #[tokio::test]
    async fn stage_refresh_without_optin_refuses_in_place_pull_325() {
        let tmp = TempDir::new().unwrap();
        let (home, env, source) = setup_installed_catalog(&tmp, false).await;
        let catalog = home.join("marketplace/acme");
        let head_before = git_head(&catalog);
        let src_repo = tmp.path().join("repo");
        fs::write(src_repo.join("UPSTREAM_CHANGELOG.md"), "advance\n").unwrap();
        git(&["add", "-A"], &src_repo);
        git(&["commit", "-qm", "upstream advance"], &src_repo);
        assert_ne!(head_before, git_head(&src_repo), "夹具应制造上游新提交");

        let mut reg = SkillRegistry::new();
        let skills = stage_marketplace_skills(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
        )
        .await;
        assert!(
            skills.is_empty(),
            "无 opt-in 的 refresh=true 必须被拒绝: {skills:?}"
        );
        assert_eq!(
            git_head(&catalog),
            head_before,
            "守卫拒绝后不得执行原地 git pull"
        );
    }

    /// #325 守卫边界：clone 缺失时 `refresh=true` 仍正常 clone（无既有内容可绕过）。
    #[tokio::test]
    async fn stage_refresh_missing_clone_still_clones_325() {
        let tmp = TempDir::new().unwrap();
        let (home, env, source) = setup_installed_catalog(&tmp, false).await;
        let catalog = home.join("marketplace/acme");
        fs::remove_dir_all(&catalog).unwrap();
        assert!(!catalog.exists());

        let mut reg = SkillRegistry::new();
        let skills = stage_marketplace_skills(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
        )
        .await;
        assert!(
            !skills.is_empty(),
            "clone 缺失时 refresh=true 应正常 clone 并注册: {skills:?}"
        );
        assert!(catalog.join(".git").exists(), "catalog 应被重新 clone");
    }

    /// 外部 Git clone：卸载仍删除 plugin 独占的 `.plugins/<mp>/<plugin>`，不碰共享 catalog。
    #[tokio::test]
    async fn uninstall_external_git_plugin_removes_clone_root_271() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let url = build_plugin_git_repo(&plugin_repo);
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[("audit", serde_json::json!({"source": "url", "url": url}))],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let ip = PathBuf::from(rec.install_path.unwrap());
        let ext_root = home.join("marketplace/.plugins/acme/audit");
        assert_eq!(ip, ext_root, "Git 源 installPath = 独占外部 clone 根");
        assert!(ext_root.exists());

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();

        assert!(!ext_root.exists(), "独占外部 clone MUST 随卸载删除");
        assert!(
            home.join("marketplace/acme").exists(),
            "共享 catalog MUST NOT 因外部 plugin 卸载删除"
        );
        assert!(ledger_records(&home, &env, "audit@acme").is_empty());
    }

    /// #325 🟡10：独占外部 clone 删除失败 → uninstall 在任何 registry 注销/停摘/账本/intent 写入前
    /// 返回 `Err(InstallPathRemovalFailed)`；账本 + intent + skills 全部保持不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn uninstall_removal_failure_keeps_ledger_intent_registry_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let url = build_plugin_git_repo(&plugin_repo);
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[("audit", serde_json::json!({"source": "url", "url": url}))],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let ext_root = home.join("marketplace/.plugins/acme/audit");
        assert!(ext_root.is_dir());
        assert!(
            reg.contains("audit:code-review"),
            "安装后 registry 应有 plugin SKILL"
        );
        let refs_before = reg.all_refs();

        // 把独占外部 clone 换成指向盘外的 symlink → safe_rmtree 拒删 → Failed。
        fs::remove_dir_all(&ext_root).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep"), b"x").unwrap();
        symlink(&outside, &ext_root).unwrap();
        // 四次复审：凭据形态 installPath（独占根后代）→ Display 与 tracing 均须脱敏。
        let cred_path = ext_root.join("alice:pw@host/sub?token=SECRET");
        crate::settings::store::update_installed_plugins(
            |file| {
                if let Some(recs) = file.account.plugins.get_mut("audit@acme") {
                    if let Some(rec) = recs.first_mut() {
                        rec.install_path = Some(cred_path.to_string_lossy().into_owned());
                    }
                }
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        let (logs, subscriber) = capture_subscriber();
        let err = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .with_subscriber(subscriber)
        .await
        .expect_err("删除失败必须返回 Err");
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("failed to remove exclusive plugin clone"),
            "日志必须实际命中目标消息: {logs_text}"
        );
        assert!(
            !logs_text.contains("SECRET") && !logs_text.contains("pw@host"),
            "失败日志不得回显凭据形态 installPath: {logs_text}"
        );
        assert!(
            !err.to_string().contains("SECRET") && !err.to_string().contains("pw@host"),
            "错误 Display 不得回显凭据形态 installPath: {err}"
        );
        assert!(
            matches!(
                err,
                PluginInstallError::InstallPathRemovalFailed { ref plugin_id, .. }
                    if plugin_id == "audit@acme"
            ),
            "{err:?}"
        );
        assert!(
            !ledger_records(&home, &env, "audit@acme").is_empty(),
            "删除失败必须保留 installed_plugins 账本记录"
        );
        assert!(
            load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme"),
            "删除失败必须保留安装意图"
        );
        assert_eq!(
            reg.all_refs(),
            refs_before,
            "删除失败不得注销/改动 registry"
        );
        assert!(reg.contains("audit:code-review"));
        assert!(outside.join("keep").exists(), "盘外目标不得被删");
    }

    /// 多 scope × Git 源：仅卸 user 时其余 scope 仍依赖同一外部 clone，不得删除；全卸尽后才删。
    #[tokio::test]
    async fn uninstall_git_plugin_user_scope_keeps_project_clone_271() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let url = build_plugin_git_repo(&plugin_repo);
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[("audit", serde_json::json!({"source": "url", "url": url}))],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let ext_root = home.join("marketplace/.plugins/acme/audit");

        let mut reg = SkillRegistry::new();
        for opts in [
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            InstallOptions {
                scope: Some("project"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
        ] {
            install_plugin("audit@acme", &mut reg, &home, opts, None)
                .await
                .unwrap();
        }
        assert!(ext_root.exists());

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                scope: Some("user"),
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 1);
        assert!(
            ext_root.exists(),
            "剩余 project scope 仍依赖同一外部 clone → MUST 保留"
        );

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(!ext_root.exists(), "全部 scope 移除后外部 clone 删除");
    }

    /// 跨 scope 源类型变化：user 装 Git 源（ext clone）、project 装相对源（catalog）。先卸 user 时 retained
    /// project 记录**不引用** ext clone → 必须删除，不得因按「记录数」门控而永久泄漏。
    #[tokio::test]
    async fn uninstall_user_git_scope_with_project_relative_does_not_leak_ext_clone_271() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let url = build_plugin_git_repo(&plugin_repo);
        let repo = tmp.path().join("repo");
        let source_git = build_marketplace_repo_with_entries(
            &repo,
            &[("audit", serde_json::json!({"source": "url", "url": url}))],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source_git.clone()).await;
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let ext_root = home.join("marketplace/.plugins/acme/audit");

        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(ext_root.exists(), "Git 源 user 记录落在独占 ext clone");

        // 上游 marketplace 改为相对源并 refresh（模拟跨 scope 源类型变化）。
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugin"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugin/skills/audit-skill");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: audit-skill\ndescription: audit\n---\nbody",
        )
        .unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "relative"], &repo);
        let mut throwaway = SkillRegistry::new();
        stage_marketplace_skills_unguarded(
            "acme",
            &source_git,
            &mut throwaway,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;

        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                scope: Some("project"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let recs = ledger_records(&home, &env, "audit@acme");
        assert_eq!(recs.len(), 2);
        let project_path = recs
            .iter()
            .find(|r| r.extra.get("scope").and_then(Value::as_str) == Some("project"))
            .and_then(|r| r.install_path.clone())
            .unwrap();
        assert!(
            Path::new(&project_path).starts_with(home.join("marketplace/acme")),
            "project 记录应落在共享 catalog：{project_path}"
        );

        // 先卸 user：retained project 不引用 ext clone → ext clone 删除（不永久泄漏）。
        let removed = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                scope: Some("user"),
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(removed);
        assert!(
            !ext_root.exists(),
            "retained 记录不引用 ext clone → 先卸 user 时即删除（#276 复审 🟡1）"
        );
        let recs = ledger_records(&home, &env, "audit@acme");
        assert_eq!(recs.len(), 1);
        assert!(
            Path::new(&project_path).exists(),
            "project 的 catalog 路径保留"
        );
        assert!(
            reg.is_orphan("audit:code-review"),
            "#284：retained project 记录仍在 → 技能（孤儿态）保留（文件侧删 clone 与 skills 保留是有意分叉）"
        );

        // 再卸尽：catalog 仍保留。
        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(ledger_records(&home, &env, "audit@acme").is_empty());
        assert!(Path::new(&project_path).exists());
        assert!(
            !reg.contains("audit:code-review"),
            "#284：全部 scope 移除 → 技能完整注销"
        );
    }

    /// #284：retained 记录 installPath 缺失/畸形 → 文件侧按「不引用 ext clone」删除 clone，但 skills 判据只看
    /// 记录存在性 ⇒ 保留。三者同源于 retained、粒度不同，是**有意分叉**（勿把一侧改成另一侧）。
    #[tokio::test]
    async fn uninstall_scoped_missing_retained_install_path_keeps_skills_284() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let url = build_plugin_git_repo(&plugin_repo);
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[("audit", serde_json::json!({"source": "url", "url": url}))],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let ext_root = home.join("marketplace/.plugins/acme/audit");

        let mut reg = SkillRegistry::new();
        for opts in [
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            InstallOptions {
                scope: Some("project"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
        ] {
            install_plugin("audit@acme", &mut reg, &home, opts, None)
                .await
                .unwrap();
        }
        assert!(ext_root.exists());
        assert!(reg.is_orphan("audit:code-review"));

        // retained（project）记录的 installPath 置空（模拟缺失/畸形账本）。
        update_installed_plugins(
            |data: &mut InstalledPluginsFile| {
                if let Some(recs) = data.account.plugins.get_mut("audit@acme") {
                    for r in recs {
                        if r.extra.get("scope").and_then(Value::as_str) == Some("project") {
                            r.install_path = None;
                        }
                    }
                }
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                scope: Some("user"),
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();

        assert!(
            !ext_root.exists(),
            "retained installPath 缺失 → 不算引用 ext clone，文件侧删除"
        );
        assert!(
            reg.is_orphan("audit:code-review"),
            "#284：skills 判据只看记录存在性 → 保留（有意分叉）"
        );
        assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 1);
    }

    /// 真实 git-subdir 源：install → uninstall 删除整个独占 clone 根，共享 catalog 保留。
    #[tokio::test]
    async fn uninstall_git_subdir_plugin_removes_clone_root_271() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let skill = plugin_repo.join("pkg/sub/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &plugin_repo);
        // file:// 部分克隆（--filter=tree:0 --sparse）依赖服务端 allowFilter。
        git(&["config", "uploadpack.allowFilter", "true"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "init"], &plugin_repo);
        let url = format!("file://{}", plugin_repo.display());
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[(
                "audit",
                serde_json::json!({"source": "git-subdir", "url": url, "path": "pkg/sub"}),
            )],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let ext_root = home.join("marketplace/.plugins/acme/audit");

        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let ip = PathBuf::from(rec.install_path.unwrap());
        assert_eq!(
            ip,
            ext_root.join("pkg/sub"),
            "git-subdir installPath 为 clone 根后代"
        );

        uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(!ext_root.exists(), "git-subdir → 删除整个独占 clone 根");
        assert!(
            home.join("marketplace/acme").exists(),
            "共享 catalog 不因外部 plugin 卸载删除"
        );
    }

    // ---- enable / disable ---------------------------------------------------
    #[tokio::test]
    async fn disable_then_enable_toggles_flag_and_skills() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        // enabledPlugins 写 user scope → 经 env 控制 XDG_CONFIG_HOME。
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let mut env = env;
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );

        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(
            reg.resolve("audit:code-review").is_none(),
            "install 后 orphan（installed_disabled）"
        );

        // enable：激活 skill + 挂 server + enabledPlugins=true。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:code-review").is_some(), "enable 后活跃");

        // disable：enabledPlugins=false + 摘 server + orphan skill。
        disable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            DisableOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:code-review").is_none()); // orphaned（resolve 排除孤儿）
        assert_eq!(
            *hooks.removed.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
        let user_settings = user_settings_path(Some(&env));
        let txt = fs::read_to_string(&user_settings).unwrap();
        assert!(txt.contains("\"audit@acme\""));
        assert!(txt.contains("false"));

        // enable：enabledPlugins=true + 复活 skill + 重挂 server。
        let hooks2 = RecordingHooks::new();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks2),
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:code-review").is_some()); // 复活
        assert_eq!(
            *hooks2.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
        let txt = fs::read_to_string(&user_settings).unwrap();
        assert!(txt.contains("true"));

        // #115 R1（方案 A）：幂等 re-enable（已启用再 enable）→ enabledPlugins 内容未变 → 返回 changed=false，
        // 供 Computer 层不虚假 bump config revision（步骤 ③④ 的 skill 复活 / server 重挂仍幂等跑，仅**内容**
        // delta 由 changed 表达）。对齐 disable 的对称语义（首次真变=true）。
        let hooks3 = RecordingHooks::new();
        let changed = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks3),
        )
        .await
        .unwrap();
        assert!(
            !changed,
            "幂等 re-enable（已启用）→ changed=false（不虚假 bump）"
        );
    }

    #[tokio::test]
    async fn enable_rollback_on_register_failure_redisables_and_reorphans() {
        // #94 点 4 回滚契约回归：enable 先写 enabledPlugins=true 再挂 server；register_server 失败须原子回滚
        // （回写 false + 重 orphan skills），避免半启用态被 boot 恢复复活。
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let mut env = env;
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );

        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        // disable → 进入禁用态（enabledPlugins=false、skill orphaned）。
        disable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            DisableOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:code-review").is_none());

        // enable 但 register_server 注定失败 → Err(Hook) + 原子回滚。
        let failing = RecordingHooks::new().failing_register("audit-mcp");
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&failing),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));

        // 回滚末态：skill 重新 orphaned（非活跃）+ enabledPlugins 落定为 false（非半启用 true）。
        assert!(reg.resolve("audit:code-review").is_none());
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(false));
    }

    #[tokio::test]
    async fn enable_rollback_removes_already_remounted_servers() {
        // #94 点 4 回滚契约：多 server 时 register_server 中途失败，须摘除**本次已挂**的 server（不只回写账本）。
        // 文件名 sort 决定挂载序（enumerate_bundled_server_files）：alpha-mcp 先挂成功、zeta-mcp 失败 → 回滚摘 alpha-mcp。
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) =
            setup_installed_catalog_servers(&tmp, &["alpha-mcp", "zeta-mcp"]).await;
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let mut env = env;
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );

        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        disable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            DisableOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            Some(&hooks),
        )
        .await
        .unwrap();

        // enable：第二个 server（zeta-mcp）注册失败 → 回滚摘除已挂的第一个（alpha-mcp）。
        let failing = RecordingHooks::new().failing_register("zeta-mcp");
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&failing),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));
        // 已挂的 alpha-mcp 被回滚摘除；zeta-mcp（失败者）也纳入清理集合，防 register 部分成功残留。
        assert_eq!(
            *failing.removed.lock().unwrap(),
            vec!["alpha-mcp".to_string(), "zeta-mcp".to_string()]
        );
        // 账本回写 false（确定性禁用末态）。
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(false));
    }

    #[tokio::test]
    async fn enable_not_installed_is_precondition_error() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let mut reg = SkillRegistry::new();
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Precondition(_)));
    }

    // ---- #274：enable 内容缺失 fail-fast + 回滚 ---------------------------------
    fn cfg_env(tmp: &TempDir, mut env: EnvMap) -> EnvMap {
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );
        env
    }

    #[tokio::test]
    async fn enable_skills_only_missing_root_fails_and_disables_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(rec.install_path.unwrap());
        fs::remove_dir_all(&root).unwrap();

        let hooks = RecordingHooks::new();
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PluginInstallError::ContentUnavailable { .. }),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("install_path_missing"),
            "诊断须含稳定原因码：{err}"
        );
        // Discussion#82 场景①：prior-absent 预检失败 → key 保持不存在（不得写 false），且不包装 retained。
        assert!(!matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert_eq!(
            enabled_flag(&env, "audit@acme"),
            None,
            "prior-absent 预检失败 MUST NOT 创建 settings 键（不得写 false）"
        );
        assert!(
            !user_settings_path(Some(&env)).exists(),
            "预检零写 → 不得创建 user settings 文件"
        );
        assert!(reg.resolve("audit:code-review").is_none());
        assert!(hooks.registered.lock().unwrap().is_empty());
        assert!(
            !ledger_records(&home, &env, "audit@acme").is_empty(),
            "记录仍在 = installed_disabled"
        );
    }

    #[tokio::test]
    async fn enable_server_record_missing_root_fails_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        fs::remove_dir_all(Path::new(rec.install_path.as_deref().unwrap())).unwrap();

        let hooks = RecordingHooks::new();
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(hooks.registered.lock().unwrap().is_empty());
        assert_ne!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    #[tokio::test]
    async fn enable_missing_root_isolated_to_plugin_274() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_marketplace_repo_with_entries(
            &repo,
            &[
                ("alpha", serde_json::json!("./plugin")),
                ("beta", serde_json::json!("./plugin/nested")),
            ],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let mut reg = SkillRegistry::new();
        let mut paths = HashMap::new();
        for pid in ["alpha@acme", "beta@acme"] {
            let rec = install_plugin(
                pid,
                &mut reg,
                &home,
                InstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
            paths.insert(pid.to_string(), PathBuf::from(rec.install_path.unwrap()));
        }
        fs::remove_dir_all(&paths["beta@acme"]).unwrap();

        let err = enable_plugin(
            "beta@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert_ne!(enabled_flag(&env, "beta@acme"), Some(true));
        assert!(!ledger_records(&home, &env, "beta@acme").is_empty());

        // 兄弟插件不受影响：alpha 根仍在 → enable 成功。
        enable_plugin(
            "alpha@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("兄弟插件应不受影响");
        assert!(reg.resolve("alpha:alpha-skill").is_some());
        assert_eq!(enabled_flag(&env, "alpha@acme"), Some(true));
        assert!(paths["alpha@acme"].exists());
    }

    #[tokio::test]
    async fn enable_multi_scope_any_missing_fails_274() {
        // ∀ 判据（#276 复审口径，对齐 Python `ledger_entry_fully_materialized`）：enable 聚合全部记录的
        // bundled servers 进同一投影，因此**任一**记录不可物化其声明内容 → 整体失败 + 回滚。
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let good_root = PathBuf::from(rec.install_path.unwrap());
        let good_s = good_root.to_string_lossy().into_owned();
        let missing_s = home.join("gone").to_string_lossy().into_owned();
        // 追加一条 install_path 缺失的 project 记录：账本多记录、部分缺失。
        {
            let missing_s = missing_s.clone();
            store::update_installed_plugins(
                move |data| {
                    let mut extra = Map::new();
                    extra.insert("scope".to_string(), Value::String("project".to_string()));
                    data.account.plugins.get_mut("audit@acme").unwrap().push(
                        InstalledPluginRecord {
                            install_path: Some(missing_s),
                            mcp_servers: Vec::new(),
                            extra,
                        },
                    );
                },
                Some(&home),
                Some(&env),
            )
            .unwrap();
        }

        // 一部分记录缺根 → 整体 Err，且零写（不得留 enabled=true）。
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(
            err.to_string().contains("install_path_missing"),
            "应指明缺失记录：{err}"
        );
        assert_ne!(
            enabled_flag(&env, "audit@acme"),
            Some(true),
            "多 scope 任一缺失 → MUST NOT 启用"
        );
        assert!(reg.resolve("audit:code-review").is_none());
        assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 2);

        // 移除损坏记录（恢复单条健康记录）→ 全部记录健康 → enable 成功。
        {
            let good_s = good_s.clone();
            store::update_installed_plugins(
                move |data| {
                    data.account
                        .plugins
                        .get_mut("audit@acme")
                        .unwrap()
                        .retain(|r| r.install_path.as_deref() == Some(good_s.as_str()));
                },
                Some(&home),
                Some(&env),
            )
            .unwrap();
        }
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("全部记录健康时应成功");
        assert!(reg.resolve("audit:code-review").is_some());
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
        assert!(good_root.exists());
    }

    #[tokio::test]
    async fn enable_prior_true_preflight_failure_keeps_state_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(rec.install_path.unwrap());
        // 先正常启用（flag=true、skill 活跃），再损坏根。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:code-review").is_some());
        fs::remove_dir_all(&root).unwrap();

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        // Discussion#82 裁决 C：prior-true 预检失败保持 true，既有能力不动；诊断包装明示 retained。
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert_eq!(
            enabled_flag(&env, "audit@acme"),
            Some(true),
            "prior-true 预检失败 MUST 保持 true（不得强制回落 false）"
        );
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "prior-true 预检失败 MUST 保持既有 SKILL 投影"
        );
    }

    #[tokio::test]
    async fn enable_declared_skills_missing_fails_274() {
        // 声明态判据：plugin.json 显式声明 skills 组件 → 实际零投影必须失败。
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(rec.install_path.unwrap());
        fs::create_dir_all(root.join(".tfrobot-plugin")).unwrap();
        fs::write(
            root.join(".tfrobot-plugin/plugin.json"),
            r#"{"skills": ["skills"]}"#,
        )
        .unwrap();
        fs::remove_dir_all(root.join("skills")).unwrap();

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(
            err.to_string().contains("no_projectable_content"),
            "声明 skills 但零投影：{err}"
        );
        assert_ne!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    #[tokio::test]
    async fn enable_truly_empty_plugin_succeeds_274() {
        // 「真空白插件」（未声明任何组件、无 skills/servers 文件）→ 无内容可投影不是失败。
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"empty","source":"./empty"}]}"#,
        )
        .unwrap();
        fs::create_dir_all(repo.join("empty")).unwrap();
        fs::write(repo.join("empty/README.md"), "empty plugin").unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let (home, env) = setup_home_with_catalog(&tmp, source).await;

        let mut reg = SkillRegistry::new();
        install_plugin(
            "empty@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        enable_plugin(
            "empty@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("未声明内容的空插件应允许启用");
        assert_eq!(enabled_flag(&env, "empty@acme"), Some(true));
    }

    /// 🔴1：另一 scope 仍启用时，本 scope 失败回滚 MUST NOT orphan 其 SKILL 投影
    /// （否则「合并 enabled=true + 零 SKILL」）。
    #[tokio::test]
    async fn enable_failing_scope_keeps_other_scope_enabled_and_skills_274() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let url = build_plugin_git_repo(&plugin_repo);
        let repo = tmp.path().join("repo");
        let source_git = build_marketplace_repo_with_entries(
            &repo,
            &[("audit", serde_json::json!({"source": "url", "url": url}))],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source_git.clone()).await;
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let mut reg = SkillRegistry::new();

        // user：Git 源（外部 clone）。
        let user_rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let ext_root = PathBuf::from(user_rec.install_path.unwrap());

        // 上游改为相对源并 refresh 后装 project scope。
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugin"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugin/skills/audit-skill");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: audit-skill\ndescription: audit\n---\nbody",
        )
        .unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "relative"], &repo);
        let mut throwaway = SkillRegistry::new();
        stage_marketplace_skills_unguarded(
            "acme",
            &source_git,
            &mut throwaway,
            &home,
            MarketplaceStageOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                scope: Some("project"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        // 先让 project scope 正常启用（skills 活跃、project flag=true）。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("project"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:audit-skill").is_some());
        assert_eq!(
            enabled_plugin_raw_value(
                "audit@acme",
                "project",
                Some(project.to_str().unwrap()),
                Some(&env)
            ),
            Some(true)
        );

        // 破坏 user 记录根 → enable(user) 预检失败。
        fs::remove_dir_all(&ext_root).unwrap();
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("user"),
                project_path: Some(project.to_str().unwrap()),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        // 其他 scope 仍 true → SKILL 投影 MUST 保留（不得 orphan）。
        assert_eq!(
            enabled_plugin_raw_value(
                "audit@acme",
                "project",
                Some(project.to_str().unwrap()),
                Some(&env)
            ),
            Some(true),
            "project scope 的 enabled=true 不得被失败回滚打掉"
        );
        assert!(
            reg.resolve("audit:audit-skill").is_some(),
            "仍有 scope 启用 → SKILL MUST 保持可解析（🔴1）"
        );
        assert_eq!(
            enabled_plugin_raw_value("audit@acme", "user", None, Some(&env)),
            None,
            "失败 scope 原 absent → 保持 absent"
        );
    }

    /// 🟡10：多 scope 同根 + 同配置的 bundled server 去重（不误判身份坍缩）。
    #[tokio::test]
    async fn enable_multi_scope_same_root_server_deduped_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root_s = rec.install_path.unwrap();
        // 第二条记录指向同一根（多 scope 常态）。
        {
            let root_s = root_s.clone();
            store::update_installed_plugins(
                move |data| {
                    let mut extra = Map::new();
                    extra.insert("scope".to_string(), Value::String("project".to_string()));
                    data.account.plugins.get_mut("audit@acme").unwrap().push(
                        InstalledPluginRecord {
                            install_path: Some(root_s),
                            mcp_servers: Vec::new(),
                            extra,
                        },
                    );
                },
                Some(&home),
                Some(&env),
            )
            .unwrap();
        }

        let hooks = RecordingHooks::new();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .expect("同根+同配置去重后应成功");
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()],
            "同一 server 只挂一次"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    /// 🟡5/🟡10：跨记录同 bundle_id 但**异根/异配置** → 仍按身份坍缩硬错（不静默首胜）。
    #[tokio::test]
    async fn enable_multi_scope_conflicting_server_config_errors_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(rec.install_path.unwrap());
        let alt = home.join("alt-root");
        fs::create_dir_all(alt.join("skills/code-review")).unwrap();
        fs::copy(
            root.join("skills/code-review/SKILL.md"),
            alt.join("skills/code-review/SKILL.md"),
        )
        .unwrap();
        fs::create_dir_all(alt.join("mcp-servers")).unwrap();
        fs::write(
            alt.join("mcp-servers/audit-mcp.json"),
            r#"{"type":"stdio","name":"audit-mcp","server_parameters":{"command":"node-alt"}}"#,
        )
        .unwrap();
        {
            let alt_s = alt.to_string_lossy().into_owned();
            store::update_installed_plugins(
                move |data| {
                    let mut extra = Map::new();
                    extra.insert("scope".to_string(), Value::String("project".to_string()));
                    data.account.plugins.get_mut("audit@acme").unwrap().push(
                        InstalledPluginRecord {
                            install_path: Some(alt_s),
                            mcp_servers: vec![BundleId::try_from("audit-mcp".to_string()).unwrap()],
                            extra,
                        },
                    );
                },
                Some(&home),
                Some(&env),
            )
            .unwrap();
        }

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PluginInstallError::Conflict(_)),
            "异根/异配置同 bundle_id 应硬错：{err:?}"
        );
        assert_ne!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    /// 🟡11：entry 级 `skills` 声明存在、实际零投影 → 失败（声明态判据覆盖 entry 来源）。
    #[tokio::test]
    async fn enable_entry_declared_skills_missing_fails_274() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugin","skills":["./custom-skills"]}]}"#,
        )
        .unwrap();
        fs::create_dir_all(repo.join("plugin")).unwrap();
        fs::write(repo.join("plugin/README.md"), "no conventional skills").unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(
            err.to_string().contains("no_projectable_content"),
            "entry 声明 skills 而零投影：{err}"
        );
        assert_ne!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    #[tokio::test]
    async fn enable_declared_server_files_deleted_fails_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(rec.install_path.unwrap());
        fs::remove_dir_all(root.join("mcp-servers")).unwrap();

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(
            err.to_string().contains("declared_server_missing"),
            "声明 server 不可投影：{err}"
        );
        assert_ne!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    #[tokio::test]
    async fn enable_staging_zero_registration_rolls_back_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(rec.install_path.unwrap());
        // 文件在（预检 expect_skills），但缺 frontmatter description → staging 零注册。
        fs::write(
            root.join("skills/code-review/SKILL.md"),
            "---\nname: code-review\n---\nbody",
        )
        .unwrap();

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(
            err.to_string().contains("skills_not_staged"),
            "期望有 SKILL 却零注册：{err}"
        );
        assert_eq!(
            enabled_flag(&env, "audit@acme"),
            None,
            "原 absent 精确还原为 absent（🟡2，不升级成显式 false）"
        );
        assert!(reg.resolve("audit:code-review").is_none());
    }

    #[tokio::test]
    async fn enable_marketplace_unregistered_rolls_back_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.shift_remove("acme");
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Precondition(_)));
        assert_eq!(
            enabled_flag(&env, "audit@acme"),
            None,
            "写 true 后 resolve 失败须恢复原值 absent（🟡2）"
        );
    }

    #[tokio::test]
    async fn enable_all_records_without_install_path_fails_274() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, false).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        store::update_installed_plugins(
            |data| {
                for r in data.account.plugins.get_mut("audit@acme").unwrap() {
                    r.install_path = None;
                }
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert_ne!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    // ---- #286 follow-up：enable 失败回滚（pre-state / attempt-only / existing-wins）----
    /// 预检零写：prior-true 失败保持 true；既有 bundled server 不摘除（不做任何回收动作）。
    #[tokio::test]
    async fn enable_prior_true_preflight_failure_keeps_servers_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        // prior=true（有效已启用）：预检零写失败 → 保持 true + 既有 server 不动（不得强制 false/回收）。
        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "prior-true 预检失败 MUST NOT 摘除既有 bundled server（§2.4 pre-state）"
        );
        assert_eq!(
            enabled_flag(&env, "audit@acme"),
            Some(true),
            "prior-true 预检失败 MUST 保持 true"
        );
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "prior-true 预检失败 MUST 保持 SKILL 投影"
        );
    }

    /// 预检零写不读 `non_plugin`：prior-true 预检失败保持 true；即使 non_plugin=None 也不存在
    /// 「摘除」动作（三档判定只在写后失败路径生效）。
    #[tokio::test]
    async fn enable_prior_true_preflight_failure_ignores_non_plugin_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(None),
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "预检零写无摘除动作（non_plugin 不参与预检路径）"
        );
    }

    /// 另一 project 锚点仍启用时，失败 scope（user，本锚点无值）的预检零写仍 MUST NOT 摘 server；
    /// 诊断只看本次操作锚点，故不包装 retained（行为与诊断分离）。
    #[tokio::test]
    async fn enable_preflight_failure_keeps_servers_when_other_scope_enabled_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let pp = project.to_str().unwrap();
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 追加一条 project-scope 记录（同根同配置；模拟项目内安装），随后 project scope 置 true。
        store::update_installed_plugins(
            |data| {
                let recs = data.account.plugins.get_mut("audit@acme").unwrap();
                let mut rec = recs[0].clone();
                rec.extra
                    .insert("scope".to_string(), Value::String("project".to_string()));
                rec.extra
                    .insert("projectPath".to_string(), Value::String(pp.to_string()));
                recs.push(rec);
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("project"),
                project_path: Some(pp),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        // 失败 scope=user（absent，不写盘）；project 仍 true → 保留既有 server 与 SKILL 投影。
        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&h2),
        )
        .await
        .unwrap_err();
        // 诊断只看**本次操作锚点**的合并视图：另一个 project 锚点的 true 不参与（不包装 retained）；
        // 但行为上仍不得回收/注销该锚点的既有能力（下面的 server/SKILL 断言）。
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(!matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "另一 scope 仍 enabled → server MUST 保留"
        );
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "另一 scope 仍 enabled → SKILL 投影 MUST 保留"
        );
        assert_eq!(
            enabled_plugin_raw_value("audit@acme", "project", Some(pp), Some(&env)),
            Some(true),
            "失败 scope=user 的回滚不得打掉 project scope 的 true"
        );
    }

    /// 场景③（conformance §5 / Discussion#82）：user=true、project absent，在 project enable 预检失败
    /// → project key 仍 **absent**（不得写 false/true）、user=true 不动、既有 SKILL/server 保持；
    /// 诊断包装 retained（有效合并视图仍 true）。
    #[tokio::test]
    async fn enable_preflight_failure_cross_scope_user_true_project_absent_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let pp = project.to_str().unwrap();
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 追加 project 记录（同根；模拟多 scope 安装）。
        store::update_installed_plugins(
            |data| {
                let recs = data.account.plugins.get_mut("audit@acme").unwrap();
                let mut rec = recs[0].clone();
                rec.extra
                    .insert("scope".to_string(), Value::String("project".to_string()));
                rec.extra
                    .insert("projectPath".to_string(), Value::String(pp.to_string()));
                recs.push(rec);
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        // user scope 成功启用（有效 prior-true 来自更低 scope）。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            enabled_plugin_raw_value("audit@acme", "user", None, Some(&env)),
            Some(true)
        );
        assert_eq!(
            enabled_plugin_raw_value("audit@acme", "project", Some(pp), Some(&env)),
            None,
            "project 原 absent"
        );
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        // provider 模拟五层合并视图：user=true → 有效 true。
        let provider = |_: Option<&str>| {
            let mut ep = Map::new();
            ep.insert("audit@acme".to_string(), Value::Bool(true));
            let mut settings = Map::new();
            settings.insert("enabledPlugins".to_string(), Value::Object(ep));
            settings
        };
        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let ctx = EnableReclaimContext {
            gate_project_path: Some(pp),
            resolved_settings: Some(&provider),
            non_plugin_bundle_ids: Some(&HashSet::new()),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("project"),
                project_path: Some(pp),
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert_eq!(
            enabled_plugin_raw_value("audit@acme", "project", Some(pp), Some(&env)),
            None,
            "project 预检失败 MUST 保持 absent（不得写 false/true）"
        );
        assert_eq!(
            enabled_plugin_raw_value("audit@acme", "user", None, Some(&env)),
            Some(true),
            "user=true 不得被更高 scope 的失败触碰"
        );
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "有效 prior-true → 既有 server 保持"
        );
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "有效 prior-true → SKILL 投影保持"
        );
    }

    /// 场景①反档：prior-false（显式 disabled）预检失败 → 保持 false、不包装、投影不出现。
    #[tokio::test]
    async fn enable_preflight_failure_prior_false_keeps_false_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // disable → enabledPlugins=false、skill orphan。
        disable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            DisableOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(false));
        let root = PathBuf::from(rec.install_path.unwrap());
        fs::remove_dir_all(&root).unwrap();

        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(
            !matches!(err, PluginInstallError::EnableFailedRetained { .. }),
            "prior-false 失败 MUST NOT 携带 retained 文案"
        );
        assert_eq!(
            enabled_flag(&env, "audit@acme"),
            Some(false),
            "prior-false 预检失败 MUST 精确保持 false"
        );
        assert!(h2.removed.lock().unwrap().is_empty());
        assert!(reg.resolve("audit:code-review").is_none());
    }

    /// 写后失败三档：用户声明（origin != plugin）的**本次新挂** server 只移除本 plugin 贡献
    /// （运行期 unmount），durable mcp.json 字节不变。
    #[tokio::test]
    async fn enable_write_after_failure_user_declared_contribution_removed_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 用户 durable 声明（真实 user mcp.json 路径）；installer 永不写它。
        let user_mcp = crate::settings::mcp_config::user_mcp_config_path(Some(&env));
        fs::create_dir_all(user_mcp.parent().unwrap()).unwrap();
        let before = br#"{"servers":{"audit-mcp":{"type":"stdio","server_parameters":{"command":"user-cmd"}}}}"#;
        fs::write(&user_mcp, before).unwrap();

        let non_plugin: HashSet<BundleId> =
            std::iter::once(BundleId::try_from("audit-mcp".to_string()).unwrap()).collect();
        let h2 = RecordingHooks::new().failing_register("audit-mcp");
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&non_plugin)),
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));
        assert_eq!(
            *h2.removed.lock().unwrap(),
            vec!["audit-mcp".to_string()],
            "用户声明的本次新挂 server 只移除本 plugin 贡献（运行期 unmount）"
        );
        assert_eq!(
            fs::read(&user_mcp).unwrap(),
            before,
            "durable mcp.json 不得被回滚删除/改写"
        );
    }

    /// 写后失败三档：其他 plugin 仍声明依赖的**本次新挂** server 只移除本 plugin 贡献
    /// （运行期 unmount），他 plugin 账本依赖记录不变。
    #[tokio::test]
    async fn enable_write_after_failure_other_plugin_dependency_kept_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 账本另一 plugin 仍声明依赖 audit-mcp。
        store::update_installed_plugins(
            |data| {
                data.account.plugins.insert(
                    "other@acme".to_string(),
                    vec![InstalledPluginRecord {
                        install_path: None,
                        mcp_servers: vec![BundleId::try_from("audit-mcp".to_string()).unwrap()],
                        extra: Map::new(),
                    }],
                );
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        let h2 = RecordingHooks::new().failing_register("audit-mcp");
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));
        assert_eq!(
            *h2.removed.lock().unwrap(),
            vec!["audit-mcp".to_string()],
            "他 plugin 依赖的本次新挂 server 只移除本 plugin 贡献（运行期 unmount）"
        );
        assert_eq!(
            ledger_records(&home, &env, "other@acme")[0].mcp_servers,
            vec![BundleId::try_from("audit-mcp".to_string()).unwrap()],
            "他 plugin 账本依赖记录不得被回滚删除/改写"
        );
    }

    /// B：remount 对 existing 的 bundle_id 跳过（§2.5-1 existing wins，不覆盖既有实例）。
    #[tokio::test]
    async fn enable_remount_skips_existing_instance_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        let hooks = RecordingHooks::new().with_existing(&["audit-mcp"]);
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "依赖已满足（existing 命中）→ MUST NOT 重挂/覆盖既有实例"
        );
        assert!(hooks.removed.lock().unwrap().is_empty());
    }

    /// B：幂等 re-enable（prior=true）中途注册失败 → 只摘本次新增，既有实例不被误摘。
    #[tokio::test]
    async fn enable_reenable_register_failure_removes_only_new_servers_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) =
            setup_installed_catalog_servers(&tmp, &["alpha-mcp", "beta-mcp", "zeta-mcp"]).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 首次启用：三个 server 全部挂上（prior=true）。
        let first = RecordingHooks::new();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&first),
        )
        .await
        .unwrap();
        assert_eq!(first.registered.lock().unwrap().len(), 3);

        // 幂等 re-enable：alpha 已存在（skip），beta 本次新增，zeta 注册失败 → 清理 beta + zeta。
        let second = RecordingHooks::new()
            .with_existing(&["alpha-mcp"])
            .failing_register("zeta-mcp");
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&second),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::Hook(_)
        ));
        assert_eq!(
            *second.registered.lock().unwrap(),
            vec!["beta-mcp".to_string()],
            "仅本次真实新增的 server 被挂载"
        );
        assert_eq!(
            *second.removed.lock().unwrap(),
            vec!["beta-mcp".to_string(), "zeta-mcp".to_string()],
            "回滚 MUST 只清理本次新增（beta）与失败者（zeta）；已挂的 alpha 不得误摘"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    /// D：rematerialize 后账本记录只剩 user/无 projectPath，project/local 的 true 须经调用方
    /// `options.project_path` 可见（否则误回收 + 误 orphan）。
    #[tokio::test]
    async fn enable_failure_uses_caller_project_path_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let project = tmp.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        let pp = project.to_str().unwrap();
        let mut reg = SkillRegistry::new();
        // 仅 user 记录（等价 rematerialize 后形态：scope=user、无 projectPath）。
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // local scope 在调用方 project_path 下启用（账本无 local 记录）。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("local"),
                project_path: Some(pp),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            enabled_plugin_raw_value("audit@acme", "local", Some(pp), Some(&env)),
            Some(true)
        );
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        // 失败 scope=project（absent，不写盘）；local 仍 true → 须保留 server 与 SKILL。
        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("project"),
                project_path: Some(pp),
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(err.to_string().contains("existing enabled state retained"));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "调用方 project_path 下 local=true 可见 → MUST 保留 server"
        );
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "调用方 project_path 下 local=true 可见 → MUST 保留 SKILL 投影"
        );
    }

    /// 同 scope 多锚点（#286 复审 🟡2）：记录 projectPath=A 无值、调用方锚点 B 为 true → MUST 保留。
    #[tokio::test]
    async fn enable_failure_keeps_servers_from_caller_anchor_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let project_b = tmp.path().join("proj-b");
        let project_a = tmp.path().join("proj-a");
        fs::create_dir_all(&project_b).unwrap();
        fs::create_dir_all(&project_a).unwrap();
        let pb = project_b.to_str().unwrap();
        let pa = project_a.to_str().unwrap();
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 追加一条 project 记录，其 projectPath=A（A 下无任何 settings 值）。
        store::update_installed_plugins(
            |data| {
                let recs = data.account.plugins.get_mut("audit@acme").unwrap();
                let mut rec = recs[0].clone();
                rec.extra
                    .insert("scope".to_string(), Value::String("project".to_string()));
                rec.extra
                    .insert("projectPath".to_string(), Value::String(pa.to_string()));
                recs.push(rec);
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        // 调用方锚点 B 下 project=true（技能活跃、server 由 h2 的 existing 模拟已挂）。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("project"),
                project_path: Some(pb),
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                project_path: Some(pb),
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(err.to_string().contains("existing enabled state retained"));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "记录锚 A 无值但调用方锚 B=true → MUST 保留 server（只读记录锚会误摘）"
        );
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "调用方锚 B 仍 enabled → SKILL 投影 MUST 保留"
        );
    }

    /// skills_not_staged（写后失败、prior=absent）路径同样回收（#286 复审 🟡7）。
    #[tokio::test]
    async fn enable_skills_not_staged_keeps_preexisting_servers_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let rec = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 缺 frontmatter description → staging 零注册（预检 expect_skills 仍为 true）。
        let root = PathBuf::from(rec.install_path.unwrap());
        fs::write(
            root.join("skills/code-review/SKILL.md"),
            "---\nname: code-review\n---\nbody",
        )
        .unwrap();

        // `existing` 是操作前既存条目（声明面 / 已挂均可能）——本次未 mount，回滚基线不得撤销它。
        let hooks = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::ContentUnavailable { .. }));
        assert!(
            err.to_string().contains("skills_not_staged"),
            "期望 skills_not_staged：{err}"
        );
        assert!(
            hooks.removed.lock().unwrap().is_empty(),
            "写后失败只撤本次新挂；操作前既存 server 保持 pre-state（§2.4 回滚基线）"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), None);
    }

    /// source-conflict（写后失败、prior=absent）路径同样回收，且顺序 MUST 为「先 restore 再读门控」
    /// （先回收会读到步骤 ② 的 true 而漏摘；#286 复审 🟡7）。
    #[tokio::test]
    async fn enable_source_conflict_keeps_preexisting_servers_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 用 user 源占名 → enable 的 staging 产生跨源冲突（#275 fail-closed）。
        reg.unregister("audit:code-review");
        assert!(reg.register(user_skill("audit:code-review")));

        let hooks = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            plugin_name_conflict(&err).kind,
            PluginNameConflictKind::SkillSource { .. }
        ));
        assert!(
            hooks.removed.lock().unwrap().is_empty(),
            "source-conflict 写后失败只撤本次新挂；操作前既存 server 保持 pre-state"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), None);
        assert_eq!(reg.resolve("audit:code-review").unwrap().source, "user");
    }

    /// 🔴1：hook 报「声明面」命中（含 disabled/待审批未挂载）≠ 运行期已挂载——existing-wins 不得据此跳过；
    /// 运行期 mounted 为空 ⇒ 插件仍须挂载。
    #[tokio::test]
    async fn enable_mounts_when_existing_is_declaration_only_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        let hooks = RecordingHooks::new().with_existing(&["audit-mcp"]); // 声明面命中
        let mounted: HashSet<BundleId> = HashSet::new(); // 但运行期未挂载
        let ctx = EnableReclaimContext {
            mounted_bundle_ids: Some(&mounted),
            ..Default::default()
        };
        enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&hooks),
        )
        .await
        .unwrap();
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["audit-mcp".to_string()],
            "声明面命中但未挂载 → MUST 挂载（不得留 enabled=true 零 server 投影）"
        );
    }

    /// 🔴1 反向：`ctx.mounted_bundle_ids` 命中 ⇒ existing-wins 跳过（不依赖 hook 的声明面）。
    #[tokio::test]
    async fn enable_skips_mount_when_runtime_mounted_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        let hooks = RecordingHooks::new(); // 声明面为空
        let mounted: HashSet<BundleId> =
            std::iter::once(BundleId::try_from("audit-mcp".to_string()).unwrap()).collect();
        let ctx = EnableReclaimContext {
            mounted_bundle_ids: Some(&mounted),
            ..Default::default()
        };
        enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&hooks),
        )
        .await
        .unwrap();
        assert!(
            hooks.registered.lock().unwrap().is_empty(),
            "运行期已挂载 → MUST existing-wins 跳过（不覆盖既有实例）"
        );
    }

    /// 🔴2：记录锚 A 的显式 false MUST NOT 否决运行期锚点（user=true）——否则误摘 B 仍需要的 server。
    #[tokio::test]
    async fn enable_failure_not_vetoed_by_non_runtime_project_false_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let project_a = tmp.path().join("proj-a");
        let project_b = tmp.path().join("proj-b");
        fs::create_dir_all(&project_a).unwrap();
        fs::create_dir_all(&project_b).unwrap();
        let pa = project_a.to_str().unwrap();
        let pb = project_b.to_str().unwrap();
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 追加 project 记录（projectPath=A）；user scope 启用；A 显式 false。
        store::update_installed_plugins(
            |data| {
                let recs = data.account.plugins.get_mut("audit@acme").unwrap();
                let mut rec = recs[0].clone();
                rec.extra
                    .insert("scope".to_string(), Value::String("project".to_string()));
                rec.extra
                    .insert("projectPath".to_string(), Value::String(pa.to_string()));
                recs.push(rec);
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        write_enabled_plugin("audit@acme", false, "project", Some(pa), Some(&env)).unwrap();
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        // 失败 scope=project（写盘锚 A）；运行期锚 B 无值、user=true → MUST 保留。
        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let ctx = EnableReclaimContext {
            gate_project_path: Some(pb),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                scope: Some("project"),
                project_path: Some(pa),
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "非运行期项目 A 的显式 false MUST NOT 否决运行期 user=true"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "user scope 仍 enabled → SKILL 投影 MUST 保留"
        );
    }

    /// §2.4 回滚基线：prior=absent + 陈旧「已挂载」server 被 existing-wins 跳过 + 新 server 注册失败 →
    /// 只清理本次新挂（beta）与失败者（zeta）；陈旧 skipped 的 alpha 保持操作前 pre-state（不得当本次新增撤销）。
    #[tokio::test]
    async fn enable_register_failure_cleans_only_attempt_servers_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) =
            setup_installed_catalog_servers(&tmp, &["alpha-mcp", "beta-mcp", "zeta-mcp"]).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        // alpha 运行期已挂载（陈旧实例）→ skip；beta 本次新增；zeta 注册失败。
        let hooks = RecordingHooks::new().failing_register("zeta-mcp");
        let mounted: HashSet<BundleId> =
            std::iter::once(BundleId::try_from("alpha-mcp".to_string()).unwrap()).collect();
        let ctx = EnableReclaimContext {
            mounted_bundle_ids: Some(&mounted),
            non_plugin_bundle_ids: Some(&HashSet::new()),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));
        assert_eq!(
            *hooks.registered.lock().unwrap(),
            vec!["beta-mcp".to_string()],
            "alpha 已挂载 skipped、beta 新增、zeta 失败"
        );
        let mut removed = hooks.removed.lock().unwrap().clone();
        removed.sort();
        assert_eq!(
            removed,
            vec!["beta-mcp".to_string(), "zeta-mcp".to_string()],
            "只清理本次新挂（beta）与失败者（zeta）；操作前 skipped 的 alpha 保持 pre-state（§2.4 回滚基线）"
        );
    }

    /// §2.4 回滚基线：操作前已存在的**活跃** skill（half-state）在写后失败后保持 active；
    /// 不得用「无 scope 启用 → 全量 orphan」的门控回滚覆盖 pre-state（快照恢复的鉴别用例）。
    #[tokio::test]
    async fn enable_write_after_failure_keeps_preexisting_active_skill_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // 正常启用 → skill active；随后只把 raw 改成 false，制造「disabled + active」half-state。
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(reg.resolve("audit:code-review").is_some());
        write_enabled_plugin("audit@acme", false, "user", None, Some(&env)).unwrap();
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(false));

        let hooks = RecordingHooks::new().failing_register("audit-mcp");
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));
        assert!(!matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(false));
        assert!(
            reg.resolve("audit:code-review").is_some(),
            "操作前 active skill MUST 保持 pre-state（不得被门控 orphan 覆盖）"
        );
        assert_eq!(
            *hooks.removed.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
    }

    /// pre∧post 条件：provider 序列 pre=true / post=false（模拟回滚后失效）→ MUST NOT 包装；
    /// 且 provider 必须 pre/post 各求值一次（缓存 pre 的变异会被 post=false 掩盖而转红）。
    #[tokio::test]
    async fn enable_write_after_failure_requires_pre_and_post_enabled_82() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        let calls = AtomicUsize::new(0);
        let provider = |_: Option<&str>| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            let mut ep = Map::new();
            // 第 1 次（pre）= true；第 2 次（post）= false。
            ep.insert("audit@acme".to_string(), Value::Bool(n == 0));
            let mut m = Map::new();
            m.insert("enabledPlugins".to_string(), Value::Object(ep));
            m
        };
        let hooks = RecordingHooks::new().failing_register("audit-mcp");
        let ctx = EnableReclaimContext {
            resolved_settings: Some(&provider),
            non_plugin_bundle_ids: Some(&HashSet::new()),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));
        assert!(
            !matches!(err, PluginInstallError::EnableFailedRetained { .. }),
            "pre=true / post=false 不得包装 retained"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "provider 必须 pre/post 各现算一次（实际 {} 次）",
            calls.load(Ordering::SeqCst)
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), None);
    }

    /// prior-true 写后失败（resolve_marketplace_source 阶段）：已写 true 后失败 → 包装 retained。
    #[tokio::test]
    async fn enable_prior_true_resolve_source_failure_retained_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
        // 移除 marketplace 注册 → write 之后的 resolve_marketplace_source 失败。
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.shift_remove("acme");
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        let hooks = RecordingHooks::new();
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::Precondition(_)
        ));
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    /// prior-true 写后失败（source-conflict 阶段）：包装 retained，且 registry 回快照（user skill 保留）。
    #[tokio::test]
    async fn enable_prior_true_source_conflict_retained_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
        reg.unregister("audit:code-review");
        assert!(reg.register(user_skill("audit:code-review")));

        let hooks = RecordingHooks::new();
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            reclaim_ctx(Some(&HashSet::new())),
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            plugin_name_conflict(err.retained_source_deep()).kind,
            PluginNameConflictKind::SkillSource { .. }
        ));
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
        assert_eq!(reg.resolve("audit:code-review").unwrap().source, "user");
    }

    /// remove_server 失败：仅 WARN，**原 Hook 错优先上抛**；其余 attempt server 仍尝试清理。
    #[tokio::test]
    async fn enable_register_failure_remove_error_preserves_original_error_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) =
            setup_installed_catalog_servers(&tmp, &["alpha-mcp", "beta-mcp", "zeta-mcp"]).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        // alpha 操作前已挂（skip）；beta 本次新挂但 remove 失败；zeta 注册失败。
        let hooks = RecordingHooks::new()
            .with_existing(&["alpha-mcp"])
            .failing_register("zeta-mcp")
            .failing_remove("beta-mcp");
        let mounted: HashSet<BundleId> =
            std::iter::once(BundleId::try_from("alpha-mcp".to_string()).unwrap()).collect();
        let ctx = EnableReclaimContext {
            mounted_bundle_ids: Some(&mounted),
            non_plugin_bundle_ids: Some(&HashSet::new()),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&hooks),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PluginInstallError::Hook(_)));
        assert!(
            err.to_string().contains("boom on zeta-mcp"),
            "原注册错误须优先上抛：{err}"
        );
        let mut removed = hooks.removed.lock().unwrap().clone();
        removed.sort();
        assert_eq!(
            removed,
            vec!["beta-mcp".to_string(), "zeta-mcp".to_string()],
            "remove 失败不阻断其余清理；alpha 保持 pre-state"
        );
    }

    /// 本次新挂三档（§4.9.1-2 / 架构师确认）：可回收 → 回收；用户声明 / 他 plugin 依赖 → 只移除本 plugin
    /// 贡献（运行期 unmount），durable settings/mcp.json 与他 plugin 账本记录不变。
    #[tokio::test]
    async fn enable_register_failure_three_tiers_keep_durable_owners_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog_servers(
            &tmp,
            &["alpha-mcp", "beta-mcp", "gamma-mcp", "zeta-mcp"],
        )
        .await;
        let env = cfg_env(&tmp, env);
        // 用户声明 beta-mcp：写到真实 user mcp.json 路径（installer 永不写它；durable hook 会命中此处）。
        let user_mcp = crate::settings::mcp_config::user_mcp_config_path(Some(&env));
        fs::create_dir_all(user_mcp.parent().unwrap()).unwrap();
        let user_mcp_bytes =
            br#"{"servers":{"beta-mcp":{"type":"stdio","server_parameters":{"command":"user-cmd"}}}}"#;
        fs::write(&user_mcp, user_mcp_bytes).unwrap();
        // 他 plugin 依赖 gamma-mcp。
        store::update_installed_plugins(
            |data| {
                data.account.plugins.insert(
                    "other@acme".to_string(),
                    vec![InstalledPluginRecord {
                        install_path: None,
                        mcp_servers: vec![BundleId::try_from("gamma-mcp".to_string()).unwrap()],
                        extra: Map::new(),
                    }],
                );
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        // alpha 操作前已挂（skip）；beta 用户声明（本次新挂）；gamma 他 plugin 依赖（本次新挂）；
        // zeta 注册失败（纳入清理，防部分成功残留）。
        let hooks = RecordingHooks::new()
            .with_existing(&["alpha-mcp"])
            .failing_register("zeta-mcp");
        let non_plugin: HashSet<BundleId> =
            std::iter::once(BundleId::try_from("beta-mcp".to_string()).unwrap()).collect();
        let mounted: HashSet<BundleId> =
            std::iter::once(BundleId::try_from("alpha-mcp".to_string()).unwrap()).collect();
        let ctx = EnableReclaimContext {
            mounted_bundle_ids: Some(&mounted),
            non_plugin_bundle_ids: Some(&non_plugin),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&hooks),
        )
        .await
        .unwrap_err();
        // prior=absent → 不包装；原始 Hook 错误上抛。
        assert!(matches!(err, PluginInstallError::Hook(_)));
        let mut removed = hooks.removed.lock().unwrap().clone();
        removed.sort();
        assert_eq!(
            removed,
            vec![
                "beta-mcp".to_string(),
                "gamma-mcp".to_string(),
                "zeta-mcp".to_string()
            ],
            "本次新挂全部撤（含失败者）；操作前 alpha 保持"
        );
        assert_eq!(
            fs::read(&user_mcp).unwrap(),
            user_mcp_bytes,
            "用户声明（mcp.json）不得被回滚删除/改写"
        );
        assert_eq!(
            ledger_records(&home, &env, "other@acme")[0].mcp_servers,
            vec![BundleId::try_from("gamma-mcp".to_string()).unwrap()],
            "他 plugin 依赖记录不得被回滚删除/改写"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), None);
    }

    /// 🟡4：五层解析（含 flag/policy）的 `enabledPlugins=true` 参与门控——文件三层为空也保留。
    #[tokio::test]
    async fn enable_failure_keeps_when_resolved_settings_true_286() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        // 解析视图（如 flag/policy 层）显式 true；文件三层无该键。
        let settings_provider = |_: Option<&str>| {
            let mut ep = Map::new();
            ep.insert("audit@acme".to_string(), Value::Bool(true));
            let mut settings = Map::new();
            settings.insert("enabledPlugins".to_string(), Value::Object(ep));
            settings
        };
        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let ctx = EnableReclaimContext {
            resolved_settings: Some(&settings_provider),
            non_plugin_bundle_ids: Some(&HashSet::new()),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&h2),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(err.to_string().contains("existing enabled state retained"));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "五层解析 true（flag/policy）→ MUST 保留 server"
        );
    }

    /// 预检失败诊断：provider（五层合并视图）为 true 时包装 retained；pre/post 相同时（预检零写）
    /// 仅需 post 求值。写后失败的 provider 回滚后求值由 conformance ④b 覆盖。
    #[tokio::test]
    async fn enable_preflight_provider_diagnostic_82() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src) = setup_installed_catalog(&tmp, true).await;
        let env = cfg_env(&tmp, env);
        let mut reg = SkillRegistry::new();
        let hooks = RecordingHooks::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            Some(&hooks),
        )
        .await
        .unwrap();
        let root = PathBuf::from(
            ledger_records(&home, &env, "audit@acme")[0]
                .install_path
                .clone()
                .unwrap(),
        );
        fs::remove_dir_all(&root).unwrap();

        // provider 模拟运行期解析：每次调用现读 settings（预检零写 → 读到 pre-state true）。
        let provider = |_: Option<&str>| {
            let mut settings = Map::new();
            if let Some(v) = enabled_plugin_raw_value("audit@acme", "user", None, Some(&env)) {
                let mut ep = Map::new();
                ep.insert("audit@acme".to_string(), Value::Bool(v));
                settings.insert("enabledPlugins".to_string(), Value::Object(ep));
            }
            settings
        };
        let h2 = RecordingHooks::new().with_existing(&["audit-mcp"]);
        let ctx = EnableReclaimContext {
            resolved_settings: Some(&provider),
            non_plugin_bundle_ids: Some(&HashSet::new()),
            ..Default::default()
        };
        let err = enable_plugin_with_reclaim(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            ctx,
            Some(&h2),
        )
        .await
        .unwrap_err();
        // provider 合并视图为 true（pre-state）→ 包装 retained、server 保留。
        assert!(matches!(
            err,
            PluginInstallError::EnableFailedRetained { .. }
        ));
        assert!(matches!(
            err.retained_source_deep(),
            PluginInstallError::ContentUnavailable { .. }
        ));
        assert!(
            h2.removed.lock().unwrap().is_empty(),
            "预检零写（prior-true 保留）→ MUST NOT 回收"
        );
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
    }

    // ---- v0.3.0 一次性迁移 / migration --------------------------------------
    /// 直接写一条 v0.2.x 式账本记录（scope，无 installPath/bundled）/ seed a v0.2.x-style ledger record。
    fn seed_ledger_record(home: &Path, pid: &str, scope: &str, env: &EnvMap) {
        let pid = pid.to_string();
        let mut extra = Map::new();
        extra.insert("scope".to_string(), Value::String(scope.to_string()));
        store::update_installed_plugins(
            move |file| {
                file.account.plugins.insert(
                    pid,
                    vec![InstalledPluginRecord {
                        install_path: None,
                        mcp_servers: Vec::new(),
                        extra,
                    }],
                );
            },
            Some(home),
            Some(env),
        )
        .unwrap();
    }

    #[test]
    fn write_enabled_plugin_returns_changed_only_on_real_content_change() {
        // #115 R1（方案 A）：`apply_enabled_plugin_write` 据**实际写盘**返回 changed——首写真变=true、
        // 幂等重写同值=false（不写盘）。这是 Computer「只在真变时 bump config revision + 通知 robot」的
        // 授权信号源，false-negative 安全（写了即真变）。
        let tmp = TempDir::new().unwrap();
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        ))
        .collect();

        assert!(
            write_enabled_plugin("a@mp", true, "user", None, Some(&env)).unwrap(),
            "首次写 true → 真变"
        );
        assert!(
            !write_enabled_plugin("a@mp", true, "user", None, Some(&env)).unwrap(),
            "幂等重写同值 true → 无变化（no-op）"
        );
        assert!(
            write_enabled_plugin("a@mp", false, "user", None, Some(&env)).unwrap(),
            "翻到 false → 真变"
        );
        assert!(
            !write_enabled_plugin("a@mp", false, "user", None, Some(&env)).unwrap(),
            "重复 disable（false→false）→ 无变化（no-op）"
        );
        assert!(
            write_enabled_plugin("a@mp", true, "user", None, Some(&env)).unwrap(),
            "再翻 true → 真变"
        );
    }

    #[test]
    fn project_enable_noop_preserves_read_roots_253() {
        // A+：project scope 写入保留 readRoots（不主动删除）；同值写 → 完全 no-op（不扰盘）。
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let path = workdir_project_settings_path(&wd);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "readRoots": ["/data"],
                "landingRoot": "/landing",
                "enabledMcpjsonServers": ["srv"],
                "permissions": "invalid-not-object",
                "keepUnknown": {"k": 1},
                "enabledPlugins": {"a@mp": true}
            }"#,
        )
        .unwrap();
        let before = fs::read(&path).unwrap();
        let before_mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let changed = write_enabled_plugin("a@mp", true, "project", wd.to_str(), None).unwrap();
        assert!(!changed, "同值写 → enabledPlugins 无变化");
        assert_eq!(fs::read(&path).unwrap(), before, "no-op 不得重写");
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            before_mtime
        );
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved["readRoots"],
            serde_json::json!(["/data"]),
            "A+：readRoots 必须保留"
        );
        // 其他字段（含被校验过滤的 project 字段）原值保留。
        assert_eq!(saved["landingRoot"], serde_json::json!("/landing"));
        assert_eq!(saved["enabledMcpjsonServers"], serde_json::json!(["srv"]));
        assert_eq!(
            saved["permissions"],
            serde_json::json!("invalid-not-object")
        );
        assert_eq!(saved["keepUnknown"], serde_json::json!({"k": 1}));
        assert_eq!(saved["enabledPlugins"]["a@mp"], serde_json::json!(true));
        // 幂等：再次 enable 无改动。
        assert!(!write_enabled_plugin("a@mp", true, "project", wd.to_str(), None).unwrap());
    }

    #[test]
    fn project_enable_real_write_preserves_other_filtered_fields() {
        // #245：真写盘（enabledPlugins 缺目标键）同样必须 raw 保真，不得删除其他被过滤字段。
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let path = workdir_project_settings_path(&wd);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "readRoots": ["/data"],
                "landingRoot": "/landing",
                "enabledMcpjsonServers": ["srv"],
                "permissions": "invalid-not-object",
                "enabledPlugins": {"other@mp": true}
            }"#,
        )
        .unwrap();
        let changed = write_enabled_plugin("new@mp", true, "project", wd.to_str(), None).unwrap();
        assert!(changed, "enabledPlugins 缺目标键 → 真写盘");
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved["readRoots"],
            serde_json::json!(["/data"]),
            "A+：readRoots 必须保留"
        );
        assert_eq!(saved["landingRoot"], serde_json::json!("/landing"));
        assert_eq!(saved["enabledMcpjsonServers"], serde_json::json!(["srv"]));
        assert_eq!(
            saved["permissions"],
            serde_json::json!("invalid-not-object")
        );
        assert_eq!(saved["enabledPlugins"]["other@mp"], serde_json::json!(true));
        assert_eq!(saved["enabledPlugins"]["new@mp"], serde_json::json!(true));
    }

    #[test]
    fn project_clear_enabled_plugin_real_write_preserves_filtered_fields() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let path = workdir_project_settings_path(&wd);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"readRoots":["/data"],"landingRoot":"/landing","enabledPlugins":{"a@mp":true}}"#,
        )
        .unwrap();
        clear_enabled_plugin("a@mp", "project", wd.to_str(), None).unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved["readRoots"],
            serde_json::json!(["/data"]),
            "A+：readRoots 必须保留"
        );
        assert_eq!(saved["landingRoot"], serde_json::json!("/landing"));
        assert!(saved["enabledPlugins"].get("a@mp").is_none(), "{saved}");
    }

    #[test]
    fn project_set_enabled_if_absent_real_write_preserves_filtered_fields() {
        let tmp = TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        let path = workdir_project_settings_path(&wd);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"readRoots":["/data"],"landingRoot":"/landing","enabledPlugins":{}}"#,
        )
        .unwrap();
        set_enabled_true_if_absent("a@mp", "project", wd.to_str(), None).unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved["readRoots"],
            serde_json::json!(["/data"]),
            "A+：readRoots 必须保留"
        );
        assert_eq!(saved["landingRoot"], serde_json::json!("/landing"));
        assert_eq!(saved["enabledPlugins"]["a@mp"], serde_json::json!(true));
    }

    // ---- #253：corrupt / 目标容器畸形 fail-closed；非法兄弟条目保留 -----------------
    fn xdg_only(tmp: &TempDir) -> EnvMap {
        std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("cfg").to_string_lossy().into_owned(),
        ))
        .collect()
    }

    fn settings_mtime(path: &Path) -> std::time::SystemTime {
        fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn enable_plugin_refuses_corrupt_settings_and_keeps_bytes_253() {
        let tmp = TempDir::new().unwrap();
        let env = xdg_only(&tmp);
        let path = user_settings_path(Some(&env));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{not json").unwrap();
        let before = fs::read(&path).unwrap();
        assert!(write_enabled_plugin("a@mp", true, "user", None, Some(&env)).is_err());
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "corrupt 文件必须逐字节不变"
        );
    }

    #[test]
    fn enable_plugin_refuses_non_object_enabled_plugins_253() {
        let tmp = TempDir::new().unwrap();
        let env = xdg_only(&tmp);
        let path = user_settings_path(Some(&env));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"enabledPlugins":"oops","keepUnknown":1}"#).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(write_enabled_plugin("a@mp", true, "user", None, Some(&env)).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn enable_plugin_preserves_invalid_sibling_entries_253() {
        let tmp = TempDir::new().unwrap();
        let env = xdg_only(&tmp);
        let path = user_settings_path(Some(&env));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"enabledPlugins":{"bad key":42,"other@mp":true},"keepUnknown":{"k":1}}"#,
        )
        .unwrap();
        assert!(write_enabled_plugin("a@mp", true, "user", None, Some(&env)).unwrap());
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["enabledPlugins"]["bad key"], serde_json::json!(42));
        assert_eq!(saved["enabledPlugins"]["other@mp"], serde_json::json!(true));
        assert_eq!(saved["enabledPlugins"]["a@mp"], serde_json::json!(true));
        assert_eq!(saved["keepUnknown"], serde_json::json!({"k": 1}));
    }

    #[test]
    fn clear_and_set_if_absent_refuse_non_object_enabled_plugins_253() {
        let tmp = TempDir::new().unwrap();
        let env = xdg_only(&tmp);
        let path = user_settings_path(Some(&env));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"enabledPlugins":[]}"#).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(clear_enabled_plugin("a@mp", "user", None, Some(&env)).is_err());
        assert!(set_enabled_true_if_absent("a@mp", "user", None, Some(&env)).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn clear_enabled_plugin_keeps_empty_object_and_preserves_siblings_253() {
        let tmp = TempDir::new().unwrap();
        let env = xdg_only(&tmp);
        let path = user_settings_path(Some(&env));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"enabledPlugins":{"a@mp":true,"b@mp":false},"keep":1}"#,
        )
        .unwrap();
        clear_enabled_plugin("a@mp", "user", None, Some(&env)).unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved["enabledPlugins"].get("a@mp").is_none());
        assert_eq!(saved["enabledPlugins"]["b@mp"], serde_json::json!(false));
        clear_enabled_plugin("b@mp", "user", None, Some(&env)).unwrap();
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["enabledPlugins"], serde_json::json!({}));
        assert_eq!(saved["keep"], serde_json::json!(1));
    }

    #[test]
    fn enable_plugin_noop_does_not_touch_mtime_253() {
        let tmp = TempDir::new().unwrap();
        let env = xdg_only(&tmp);
        let path = user_settings_path(Some(&env));
        assert!(write_enabled_plugin("a@mp", true, "user", None, Some(&env)).unwrap());
        let before_mtime = settings_mtime(&path);
        let before_bytes = fs::read(&path).unwrap();
        assert!(!write_enabled_plugin("a@mp", true, "user", None, Some(&env)).unwrap());
        assert_eq!(settings_mtime(&path), before_mtime);
        assert_eq!(fs::read(&path).unwrap(), before_bytes);
    }

    #[tokio::test]
    async fn migrate_ledger_to_intent_backfills_enables_once_and_preserves_user_disable() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        ))
        .collect();

        // v0.2.x 态：两条账本记录、无意图文件、无 enabledPlugins；用户已显式 disable lint@acme。
        seed_ledger_record(&home, "audit@acme", "user", &env);
        seed_ledger_record(&home, "lint@acme", "user", &env);
        write_enabled_plugin("lint@acme", false, "user", None, Some(&env)).unwrap();
        assert!(!store::installed_plugins_intent_path(Some(&home), Some(&env)).exists());

        // 迁移。
        assert!(migrate_ledger_to_intent_once(&home, Some(&env)).unwrap());
        // 意图回填两者。
        let intent = store::load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins;
        assert!(intent.contains("audit@acme") && intent.contains("lint@acme"));
        // enabledPlugins：audit absent → 迁为 true；lint 保用户 false（不覆盖）。
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
        assert_eq!(
            enabled_flag(&env, "lint@acme"),
            Some(false),
            "迁移不覆盖用户显式 disable"
        );

        // 幂等：意图文件已存在 → 二次迁移 no-op。
        assert!(!migrate_ledger_to_intent_once(&home, Some(&env)).unwrap());
    }

    #[tokio::test]
    async fn migrate_empty_ledger_marks_done_without_rerun() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = EnvMap::new();
        // 无账本 → 迁移落空意图文件、返回 false（无存量），但标记完成（下次跳过）。
        assert!(!migrate_ledger_to_intent_once(&home, Some(&env)).unwrap());
        assert!(store::installed_plugins_intent_path(Some(&home), Some(&env)).exists());
        assert!(!migrate_ledger_to_intent_once(&home, Some(&env)).unwrap());
    }

    // 🟡2 回归：config-first 下 install 写 intent 后写账本失败留悬挂 intent 条目 → uninstall 须收敛（否则永久残留）。
    #[tokio::test]
    async fn uninstall_converges_dangling_intent_without_ledger_record() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = EnvMap::new();
        // 模拟悬挂态：intent 有 pid、账本无记录。
        store::update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("audit@acme".to_string());
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        let mut reg = SkillRegistry::new();
        let removed = uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(removed, "悬挂 intent 应被收敛（返回 true）");
        assert!(
            !store::load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme")
        );

        // 再次卸载 → 真 no-op。
        assert!(!uninstall_plugin(
            "audit@acme",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap());
    }

    // ---- #275：跨 marketplace 同名 plugin 唯一性 --------------------------

    /// 构造含指定 plugin 的 marketplace 源仓库（plugin 名可变，供跨 marketplace 同名用）。
    fn build_plugin_repo(repo: &Path, plugin: &str, description: &str) -> Value {
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        // 清单顶层 name 取仓库目录名（调用方按 `<repo-stem>` 注册 marketplace）。
        let marketplace = repo
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("test-marketplace");
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            format!(
                r#"{{"name": "{marketplace}", "plugins": [{{"name": "{plugin}", "source": "./plugins/{plugin}"}}]}}"#
            ),
        )
        .unwrap();
        let skill = repo.join(format!("plugins/{plugin}/skills/code-review"));
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: code-review\ndescription: {description}\n---\nbody"),
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())})
    }

    /// 一个 marketplace 含多个 plugin（R1：同源其它已装 plugin 不得当保护伞）。
    fn build_multi_plugin_repo(repo: &Path, plugins: &[(&str, &str)]) -> Value {
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        // 清单顶层 name 取仓库目录名（调用方按 `<repo-stem>` 注册 marketplace）。
        let marketplace = repo
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("test-marketplace");
        let entries: Vec<String> = plugins
            .iter()
            .map(|(plugin, _)| format!(r#"{{"name": "{plugin}", "source": "./plugins/{plugin}"}}"#))
            .collect();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            format!(
                r#"{{"name": "{marketplace}", "plugins": [{}]}}"#,
                entries.join(",")
            ),
        )
        .unwrap();
        for (plugin, description) in plugins {
            let skill = repo.join(format!("plugins/{plugin}/skills/code-review"));
            fs::create_dir_all(&skill).unwrap();
            fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: code-review\ndescription: {description}\n---\nbody"),
            )
            .unwrap();
        }
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())})
    }

    /// 预 clone marketplace catalog + 写 known_marketplaces.json（install/enable 前置）。
    async fn seed_marketplace(home: &Path, env: &EnvMap, name: &str, source: &Value) {
        let mut throwaway = SkillRegistry::new();
        stage_marketplace_skills(
            name,
            source,
            &mut throwaway,
            home,
            MarketplaceStageOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        let src = source.clone();
        let mp = name.to_string();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    mp,
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: src,
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(env),
        )
        .unwrap();
    }

    /// 两个 marketplace（mp-a / mp-b，各含同名 plugin `alpha`）→ (home, env, src_a, src_b)。
    async fn setup_cross_marketplace(tmp: &TempDir) -> (PathBuf, EnvMap, Value, Value) {
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg_home = tmp.path().join("cfg");
        fs::create_dir_all(&cfg_home).unwrap();
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg_home.to_string_lossy().into_owned(),
        );
        let src_a = build_plugin_repo(&tmp.path().join("mp-a"), "alpha", "from mp-a");
        let src_b = build_plugin_repo(&tmp.path().join("mp-b"), "alpha", "from mp-b");
        seed_marketplace(&home, &env, "mp-a", &src_a).await;
        seed_marketplace(&home, &env, "mp-b", &src_b).await;
        (home, env, src_a, src_b)
    }

    fn seed_intent(home: &Path, env: &EnvMap, pids: &[&str]) {
        let pids: Vec<String> = pids.iter().map(|s| s.to_string()).collect();
        crate::settings::store::update_installed_plugins_intent(
            move |file| {
                for pid in pids {
                    file.account.installed_plugins.insert(pid);
                }
            },
            Some(home),
            Some(env),
        )
        .unwrap();
    }

    fn seed_ledger_record_with_path(home: &Path, env: &EnvMap, pid: &str, install_path: &Path) {
        let pid = pid.to_string();
        let install_path = install_path.to_string_lossy().into_owned();
        crate::settings::store::update_installed_plugins(
            move |file| {
                file.account.plugins.insert(
                    pid,
                    vec![InstalledPluginRecord {
                        install_path: Some(install_path),
                        mcp_servers: Vec::new(),
                        extra: Map::new(),
                    }],
                );
            },
            Some(home),
            Some(env),
        )
        .unwrap();
    }

    fn plugin_root(home: &Path, marketplace: &str, plugin: &str) -> PathBuf {
        marketplace_skill_dir(home, marketplace, &[])
            .join("plugins")
            .join(plugin)
    }

    fn plugin_name_conflict(err: &PluginInstallError) -> &PluginNameConflictError {
        match err {
            PluginInstallError::NameConflict(e) => e,
            other => panic!("expected NameConflict, got {other:?}"),
        }
    }

    /// 序 1（conformance-tests.md:365 原复现序）：已装 `alpha@mp-a` 后 install `alpha@mp-b` →
    /// 安装层拒绝，零变更（不 clone mp-b、不写 intent/ledger/settings、registry 不动）。
    #[tokio::test]
    async fn install_rejects_duplicate_bare_plugin_before_materialize_zero_change() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "alpha@mp-a",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        enable_plugin(
            "alpha@mp-a",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        // 删掉 mp-b 预 clone：若前置门在 materialize 之后，install 会尝试重新 clone 并留下目录。
        let mp_b_dir = marketplace_skill_dir(&home, "mp-b", &[]);
        fs::remove_dir_all(&mp_b_dir).unwrap();

        let intent_path =
            crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env));
        let ledger_path = installed_plugins_path(Some(&home), Some(&env));
        let settings_path = user_settings_path(Some(&env));
        let intent_before = fs::read(&intent_path).unwrap();
        let ledger_before = fs::read(&ledger_path).unwrap();
        let settings_before = fs::read(&settings_path).unwrap();
        let refs_before = reg.all_refs();

        let err = install_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        let conflict = plugin_name_conflict(&err);
        assert_eq!(conflict.plugin, "alpha");
        assert!(matches!(
            &conflict.kind,
            PluginNameConflictKind::Installed { installed_pid } if installed_pid == "alpha@mp-a"
        ));

        // 零变更：不 clone、不写三处持久化、registry 不动。
        assert!(!mp_b_dir.exists(), "前置门必须在 materialize/clone 之前");
        assert_eq!(fs::read(&intent_path).unwrap(), intent_before);
        assert_eq!(fs::read(&ledger_path).unwrap(), ledger_before);
        assert_eq!(fs::read(&settings_path).unwrap(), settings_before);
        assert_eq!(reg.all_refs(), refs_before);
        assert_eq!(
            reg.resolve("alpha:code-review").unwrap().source,
            "marketplace:mp-a"
        );
    }

    /// 同 pid 重装不属于跨 marketplace 冲突，仍幂等允许。
    #[tokio::test]
    async fn reinstall_same_pid_is_not_rejected() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "alpha@mp-a",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        install_plugin(
            "alpha@mp-a",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("同 pid 重装不得按跨 marketplace 冲突拒绝");
        let intent = crate::settings::store::load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins;
        assert_eq!(intent.iter().filter(|p| *p == "alpha@mp-a").count(), 1);
        assert_eq!(ledger_records(&home, &env, "alpha@mp-a").len(), 1);
    }

    /// 序 4（存量双装）：intent 中两个同名 pid 并存 → enable 任一都 fail-closed，指引先 uninstall。
    #[tokio::test]
    async fn enable_rejects_legacy_duplicate_bare_plugin() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        seed_intent(&home, &env, &["alpha@mp-a", "alpha@mp-b"]);
        seed_ledger_record_with_path(
            &home,
            &env,
            "alpha@mp-a",
            &plugin_root(&home, "mp-a", "alpha"),
        );
        seed_ledger_record_with_path(
            &home,
            &env,
            "alpha@mp-b",
            &plugin_root(&home, "mp-b", "alpha"),
        );

        let mut reg = SkillRegistry::new();
        let err = enable_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        let conflict = plugin_name_conflict(&err);
        assert!(matches!(
            &conflict.kind,
            PluginNameConflictKind::Installed { installed_pid } if installed_pid == "alpha@mp-a"
        ));
        // 写 enabledPlugins 之前失败：零变更。
        assert_eq!(enabled_flag(&env, "alpha@mp-b"), None);
        assert_eq!(enabled_flag(&env, "alpha@mp-a"), None);
    }

    fn user_skill(name: &str) -> smcp::A2CSkillRef {
        smcp::A2CSkillRef {
            name: name.to_string(),
            source: "user".to_string(),
            uri: None,
            path: format!("/abs/skills/{name}"),
            description: "d".to_string(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: None,
            skill_metadata: None,
        }
    }

    /// add-only 的 marketplace 源不应挡住已安装来源（installed intent 优先）：install mp-b 时清掉
    /// 未安装 mp-a 的占名，mp-b 成为 owner。
    #[tokio::test]
    async fn install_overrides_add_only_marketplace_owner() {
        let tmp = TempDir::new().unwrap();
        let (home, env, src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        let mut reg = SkillRegistry::new();
        stage_marketplace_skills(
            "mp-a",
            &src_a,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert_eq!(
            reg.resolve("alpha:code-review").unwrap().source,
            "marketplace:mp-a"
        );

        install_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("已安装来源应胜过仅 add 的 marketplace 占名");
        let (kept, orphaned) = reg
            .all_refs()
            .into_iter()
            .find(|(r, _)| r.name == "alpha:code-review")
            .unwrap();
        assert_eq!(kept.source, "marketplace:mp-b");
        assert!(orphaned);
        let intent = crate::settings::store::load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins;
        assert!(intent.contains("alpha@mp-b"));
    }

    /// 非 marketplace 源（user）占名仍 fail-closed：清掉 add-only 源不等于放弃全局唯一性。
    #[tokio::test]
    async fn install_fails_closed_on_non_marketplace_skill_conflict() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        let mut reg = SkillRegistry::new();
        assert!(reg.register(user_skill("alpha:code-review")));

        let err = install_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        let conflict = plugin_name_conflict(&err);
        assert!(matches!(
            &conflict.kind,
            PluginNameConflictKind::SkillSource { .. }
        ));
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists(),
            "fail-closed 不写安装意图"
        );
        assert_eq!(reg.resolve("alpha:code-review").unwrap().source, "user");
    }

    /// add-only 的 marketplace 源不应挡住已安装来源：enable mp-b 时清掉未安装 mp-a 的占名。
    #[tokio::test]
    async fn enable_overrides_add_only_marketplace_owner() {
        let tmp = TempDir::new().unwrap();
        let (home, env, src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        seed_intent(&home, &env, &["alpha@mp-b"]);
        seed_ledger_record_with_path(
            &home,
            &env,
            "alpha@mp-b",
            &plugin_root(&home, "mp-b", "alpha"),
        );
        let mut reg = SkillRegistry::new();
        stage_marketplace_skills(
            "mp-a",
            &src_a,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;

        enable_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("已安装来源应胜过仅 add 的 marketplace 占名");
        assert_eq!(enabled_flag(&env, "alpha@mp-b"), Some(true));
        assert_eq!(
            reg.resolve("alpha:code-review").unwrap().source,
            "marketplace:mp-b"
        );
    }

    async fn setup_mixed_marketplaces(tmp: &TempDir) -> (PathBuf, EnvMap, Value) {
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg.to_string_lossy().into_owned(),
        );
        let src_a = build_multi_plugin_repo(
            &tmp.path().join("mp-a"),
            &[("alpha", "from mp-a"), ("beta", "beta mp-a")],
        );
        let src_b = build_plugin_repo(&tmp.path().join("mp-b"), "alpha", "from mp-b");
        seed_marketplace(&home, &env, "mp-a", &src_a).await;
        seed_marketplace(&home, &env, "mp-b", &src_b).await;
        (home, env, src_a)
    }

    /// R1（install）：mp-a 装了 **beta** 但 alpha 未装 → mp-a 的 alpha 不得挡住 mp-b 的 alpha。
    #[tokio::test]
    async fn install_alpha_ignores_same_marketplace_installed_beta() {
        let tmp = TempDir::new().unwrap();
        let (home, env, src_a) = setup_mixed_marketplaces(&tmp).await;
        let mut reg = SkillRegistry::new();
        stage_marketplace_skills(
            "mp-a",
            &src_a,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        install_plugin(
            "beta@mp-a",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();

        install_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("R1：同源其它已装 plugin 不得挡住 alpha@mp-b");
        let (kept, _) = reg
            .all_refs()
            .into_iter()
            .find(|(r, _)| r.name == "alpha:code-review")
            .unwrap();
        assert_eq!(kept.source, "marketplace:mp-b");
        let intent = crate::settings::store::load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins;
        assert!(intent.contains("beta@mp-a") && intent.contains("alpha@mp-b"));
    }

    /// R1（enable）：mp-a 装了 **beta** 但 alpha 未装 → enable mp-b 的 alpha 不得被 mp-a 占名挡住。
    #[tokio::test]
    async fn enable_alpha_ignores_same_marketplace_installed_beta() {
        let tmp = TempDir::new().unwrap();
        let (home, env, src_a) = setup_mixed_marketplaces(&tmp).await;
        seed_intent(&home, &env, &["beta@mp-a", "alpha@mp-b"]);
        seed_ledger_record_with_path(
            &home,
            &env,
            "alpha@mp-b",
            &plugin_root(&home, "mp-b", "alpha"),
        );
        let mut reg = SkillRegistry::new();
        stage_marketplace_skills(
            "mp-a",
            &src_a,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;

        enable_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("R1：同源其它已装 plugin 不得挡住 enable alpha@mp-b");
        assert_eq!(enabled_flag(&env, "alpha@mp-b"), Some(true));
        assert_eq!(
            reg.resolve("alpha:code-review").unwrap().source,
            "marketplace:mp-b"
        );
    }

    /// 非 marketplace 源（user）占名仍 fail-closed：enable 恢复 enabledPlugins 原值（absent → 删键）+
    /// registry 快照。
    #[tokio::test]
    async fn enable_rolls_back_enabled_flag_on_non_marketplace_skill_conflict() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        seed_intent(&home, &env, &["alpha@mp-b"]);
        seed_ledger_record_with_path(
            &home,
            &env,
            "alpha@mp-b",
            &plugin_root(&home, "mp-b", "alpha"),
        );
        let mut reg = SkillRegistry::new();
        assert!(reg.register(user_skill("alpha:code-review")));

        let err = enable_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        let conflict = plugin_name_conflict(&err);
        assert!(matches!(
            &conflict.kind,
            PluginNameConflictKind::SkillSource { .. }
        ));
        assert_eq!(
            enabled_flag(&env, "alpha@mp-b"),
            None,
            "原 absent 精确还原为 absent（#274 🟡2）"
        );
        assert_eq!(reg.resolve("alpha:code-review").unwrap().source, "user");
    }

    /// uninstall 须注销 orphan（installed_disabled）条目，让「按指引卸载后可换源」在本进程闭环。
    #[tokio::test]
    async fn uninstall_removes_orphan_skill_entries() {
        let tmp = TempDir::new().unwrap();
        let (home, env, _src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        let mut reg = SkillRegistry::new();
        install_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(reg.is_orphan("alpha:code-review"));

        uninstall_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap();
        assert!(reg.source_conflicts().is_empty());
        assert!(
            !reg.contains("alpha:code-review"),
            "uninstall 应注销 active + orphan 条目"
        );
    }

    /// 复审 🔴 回归：dangling-intent 早退路径也必须清 registry（含 orphan），否则「按 uninstall
    /// 指引换源」在本进程内仍被跨源守卫挡住。
    #[tokio::test]
    async fn uninstall_dangling_intent_clears_orphan_skills_and_allows_source_switch() {
        let tmp = TempDir::new().unwrap();
        let (home, env, src_a, _src_b) = setup_cross_marketplace(&tmp).await;
        let mut reg = SkillRegistry::new();
        // 模拟 install alpha@mp-a 写 intent 成功、写 ledger 失败：skills 已 stage 并 mark_orphan。
        stage_marketplace_skills(
            "mp-a",
            &src_a,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(reg.mark_orphan("alpha:code-review"));
        seed_intent(&home, &env, &["alpha@mp-a"]);

        assert!(uninstall_plugin(
            "alpha@mp-a",
            &mut reg,
            &home,
            UninstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            &HashSet::new(),
            None,
        )
        .await
        .unwrap());
        assert!(
            !reg.contains("alpha:code-review"),
            "dangling uninstall 必须注销 active + orphan 条目"
        );

        // 同进程换源：install alpha@mp-b 成功（不再被 mp-a orphan 占名）。
        install_plugin(
            "alpha@mp-b",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("uninstall 后换源 install 不得再被占名阻塞");
        let (kept, orphaned) = reg
            .all_refs()
            .into_iter()
            .find(|(r, _)| r.name == "alpha:code-review")
            .unwrap();
        assert_eq!(kept.source, "marketplace:mp-b");
        assert!(orphaned, "install 后仍为 installed_disabled（orphan）");
    }

    // ── #267 marketplace 改名守卫（install refresh）/ rename guard on install refresh ──

    /// 把 setup 的 baseline None 升级为 #272 注册形态（新 add 恒写 baseline = 注册名）。
    fn pin_baseline(home: &Path, env: &EnvMap, name: &str) {
        let name = name.to_string();
        update_known_marketplaces(
            move |file| {
                file.account
                    .marketplaces
                    .get_mut(&name)
                    .unwrap()
                    .manifest_name_baseline = Some(name.clone());
            },
            Some(home),
            Some(env),
        )
        .unwrap();
    }

    /// #267 item 1：`install_plugin{refresh:true}` 拉到来料改名清单 → 在**任何**物化之前拒绝；
    /// 旧 catalog / 旧能力 / 意图均不变。
    #[tokio::test]
    async fn install_refresh_rejects_renamed_manifest_before_materialize_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        pin_baseline(&home, &env, "acme");
        let clone = home.join("marketplace").join("acme");
        let head = git_head(&clone);

        // 上游改名（内容与 plugin 条目不变）。
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        let text = fs::read_to_string(&manifest)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        fs::write(&manifest, text).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "rename"], &repo);

        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("manifest name changed"), "{msg}");
        assert!(reg.is_empty(), "拒绝必须发生在 skill 注册之前");
        assert_eq!(git_head(&clone), head, "拒绝不得提交新内容");
        assert!(
            load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .is_empty(),
            "拒绝不得写安装意图"
        );
        assert!(
            load_installed_plugins(Some(&home), Some(&env))
                .account
                .plugins
                .is_empty(),
            "拒绝不得写账本"
        );
    }

    /// #267 item 1 正向：同源上游更新 → `install_plugin{refresh:true}` 正常收敛。
    #[tokio::test]
    async fn install_refresh_same_source_updates_content_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        pin_baseline(&home, &env, "acme");

        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        // install 后 skill 为 installed_disabled（orphan，不投影）→ 经 all_refs 读取描述。
        let desc = |reg: &SkillRegistry| {
            reg.all_refs()
                .into_iter()
                .find(|(r, _)| r.name == "audit:code-review")
                .map(|(r, orphaned)| {
                    assert!(orphaned, "install 后应为 installed_disabled");
                    r.description
                })
                .expect("install 必须注册 audit:code-review")
        };
        assert_eq!(desc(&reg), "review code");

        // 上游同源更新内容。
        let skill = repo.join("plugins/audit/skills/code-review/SKILL.md");
        fs::write(
            &skill,
            "---\nname: code-review\ndescription: review code v2\n---\nbody",
        )
        .unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "update"], &repo);

        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(desc(&reg), "review code v2");
    }

    /// 改 marketplace.json 的清单名并提交（install 改名路径用）。
    fn rename_manifest(repo: &Path, new_name: &str) {
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        // JSON 级改 name（字符串替换无法处理连续改名：`"acme-v2"` 不含完整 token `"acme"`）。
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
        value["name"] = serde_json::json!(new_name);
        fs::write(&manifest, serde_json::to_string(&value).unwrap()).unwrap();
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "rename"], repo);
    }

    /// #267 审查 🔴：legacy（baseline None）install refresh 拉到改名清单 → 接受（legacy  grandfather）
    /// 但**必须钉住新基线**并给 advisory；此后再次改名即被拒绝（守卫收敛）。
    #[tokio::test]
    async fn install_refresh_legacy_pins_baseline_then_rejects_next_rename_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        // setup 默认 baseline None（= pre-#272 legacy 注册），不 pin。

        let mut reg = SkillRegistry::new();
        rename_manifest(&repo, "acme-v2");
        let (logs, subscriber) = capture_subscriber();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .with_subscriber(subscriber)
        .await
        .expect("legacy 首次观测改名应接受（保留旧注册名）");
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("install: legacy manifest-name advisory")
                && logs_text.contains("mismatch, applied_baseline=Some(\"acme-v2\")"),
            "install refresh legacy advisory 须经 helper 含 applied_baseline: {logs_text}"
        );

        let entry = crate::settings::store::load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .expect("注册保留");
        assert_eq!(
            entry.manifest_name_baseline.as_deref(),
            Some("acme-v2"),
            "legacy 首次 refresh 必须钉住来料清单名（否则改名守卫永不收敛）"
        );

        // 基线已钉住 → 下一次改名被拒绝，catalog 不再推进。
        let clone = home.join("marketplace").join("acme");
        let head = git_head(&clone);
        rename_manifest(&repo, "acme-v3");
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("manifest name changed"), "{err}");
        assert_eq!(git_head(&clone), head, "拒绝不得再推进 catalog");
    }

    /// #267 审查 🟡7(a)：install refresh 的 ⓪' 网络失败 → 保留旧 catalog 继续（降级），install 成功。
    #[tokio::test]
    async fn install_refresh_network_failure_degrades_to_existing_catalog_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        pin_baseline(&home, &env, "acme");

        // 上游不可达：fetch / staged clone 均失败 → 走降级分支。
        fs::remove_dir_all(&repo).unwrap();

        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("网络失败必须降级为使用旧 catalog，而不是拒绝安装");
        assert_eq!(
            reg.all_refs()
                .into_iter()
                .find(|(r, _)| r.name == "audit:code-review")
                .map(|(r, _)| r.description)
                .as_deref(),
            Some("review code"),
            "旧 catalog 内容应继续可用"
        );
    }

    /// #326 十轮 🟡9：install refresh 遇旧 clone untracked 碰撞导致 refresh 未提交（preserve-only 失败）
    /// 必须按可恢复 I/O 降级继续使用旧 catalog，而不是当作目录守卫硬失败；用户文件与旧 HEAD 保留。
    #[tokio::test]
    async fn install_refresh_untracked_collision_degrades_to_existing_catalog_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: old catalog\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        pin_baseline(&home, &env, "acme");
        let clone = home.join("marketplace/acme");
        let old_head = git_head(&clone);
        fs::write(clone.join("collide.txt"), "user-local").unwrap();
        // 上游新增同名路径 → 旧 clone ff/staged swap 均因 untracked 碰撞失败（旧树完整保留）。
        fs::write(repo.join("collide.txt"), "upstream").unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "add-collide"], &repo);

        let mut reg = SkillRegistry::new();
        install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("untracked collision preservation failure must degrade to existing catalog");
        assert_eq!(
            fs::read_to_string(clone.join("collide.txt")).unwrap(),
            "user-local",
            "用户 untracked 文件必须保留"
        );
        assert_eq!(
            git_head(&clone),
            old_head,
            "refresh 失败降级不得推进/替换旧 clone"
        );
        assert_eq!(
            reg.all_refs()
                .into_iter()
                .find(|(r, _)| r.name == "audit:code-review")
                .map(|(r, _)| r.description)
                .as_deref(),
            Some("old catalog"),
            "旧 catalog 内容应继续可用"
        );
        assert!(load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins
            .contains("audit@acme"));
        assert!(load_installed_plugins(Some(&home), Some(&env))
            .account
            .plugins
            .contains_key("audit@acme"));
    }

    /// #326 十轮 🟡7：既有目录是**异源** git 仓但携带合法同名清单/plugin 内容——install(no refresh)
    /// 的 ensure/offline reuse 必须因 origin 不匹配 fail-closed，不得复用/物化并写 intent/ledger。
    #[tokio::test]
    async fn install_offline_reuse_rejects_hetero_origin_same_manifest_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        let existing = home.join("marketplace/acme");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let env = xdg_only(&tmp);
        git(
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                existing.to_str().unwrap(),
            ],
            tmp.path(),
        );
        git(
            &[
                "remote",
                "set-url",
                "origin",
                "https://example.com/other.git",
            ],
            &existing,
        );
        fs::write(existing.join("USER-KEEP.txt"), b"important user content").unwrap();
        assert!(
            existing.join(".tfrobot-plugin/marketplace.json").is_file()
                && existing
                    .join("plugins/audit/skills/code-review/SKILL.md")
                    .is_file(),
            "fixture must carry valid same-name manifest and plugin content"
        );
        seed_known_entry(&home, &env, "acme", source, Some("acme"));

        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: false,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("hetero-origin same-name catalog must be rejected");
        assert!(
            matches!(
                err,
                PluginInstallError::Staging(_) | PluginInstallError::Precondition(_)
            ),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("managed git clone")
                || msg.contains("catalog ensure failed")
                || msg.contains("offline catalog validation failed"),
            "error should identify rejected catalog identity: {msg}"
        );
        assert_eq!(
            fs::read(existing.join("USER-KEEP.txt")).unwrap(),
            b"important user content"
        );
        assert!(existing
            .join("plugins/audit/skills/code-review/SKILL.md")
            .is_file());
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists()
        );
        assert!(reg.is_empty());
    }

    /// #267 审查 🟡7(d)：install refresh 的改名拒绝发生在 `materialize_plugin` 之前——外部 Git plugin
    /// clone 不得被提前推进。
    #[tokio::test]
    async fn install_refresh_rename_rejection_does_not_touch_external_plugin_clone_267() {
        let tmp = TempDir::new().unwrap();
        // 外部 plugin 源（独立 git 仓库）。
        let ext_repo = tmp.path().join("ext-plugin");
        let skill = ext_repo.join("skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: ext code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &ext_repo);
        git(&["add", "-A"], &ext_repo);
        git(&["commit", "-qm", "init"], &ext_repo);
        let ext_url = format!("file://{}", ext_repo.display());

        // marketplace 清单指向外部 git plugin。
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            format!(
                r#"{{"name": "acme", "plugins": [{{"name": "audit", "source": {{"source": "url", "url": "{ext_url}"}}}}]}}"#
            ),
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        pin_baseline(&home, &env, "acme");

        let ext_clone = home.join("marketplace/.plugins/acme/audit");
        let ext_head = git_head(&ext_clone);
        let catalog_head = git_head(&home.join("marketplace/acme"));

        rename_manifest(&repo, "acme-v2");
        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("manifest name changed"), "{err}");
        assert_eq!(
            git_head(&ext_clone),
            ext_head,
            "改名拒绝必须发生在外部 plugin clone 之前"
        );
        assert_eq!(
            git_head(&home.join("marketplace/acme")),
            catalog_head,
            "改名拒绝不得推进 catalog"
        );
    }

    /// #325 五次复审 🔴4：catalog 叶子 symlink 与整个 marketplace 目录 symlink 逃逸 → install_plugin
    /// 入口 fail-closed（Precondition），零账本/意图/SKILL/.plugins 写入，盘外 catalog 不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn install_plugin_rejects_symlinked_catalog_and_marketplace_home_fail_closed_325() {
        use std::os::unix::fs::symlink;
        for whole_marketplace_home in [false, true] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            let source = build_source_repo_with_servers(&repo, &[]);
            let url = source["url"].as_str().unwrap().to_string();
            let home = tmp.path().join("home");
            fs::create_dir_all(home.join("marketplace")).unwrap();
            let cfg_home = tmp.path().join("cfg");
            fs::create_dir_all(&cfg_home).unwrap();
            let env: EnvMap = std::iter::once((
                "XDG_CONFIG_HOME".to_string(),
                cfg_home.to_string_lossy().into_owned(),
            ))
            .collect();
            let outside_root = tmp.path().join("outside");
            let outside_clone = if whole_marketplace_home {
                outside_root.join("marketplace/acme")
            } else {
                outside_root.join("acme")
            };
            fs::create_dir_all(outside_clone.parent().unwrap()).unwrap();
            git(
                &["clone", "-q", &url, outside_clone.to_str().unwrap()],
                tmp.path(),
            );
            let manifest_before =
                fs::read_to_string(outside_clone.join(".tfrobot-plugin/marketplace.json")).unwrap();
            if whole_marketplace_home {
                fs::remove_dir_all(home.join("marketplace")).unwrap();
                symlink(outside_root.join("marketplace"), home.join("marketplace")).unwrap();
            } else {
                symlink(&outside_clone, home.join("marketplace/acme")).unwrap();
            }
            let source_for_ledger = source.clone();
            update_known_marketplaces(
                move |file| {
                    file.account.marketplaces.insert(
                        "acme".to_string(),
                        crate::settings::reconciler::KnownMarketplaceEntry {
                            manifest_name_baseline: None,
                            source: source_for_ledger.clone(),
                            extra: Map::new(),
                        },
                    );
                },
                Some(&home),
                Some(&env),
            )
            .unwrap();
            let mut reg = SkillRegistry::new();
            let err = install_plugin(
                "audit@acme",
                &mut reg,
                &home,
                InstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect_err("catalog 路径 symlink 逃逸必须 fail-closed");
            let case = if whole_marketplace_home {
                "marketplace-home"
            } else {
                "catalog-leaf"
            };
            assert!(
                matches!(
                    &err,
                    PluginInstallError::Precondition(msg)
                        if msg.contains("escapes SKILL Home or is symlink")
                ),
                "{case}: {err:?}"
            );
            assert!(reg.is_empty(), "{case}: 不得注册 SKILL");
            assert!(
                ledger_records(&home, &env, "audit@acme").is_empty(),
                "{case}: 不得写账本"
            );
            assert!(
                !load_installed_plugins_intent(Some(&home), Some(&env))
                    .account
                    .installed_plugins
                    .contains("audit@acme"),
                "{case}: 不得写 install intent"
            );
            assert_eq!(
                fs::read_to_string(outside_clone.join(".tfrobot-plugin/marketplace.json")).unwrap(),
                manifest_before,
                "{case}: 盘外 catalog 不得改动"
            );
            if whole_marketplace_home {
                assert!(!outside_root.join("marketplace/.plugins").exists());
            } else {
                assert!(!home.join("marketplace/.plugins").exists());
            }
        }
    }

    /// #325 五次复审 🔴1：uninstall 细化入口在 hook 失败 / 账本写失败 / intent 写失败时均报告
    /// `mutated=true`（失败前已发生副作用），且状态与失败阶段一致。
    #[tokio::test]
    async fn uninstall_detailed_hook_and_write_failures_report_mutated_325() {
        let make_env = |tmp: &TempDir| -> EnvMap {
            let cfg = tmp.path().join("cfg");
            fs::create_dir_all(&cfg).unwrap();
            std::iter::once((
                "XDG_CONFIG_HOME".to_string(),
                cfg.to_string_lossy().into_owned(),
            ))
            .collect()
        };
        let seed = |home: &Path, env: &EnvMap, install_path: Option<&Path>, bundled: &[&str]| {
            let install_path = install_path.map(|p| p.to_string_lossy().into_owned());
            let mcp_servers: Vec<BundleId> = bundled
                .iter()
                .map(|s| BundleId::try_from((*s).to_string()).unwrap())
                .collect();
            update_installed_plugins(
                move |file| {
                    file.account.plugins.insert(
                        "audit@acme".to_string(),
                        vec![InstalledPluginRecord {
                            install_path: install_path.clone(),
                            mcp_servers: mcp_servers.clone(),
                            extra: Map::new(),
                        }],
                    );
                },
                Some(home),
                Some(env),
            )
            .unwrap();
            update_installed_plugins_intent(
                |file| {
                    file.account
                        .installed_plugins
                        .insert("audit@acme".to_string());
                },
                Some(home),
                Some(env),
            )
            .unwrap();
        };
        let register_skill = |reg: &mut SkillRegistry, home: &Path| {
            reg.register(smcp::A2CSkillRef {
                name: "audit:code-review".to_string(),
                source: "marketplace:acme".to_string(),
                uri: None,
                path: home.to_string_lossy().into_owned(),
                description: "d".to_string(),
                license: None,
                compatibility: None,
                allowed_tools: None,
                tags: None,
                version: None,
                skill_metadata: None,
            });
        };

        // A. McpHookError：独占 clone 已删 + hook 停摘失败 → mutated=true；账本/intent/skills 保留。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let env = make_env(&tmp);
            let ext = home.join("marketplace/.plugins/acme/audit");
            fs::create_dir_all(&ext).unwrap();
            fs::write(ext.join("keep"), b"x").unwrap();
            seed(&home, &env, Some(&ext), &["audit-mcp"]);
            let mut reg = SkillRegistry::new();
            register_skill(&mut reg, &home);
            let hooks = RecordingHooks::new().failing_remove("audit-mcp");
            let failure = uninstall_plugin_detailed(
                "audit@acme",
                &mut reg,
                &home,
                UninstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                &HashSet::new(),
                Some(&hooks),
            )
            .await
            .expect_err("hook 失败必须 Err");
            assert!(
                matches!(failure.error, PluginInstallError::Hook(_)),
                "{:?}",
                failure.error
            );
            assert!(failure.mutated, "clone 删除/停摘尝试后失败必须标记 mutated");
            assert!(!ext.exists(), "部分变更真实发生（clone 已删）");
            assert_eq!(
                *hooks.removed.lock().unwrap(),
                vec!["audit-mcp".to_string()],
                "停摘已尝试"
            );
            assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 1);
            assert!(load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme"));
            assert!(
                reg.contains("audit:code-review"),
                "账本/意图失败前不注销 SKILL"
            );
        }

        // B. 账本写失败：clone 已删、账本锁不可用 → Err(Store) + mutated=true；账本/intent/skills 保留。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let env = make_env(&tmp);
            let ext = home.join("marketplace/.plugins/acme/audit");
            fs::create_dir_all(&ext).unwrap();
            fs::write(ext.join("keep"), b"x").unwrap();
            seed(&home, &env, Some(&ext), &[]);
            let mut reg = SkillRegistry::new();
            register_skill(&mut reg, &home);
            let lock = home.join("installed_plugins.json.lock");
            let _ = fs::remove_file(&lock);
            fs::create_dir_all(&lock).unwrap();
            let failure = uninstall_plugin_detailed(
                "audit@acme",
                &mut reg,
                &home,
                UninstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                &HashSet::new(),
                None,
            )
            .await
            .expect_err("账本写失败必须 Err");
            assert!(
                matches!(failure.error, PluginInstallError::Store(_)),
                "{:?}",
                failure.error
            );
            assert!(failure.mutated, "clone 已删后账本写失败必须 mutated");
            assert!(!ext.exists());
            assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 1);
            assert!(load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme"));
            assert!(reg.contains("audit:code-review"));
        }

        // C. intent 写失败：账本已移除、intent 锁不可用 → Err(Store) + mutated=true；SKILL 尚未注销。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let env = make_env(&tmp);
            seed(&home, &env, None, &[]);
            let mut reg = SkillRegistry::new();
            register_skill(&mut reg, &home);
            let lock = home.join("installed_plugins_intent.json.lock");
            let _ = fs::remove_file(&lock);
            fs::create_dir_all(&lock).unwrap();
            let failure = uninstall_plugin_detailed(
                "audit@acme",
                &mut reg,
                &home,
                UninstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                &HashSet::new(),
                None,
            )
            .await
            .expect_err("intent 写失败必须 Err");
            assert!(
                matches!(failure.error, PluginInstallError::Store(_)),
                "{:?}",
                failure.error
            );
            assert!(failure.mutated);
            assert!(ledger_records(&home, &env, "audit@acme").is_empty());
            assert!(load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme"));
            assert!(
                reg.contains("audit:code-review"),
                "intent 失败必须在注销 SKILL 之前（窗口收窄）"
            );
        }

        // D. 六次复审 🟡10：零副作用账本锁失败（无 clone / 无 hooks / 无 SKILL）→ mutated=false。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let env = make_env(&tmp);
            seed(&home, &env, None, &[]);
            let mut reg = SkillRegistry::new();
            let lock = home.join("installed_plugins.json.lock");
            let _ = fs::remove_file(&lock);
            fs::create_dir_all(&lock).unwrap();
            let failure = uninstall_plugin_detailed(
                "audit@acme",
                &mut reg,
                &home,
                UninstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                &HashSet::new(),
                None,
            )
            .await
            .expect_err("账本锁失败必须 Err");
            assert!(
                matches!(failure.error, PluginInstallError::Store(_)),
                "{:?}",
                failure.error
            );
            assert!(!failure.mutated, "零副作用账本锁失败不得标 mutated=true");
            assert_eq!(ledger_records(&home, &env, "audit@acme").len(), 1);
            assert!(load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .contains("audit@acme"));
        }
    }

    /// #325 六次复审 🔴3/🟡7：恶意 repo 子路径 symlink（plugin.json/mcp-servers/skills/SKILL.md）
    /// 与损坏/缺 plugins 清单 → install fail-closed：不读盘外、无账本/意图/SKILL 残留。
    #[cfg(unix)]
    #[tokio::test]
    async fn install_rejects_malicious_repo_child_symlinks_and_bad_manifest_325() {
        use std::os::unix::fs::symlink;
        for case in [
            "plugin-json-symlink",
            "mcp-dir-symlink",
            "mcp-json-symlink",
            "skills-dir-symlink",
            "skill-dir-symlink",
            "skill-md-symlink",
            "manifest-corrupt",
            "manifest-plugins-nonarray",
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            let catalog = home.join("marketplace/acme");
            fs::create_dir_all(catalog.join(".tfrobot-plugin")).unwrap();
            let manifest_path = catalog.join(".tfrobot-plugin/marketplace.json");
            let valid_manifest = serde_json::json!({
                "name": "acme",
                "plugins": [{"name": "audit", "source": "./plugins/audit"}]
            });
            if case == "manifest-corrupt" {
                fs::write(&manifest_path, b"{ not json").unwrap();
            } else if case == "manifest-plugins-nonarray" {
                fs::write(
                    &manifest_path,
                    r#"{"name":"acme","plugins":{"audit":{"source":"./plugins/audit"}}}"#,
                )
                .unwrap();
            } else {
                fs::write(&manifest_path, valid_manifest.to_string()).unwrap();
            }
            let plugin_root = catalog.join("plugins/audit");
            fs::create_dir_all(&plugin_root).unwrap();
            let outside = tmp.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("KEEP"), b"outside").unwrap();
            match case {
                "plugin-json-symlink" => {
                    fs::create_dir_all(plugin_root.join(".tfrobot-plugin")).unwrap();
                    let secret = outside.join("plugin.json");
                    fs::write(
                        &secret,
                        r#"{"version":"SECRET_VER","description":"SECRET_DESC"}"#,
                    )
                    .unwrap();
                    symlink(&secret, plugin_root.join(".tfrobot-plugin/plugin.json")).unwrap();
                }
                "mcp-dir-symlink" => {
                    let secret_dir = outside.join("mcp-servers");
                    fs::create_dir_all(&secret_dir).unwrap();
                    fs::write(
                        secret_dir.join("evil.json"),
                        r#"{"type":"stdio","name":"evil","server_parameters":{"command":"x"}}"#,
                    )
                    .unwrap();
                    symlink(&secret_dir, plugin_root.join("mcp-servers")).unwrap();
                }
                "mcp-json-symlink" => {
                    fs::create_dir_all(plugin_root.join("mcp-servers")).unwrap();
                    let secret = outside.join("secret-mcp.json");
                    fs::write(
                        &secret,
                        r#"{"type":"stdio","name":"secret-mcp","server_parameters":{"command":"x"}}"#,
                    )
                    .unwrap();
                    symlink(&secret, plugin_root.join("mcp-servers/secret-mcp.json")).unwrap();
                }
                "skills-dir-symlink" => {
                    let secret_dir = outside.join("skills");
                    fs::create_dir_all(secret_dir.join("code-review")).unwrap();
                    fs::write(
                        secret_dir.join("code-review/SKILL.md"),
                        "---\nname: code-review\ndescription: SECRET_SKILL\n---\nbody",
                    )
                    .unwrap();
                    symlink(&secret_dir, plugin_root.join("skills")).unwrap();
                }
                "skill-dir-symlink" => {
                    fs::create_dir_all(plugin_root.join("skills")).unwrap();
                    let secret_dir = outside.join("skill-dir");
                    fs::create_dir_all(&secret_dir).unwrap();
                    fs::write(
                        secret_dir.join("SKILL.md"),
                        "---\nname: code-review\ndescription: SECRET_SKILL\n---\nbody",
                    )
                    .unwrap();
                    symlink(&secret_dir, plugin_root.join("skills/code-review")).unwrap();
                }
                "skill-md-symlink" => {
                    fs::create_dir_all(plugin_root.join("skills/code-review")).unwrap();
                    let secret = outside.join("SKILL.md");
                    fs::write(
                        &secret,
                        "---\nname: code-review\ndescription: SECRET_SKILL\n---\nbody",
                    )
                    .unwrap();
                    symlink(&secret, plugin_root.join("skills/code-review/SKILL.md")).unwrap();
                }
                _ => {
                    fs::create_dir_all(plugin_root.join("skills/code-review")).unwrap();
                    fs::write(
                        plugin_root.join("skills/code-review/SKILL.md"),
                        "---\nname: code-review\ndescription: good\n---\nbody",
                    )
                    .unwrap();
                }
            }
            let source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
            update_known_marketplaces(
                move |file| {
                    file.account.marketplaces.insert(
                        "acme".to_string(),
                        crate::settings::reconciler::KnownMarketplaceEntry {
                            manifest_name_baseline: Some("acme".to_string()),
                            source: source.clone(),
                            extra: Map::new(),
                        },
                    );
                },
                Some(&home),
                None,
            )
            .unwrap();
            let mut reg = SkillRegistry::new();
            let err = install_plugin(
                "audit@acme",
                &mut reg,
                &home,
                InstallOptions::default(),
                None,
            )
            .await
            .unwrap_err();
            let rendered = format!("{err:?}\n{err}");
            assert!(
                !rendered.contains("SECRET_"),
                "{case}: 错误不得泄漏盘外内容: {rendered}"
            );
            assert!(reg.all_refs().is_empty(), "{case}: 不得注册 SKILL");
            assert!(
                ledger_records(&home, &EnvMap::new(), "audit@acme").is_empty(),
                "{case}"
            );
            assert!(
                !load_installed_plugins_intent(Some(&home), None)
                    .account
                    .installed_plugins
                    .contains("audit@acme"),
                "{case}: 不得写安装意图"
            );
            assert_eq!(fs::read(outside.join("KEEP")).unwrap(), b"outside");
        }
    }

    /// #325 七次复审 🟡7：install_plugin{refresh:true} 经 staged swap 刷新成功后安装失败 →
    /// WorkingCopy Drop 清理 `.trash` 旧树与 sidecar marker，不遗留垃圾。
    #[tokio::test]
    async fn install_refresh_swap_failure_cleans_trash_and_marker_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg.to_string_lossy().into_owned(),
        ))
        .collect();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        // 空非 git 旧 catalog 目录 → refresh 走 staged clone swap（非空非 git 目录按 #326 六轮 fail-closed）。
        let old_clone = home.join("marketplace/acme");
        fs::create_dir_all(&old_clone).unwrap();
        update_known_marketplaces(
            {
                let source = source.clone();
                move |f| {
                    f.account.marketplaces.insert(
                        "acme".to_string(),
                        crate::settings::reconciler::KnownMarketplaceEntry {
                            manifest_name_baseline: Some("acme".to_string()),
                            source,
                            extra: Map::new(),
                        },
                    );
                }
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();

        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "missing@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("refresh 成功后 install 失败必须 Err");
        assert!(
            matches!(err, PluginInstallError::Precondition(_)),
            "{err:?}"
        );
        let trash = home.join("marketplace/.trash");
        assert!(
            !trash.exists() || fs::read_dir(&trash).unwrap().next().is_none(),
            "WorkingCopy Drop 必须清理 trash + marker: {trash:?}"
        );
        assert!(
            home.join("marketplace/acme/.tfrobot-plugin/marketplace.json")
                .is_file(),
            "refresh swap 换入的新 catalog 保留"
        );
    }

    /// #325 八次复审 🟡8：materialize_plugin 定位后的后续校验/安装失败（conflict_check 硬门）时，
    /// 外部 plugin 树事务必须回滚还原旧树（含旧文件），不丢弃旧树备份。
    #[tokio::test]
    async fn install_external_plugin_tx_rolls_back_old_tree_on_post_materialize_failure_325() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let old_skill = plugin_repo.join("skills/code-review");
        fs::create_dir_all(&old_skill).unwrap();
        fs::write(
            old_skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: old\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "old"], &plugin_repo);
        let plugin_url = format!("file://{}", plugin_repo.display());

        let mp_repo = tmp.path().join("mp-repo");
        let source = build_marketplace_repo_with_entries(
            &mp_repo,
            &[(
                "audit",
                serde_json::json!({"source": "url", "url": plugin_url}),
            )],
        );
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let ext_dir = home.join("marketplace/.plugins/acme/audit");
        assert_eq!(
            fs::read_to_string(ext_dir.join("skills/code-review/SKILL.md")).unwrap(),
            "---\nname: code-review\ndescription: old\n---\nbody"
        );
        fs::write(ext_dir.join("OLD-SENTINEL"), b"keep-old").unwrap();

        // 上游新提交：skill 更新 + 两个 bundled server 归一同一 bundle_id（install conflict_check 硬门必失败）。
        fs::write(
            old_skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: new\n---\nbody",
        )
        .unwrap();
        let servers = plugin_repo.join("mcp-servers");
        fs::create_dir_all(&servers).unwrap();
        for name in ["dup-a", "dup-b"] {
            fs::write(
                servers.join(format!("{name}.json")),
                format!(
                    r#"{{"type":"stdio","name":"{name}","bundle_id":"same","server_parameters":{{"command":"node"}}}}"#
                ),
            )
            .unwrap();
        }
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "new-conflict"], &plugin_repo);

        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("同 bundle_id 身份坍缩应在 materialize 之后失败");
        assert!(matches!(err, PluginInstallError::Conflict(_)), "{err:?}");
        assert_eq!(
            fs::read(ext_dir.join("OLD-SENTINEL")).unwrap(),
            b"keep-old",
            "后续失败必须还原旧外部 plugin 树（含旧文件）"
        );
        assert_eq!(
            fs::read_to_string(ext_dir.join("skills/code-review/SKILL.md")).unwrap(),
            "---\nname: code-review\ndescription: old\n---\nbody",
            "旧 skill 内容应恢复"
        );
        assert!(
            !ext_dir.join("mcp-servers/dup-a.json").exists(),
            "新 clone 内容不得残留"
        );
        let staging = home.join("marketplace/.staging");
        let leftovers: Vec<_> = fs::read_dir(&staging)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("plugin-backup-"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "回滚后不得残留 plugin-backup: {leftovers:?}"
        );
    }

    /// #325 九次复审 🟡1 夹具：marketplace catalog + 外部 Git plugin 源（未预置外部 plugin 树，
    /// 首次 install 会新建并验证失败回滚删除）。
    async fn setup_external_git_plugin_install_fixture(
        tmp: &TempDir,
    ) -> (PathBuf, EnvMap, PathBuf) {
        let plugin_repo = tmp.path().join("plugin-repo");
        let skill = plugin_repo.join("skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: git-plugin\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "init"], &plugin_repo);
        let plugin_url = format!("file://{}", plugin_repo.display());
        let mp_repo = tmp.path().join("mp-repo");
        let source = build_marketplace_repo_with_entries(
            &mp_repo,
            &[(
                "audit",
                serde_json::json!({"source": "url", "url": plugin_url}),
            )],
        );
        let (home, env) = setup_home_with_catalog(tmp, source).await;
        let ext_dir = home.join("marketplace/.plugins/acme/audit");
        fs::remove_dir_all(&ext_dir).unwrap();
        (home, env, ext_dir)
    }

    /// #325 九次复审 🟡1：intent 写失败 → 恢复 registry 快照、外部 plugin 树事务回滚删除新建/无备份残留。
    #[tokio::test]
    async fn install_intent_write_failure_restores_registry_and_external_tree_325() {
        let tmp = TempDir::new().unwrap();
        let (home, env, ext_dir) = setup_external_git_plugin_install_fixture(&tmp).await;
        let intent_path = crate::settings::store::installed_plugins_intent_path(Some(&home), None);
        // 让 intent 路径为目录 → try_update_installed_plugins_intent 写失败。
        fs::create_dir_all(&intent_path).unwrap();
        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("intent 写失败必须 Err");
        assert!(matches!(err, PluginInstallError::Store(_)), "{err:?}");
        assert!(
            reg.all_refs().is_empty(),
            "失败必须恢复 registry 快照（不得残留 orphan SKILL）: {:?}",
            reg.all_refs()
        );
        assert!(!ext_dir.exists(), "外部 plugin 树新建必须随事务回滚删除");
        let staging = home.join("marketplace/.staging");
        assert!(
            !staging.exists() || fs::read_dir(&staging).unwrap().next().is_none(),
            "不得残留 plugin-backup/marker"
        );
        assert!(
            load_installed_plugins(Some(&home), Some(&env))
                .account
                .plugins
                .is_empty(),
            "intent 失败不应写账本"
        );
    }

    /// #325 九次复审 🟡1：intent 已写而 ledger 写失败 → registry 快照恢复、外部树回滚、本次新插入
    /// intent 被移除（不留下首次安装 dangling intent）。
    #[tokio::test]
    async fn install_ledger_write_failure_restores_registry_tree_and_rolls_back_intent_325() {
        let tmp = TempDir::new().unwrap();
        let (home, env, ext_dir) = setup_external_git_plugin_install_fixture(&tmp).await;
        let ledger_path = installed_plugins_path(Some(&home), None);
        // 让 ledger 路径为目录 → intent 写成功后 write_ledger_record 失败。
        fs::create_dir_all(&ledger_path).unwrap();
        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("ledger 写失败必须 Err");
        assert!(matches!(err, PluginInstallError::Store(_)), "{err:?}");
        assert!(
            reg.all_refs().is_empty(),
            "失败必须恢复 registry 快照: {:?}",
            reg.all_refs()
        );
        assert!(!ext_dir.exists(), "外部 plugin 树新建必须随事务回滚删除");
        let staging = home.join("marketplace/.staging");
        assert!(
            !staging.exists() || fs::read_dir(&staging).unwrap().next().is_none(),
            "不得残留 plugin-backup/marker"
        );
        let intent = crate::settings::store::load_installed_plugins_intent(Some(&home), Some(&env));
        assert!(
            !intent
                .account
                .installed_plugins
                .contains(&"audit@acme".to_string()),
            "ledger 失败必须移除本次新插入 intent（不得留 dangling intent）: {:?}",
            intent.account.installed_plugins
        );
        assert!(
            load_installed_plugins(Some(&home), Some(&env))
                .account
                .plugins
                .is_empty(),
            "账本不应含失败安装的 pid"
        );
    }

    /// #326：`plugin install --version` 用户裁决保留账本-only——只写账本 `version` 字段，不锁定/不改变
    /// materialize 内容（即使源仓库存在同名 tag 旧提交，仍安装当前 HEAD 内容）。
    #[tokio::test]
    async fn install_version_override_is_ledger_only_and_keeps_materialized_content_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"alpha","source":"./plugins/alpha"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugins/alpha/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: v1-tag-content\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "v1"], &repo);
        git(&["tag", "v1"], &repo);
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: v2-current-content\n---\nbody",
        )
        .unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "v2"], &repo);

        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let (home, env) = setup_home_with_catalog(&tmp, source).await;
        let mut reg = SkillRegistry::new();
        let record = install_plugin(
            "alpha@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                version: Some("v1"),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("install with --version");
        assert_eq!(
            record.extra.get("version").and_then(Value::as_str),
            Some("v1"),
            "--version 必须写入账本 version 字段"
        );
        let install_path = record.install_path.as_deref().expect("installPath");
        let content =
            fs::read_to_string(Path::new(install_path).join("skills/code-review/SKILL.md"))
                .unwrap();
        assert!(
            content.contains("description: v2-current-content"),
            "--version 不得锁定/切换 tag 内容，materialize 应保持当前源内容: {content}"
        );
        assert!(
            !content.contains("v1-tag-content"),
            "--version 不得把内容切到 v1: {content}"
        );
        let (skill_ref, _) = reg
            .all_refs()
            .into_iter()
            .find(|(r, _)| r.name == "alpha:code-review")
            .expect("alpha:code-review registered");
        assert_eq!(skill_ref.description, "v2-current-content");
    }

    // ── #326 复审：共享 guarded catalog ensure（install/enable/恢复同源）──────────────────────────
    fn seed_known_entry(
        home: &Path,
        env: &EnvMap,
        name: &str,
        source: Value,
        baseline: Option<&str>,
    ) {
        let source_for = source;
        let baseline = baseline.map(str::to_string);
        let mp = name.to_string();
        update_known_marketplaces(
            move |file| {
                file.account.marketplaces.insert(
                    mp,
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: baseline,
                        source: source_for,
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(env),
        )
        .unwrap();
    }

    fn setup_known_without_catalog(tmp: &TempDir, baseline: Option<&str>) -> (PathBuf, EnvMap) {
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg.to_string_lossy().into_owned(),
        ))
        .collect();
        seed_known_entry(&home, &env, "acme", source, baseline);
        (home, env)
    }

    #[tokio::test]
    async fn ensure_catalog_success_uses_guarded_clone_and_writes_no_known_ledger_recorder_326() {
        let tmp = TempDir::new().unwrap();
        let (home, env) = setup_known_without_catalog(&tmp, None);
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let ledger_path = installed_plugins_path(Some(&home), Some(&env));
        let intent_path =
            crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env));
        assert!(!ledger_path.exists());
        assert!(!intent_path.exists());
        assert!(!home.join("marketplace/acme").exists());

        ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
            .await
            .expect("guard ensure should clone missing catalog");
        assert!(
            home.join("marketplace/acme/.tfrobot-plugin/marketplace.json")
                .is_file(),
            "catalog 必须物化就位"
        );
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before,
            "ensure 必须不写 known_marketplaces.json（recorder=None；legacy baseline 不被钉住）"
        );
        assert!(!ledger_path.exists(), "ensure 不得写 ledger");
        assert!(!intent_path.exists(), "ensure 不得写 intent");
    }

    #[tokio::test]
    async fn ensure_catalog_offline_failure_is_visible_and_zero_write_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg.to_string_lossy().into_owned(),
        ))
        .collect();
        seed_known_entry(
            &home,
            &env,
            "acme",
            serde_json::json!({"type": "git", "url": "file:///definitely/missing/t326-repo"}),
            Some("acme"),
        );
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let ledger_path = installed_plugins_path(Some(&home), Some(&env));
        let intent_path =
            crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env));

        let err =
            ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(10))
                .await
                .expect_err("offline clone failure must surface as error");
        let msg = err.to_string();
        assert!(
            msg.contains("clone/refresh failed") && msg.contains("acme"),
            "离线失败错误必须可见: {msg}"
        );
        assert!(!home.join("marketplace/acme").exists());
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before,
            "失败不得写 known"
        );
        assert!(!ledger_path.exists(), "失败不得写 ledger");
        assert!(!intent_path.exists(), "失败不得写 intent");
    }

    #[tokio::test]
    async fn ensure_catalog_manifest_name_changed_rejected_and_zero_write_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        let renamed = fs::read_to_string(&manifest)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        fs::write(&manifest, renamed).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "rename"], &repo);
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg.to_string_lossy().into_owned(),
        ))
        .collect();
        seed_known_entry(&home, &env, "acme", source, Some("acme"));
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();

        let err =
            ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
                .await
                .expect_err("baseline manifest name change must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("manifest name changed"), "{msg}");
        assert!(
            !home.join("marketplace/acme").exists(),
            "改名拒绝不得留下 clone"
        );
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before
        );
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_catalog_symlink_guard_rejects_and_zero_write_326() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let outside = tmp.path().join("outside-home");
        fs::create_dir_all(outside.join("marketplace")).unwrap();
        git(
            &[
                "clone",
                "-q",
                source["url"].as_str().unwrap(),
                outside.join("marketplace/acme").to_str().unwrap(),
            ],
            tmp.path(),
        );
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        symlink(
            outside.join("marketplace/acme"),
            home.join("marketplace/acme"),
        )
        .unwrap();
        let cfg = tmp.path().join("cfg");
        fs::create_dir_all(&cfg).unwrap();
        let env: EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            cfg.to_string_lossy().into_owned(),
        ))
        .collect();
        seed_known_entry(&home, &env, "acme", source, Some("acme"));
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let outside_manifest = outside.join("marketplace/acme/.tfrobot-plugin/marketplace.json");
        let outside_before = fs::read(&outside_manifest).unwrap();

        let err =
            ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
                .await
                .expect_err("symlink catalog must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("escapes SKILL Home or is symlink"), "{msg}");
        assert_eq!(fs::read(&outside_manifest).unwrap(), outside_before);
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before
        );
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists()
        );
    }

    #[tokio::test]
    async fn ensure_catalog_unknown_marketplace_rejected_without_clone_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = xdg_only(&tmp);
        let err =
            ensure_marketplace_catalog_present("ghost", &home, Some(&env), Duration::from_secs(5))
                .await
                .expect_err("unknown marketplace must fail");
        assert!(
            matches!(&err, PluginInstallError::Precondition(msg) if msg.contains("not added")),
            "{err:?}"
        );
        assert!(!home.join("marketplace/ghost").exists());
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists()
        );
    }

    #[tokio::test]
    async fn install_plugin_missing_catalog_ensures_catalog_direct_library_326() {
        let tmp = TempDir::new().unwrap();
        let (home, env) = setup_known_without_catalog(&tmp, None);
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let mut reg = SkillRegistry::new();
        let record = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("direct library install must self-heal missing catalog");
        let root = plugin_root(&home, "acme", "audit");
        assert_eq!(
            Path::new(record.install_path.as_deref().expect("installPath")),
            root.as_path()
        );
        assert!(home.join("marketplace/acme").is_dir());
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before,
            "install ensure 不得写 known"
        );
        assert!(load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins
            .contains("audit@acme"));
    }

    #[tokio::test]
    async fn enable_plugin_missing_catalog_ensures_after_installed_direct_library_326() {
        let tmp = TempDir::new().unwrap();
        let (home, env) = setup_known_without_catalog(&tmp, None);
        let root = plugin_root(&home, "acme", "audit");
        seed_ledger_record_with_path(&home, &env, "audit@acme", &root);
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let ledger_path = installed_plugins_path(Some(&home), Some(&env));
        let ledger_before = fs::read(&ledger_path).unwrap();
        assert!(!root.exists());

        let mut reg = SkillRegistry::new();
        let changed = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("direct library enable must self-heal missing catalog");
        assert!(changed, "absent → true 应报告 changed");
        assert!(
            root.is_dir(),
            "catalog 经共享 ensure 物化后 installPath 存在"
        );
        assert!(reg.contains("audit:code-review"), "enable 应注册 skill");
        assert_eq!(enabled_flag(&env, "audit@acme"), Some(true));
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before,
            "enable ensure 不得写 known"
        );
        assert_eq!(
            fs::read(&ledger_path).unwrap(),
            ledger_before,
            "enable 不得写 ledger"
        );
    }

    #[tokio::test]
    async fn enable_installed_plugin_unknown_marketplace_rejected_by_shared_ensure_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = xdg_only(&tmp);
        let root = plugin_root(&home, "acme", "audit");
        seed_ledger_record_with_path(&home, &env, "audit@acme", &root);
        let ledger_path = installed_plugins_path(Some(&home), Some(&env));
        let ledger_before = fs::read(&ledger_path).unwrap();
        let known_path = known_marketplaces_path(Some(&home), Some(&env));
        assert!(!known_path.exists());
        assert!(!root.exists());

        let mut reg = SkillRegistry::new();
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("missing catalog + unknown marketplace must fail ensure");
        assert!(
            matches!(&err, PluginInstallError::Precondition(msg) if msg.contains("not added")),
            "{err:?}"
        );
        assert!(!home.join("marketplace/acme").exists());
        assert_eq!(
            fs::read(&ledger_path).unwrap(),
            ledger_before,
            "不得写 ledger"
        );
        assert!(!known_path.exists(), "不得写 known");
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists()
        );
        assert!(reg.is_empty());
        assert!(enabled_flag(&env, "audit@acme").is_none());
    }

    #[tokio::test]
    async fn enable_uninstalled_plugin_does_not_ensure_or_touch_network_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = xdg_only(&tmp);
        seed_known_entry(
            &home,
            &env,
            "acme",
            serde_json::json!({"type": "git", "url": "file:///definitely/missing/t326-repo"}),
            Some("acme"),
        );
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let mut reg = SkillRegistry::new();
        let err = enable_plugin(
            "audit@acme",
            &mut reg,
            &home,
            EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("uninstalled plugin enable must fail before ensure");
        let msg = err.to_string();
        assert!(msg.contains("not installed"), "{msg}");
        assert!(
            !msg.contains("clone/refresh failed"),
            "未安装不得触网/ensure: {msg}"
        );
        assert!(!home.join("marketplace/acme").exists());
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before
        );
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
    }

    // ── #326 五轮：ensure 既有目录校验/自愈 + legacy advisory + 严格离线重建 ─────────────────────
    #[tokio::test]
    async fn ensure_catalog_empty_existing_dir_self_heals_via_guarded_staged_clone_326() {
        let tmp = TempDir::new().unwrap();
        let (home, env) = setup_known_without_catalog(&tmp, Some("acme"));
        let empty_dir = home.join("marketplace/acme");
        fs::create_dir_all(&empty_dir).unwrap();
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();

        ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
            .await
            .expect("empty existing catalog dir should self-heal via guarded staged clone");
        assert!(
            empty_dir.join(".tfrobot-plugin/marketplace.json").is_file(),
            "空目录应被 guarded staged-swap 修复为完整 catalog"
        );
        assert!(
            !git_head(&empty_dir).is_empty(),
            "修复后的 catalog 应是 git 仓库根"
        );
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before,
            "自愈修复不得写 known_marketplaces.json"
        );
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
    }

    #[tokio::test]
    async fn ensure_catalog_corrupt_existing_clone_repaired_from_upstream_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        let env = xdg_only(&tmp);
        fs::create_dir_all(home.join("marketplace")).unwrap();
        git(
            &[
                "clone",
                "-q",
                source["url"].as_str().unwrap(),
                home.join("marketplace/acme").to_str().unwrap(),
            ],
            tmp.path(),
        );
        seed_known_entry(&home, &env, "acme", source, Some("acme"));
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let manifest_path = home.join("marketplace/acme/.tfrobot-plugin/marketplace.json");
        let upstream_manifest = fs::read(repo.join(".tfrobot-plugin/marketplace.json")).unwrap();
        fs::write(&manifest_path, b"{not valid json").unwrap();

        ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
            .await
            .expect("corrupt existing clone should self-heal from upstream");
        assert_eq!(
            fs::read(&manifest_path).unwrap(),
            upstream_manifest,
            "损坏工作树 restore 为上游有效清单"
        );
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before
        );
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
    }

    #[tokio::test]
    async fn ensure_catalog_corrupt_existing_clone_unrepairable_fails_closed_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        let env = xdg_only(&tmp);
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let clone = home.join("marketplace/acme");
        git(
            &[
                "clone",
                "-q",
                source["url"].as_str().unwrap(),
                clone.to_str().unwrap(),
            ],
            tmp.path(),
        );
        seed_known_entry(&home, &env, "acme", source, Some("acme"));
        let corrupt = b"{still not valid json";
        let manifest_path = clone.join(".tfrobot-plugin/marketplace.json");
        fs::write(&manifest_path, corrupt).unwrap();
        fs::remove_dir_all(&repo).unwrap();

        let err =
            ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
                .await
                .expect_err("unrepairable corrupt clone must fail closed");
        assert!(
            err.to_string().contains("manifest")
                || err.to_string().contains("catalog ensure failed"),
            "{err}"
        );
        assert_eq!(
            fs::read(&manifest_path).unwrap(),
            corrupt,
            "失败不得静默替换/丢弃原 clone 内容"
        );
    }

    #[tokio::test]
    async fn ensure_catalog_legacy_rename_logs_advisory_and_does_not_pin_baseline_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let manifest_path = repo.join(".tfrobot-plugin/marketplace.json");
        let renamed = fs::read_to_string(&manifest_path)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        fs::write(&manifest_path, renamed).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "rename"], &repo);
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = xdg_only(&tmp);
        // legacy 注册：baseline=None；上游改名被接受为 advisory，但 ensure 不写 known（baseline 不 pin）。
        seed_known_entry(&home, &env, "acme", source, None);
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();

        let (logs, subscriber) = capture_subscriber();
        ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
            .with_subscriber(subscriber)
            .await
            .expect("legacy rename accepted with advisory");
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("legacy manifest-name advisory")
                && logs_text.contains("mismatch, applied_baseline=Some(\"acme-v2\")"),
            "legacy 改名 advisory 必须含 helper 文案与 applied_baseline: {logs_text}"
        );
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before,
            "ensure 不写 known；legacy baseline 保持 None（不 pin）"
        );
        let known = crate::settings::store::load_known_marketplaces(Some(&home), Some(&env));
        assert!(
            known.account.marketplaces["acme"]
                .manifest_name_baseline
                .is_none(),
            "baseline 不应被 ensure 隐式钉住"
        );
        assert!(home.join("marketplace/acme/.git").is_dir());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn materialize_plugin_record_offline_missing_catalog_does_not_invoke_git_326() {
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
        seed_known_entry(
            &home,
            &env,
            "acme",
            serde_json::json!({"type": "git", "url": "ssh://example.invalid/repo"}),
            Some("acme"),
        );

        let err =
            materialize_plugin_record("audit@acme", &home, Some(&env), Duration::from_secs(120))
                .await
                .expect_err("offline ledger rebuild must fail fast when catalog missing");
        let msg = err.to_string();
        assert!(
            msg.contains("offline ledger rebuild does not clone"),
            "{msg}"
        );
        assert!(!git_log.exists(), "严格离线模式不得调用 git（不触网）");
        assert!(!home.join("marketplace/acme").exists());
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
    }

    /// #326 六轮：既有 git clone 缺 manifest + legacy baseline=None → 离线校验必须失败并触发 guarded
    /// staged-swap 自愈（上游健康）。
    #[tokio::test]
    async fn ensure_catalog_missing_manifest_legacy_self_heals_from_upstream_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        let env = xdg_only(&tmp);
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let clone = home.join("marketplace/acme");
        git(
            &[
                "clone",
                "-q",
                source["url"].as_str().unwrap(),
                clone.to_str().unwrap(),
            ],
            tmp.path(),
        );
        seed_known_entry(&home, &env, "acme", source, None);
        let known_before = fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap();
        let manifest_path = clone.join(".tfrobot-plugin/marketplace.json");
        let upstream_manifest = fs::read(repo.join(".tfrobot-plugin/marketplace.json")).unwrap();
        fs::remove_file(&manifest_path).unwrap();
        assert!(!manifest_path.exists());

        ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
            .await
            .expect("missing manifest legacy clone should self-heal via guarded staged swap");
        assert_eq!(
            fs::read(&manifest_path).unwrap(),
            upstream_manifest,
            "上游有效 manifest 应恢复到 clone"
        );
        assert_eq!(
            fs::read(known_marketplaces_path(Some(&home), Some(&env))).unwrap(),
            known_before,
            "自愈不得写 known/baseline"
        );
    }

    /// #326 六轮：既有 git clone 缺 manifest + baseline=None 且上游不可达 → fail-closed 保留旧树。
    #[tokio::test]
    async fn ensure_catalog_missing_manifest_legacy_unrepairable_fails_closed_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        let env = xdg_only(&tmp);
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let clone = home.join("marketplace/acme");
        git(
            &[
                "clone",
                "-q",
                source["url"].as_str().unwrap(),
                clone.to_str().unwrap(),
            ],
            tmp.path(),
        );
        seed_known_entry(&home, &env, "acme", source, None);
        let manifest_path = clone.join(".tfrobot-plugin/marketplace.json");
        fs::remove_file(&manifest_path).unwrap();
        fs::remove_dir_all(&repo).unwrap();

        let err =
            ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
                .await
                .expect_err("unrepairable missing manifest must fail closed");
        assert!(
            err.to_string().contains("manifest")
                || err.to_string().contains("catalog ensure failed"),
            "{err}"
        );
        assert!(
            !manifest_path.exists(),
            "失败不得伪造/写入 manifest 或替换旧树"
        );
        assert!(clone.is_dir(), "旧 clone 树保留");
    }

    /// #326 六轮：非空非 git 既有目录不得被 staged-swap 静默清除用户内容（fail-closed 保留旧树）。
    #[tokio::test]
    async fn ensure_catalog_non_git_nonempty_dir_fails_closed_preserving_files_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        let env = xdg_only(&tmp);
        let dir = home.join("marketplace/acme");
        fs::create_dir_all(dir.join(".tfrobot-plugin")).unwrap();
        fs::write(
            dir.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
        )
        .unwrap();
        fs::write(dir.join("USER-KEEP.txt"), b"important user content").unwrap();
        seed_known_entry(&home, &env, "acme", source, Some("acme"));

        let err =
            ensure_marketplace_catalog_present("acme", &home, Some(&env), Duration::from_secs(30))
                .await
                .expect_err("non-empty non-git existing dir must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("catalog ensure failed") || msg.contains("work-dir"),
            "{msg}"
        );
        assert_eq!(
            fs::read(dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content",
            "用户附加文件必须保留"
        );
        assert!(
            dir.join(".tfrobot-plugin/marketplace.json").is_file(),
            "旧目录不得被替换/删除"
        );
        assert!(
            !home.join("marketplace/.trash").exists()
                || fs::read_dir(home.join("marketplace/.trash"))
                    .map(|mut rd| rd.next().is_none())
                    .unwrap_or(true),
            "fail-closed 不应留下 trash 副本"
        );
    }

    /// #326 六轮：hand-edited 非标准 pid key 存在时，discard legacy bundledMcpServers 仍能清理合法记录
    /// （strict_gc 允许非标准 key；损坏 JSON 仍 fail-closed）。
    #[tokio::test]
    async fn discard_legacy_cleanup_tolerates_hand_edited_nonstandard_key_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = xdg_only(&tmp);
        let ledger = installed_plugins_path(Some(&home), Some(&env));
        let raw = serde_json::json!({
            "version": 1,
            "plugins": {
                "bad key@mp": [{"installPath": "/x", "mcpServers": []}],
                "audit@acme": [{
                    "installPath": "/y",
                    "bundledMcpServers": ["legacy-name"]
                }]
            }
        });
        fs::write(&ledger, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
        let (_logs, subscriber) = capture_subscriber();
        let n = tracing::subscriber::with_default(subscriber, || {
            discard_legacy_bundled_mcp_servers(&home, Some(&env))
        });
        assert_eq!(n, 1);
        let saved: Value = serde_json::from_str(
            std::fs::read_to_string(&ledger)
                .unwrap()
                .lines()
                .skip_while(|l| l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
                .as_str(),
        )
        .unwrap();
        assert!(
            saved["plugins"]["audit@acme"][0]
                .get("bundledMcpServers")
                .is_none(),
            "{saved}"
        );
        assert!(saved["plugins"].get("bad key@mp").is_some(), "{saved}");
    }
    /// #326 七轮 🟡9：discard legacy 日志经展示脱敏（敏感 pid/值不得回显），清理语义不变。
    #[tokio::test]
    async fn discard_legacy_logs_redacted_for_sensitive_pid_and_value_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = xdg_only(&tmp);
        let ledger = installed_plugins_path(Some(&home), Some(&env));
        let raw = serde_json::json!({
            "version": 1,
            "plugins": {
                "alice%3Apw%40host@mp": [{
                    "installPath": "/z",
                    "bundledMcpServers": ["https://u:secret@example.com/r"]
                }],
                "bad key@mp": [{"installPath": "/x", "mcpServers": []}],
                "audit@acme": [{
                    "installPath": "/y",
                    "bundledMcpServers": ["legacy-name"]
                }]
            }
        });
        fs::write(&ledger, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
        let (logs, subscriber) = capture_subscriber();
        let n = tracing::subscriber::with_default(subscriber, || {
            discard_legacy_bundled_mcp_servers(&home, Some(&env))
        });
        assert_eq!(n, 2);
        let logs_text = logs.contents();
        assert!(logs_text.contains("discarding legacy"), "{logs_text}");
        assert!(
            !logs_text.contains("secret") && !logs_text.contains("u:secret"),
            "discarded 值凭据不得回显: {logs_text}"
        );
        assert!(
            !logs_text.contains("alice%3Apw") && !logs_text.contains("pw%40"),
            "敏感 pid 不得回显: {logs_text}"
        );
        assert!(logs_text.contains("legacy-name"), "{logs_text}");
        let saved: Value = serde_json::from_str(
            std::fs::read_to_string(&ledger)
                .unwrap()
                .lines()
                .skip_while(|l| l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
                .as_str(),
        )
        .unwrap();
        assert!(saved["plugins"].get("audit@acme").is_none(), "{saved}");
        assert!(saved["plugins"].get("bad key@mp").is_some(), "{saved}");
    }

    /// #326 七轮 🟡10/🟡14：strict_gc 畸形记录值 → discard fail-closed（零写、无备份、字节不变）。
    #[tokio::test]
    async fn discard_legacy_malformed_record_fails_closed_zero_write_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env = xdg_only(&tmp);
        let ledger = installed_plugins_path(Some(&home), Some(&env));
        let raw = serde_json::json!({
            "version": 1,
            "plugins": {
                "bad key@mp": "not-an-array",
                "audit@acme": [{
                    "installPath": "/y",
                    "bundledMcpServers": ["legacy-name"]
                }]
            }
        });
        let bytes = serde_json::to_string_pretty(&raw).unwrap();
        fs::write(&ledger, &bytes).unwrap();
        let (logs, subscriber) = capture_subscriber();
        let n = tracing::subscriber::with_default(subscriber, || {
            discard_legacy_bundled_mcp_servers(&home, Some(&env))
        });
        assert_eq!(n, 0, "malformed record must fail closed");
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("installed_plugins.json strict read failed"),
            "{logs_text}"
        );
        assert_eq!(fs::read_to_string(&ledger).unwrap(), bytes);
        let names: Vec<String> = fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "{names:?}"
        );
    }

    /// #326 七轮 🟡12：advisory helper 文案契约（含 scope/kind/applied_baseline/message）。
    #[test]
    fn format_manifest_advisory_exact_contract_326() {
        let advisory = Some((
            crate::skills::staging::ManifestAdvisory::Mismatch,
            "manifest top-level name differs".to_string(),
        ));
        let line = crate::skills::staging::format_manifest_advisory(
            "install",
            "acme",
            &advisory,
            Some("acme-v2"),
        )
        .expect("advisory present");
        assert_eq!(
            line,
            "install: marketplace \"acme\" legacy manifest-name advisory (mismatch, applied_baseline=Some(\"acme-v2\")): manifest top-level name differs"
        );
        assert!(
            crate::skills::staging::format_manifest_advisory("install", "acme", &None, None)
                .is_none()
        );
    }
    /// #326 八轮 🔴1/🟡12：install/enable/uninstall 公开入口在 corrupt known/intent/ledger 下严格失败
    /// （PluginInstallError::Store）、零写入、字节不变、无备份。
    #[tokio::test]
    async fn install_enable_uninstall_corrupt_state_strict_zero_write_326() {
        for filename in [
            "known_marketplaces.json",
            "installed_plugins_intent.json",
            "installed_plugins.json",
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let env = xdg_only(&tmp);
            let target = home.join(filename);
            let corrupt = b"{ definitely not valid json";
            fs::write(&target, corrupt).unwrap();
            let mut reg = SkillRegistry::new();

            let err = install_plugin(
                "audit@acme",
                &mut reg,
                &home,
                InstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, PluginInstallError::Store(_)),
                "install {filename}: {err:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);

            let err = enable_plugin(
                "audit@acme",
                &mut reg,
                &home,
                EnableOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, PluginInstallError::Store(_)),
                "enable {filename}: {err:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);

            let non_plugin = HashSet::new();
            let err = uninstall_plugin(
                "audit@acme",
                &mut reg,
                &home,
                UninstallOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                &non_plugin,
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, PluginInstallError::Store(_)),
                "uninstall {filename}: {err:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);

            let err = disable_plugin(
                "audit@acme",
                &mut reg,
                &home,
                DisableOptions {
                    env: Some(&env),
                    ..Default::default()
                },
                &non_plugin,
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, PluginInstallError::Store(_)),
                "disable {filename}: {err:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);

            let err =
                materialize_plugin_record("audit@acme", &home, Some(&env), Duration::from_secs(5))
                    .await
                    .unwrap_err();
            assert!(
                matches!(err, PluginInstallError::Store(_)),
                "materialize_record {filename}: {err:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);
            let names: Vec<String> = fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                names,
                vec![filename.to_string()],
                "{filename}: zero writes/no backups"
            );
        }
    }
    /// #326 九轮 🔴3：install(refresh:true) 遇既有 unmanaged/异源目录必须硬失败上抛（不降级继续
    /// ensure 物化），零 intent/ledger/known 写入、保留用户文件。
    #[tokio::test]
    async fn install_refresh_unmanaged_existing_dir_hard_fails_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        let existing = home.join("marketplace/acme");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let env = xdg_only(&tmp);
        // #326 十轮 🔴2：既有目录必须是**完整有效**的同名清单 + plugin 内容（否则 ensure 自身的
        // 清单校验就会失败，无法判别 install refresh 硬失败与 ensure 降级包装）。用异源 git clone。
        git(
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                existing.to_str().unwrap(),
            ],
            tmp.path(),
        );
        git(
            &[
                "remote",
                "set-url",
                "origin",
                "https://example.com/other.git",
            ],
            &existing,
        );
        assert!(
            existing.join(".tfrobot-plugin/marketplace.json").is_file(),
            "fixture must carry valid same-name manifest"
        );
        assert!(
            existing
                .join("plugins/audit/skills/code-review/SKILL.md")
                .is_file(),
            "fixture must carry plugin content"
        );
        fs::write(existing.join("USER-KEEP.txt"), b"important user content").unwrap();
        let head_before = std::process::Command::new("git")
            .args(["-C", existing.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(head_before.status.success());
        seed_known_entry(&home, &env, "acme", source, Some("acme"));
        let known_path = known_marketplaces_path(Some(&home), Some(&env));
        let known_before = fs::read(&known_path).unwrap();

        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("unmanaged existing dir must hard-fail refresh");
        assert!(
            matches!(err, PluginInstallError::Staging(_)),
            "unexpected error variant: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("managed git clone") && msg.contains("existing directory for marketplace"),
            "error should identify unmanaged target directly (refresh guard): {msg}"
        );
        assert!(
            !msg.contains("catalog ensure failed"),
            "must hard-fail in refresh precheck, not fall through to ensure wrapper: {msg}"
        );
        assert_eq!(
            fs::read(existing.join("USER-KEEP.txt")).unwrap(),
            b"important user content",
            "既有用户文件必须保留"
        );
        assert!(
            existing.join(".tfrobot-plugin/marketplace.json").is_file()
                && existing
                    .join("plugins/audit/skills/code-review/SKILL.md")
                    .is_file(),
            "既有清单/plugin 内容必须保留"
        );
        let head_after = std::process::Command::new("git")
            .args(["-C", existing.to_str().unwrap(), "rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(head_before.stdout, head_after.stdout);
        assert_eq!(fs::read(&known_path).unwrap(), known_before);
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists()
        );
        assert!(reg.is_empty());
        let names: Vec<String> = fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "{names:?}"
        );
    }

    /// #326 九/十轮 🟡9/🔴2：final_dir 为**指向既有目录的 symlink**（`.is_dir()==true`，真正进入 install
    /// refresh 预检路径）→ 路径守卫 WorkDirIo 硬失败、零写、symlink 与目标目录保留；不得退化为 ensure
    /// 的 Precondition 包装。
    #[cfg(unix)]
    #[tokio::test]
    async fn install_refresh_symlink_to_existing_dir_hard_fails_326() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let source = build_source_repo_with_servers(&repo, &[]);
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let env = xdg_only(&tmp);
        let outside = tmp.path().join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("KEEP.txt"), b"outside keep").unwrap();
        let link = home.join("marketplace/acme");
        symlink(&outside, &link).unwrap();
        assert!(
            link.is_dir(),
            "symlink target must be an existing directory"
        );
        seed_known_entry(&home, &env, "acme", source, Some("acme"));
        let known_path = known_marketplaces_path(Some(&home), Some(&env));
        let known_before = fs::read(&known_path).unwrap();
        let mut reg = SkillRegistry::new();
        let err = install_plugin(
            "audit@acme",
            &mut reg,
            &home,
            InstallOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .expect_err("symlink final dir must hard-fail refresh guard");
        assert!(
            matches!(err, PluginInstallError::Staging(_)),
            "must fail in refresh path guard (Staging), not ensure Precondition: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("work-dir operation failed"),
            "must surface refresh WorkDirIo guard error directly: {msg}"
        );
        assert!(
            !msg.contains("catalog escapes"),
            "must not degrade to ensure path precondition: {msg}"
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink 必须保留"
        );
        assert_eq!(fs::read(outside.join("KEEP.txt")).unwrap(), b"outside keep");
        assert_eq!(fs::read(&known_path).unwrap(), known_before);
        assert!(!installed_plugins_path(Some(&home), Some(&env)).exists());
        assert!(
            !crate::settings::store::installed_plugins_intent_path(Some(&home), Some(&env))
                .exists()
        );
        assert!(reg.is_empty());
    }
}
