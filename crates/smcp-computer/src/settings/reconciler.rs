/*!
* 文件名: reconciler.rs
* 作者: JQQ
* 创建日期: 2026/06/03
* 最后修改日期: 2026/06/03
* 版权: 2023 JQQ. All rights reserved.
* 依赖: smcp::utils::path, skills::staging, skills::registry, settings::schema
* 描述: SKILL reconciler（启动对账 additive-only + 孤儿清理 marketplace prune / plugin gc）
*       SKILL reconciler (startup reconcile additive-only + orphan cleanup).
*/

//! Reconciler：启动对账（additive-only 只增不删）+ 孤儿清理（marketplace prune / plugin gc）。
//!
//! 对标 Python 治理层资产 `a2c_smcp/computer/settings/reconciler.py`（v0.2.1 #62）。
//! SDK 设计 / Design: python-sdk `docs/design-0.2.1-cli-marketplace-ux.md` §7.1（启动流程）/ §7.2（失败降级）/
//! §7.3（显式 sync 与孤儿清理）；父工单 #53「reconciler additive-only」决策。
//!
//! 核心契约 / Core contract（§7.1）：
//! - **先合并单一声明视图再对账**（不是逐 scope）：调用方经 [`resolve_settings`] 把所有 scope 合成单一视图
//!   （`declared`）后传入；只取 `enabledPlugins` / `extraKnownMarketplaces` 两键作对账输入。
//! - **additive-only 只增不删**：对账返回只有 `{installed, updated, up_to_date, failed, skipped}`、**无 removed**。
//!   「声明没、物化有」的条目**完全不动**（绝不自动清理）；孤儿留待 §7.3 显式 [`prune_marketplaces`] /
//!   [`gc_plugins`] 清。
//! - **同名不同源拒绝**（runtime-contract §5.14 / #294）：声明面 marketplace source 与账本记录不一致时
//!   **拒绝**——不注销 SKILL、不删 clone 树、不 stage/pull；旧注册、旧物化内容与旧运行时能力保持 active。
//!   拒绝归 `failed` 并记 `reason="marketplace_source_conflict"` 的结构化 ERROR；换源必须显式
//!   [`prune_marketplaces`] / lifecycle remove 后 re-add，且既有 `<plugin>@<name>` 意图引用须先移除
//!   （§5.14 ④，由 #272 的 remove/add 语义执行）。同源判定经
//!   [`compare_marketplace_sources`]——仅
//!   [`MarketplaceSourceRelation::Same`] 才算同源；写法不同 / 形态非法 = `Unverifiable` → fail-closed。
//!   已注册名的新声明 source 不可克隆时同样拒绝；`reason="marketplace_source_unusable"` **仅**用于「两侧
//!   完全同形（精确 `Value` 相等）且不可克隆」的情形，其余拒绝（含不同 URL / 不同写法）一律记
//!   `marketplace_source_conflict`（换源语义优先，保持 #294 口径）。
//!   **前置契约**：拒绝分支不 stage——本函数只保留调用方传入的 `SkillRegistry` 现状。用空 Registry 做启动
//!   对账的调用方须先跑 [`recover_marketplace_skills`](super::recovery::recover_marketplace_skills) 或传入
//!   既有 Registry，否则被拒 marketplace 的旧 SKILL 不会出现在该 Registry（账本与 clone 树不受影响）。
//! - **refresh 改名拒绝**（§5.14 / #267）：`autoUpdate` / 显式 `refresh` / clone 缺失重克隆一律经
//!   `refresh_marketplace_clone` 的 fetch → 来料清单名预校验 → ff / staged swap；改名 / 缺失 / 非法 /
//!   损坏清单在提交前拒绝（`reason="marketplace_manifest_name_changed"` 等），旧注册/内容/能力保留，
//!   不进入 degraded。**离线复用**（clone 在 + 非 refresh，含 baseline Some/None）仍走
//!   [`stage_marketplace_skills`](crate::skills::staging::stage_marketplace_skills)（`recorder=None`），不触网；stage 后先重验 clone 路径/清单身份，再经
//!   必需 trait 方法 `update_known_marketplaces` 单次锁内条件 RMW（同源 + 快照 baseline 未漂移）持久化
//!   元数据 + applied baseline 并完整回读；失败/冲突/回读不一致恢复 registry 快照、归 `failed`
//!   （reason `marketplace_offline_baseline_persist_failed`）。
//! - **声明式 re-add 引用门**（§5.14 / #267）：账本 + clone 均缺失且 `installedPlugins` **安装意图**仍含
//!   `<plugin>@<name>` → 拒绝（`reason="marketplace_dangling_references"`），不 clone/不注册/不写账本。
//!   仅 `enabledPlugins` 残留不阻断——那是首次声明式安装的合法期望态；显式 add 路径的完整引用守卫由
//!   `claim_marketplace_registration` 承担（含 flag/policy 层）。
//! - **失败降级铁律**（§7.2）：git clone/pull / staged 回退失败 → 记 ERROR、归 `failed`（可重试、已降级）、
//!   不阻断其余；本模块**不**向调用方抛 git/IO 异常。clone 树仍在也不归 `updated`（刷新失败 ≠ 已更新）。
//!   §5.14 拒绝**不是** clone/pull 失败：旧能力保持 active、不降级。
//!
//! 存储接缝 / Store seam（#67 / #68 边界）：本模块经 [`SkillGovernanceStore`] 读/改
//! `known_marketplaces.json` 与 `installed_plugins.json`，**不**自持久化逻辑——原子写 + 恢复归 **#67 SET-04**，
//! 真实实现的注入（含同一对象复用为 staging 记录器）归 **#68 INT-01**。bundled MCP server 的起停经
//! [`gc_plugins`] 的 [`McpTeardown`] 回调注入，真正接线（MCP manager）由 computer.py 集成承担。
//!
//! 并发 / Concurrency：[`reconcile`] **串行** stage 各 marketplace（不并发），遵守 [`stage_marketplace_skills`](crate::skills::staging::stage_marketplace_skills)
//! 文档化的同步 `file_lock` 阻塞约束。
//!
//! [`resolve_settings`]: crate::settings::scope::resolve_settings

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use smcp::utils::path::{is_within, normalize_lexical};

use crate::mcp_clients::model::BundleId;
use crate::settings::redaction::{
    known_git_source_for_display, untrusted_name_for_display, REDACTED_GIT_SOURCE,
};
use crate::settings::schema::{is_valid_enabled_plugin_key, is_valid_marketplace_name};
use crate::settings::scope::EnvMap;
use crate::settings::store::{compose_known_marketplace_entry, MarketplaceEntryFields};
use crate::skills::home::{marketplace_skill_dir, SOURCE_MARKETPLACE};
use crate::skills::manifest::{marketplace_manifest_name, read_marketplace_manifest};
use crate::skills::registry::SkillRegistry;
use crate::skills::sources::{
    compare_marketplace_sources, marketplace_clone_url, MarketplaceSourceRelation,
};
use crate::skills::staging::{
    dir_resolves_within, external_plugin_dir, format_manifest_advisory, git_head_sha,
    git_remote_origin, is_git_repo_root, path_walk_within_root, read_manifest_at_head,
    refresh_marketplace_clone, same_source_url, stage_marketplace_skills_checked,
    validate_manifest_plugins_array, validate_marketplace_clone_offline_reuse,
    validate_marketplace_manifest_for_offline_reuse, KnownMarketplaceRecorder,
    MarketplaceStageOptions, MarketplaceStageOutcome, PathWalkError, DEFAULT_GIT_TIMEOUT,
    EXTERNAL_PLUGINS_NS,
};

// ===========================================================================
// 存储模型 + 接缝 / Store model + seam
// ===========================================================================
/// `known_marketplaces.json` 单条 marketplace 记录 / one known-marketplace entry。
///
/// 显式建模 reconciler 需读回的 `source`（sourceChanged 判定）与 `manifestNameBaseline`（#272 refresh
/// 改名检测 / #289 迁移依据）；其余字段（installLocation / commitSha / autoUpdate / lastUpdated 等）经
/// `extra` 透传保真，归 store（#67）拥有。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KnownMarketplaceEntry {
    /// marketplace git 源（`{type, url}`）；sourceChanged 判定依据 / the recorded git source。
    #[serde(default)]
    pub source: Value,
    /// 首次观测到的清单顶层 `name`（legacy 首次成功 refresh 记录；新 add 直接写注册名）。
    ///
    /// 仅作 refresh 改名检测与 #289 迁移依据，**不参与**注册名派生。
    #[serde(
        default,
        rename = "manifestNameBaseline",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_baseline"
    )]
    pub manifest_name_baseline: Option<String>,
    /// 其余字段透传（store 拥有）/ passthrough fields owned by the store。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// 容错反序列化 `manifestNameBaseline`：非字符串 / 非严格 kebab → `None` + WARN。
///
/// **不能让畸形基线导致整份 entry 反序列化失败**——[`coerce_known_marketplaces`]（store）对失败会整份
/// 回落空账本。WARN 不回显原始值（手编账本可能内嵌凭据）。
fn deserialize_optional_baseline<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(match raw {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if is_valid_marketplace_name(s.trim()) => Some(s.trim().to_string()),
        Some(_) => {
            tracing::warn!("known_marketplaces: invalid manifestNameBaseline ignored");
            None
        }
    })
}

/// `known_marketplaces.json` 全量 / the whole known-marketplaces file。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KnownMarketplaces {
    /// `name → entry`（内存内 IndexMap 保插入序；**文件 reload 经 serde_json Map 不保证原序**——不得把
    /// 该顺序当 SKILL 所有权仲裁依据，已装 plugin 的源优先）/ in-memory ordered records.
    #[serde(default)]
    pub marketplaces: IndexMap<String, KnownMarketplaceEntry>,
}

/// `installed_plugins.json` 单条安装记录 / one plugin install record。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InstalledPluginRecord {
    /// plugin 物化落点。删除策略：**仅当**位于该 plugin 独占外部 clone
    /// `<home>/marketplace/.plugins/<mp>/<plugin>` 内才删（`remove_plugin_install_path`）；相对源位于共享
    /// catalog clone 的路径保留，归 marketplace remove/prune 清理（#271）/ install path。
    #[serde(
        default,
        rename = "installPath",
        skip_serializing_if = "Option::is_none"
    )]
    pub install_path: Option<String>,
    /// plugin 声明依赖的 MCP server **bundle_id**（纯数组，无 name/provenance）/ declared MCP dependency bundle_ids。
    ///
    /// #139/D3：语义 = 「plugin 声明的 MCP 依赖」（依赖关系，非所有关系）。**不存 name**——防 drift（显式
    /// `bundleId` 的 server 改名后账本名即过期）；display 名从 `installPath` 实时解析。**不存 provenance**——
    /// 「字段降级但消费者没跟上」正是档④ 成因模式，删除才是可靠护栏。gc/uninstall 停摘名单经**回收判据**
    /// （无其他 plugin 依赖 ∧ 非用户声明）过滤后才 teardown。旧格式 `bundledMcpServers: ["<name>"]` 检测即
    /// 丢弃 + 从 `installedPlugins` 意图重建（见 [`rematerialize_missing_ledger_records`](super::recovery::rematerialize_missing_ledger_records)），**无 name→id 映射**。
    #[serde(default, rename = "mcpServers", skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<BundleId>,
    /// 其余字段透传（store 拥有）/ passthrough fields owned by the store。
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `installed_plugins.json` 全量 / the whole installed-plugins file。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstalledPlugins {
    /// `pid → 安装记录列表`（保物化顺序）/ ordered install records by plugin id。
    #[serde(default)]
    pub plugins: IndexMap<String, Vec<InstalledPluginRecord>>,
}

/// `installed_plugins_intent.json` 全量：**全局安装意图（权威）** / the global install-intent file。
///
/// v0.3.0（协议 §2.4）：install/uninstall 的权威写入入口。区别于 [`InstalledPlugins`] 账本——账本是
/// materialization 派生缓存（`installPath` / `bundledMcpServers` 等），可从本意图重建；本意图记「应装哪些」，
/// 是 boot 活跃集（= 已安装 ∧ 启用）中「已安装」维度的唯一权威来源。删账本无损、删本意图才真丢安装集。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPluginsIntent {
    /// 已安装 `<plugin>@<marketplace>` 集合（保序）/ ordered set of installed plugin ids。
    #[serde(default, rename = "installedPlugins")]
    pub installed_plugins: IndexSet<String>,
}

/// SKILL 治理存储接缝（#67 SET-04 实现真 store、#68 INT-01 注入）/ governance store seam。
///
/// reconciler 经本 trait 读/改两份账本，**不**自持久化（原子写 + 恢复归 #67）。同一对象经
/// [`as_recorder`](Self::as_recorder) 复用为 staging 的 [`KnownMarketplaceRecorder`]，保证 stage 写入
/// 与 reconcile 读回同一份 `known_marketplaces.json`。RMW 闭包同步执行（遵守 store 的 `file_lock` 约束）。
pub trait SkillGovernanceStore: KnownMarketplaceRecorder {
    /// 读取 `known_marketplaces.json` 快照 / Load a snapshot。
    fn load_known_marketplaces(&self) -> KnownMarketplaces;
    /// RMW 修改 `known_marketplaces.json` / Read-modify-write。
    fn update_known_marketplaces(&self, mutate: &mut dyn FnMut(&mut KnownMarketplaces));
    /// 可失败回读 `known_marketplaces.json`（#325 六次复审 🟡13：条件写回读必须 strict）。
    ///
    /// 默认委托 [`load_known_marketplaces`](Self::load_known_marketplaces)（兼容 fake/外部 store）；
    /// 文件式 store 覆写为 strict 读取：缺失 → 空，损坏/读取失败 → `Err`（不触发 `.corrupt` 改名）。
    fn try_load_known_marketplaces(
        &self,
    ) -> Result<KnownMarketplaces, crate::settings::store::SettingsStoreError> {
        Ok(self.load_known_marketplaces())
    }
    /// 可失败条件 RMW `known_marketplaces.json`（#325 六次复审 🟡13）。
    ///
    /// `work` 在锁内执行并返回 `persist`：`false` = 不落盘（如 Conflict/幂等分支）；文件式 store 覆写为
    /// 严格读（损坏 → `Err` 且不改名/不重写）+ 仅 `persist=true` 才原子写 + 失败返回 `Err`。
    /// 默认实现兼容 fake/外部 store（**非锁内原子**）：先在快照副本上运行 `work`；返回 `false` 直接
    /// `Ok` 且**不**调用 [`update_known_marketplaces`](Self::update_known_marketplaces)（避免无条件写盘 / loose
    /// recovery 读）；返回 `true` 再委托 update 重跑 `work`（若 store 未调用闭包 → `Err`）。真正锁内条件
    /// 写入由文件式 store 覆写。
    fn try_update_known_marketplaces(
        &self,
        work: &mut dyn FnMut(&mut KnownMarketplaces) -> bool,
    ) -> Result<(), crate::settings::store::SettingsStoreError> {
        let mut preview = self.load_known_marketplaces();
        if !work(&mut preview) {
            return Ok(());
        }
        let mut ran = false;
        self.update_known_marketplaces(&mut |data| {
            let _persist = work(data);
            ran = true;
        });
        if !ran {
            return Err(crate::settings::store::SettingsStoreError::Io {
                path: std::path::PathBuf::from("known_marketplaces.json"),
                source: std::io::Error::other("known_marketplaces update did not run"),
            });
        }
        Ok(())
    }
    /// 读取 `installed_plugins.json` 快照 / Load a snapshot。
    fn load_installed_plugins(&self) -> InstalledPlugins;
    /// 可失败回读 `installed_plugins.json`（破坏性操作回读确认用；#325 四次复审）。
    ///
    /// 默认委托 [`load_installed_plugins`](Self::load_installed_plugins)（向后兼容外部 store）；文件式
    /// [`FileSkillGovernanceStore`](crate::settings::store::FileSkillGovernanceStore) 覆写为 strict 读取：
    /// 文件缺失 → 空，损坏/读取失败 → `Err`（不把「账本不可读降级为空」误判为条目已消失）。
    fn try_load_installed_plugins(
        &self,
    ) -> Result<InstalledPlugins, crate::settings::store::SettingsStoreError> {
        Ok(self.load_installed_plugins())
    }
    /// RMW 修改 `installed_plugins.json` / Read-modify-write。
    fn update_installed_plugins(&self, mutate: &mut dyn FnMut(&mut InstalledPlugins));
    /// 事务式移除 `installed_plugins.json` 中的单个 pid（#325 五次复审 🟡6）。
    ///
    /// 默认实现（兼容外部 / fake store）：先 `update_installed_plugins`，再经
    /// [`try_load_installed_plugins`](Self::try_load_installed_plugins) 回读确认 pid 已消失；回读
    /// `Err` 或 pid 仍在 → 构造 `SettingsStoreError` 返回 `Err`（调用方 fail-closed，保留 SKILL / MCP）。
    /// 文件式 [`FileSkillGovernanceStore`](crate::settings::store::FileSkillGovernanceStore) 覆写为
    /// 严格锁内 RMW：损坏账本读取直接 `Err`（不触发损坏恢复改名 / 不改写为空文件）、写失败 `Err`、
    /// 成功后确认移除。
    fn try_remove_installed_plugin(
        &self,
        pid: &str,
    ) -> Result<(), crate::settings::store::SettingsStoreError> {
        let drop_pid = pid.to_string();
        self.update_installed_plugins(&mut |data| {
            data.plugins.shift_remove(&drop_pid);
        });
        let after = self.try_load_installed_plugins()?;
        if after.plugins.contains_key(pid) {
            return Err(crate::settings::store::SettingsStoreError::Io {
                path: std::path::PathBuf::from("installed_plugins.json"),
                source: std::io::Error::other("installed plugin entry still present after update"),
            });
        }
        Ok(())
    }
    /// 读取 `installed_plugins_intent.json`（全局安装意图，v0.3.0）快照 / Load the install-intent snapshot。
    ///
    /// **必需方法（#267 审查 🟡10）**：reconcile 的声明式 re-add 引用门依赖它 fail-closed；早期版本提供
    /// 「默认返回空」的实现，未覆写的外部 store 会让该守卫静默 fail-open。v0.5.1 起移除默认实现（公开
    /// trait 破坏面，见 release notes）——实现方必须给出真实安装意图快照。
    fn load_installed_plugins_intent(&self) -> InstalledPluginsIntent;
    /// 可失败回读 `installed_plugins_intent.json`（#325 六次复审 🟡9：CLI gc 严格预读）。
    ///
    /// 默认委托 [`load_installed_plugins_intent`](Self::load_installed_plugins_intent)；文件式 store 覆写为
    /// strict 读取：缺失 → 空，损坏/读取失败 → `Err`（不触发 `.corrupt` 备份/改名）。
    fn try_load_installed_plugins_intent(
        &self,
    ) -> Result<InstalledPluginsIntent, crate::settings::store::SettingsStoreError> {
        Ok(self.load_installed_plugins_intent())
    }
    /// RMW 修改 `installed_plugins_intent.json` / Read-modify-write the install intent。默认 no-op（见上）。
    fn update_installed_plugins_intent(
        &self,
        _mutate: &mut dyn FnMut(&mut InstalledPluginsIntent),
    ) {
    }
    /// 向上转型为 staging 记录器（避免依赖 trait upcasting 语言特性）/ upcast to the staging recorder。
    fn as_recorder(&self) -> &dyn KnownMarketplaceRecorder;
}

/// bundled MCP server 停摘回调接缝（真正接线由 computer.py 集成承担，本模块只触发）/ MCP teardown seam。
#[async_trait::async_trait]
pub trait McpTeardown: Send + Sync {
    /// 停止 / 摘除给定 bundled MCP server（按 **bundle_id** 寻址）/ Tear down by bundle_id。
    ///
    /// #139/R4：由 `Vec<String>`（name）改 `Vec<BundleId>`——第二条 name 停摘链收口；同名两 server 精确停摘。
    async fn teardown(&self, servers: Vec<BundleId>);
}

// ===========================================================================
// 对账报告 + 选项 / Reconcile report + options
// ===========================================================================
/// 一次 [`reconcile`] 的结果（镜像 CC reconcile 返回；**无 removed** —— additive-only）/ Reconcile report。
///
/// 各 marketplace 名互斥地归入 installed / updated / up_to_date / failed / skipped 之一；
/// `registered_skills` 汇总本次成功注册 / 刷新的全部 SKILL 名（供 watcher / emit diff）。
///
/// `failed` 是一个并集：clone/pull 失败（降级）**或** §5.14 validation 拒绝（同名不同源 / 声明 source 不可
/// 克隆 / refresh 改名 / 声明式 re-add 悬挂引用 / #325 账本缺失 rebind 校验失败；旧注册保留、不降级）；
/// 后者 reason 只在 ERROR 日志的结构化字段中（`marketplace_source_conflict` / `marketplace_source_unusable` /
/// `marketplace_manifest_name_changed` / `_name_missing` / `_name_invalid` / `_manifest_unreadable` /
/// `marketplace_dangling_references` / `marketplace_ledger_rebind_source_mismatch` /
/// `marketplace_ledger_rebind_unavailable` / `marketplace_ledger_rebind_manifest_invalid` /
/// `marketplace_ledger_rebind_conflict` / `marketplace_ledger_rebind_clone_changed` /
/// `marketplace_ledger_rebind_persist_failed` / `marketplace_offline_baseline_persist_failed`），本结构不加字段以保 API 稳定。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// 本次新 clone 的 marketplace / newly cloned。
    pub installed: Vec<String>,
    /// autoUpdate / 显式 refresh 的刷新 / updated（source 冲突 / 改名拒绝项不 pull，见 [`reconcile`]）。
    pub updated: Vec<String>,
    /// 声明且已在、未刷新 / declared and present, not refreshed。
    pub up_to_date: Vec<String>,
    /// 本次**声明但未应用**的 marketplace，两类原因并列：① clone/pull 失败（可重试，已降级）；
    /// ② §5.14 validation 拒绝（**不可重试**：同名不同源 / 声明 source 不可克隆 / refresh 改名 /
    /// 声明式 re-add 悬挂安装意图；旧注册、旧内容、旧能力保持 active、**不**降级）。② 的 reason 只在
    /// ERROR 日志的结构化字段中。
    ///
    /// 调用方 MUST NOT 把本列表当作「该 marketplace 的旧注册已失效」：② 的旧注册仍 active（**前提**：调用方
    /// 传入的 `SkillRegistry` 已含旧物化，或启动时已先跑 recovery——拒绝分支不 stage，空 Registry 下旧 SKILL
    /// 不会出现）；也 MUST NOT 对 ② 做无界重试（须先修配置并显式 remove + re-add / 迁移）。
    /// / declared but not applied: clone failure (retryable, degraded) or §5.14 validation rejection
    /// (source conflict / rename / dangling re-add; old registration stays active only if the caller supplied
    /// the existing Registry or ran recovery first — the rejection path never stages).
    pub failed: Vec<String>,
    /// 预留（trust 门控落 #68 / strict 延后）/ reserved。§5.14 拒绝 MUST NOT 占用本桶。
    pub skipped: Vec<String>,
    /// 本次成功注册 / 刷新的全部 SKILL 名 / all registered skill names。
    pub registered_skills: Vec<String>,
}

/// [`reconcile`] 选项 / reconcile options。
#[derive(Default)]
pub struct ReconcileOptions<'a> {
    /// git 子进程 / 物化文件路径解析环境（`None` → 进程环境）/ git env。
    pub env: Option<&'a EnvMap>,
    /// `true` = 显式 sync：对**全部**已存在 clone 走守卫 refresh（不止 autoUpdate 项）；仍 additive-only。
    /// 声明面 source 与账本冲突的项**不** pull（§5.14 拒绝优先）；来料清单改名在提交前拒绝（#267）。
    pub refresh: bool,
    /// 单次 git 操作超时（`None` → [`DEFAULT_GIT_TIMEOUT`]）/ per-op git timeout。
    pub timeout: Option<Duration>,
}

// ===========================================================================
// 声明视图提取 / Declared-view extraction
// ===========================================================================
/// 从单一声明视图取合法 marketplace 声明 / Extract valid marketplace declarations（保声明顺序）。
///
/// 跳过非法名（非 strict-kebab）/ 非对象条目（记 WARN）；返回 `(name, decl)` 列表。
///
/// `pub(crate)`：boot 恢复（[`recover_marketplace_skills`](crate::settings::recovery::recover_marketplace_skills)）
/// 复用同一提取器做 §5.14 声明面换源检测，保证与 [`reconcile`] 同形（#295）。
pub(crate) fn declared_marketplaces(
    declared: &Map<String, Value>,
) -> Vec<(String, Map<String, Value>)> {
    let Some(Value::Object(raw)) = declared.get("extraKnownMarketplaces") else {
        return Vec::new();
    };
    let mut out: Vec<(String, Map<String, Value>)> = Vec::new();
    for (name, decl) in raw {
        if !is_valid_marketplace_name(name) {
            tracing::warn!(
                marketplace = %name,
                "reconcile: invalid marketplace name in extraKnownMarketplaces, skipped"
            );
            continue;
        }
        let Value::Object(decl_obj) = decl else {
            tracing::warn!(
                marketplace = %name,
                "reconcile: marketplace declaration is not an object, skipped"
            );
            continue;
        };
        out.push((name.clone(), decl_obj.clone()));
    }
    out
}

/// 单一声明视图里全部合法 marketplace 名 / All valid declared marketplace names（供孤儿判定）。
pub fn declared_marketplace_names(declared: &Map<String, Value>) -> HashSet<String> {
    declared_marketplaces(declared)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// 所有**声明过**的 plugin id（`<plugin>@<mp>`，含 `false` 禁用项）/ All declared plugin ids。
///
/// 用于孤儿判定——`false` = 声明禁用（**非**孤儿），仅 key 完全缺失才算孤儿。
pub fn declared_plugin_ids(declared: &Map<String, Value>) -> HashSet<String> {
    let Some(Value::Object(raw)) = declared.get("enabledPlugins") else {
        return HashSet::new();
    };
    raw.keys()
        .filter(|k| is_valid_enabled_plugin_key(k))
        .cloned()
        .collect()
}

/// 指向某 marketplace 名的意图引用 id 集（`installedPlugins` intent ∪ `enabledPlugins` 键）/
/// Intent reference ids bound to a marketplace name.
///
/// 协议 §5.14 remove/re-add 守卫的**单一匹配权威**：`<plugin>@<name>` 不论 `enabledPlugins` 值为
/// `true` / `false` 都算意图引用（fail-closed）；空 plugin 段（`@name`）不算引用。返回**原始 id**
/// （排序去重），展示层由调用方经 [`untrusted_name_for_display`](crate::settings::redaction::untrusted_name_for_display)
/// 脱敏——本函数不做展示归一化。
///
/// `enabled_plugins` 传 `enabledPlugins` 的原始 `Value`（非对象 → 仅 intent 源）。
pub(crate) fn intent_reference_ids(
    name: &str,
    intent: &InstalledPluginsIntent,
    enabled_plugins: Option<&Value>,
) -> Vec<String> {
    let suffix = format!("@{name}");
    let mut refs: Vec<String> = intent
        .installed_plugins
        .iter()
        .filter(|id| id.len() > suffix.len() && id.ends_with(&suffix))
        .cloned()
        .collect();
    if let Some(Value::Object(map)) = enabled_plugins {
        for key in map.keys() {
            if key.len() > suffix.len() && key.ends_with(&suffix) && !refs.iter().any(|r| r == key)
            {
                refs.push(key.clone());
            }
        }
    }
    refs.sort();
    refs.dedup();
    refs
}

/// 某 marketplace 下**启用**（`true`）的 plugin 名集合 / Enabled (`true`) plugin names for a marketplace。
///
/// `enabledPlugins` key 形如 `<plugin>@<mp>`；返回去掉 `@<mp>` 后缀的 `<plugin>` 集合，作
/// [`stage_marketplace_skills`](crate::skills::staging::stage_marketplace_skills) 的 plugin_filter（缺启用项
/// → 空集：reconciler 仍调用 stage → 仅 clone catalog、不注册 SKILL；CLI `rebuild_registry` 对空集
/// marketplace 直接跳过不 clone，两者按调用方语义区分）。
fn enabled_plugin_names_for(marketplace: &str, declared: &Map<String, Value>) -> HashSet<String> {
    let enabled = match declared.get("enabledPlugins") {
        Some(Value::Object(map)) => Some(map),
        _ => None,
    };
    crate::settings::schema::enabled_plugin_names_for_marketplace(marketplace, enabled)
}

// ===========================================================================
// 安全删除 / Guarded removal
// ===========================================================================
/// [`safe_rmtree`] 的安全预检：`true` = 路径位于 `home` 内、现有祖先/自身各段均非符号链接，且
/// （若存在）解析后仍等于 `canonicalize(home)/词法相对`；路径不存在时同样先验证既有前缀再返回 `true`。
///
/// #325：`NotFound` 不得早于 containment/symlink 守卫返回——祖先为逃逸/悬空 symlink 时叶子即使
/// 不存在也必须拒绝（`false`）；盘外不存在的路径同样 `false`。
///
/// #325 五次复审 🟡13：逐段遍历实现与 staging `dir_resolves_within` 共享 [`path_walk_within_root`]
/// （删除预检要求 `home` 必存在、叶子若存在必须是目录），避免两份守卫漂移。
///
/// **已知竞态限制（非阻塞，有意保留）**：预检（本函数）与后续 `remove_dir_all` 是两个独立窗口——
/// 并发进程若在两者之间把路径段替换为符号链接/移到别处，预检结论可能过期（TOCTOU）。本单不采用
/// fd-based（`openat`/`O_NOFOLLOW`）重写，与 Python `_safe_rmtree` 保持同一限制；单用户本机场景下
/// 由调用方串行文件锁 + 路径语义缓解，安全敏感场景需另行加固。
pub(crate) fn removal_path_is_safe(path: &Path, home: &Path) -> bool {
    match path_walk_within_root(path, home, false, false) {
        Ok(()) => true,
        Err(error) => {
            match error {
                PathWalkError::OutsideRoot
                | PathWalkError::CanonicalizeMismatch
                | PathWalkError::RootUnresolvable => {
                    tracing::error!(
                        path = %path.display(),
                        home = %home.display(),
                        "reconcile: refusing to remove path outside SKILL Home"
                    );
                }
                PathWalkError::SymlinkComponent => {
                    tracing::error!(
                        path = %path.display(),
                        "reconcile: refusing to remove symlink or path containing symlinked component"
                    );
                }
                PathWalkError::NonDirectoryComponent => {
                    tracing::warn!(
                        path = %path.display(),
                        "reconcile: refusing to remove non-directory path"
                    );
                }
                PathWalkError::StatFailed => {
                    tracing::warn!(
                        path = %path.display(),
                        "reconcile: failed to stat path; refusing removal"
                    );
                }
            }
            false
        }
    }
}

/// 仅当 `path`（**解析符号链接后**）位于 SKILL Home 内才递归删除 / rmtree only within SKILL Home。
///
/// 删除 `path`（必须位于 `home` 内且**不经任何符号链接**）。返回 `bool`：`true` = 路径已不存在
/// （本就缺失或删除成功）；`false` = 拒绝或失败（越界 / 符号链接 / 中间段 symlink / stat 或 IO 失败）。
///
/// #325：返回值供 [`prune_marketplaces`] 在删除失败时**保留账本条目与 SKILL**（原实现吞错导致账本与
/// 磁盘脱节）。安全判定先经 [`removal_path_is_safe`]（词法相对 + 逐段无 symlink + 双侧 canonicalize
/// 包含/相等守卫；`NotFound` 也只在守卫通过后才当 no-op），对齐 Python `_safe_rmtree`：
/// - `NotFound` 的叶子不会绕过守卫：祖先为逃逸/悬空 symlink 时即使叶子缺失也返回 `false`；
/// - 末段 symlink / 中间路径段 symlink（即使仍指向 Home 内，如 `.plugins -> shared`）一律拒删；
/// - 其它 stat 错误（如 ENOTDIR）→ `false`。
///
/// **已知竞态限制**：预检（[`removal_path_is_safe`]）+ 末段复核与 `remove_dir_all` 之间存在双窗口
/// TOCTOU；本实现不做 fd-based 重写，与 Python `_safe_rmtree` 同限制（见 [`removal_path_is_safe`]）。
pub(crate) fn safe_rmtree(path: &Path, home: &Path) -> bool {
    if !removal_path_is_safe(path, home) {
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "reconcile: failed to stat path; refusing removal"
            );
            return false;
        }
        Ok(meta) if meta.file_type().is_symlink() => {
            tracing::error!(
                path = %path.display(),
                "reconcile: refusing to remove symlink"
            );
            return false;
        }
        Ok(_) => {}
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "reconcile: failed to remove");
            false
        }
    }
}

/// `installPath` 是否位于该 plugin 独占的外部 clone `<home>/marketplace/.plugins/<mp>/<plugin>`
/// （含 `git-subdir` 的后代子目录）/ whether installPath lives in the plugin-exclusive external clone。
///
/// 供删除谓词与 uninstall 的「剩余 scope 是否仍引用该 clone」判定共用。以词法匹配为主（[`is_within`]
/// 分量级 + `..` 折叠），并接受 canonical/lexical 形态等价（#325：账本可能存 canonical `installPath`，
/// 而 home 是 lexical symlink 别名，如 macOS `/var`→`/private/var`）；路径可能已不存在，故额外做
/// 双向 canonicalize 回退。空/非法 marketplace 或 plugin 名（含 gc 中无 `@` 的 pid）→ `false`
/// （无法识别独占根，保守保留，漏删优于误删）。
pub(crate) fn is_external_plugin_install_path(
    install_path: &Path,
    home: &Path,
    marketplace: &str,
    plugin: &str,
) -> bool {
    if install_path.as_os_str().is_empty()
        || !is_valid_marketplace_name(marketplace)
        || !is_valid_marketplace_name(plugin)
    {
        return false;
    }
    let expected = normalize_lexical(&external_plugin_dir(home, marketplace, plugin));
    let install_norm = normalize_lexical(install_path);
    if is_within(&install_norm, &expected) {
        return true;
    }
    if let Ok(real_home) = std::fs::canonicalize(home) {
        let canonical_expected = real_home
            .join(SOURCE_MARKETPLACE)
            .join(EXTERNAL_PLUGINS_NS)
            .join(marketplace)
            .join(plugin);
        if is_within(&install_norm, &canonical_expected) {
            return true;
        }
        if canonicalize_with_missing_tail(install_path)
            .is_some_and(|real_install| is_within(&real_install, &canonical_expected))
        {
            return true;
        }
    }
    false
}

/// #325 七次复审 🟡11：canonicalize `path`，缺失叶子时由最深已存在祖先 canonicalize 后拼回剩余段
/// （统一 canonical home + lexical missing path / lexical home + canonical missing path 比较）。
fn canonicalize_with_missing_tail(path: &Path) -> Option<std::path::PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Some(normalize_lexical(&real));
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        let name = cur.file_name()?.to_os_string();
        suffix.push(name);
        if !cur.pop() {
            return None;
        }
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut out = normalize_lexical(&real);
            for seg in suffix.iter().rev() {
                out.push(seg);
            }
            return Some(out);
        }
        if cur.as_os_str().is_empty() {
            return None;
        }
    }
}

/// [`remove_plugin_install_path`] 的结果（#325：区分「非独占保留」与「删除失败」）/ removal outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallPathRemoval {
    /// 非该 plugin 独占的外部 clone（共享 catalog / 无关路径）：保留。
    NotExclusive,
    /// 独占外部 clone 已删除（或本就不存在）。
    Removed,
    /// 越界 / 符号链接逃逸 / IO 失败：残留树仍在（调用方应告警，不得视为已清理）。
    Failed,
}

/// 按 plugin 文件归属删除 `installPath`：**仅**当其位于该 plugin 独占的外部 clone
/// `<home>/marketplace/.plugins/<mp>/<plugin>`（含 `git-subdir` 的后代子目录）时，删除**整个 clone 根**
/// 并返回 [`InstallPathRemoval::Removed`]；非独占路径保留并返回 [`InstallPathRemoval::NotExclusive`]
/// （#271 方案 A）；删除失败返回 [`InstallPathRemoval::Failed`]（#325，残留树仍在）。
///
/// 相对源（`source: "./plugins/x"`）的 `installPath` 落在**共享 catalog clone** `<home>/marketplace/<mp>/...`：
/// 该树是 marketplace 级缓存——兄弟插件、剩余 scope 与重装都依赖它，归 marketplace remove/prune/gc 清理，
/// uninstall / plugin-gc MUST NOT 删除。
///
/// 实际删除仍由 [`safe_rmtree`] 的符号链接/Home 包含守卫兜底（磁盘上 ext root 为 symlink 时拒删 → `Failed`）。
pub(crate) fn remove_plugin_install_path(
    install_path: &Path,
    home: &Path,
    marketplace: &str,
    plugin: &str,
) -> InstallPathRemoval {
    if !is_external_plugin_install_path(install_path, home, marketplace, plugin) {
        tracing::debug!(
            path = %crate::settings::redaction::sanitize_source_path(&install_path.to_string_lossy()),
            marketplace,
            plugin,
            "keeping installPath (shared marketplace catalog / non-exclusive path)"
        );
        return InstallPathRemoval::NotExclusive;
    }
    if safe_rmtree(&external_plugin_dir(home, marketplace, plugin), home) {
        InstallPathRemoval::Removed
    } else {
        InstallPathRemoval::Failed
    }
}

/// 从 Registry 注销某 marketplace（可选限定单 plugin）的 SKILL / Unregister a marketplace's SKILLs。
///
/// 按 `A2CSkillRef.source == "marketplace:<mp>"` 反查（marketplace SKILL name 形如 `<plugin>:<skill>`，
/// `plugin` 给定时再按 `<plugin>:` 前缀过滤）。**含孤儿**：installed_disabled plugin 的 SKILL 在 Registry
/// 中保留为 orphan（不投影但占名），prune / gc（显式删除入口）时必须一并注销，否则同名跨源守卫会阻止换源。
/// **§5.14 同名不同源拒绝路径 MUST NOT 调用本函数**——旧注册的 SKILL（含孤儿）必须保持可用。
pub(crate) fn unregister_marketplace_skills(
    registry: &mut SkillRegistry,
    marketplace: &str,
    plugin: Option<&str>,
) {
    let want_source = format!("{SOURCE_MARKETPLACE}:{marketplace}");
    let prefix = plugin.map(|p| format!("{p}:"));
    let names = registry.names_for_source(&want_source, prefix.as_deref().unwrap_or(""), true);
    for name in names {
        registry.unregister(&name);
    }
    // #275：注销该源（或该 plugin×源）后，相关跨源冲突记录随之失效，避免后续 add/refresh 重发 stale 诊断。
    let conflict_prefix = prefix.unwrap_or_default();
    registry.clear_source_conflicts_where(|c| {
        c.name.starts_with(&conflict_prefix)
            && (c.kept_source == want_source || c.rejected_source == want_source)
    });
}

// ===========================================================================
// 启动对账（additive-only）/ Startup reconcile (additive-only)
// ===========================================================================
/// 「同名不同源」拒绝的稳定 reason 字段值（MUST NOT 复用为 `skipped`）。
///
/// `pub(crate)`：boot 恢复的声明面换源检测（#295）用同一 reason 值，两条路径日志可统一检索。
/// 日志级别不同：`reconcile()` = ERROR（拒绝注册尝试）/ boot recovery = WARN（声明变更被拒、
/// 旧能力仍按注册源恢复、不降级）。
pub(crate) const REASON_SOURCE_CONFLICT: &str = "marketplace_source_conflict";

/// 已注册名对应的声明 source 不可用时的 fail-closed reason。
///
/// **仅**用于「注册与声明的 source 精确同形（`Value` 相等）且不可克隆」——此时不是换源尝试，而是无法
/// 证明同源（§5.14「无法确定时 MUST fail-closed」）。不同 URL（即使声明侧不可用）仍归
/// [`REASON_SOURCE_CONFLICT`]（换源语义优先）。
const REASON_SOURCE_UNUSABLE: &str = "marketplace_source_unusable";

/// 账本+clone 均缺失时仍存在 `installedPlugins` 意图引用（§5.14 remove/re-add 守卫）/ dangling refs。
pub(crate) const REASON_DANGLING_REFERENCES: &str = "marketplace_dangling_references";

/// 账本缺失 + clone 存在时，clone 的 `origin` 与声明源无法证明同源（#325 rebind fail-closed）。
const REASON_LEDGER_REBIND_SOURCE_MISMATCH: &str = "marketplace_ledger_rebind_source_mismatch";

/// 账本缺失 + clone 存在时，clone 的 `origin` 不可读（非 git 目录 / git 失败；#325 fail-closed）。
const REASON_LEDGER_REBIND_UNAVAILABLE: &str = "marketplace_ledger_rebind_unavailable";

/// 账本缺失 + clone 存在时，clone 的清单缺失/不可读/顶层 `name` 非法（#325 fail-closed：
/// 无法钉住 `manifestNameBaseline` 时不 rebind，避免丢失 #272 改名守卫）。
const REASON_LEDGER_REBIND_MANIFEST_INVALID: &str = "marketplace_ledger_rebind_manifest_invalid";

/// rebind 落账时并发出现冲突账本条目（不同源或 baseline 不一致；#325 fail-closed，不覆盖既有条目）。
const REASON_LEDGER_REBIND_CONFLICT: &str = "marketplace_ledger_rebind_conflict";

/// rebind 落账前重验发现 clone 状态（仓库根 / origin / HEAD / 清单名）已变化（#325 fail-closed）。
const REASON_LEDGER_REBIND_CLONE_CHANGED: &str = "marketplace_ledger_rebind_clone_changed";

/// rebind 经 `update_known_marketplaces` 落账后回读校验失败（写失败 / 存储丢弃条目；#325 不冒成功）。
const REASON_LEDGER_REBIND_PERSIST_FAILED: &str = "marketplace_ledger_rebind_persist_failed";

/// 离线复用（全部 baseline 形态：None/Some）持久化账本元数据 + applied baseline 失败/冲突/回读不一致
/// /落账前 clone 变化（#325 不冒成功，fail-closed）。
const REASON_OFFLINE_BASELINE_PERSIST_FAILED: &str = "marketplace_offline_baseline_persist_failed";

/// marketplace source Value → 安全展示值（冲突报告 / 日志展示面）。
///
/// 只取 `url` 子字段并经 [`known_git_source_for_display`]（展示面单一权威）脱敏：userinfo /
/// query / fragment 一律移除，**scp-like → `host:path`**（#327 收敛 #295 占位符限制；与
/// marketplace list/info/add 展示一致），畸形或凭据形态 → [`REDACTED_GIT_SOURCE`] fail-closed；
/// 非对象或缺 `url` 同样占位。**不可**对整个 JSON 文本做 `redact_git_urls_in_text`：token 以空白
/// 划分，尾随 `"}` 会并入 URL 破坏展示。
///
/// `pub(crate)`：boot 恢复的声明面换源报告（#295）复用同一脱敏边界。
pub(crate) fn source_for_log(source: &Value) -> String {
    source
        .get("url")
        .and_then(Value::as_str)
        .map(known_git_source_for_display)
        .unwrap_or_else(|| REDACTED_GIT_SOURCE.to_string())
}

/// 声明 source 相对已注册 source 的 §5.14 拒绝判定：`Some(reason)` = 拒绝，`None` = 可继续。
///
/// 同源判定与 #272 注册面统一为 [`compare_marketplace_sources`]（仅 `Same` 才算同源；写法不同 /
/// 形态非法 = `Unverifiable` → fail-closed）。reason 保持 #294 安全语义：
/// - 两侧**精确同形**（`Value` 相等）且声明不可克隆 → [`REASON_SOURCE_UNUSABLE`]（非换源，无法证明同源）；
/// - 其余拒绝（不同 URL / 不同写法 / 单侧不可用）→ [`REASON_SOURCE_CONFLICT`]（换源尝试优先）。
pub(crate) fn marketplace_source_rejection(
    registered: &Value,
    declared: &Value,
) -> Option<&'static str> {
    let unusable = marketplace_clone_url(declared).is_err();
    let same_shaped_unusable = unusable && registered == declared;
    let conflict =
        compare_marketplace_sources(registered, declared) != MarketplaceSourceRelation::Same;
    if same_shaped_unusable {
        Some(REASON_SOURCE_UNUSABLE)
    } else if conflict || unusable {
        Some(REASON_SOURCE_CONFLICT)
    } else {
        None
    }
}

/// #325：账本缺失但 clone 存在时的 rebind 计划（尚未写账本，成功后由 [`reconcile`] 统一落账）。
#[derive(Debug)]
struct RebindPlan {
    /// 落账的规范化声明源（`{type:"git", url}`；与 clone origin 可证明等价，且与后续声明可比较）。
    source: Value,
    /// 计划时 clone 的 `origin` URL（落账前重验必须未变）。
    origin: String,
    /// 计划时 clone 的 `HEAD` sha（离线路径落账前重验必须未变；`commitSha` 写入值）。
    head_sha: String,
    /// 从 clone **HEAD 提交**清单读取的顶层名（`manifestNameBaseline`），保住 #272 refresh 改名守卫。
    baseline: String,
}

/// #325：rebind 条件写入结果 / conditional rebind write outcome。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebindWriteState {
    /// 账本无条目 → 本次插入。
    Inserted,
    /// 并发落账已存在同源且 baseline 一致的条目 → 不覆盖（幂等）。
    AlreadyConsistent,
    /// 存在不同源或 baseline 不一致的条目 → fail-closed 不覆盖。
    Conflict,
}

/// #325：校验「账本缺失 + clone 存在」的 rebind 前提，返回落账计划（**不写账本**）。
///
/// - `clone_dir` 自身非 git 仓库根（父级仓库发现）/ `origin` 不可读 / `HEAD` 不可读
///   → `marketplace_ledger_rebind_unavailable`；
/// - 声明源不可克隆，或与 clone origin 无法证明同源（同源判定 = SDK 既有 `same_source_url`（SSH↔HTTPS
///   回退等价）+ `compare_marketplace_sources`（简写展开逐字相等））→ `marketplace_ledger_rebind_source_mismatch`；
/// - clone **HEAD 提交**清单缺失/不可读/`plugins` 非数组/顶层 `name` 非法，或工作树清单不可读/与 HEAD
///   不一致（脏工作树）→ `marketplace_ledger_rebind_manifest_invalid`（baseline 必须来自 HEAD，保住改名守卫）。
///
/// 任一失败 → 调用方 fail-closed（不 stage、不写账本、不动 clone/registry）。不触发 fetch/pull。
async fn plan_missing_ledger_rebind(
    clone_dir: &Path,
    home: &Path,
    declared_source: &Value,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<RebindPlan, (&'static str, String)> {
    // 二次复审：clone 解析后必须仍位于期望边界 `<home>/...`（拒绝中间路径段 symlink 逃逸）。
    if !dir_resolves_within(clone_dir, home) {
        return Err((
            REASON_LEDGER_REBIND_UNAVAILABLE,
            "clone directory escapes SKILL Home".to_string(),
        ));
    }
    // #325 🔴1：clone 自身必须是 git 仓库根——否则 git 会向父目录发现仓库，把父仓库的 origin/HEAD
    // 当成 clone 自己的（同源/身份校验被绕过）。
    if !is_git_repo_root(clone_dir, timeout, env).await {
        return Err((
            REASON_LEDGER_REBIND_UNAVAILABLE,
            "clone directory is not a git repository root".to_string(),
        ));
    }
    let Some(origin) = git_remote_origin(clone_dir, timeout, env).await else {
        return Err((
            REASON_LEDGER_REBIND_UNAVAILABLE,
            "clone origin is unreadable".to_string(),
        ));
    };
    let Ok(declared_url) = marketplace_clone_url(declared_source) else {
        return Err((
            REASON_LEDGER_REBIND_SOURCE_MISMATCH,
            format!(
                "declared source is not a cloneable git source: {}",
                source_for_log(declared_source)
            ),
        ));
    };
    let mut normalized = Map::new();
    normalized.insert("type".to_string(), Value::String("git".to_string()));
    normalized.insert("url".to_string(), Value::String(declared_url.clone()));
    let declared_normalized = Value::Object(normalized);
    let mut origin_obj = Map::new();
    origin_obj.insert("type".to_string(), Value::String("git".to_string()));
    origin_obj.insert("url".to_string(), Value::String(origin.clone()));
    let origin_source = Value::Object(origin_obj);
    let same_source = same_source_url(&declared_url, &origin)
        || compare_marketplace_sources(&origin_source, declared_source)
            == MarketplaceSourceRelation::Same;
    if !same_source {
        return Err((
            REASON_LEDGER_REBIND_SOURCE_MISMATCH,
            format!(
                "clone_origin={} declared={}",
                source_for_log(&origin_source),
                source_for_log(declared_source)
            ),
        ));
    }
    let Some(head_sha) = git_head_sha(clone_dir, timeout, env).await else {
        return Err((
            REASON_LEDGER_REBIND_UNAVAILABLE,
            "clone HEAD is unreadable".to_string(),
        ));
    };
    // #325 🟡5：baseline 必须来自已提交的 HEAD 清单（工作树可能被脏改）。
    let (head_manifest, head_present) = read_manifest_at_head(clone_dir, timeout, env)
        .await
        .map_err(|e| {
            (
                REASON_LEDGER_REBIND_MANIFEST_INVALID,
                format!("clone HEAD manifest unreadable: {e}"),
            )
        })?;
    let Some(head_manifest) = head_manifest else {
        return Err((
            REASON_LEDGER_REBIND_MANIFEST_INVALID,
            format!("clone HEAD manifest missing (present={head_present})"),
        ));
    };
    if validate_manifest_plugins_array(&head_manifest).is_err() {
        return Err((
            REASON_LEDGER_REBIND_MANIFEST_INVALID,
            "clone HEAD manifest 'plugins' is not an array".to_string(),
        ));
    }
    let baseline = marketplace_manifest_name(&head_manifest).map_err(|e| {
        (
            REASON_LEDGER_REBIND_MANIFEST_INVALID,
            format!("clone HEAD manifest top-level name invalid: {e:?}"),
        )
    })?;
    // 离线 stage 复用读的是工作树清单：工作树必须可读且与 HEAD 一致（脏工作树 fail-closed）。
    let worktree_manifest = read_marketplace_manifest(clone_dir).map_err(|e| {
        (
            REASON_LEDGER_REBIND_MANIFEST_INVALID,
            format!("clone worktree manifest unreadable: {e}"),
        )
    })?;
    if worktree_manifest != head_manifest {
        return Err((
            REASON_LEDGER_REBIND_MANIFEST_INVALID,
            "clone worktree manifest differs from HEAD".to_string(),
        ));
    }
    Ok(RebindPlan {
        source: declared_normalized,
        origin,
        head_sha,
        baseline,
    })
}

/// #325：rebind 落账前重验 clone 状态未变（边界内仓库根 / origin / 离线路径 HEAD / 清单名与内容），
/// 返回当前 HEAD sha。
///
/// `allow_head_change = true` 仅用于本流程刚执行过守卫 refresh 且确实提交了新内容（HEAD 可能合法前进）；
/// 离线路径要求 HEAD 与计划时完全一致（并发改动 fail-closed）。
///
/// 二次复审：除顶层 `name` 外，还要求工作树清单与 **HEAD 清单完全一致且 `plugins` 为数组**——并发仅篡改
/// 工作树 `plugins`（name 不变）会在计划后被拒绝，避免注册篡改内容却写 HEAD commitSha。
async fn verify_rebind_clone_state(
    clone_dir: &Path,
    home: &Path,
    plan: &RebindPlan,
    allow_head_change: bool,
    expected_head: Option<&str>,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<String, (&'static str, String)> {
    if !dir_resolves_within(clone_dir, home) {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone directory escapes SKILL Home during rebind".to_string(),
        ));
    }
    if !is_git_repo_root(clone_dir, timeout, env).await {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone is no longer a git repository root".to_string(),
        ));
    }
    match git_remote_origin(clone_dir, timeout, env).await {
        Some(origin) if origin == plan.origin => {}
        _ => {
            return Err((
                REASON_LEDGER_REBIND_CLONE_CHANGED,
                "clone origin changed during rebind".to_string(),
            ))
        }
    }
    let Some(head) = git_head_sha(clone_dir, timeout, env).await else {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone HEAD unreadable during rebind".to_string(),
        ));
    };
    if allow_head_change {
        // 四次复审：refresh 路径必须把当前 HEAD 绑定到本次校验/物化的 commit_sha（缺失或不一致 →
        // 并发 HEAD 前进，拒绝并回滚 registry）；不再无条件允许 HEAD 变化。
        match expected_head {
            Some(sha) if head == sha => {}
            _ => {
                return Err((
                    REASON_LEDGER_REBIND_CLONE_CHANGED,
                    "clone HEAD differs from validated/materialized commit during rebind"
                        .to_string(),
                ))
            }
        }
    } else if head != plan.head_sha {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone HEAD changed during rebind".to_string(),
        ));
    }
    let worktree_manifest = read_marketplace_manifest(clone_dir).map_err(|e| {
        (
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            format!("clone manifest unreadable during rebind: {e}"),
        )
    })?;
    if validate_manifest_plugins_array(&worktree_manifest).is_err() {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone worktree manifest 'plugins' is not an array during rebind".to_string(),
        ));
    }
    let name = marketplace_manifest_name(&worktree_manifest).map_err(|e| {
        (
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            format!("clone manifest name invalid during rebind: {e:?}"),
        )
    })?;
    if name != plan.baseline {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone manifest name changed during rebind".to_string(),
        ));
    }
    let (head_manifest, _present) = read_manifest_at_head(clone_dir, timeout, env)
        .await
        .map_err(|e| {
            (
                REASON_LEDGER_REBIND_CLONE_CHANGED,
                format!("clone HEAD manifest unreadable during rebind: {e}"),
            )
        })?;
    let Some(head_manifest) = head_manifest else {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone HEAD manifest missing during rebind".to_string(),
        ));
    };
    if validate_manifest_plugins_array(&head_manifest).is_err() {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone HEAD manifest 'plugins' is not an array during rebind".to_string(),
        ));
    }
    if worktree_manifest != head_manifest {
        return Err((
            REASON_LEDGER_REBIND_CLONE_CHANGED,
            "clone worktree manifest differs from HEAD during rebind".to_string(),
        ));
    }
    Ok(head)
}

/// #325：离线复用（全部 baseline 形态）持久化账本元数据与应用基线（单次锁内条件 RMW）。
///
/// 五次复审：所有 offline 分支 stage 均不传 recorder，stage 成功后经必需 trait 方法
/// `update_known_marketplaces` 在锁内条件写入——要求账本条目存在、source 与声明源 §5.14 同源、当前
/// baseline == reconcile 快照 baseline（`Some(b)` 或 `None`；legacy 快照 None 时并发已落同 observed
/// baseline 视为幂等不覆盖）；闭包用 [`compose_known_marketplace_entry`] 写 installLocation/commitSha/
/// autoUpdate/lastUpdated + applied_baseline（保留未知键）并带出 `composed` 快照；回读要求**完整条目等于
/// expected**（不再只比 source+baseline，observed_baseline=None 时写失败也会被捕获）；缺失 / 源变 / 基线
/// 漂移 / 闭包未调用 / 回读不一致 → fail-closed（Err）。
#[allow(clippy::too_many_arguments)]
fn persist_offline_entry(
    store: &dyn SkillGovernanceStore,
    name: &str,
    source: &Value,
    snapshot_baseline: Option<&str>,
    applied_baseline: Option<&str>,
    install_location: &Path,
    commit_sha: Option<&str>,
    auto_update: bool,
    changed: bool,
) -> Result<(), (&'static str, String)> {
    let mut state: Option<RebindWriteState> = None;
    let mut expected_entry: Option<KnownMarketplaceEntry> = None;
    let write_name = name.to_string();
    let update_result = store.try_update_known_marketplaces(&mut |data| {
        match data.marketplaces.get_mut(&write_name) {
            Some(existing) => {
                let same_source = compare_marketplace_sources(&existing.source, source)
                    == MarketplaceSourceRelation::Same;
                if !same_source {
                    state = Some(RebindWriteState::Conflict);
                    return false;
                }
                let current = existing.manifest_name_baseline.as_deref();
                if current == snapshot_baseline {
                    let prior = existing.clone();
                    let composed = compose_known_marketplace_entry(
                        Some(&prior),
                        MarketplaceEntryFields {
                            source,
                            manifest_name_baseline: applied_baseline,
                            install_location,
                            commit_sha,
                            auto_update,
                            changed,
                        },
                    );
                    *existing = composed.clone();
                    expected_entry = Some(composed);
                    state = Some(RebindWriteState::Inserted);
                    true
                } else if snapshot_baseline.is_none()
                    && applied_baseline.is_some()
                    && current == applied_baseline
                {
                    // legacy 快照 None：并发已落同一观测基线 → 幂等不覆盖其元数据。
                    expected_entry = Some(existing.clone());
                    state = Some(RebindWriteState::AlreadyConsistent);
                    false
                } else {
                    state = Some(RebindWriteState::Conflict);
                    false
                }
            }
            None => {
                state = Some(RebindWriteState::Conflict);
                false
            }
        }
    });
    if let Err(e) = update_result {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            format!("conditional known_marketplaces update failed: {e}"),
        ));
    }
    match state {
        Some(RebindWriteState::Inserted | RebindWriteState::AlreadyConsistent) => {}
        Some(RebindWriteState::Conflict) => {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                "ledger entry missing, source changed, or baseline drift/conflict".to_string(),
            ));
        }
        None => {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                "store update did not run".to_string(),
            ));
        }
    }
    let Some(expected) = expected_entry else {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "missing expected ledger entry snapshot".to_string(),
        ));
    };
    let stored = match store.try_load_known_marketplaces() {
        Ok(known) => known.marketplaces.get(name).cloned(),
        Err(e) => {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                format!("strict ledger readback failed: {e}"),
            ));
        }
    };
    if stored.as_ref() != Some(&expected) {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "readback mismatch after persisting offline ledger entry".to_string(),
        ));
    }
    Ok(())
}

/// #325 六次复审 🟡8：offline persist 前重验 clone 身份（路径 + 清单身份/内容摘要 + git 仓库
/// origin/HEAD 同源一致）；非 git legacy（stage 时亦无 commit）仅依赖路径 + 清单摘要。
/// 任一不一致 → 恢复 registry 快照、归 failed、不写账本。
#[allow(clippy::too_many_arguments)]
async fn recheck_offline_clone_before_persist(
    name: &str,
    source: &Value,
    snapshot_baseline: Option<&str>,
    expected_applied_baseline: Option<&str>,
    expected_commit_sha: Option<&str>,
    expected_manifest_digest: Option<&str>,
    clone_dir: &Path,
    home: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(), (&'static str, String)> {
    if !dir_resolves_within(clone_dir, home) {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "clone path escapes SKILL Home before persist".to_string(),
        ));
    }
    let decision =
        validate_marketplace_manifest_for_offline_reuse(name, snapshot_baseline, clone_dir, home)
            .map_err(|e| {
            (
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                format!("clone manifest revalidation failed before persist: {e}"),
            )
        })?;
    if decision.applied_baseline.as_deref() != expected_applied_baseline {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "clone manifest identity changed before persist".to_string(),
        ));
    }
    let Some(expected_digest) = expected_manifest_digest else {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "missing staged manifest digest before persist".to_string(),
        ));
    };
    let manifest = read_marketplace_manifest(clone_dir).map_err(|e| {
        (
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            format!("clone manifest unreadable before persist: {e}"),
        )
    })?;
    if crate::skills::staging::manifest_digest(&manifest).as_deref() != Some(expected_digest) {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "clone manifest content changed before persist".to_string(),
        ));
    }
    let declared_url = marketplace_clone_url(source).map_err(|_| {
        (
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "declared source is not a cloneable git source".to_string(),
        )
    })?;
    if is_git_repo_root(clone_dir, timeout, env).await {
        let Some(expected_head) = expected_commit_sha else {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                "clone became a git repository after stage (identity changed)".to_string(),
            ));
        };
        let Some(head) = git_head_sha(clone_dir, timeout, env).await else {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                "clone HEAD unreadable before persist".to_string(),
            ));
        };
        if head != expected_head {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                "clone HEAD changed before persist".to_string(),
            ));
        }
        let Some(origin) = git_remote_origin(clone_dir, timeout, env).await else {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                "clone origin unreadable before persist".to_string(),
            ));
        };
        let mut origin_obj = Map::new();
        origin_obj.insert("type".to_string(), Value::String("git".to_string()));
        origin_obj.insert("url".to_string(), Value::String(origin.clone()));
        let origin_source = Value::Object(origin_obj);
        let same_source = same_source_url(&declared_url, &origin)
            || compare_marketplace_sources(&origin_source, source)
                == MarketplaceSourceRelation::Same;
        if !same_source {
            return Err((
                REASON_OFFLINE_BASELINE_PERSIST_FAILED,
                "clone origin differs from declared source before persist".to_string(),
            ));
        }
    } else if expected_commit_sha.is_some() {
        return Err((
            REASON_OFFLINE_BASELINE_PERSIST_FAILED,
            "clone is no longer a git repository root before persist".to_string(),
        ));
    }
    Ok(())
}

/// 对账声明的 marketplace 与物化 clone 树（additive-only）/ Reconcile declared vs materialized。
///
/// 四分支（§7.1 step 3）/ Four branches:
/// - **missing**（declared∖materialized）→ clone。**产生新内容**（missing 或 refresh）一律经
///   `refresh_marketplace_clone`：fetch → 来料清单名预校验（已注册 baseline）→ ff / staged swap；
///   改名 / 缺失 / 非法 / 损坏清单在提交前拒绝，旧内容/能力保留（#267）。
/// - **账本缺失 + clone 存在**（#325）→ 不按声明源静默重写账本：先证明 clone 目录自身是 git 仓库根，
///   校验 clone `origin` 与声明源同源（`same_source_url` + `compare_marketplace_sources`），从 clone
///   **HEAD** 清单钉住 `manifestNameBaseline`（工作树与 HEAD 不一致/不可读 fail-closed）；stage 不写账本，
///   落账前重验 clone 状态（仓库根/origin/离线路径 HEAD/清单名）后经必需 trait 方法
///   `update_known_marketplaces` 在锁内 RMW 条件写入（条目缺失 → 插入；同源且 baseline 一致 → 幂等保留；
///   冲突 → fail-closed 不覆盖）并回读校验；失败恢复 registry 快照。不一致 / origin 不可读 / 清单非法 /
///   并发冲突 / clone 变化 / 落账失败 → 归 `failed` 并记对应 `marketplace_ledger_rebind_*` reason 的 ERROR。
/// - **离线复用**（clone 在 + 非 refresh，含 legacy baseline=None 与 baseline=Some）→ 先经共享路径边界
///   守卫（叶子/中间段 symlink/逃逸 → `failed`，不读不注册）再按 refresh 同一策略校验清单
///   （`apply_manifest_policy` 的 baseline 语义 + `plugins` 必须为数组）；非法归 `failed`（validation）。
///   **全部离线分支** stage 均不传 recorder（避免先无条件覆盖并发源/元数据且写失败无法回滚）；stage 后
///   先重验 clone 路径/清单身份（防并发替换/改名），再经必需 trait 方法 `update_known_marketplaces` 单次
///   锁内条件 RMW：要求条目存在 ∧ source 与声明源 §5.14 同源 ∧ 当前 baseline == reconcile 快照 baseline
///   （`Some(b)` 或 `None`；legacy 快照 None 时并发已落同一观测基线视为幂等）→ compose
///   installLocation/commitSha/autoUpdate/lastUpdated + applied_baseline（保留未知键）；缺失/异源/基线
///   漂移/写失败/回读完整条目不等于 composed → 恢复 staging 前 registry 快照、归 `failed`，reason
///   `marketplace_offline_baseline_persist_failed`（账本保持原状）。
/// - **sourceChanged**（`compare_marketplace_sources(record.source, decl.source) != Same`）→ **拒绝**
///   （runtime-contract §5.14）：不注销 SKILL、不 `rmtree`、不 stage/pull，归 `failed` 并记
///   `reason="marketplace_source_conflict"` 的 ERROR；旧注册、旧物化内容与旧运行时能力保持 active。换源必须
///   显式 [`prune_marketplaces`] / lifecycle remove 后 re-add，且既有 `<plugin>@<name>` 意图引用须先移除
///   （§5.14 ④，由 #272 的 remove/add 语义执行）。同源判定与 #272 注册面一致：仅
///   [`MarketplaceSourceRelation::Same`]（trim + `owner/repo` 简写展开后的逐字相等）才算同源；写法不同 /
///   形态非法 = `Unverifiable` → fail-closed。已注册名的新声明 source 不可克隆时同样拒绝；reason 仅在
///   「两侧精确同形且不可克隆」时记 `marketplace_source_unusable`，其余（含不同 URL）记
///   `marketplace_source_conflict`（fail-closed——无法证明同源）。
/// - **autoUpdate**（`decl.autoUpdate == true` 或显式 `refresh`）→ 守卫 refresh（同上；source 冲突项不 pull，
///   拒绝优先）。
/// - **orphan**（materialized∖declared）→ **完全不动**（不进循环；靠 [`prune_marketplaces`] 显式清）。
///
/// 每个 declared marketplace 物化其 `enabledPlugins` 中**启用**的 plugin 的 SKILL；禁用 / 未声明 plugin 不注册。
/// 失败降级：clone/pull / staged 回退失败 → 一律归 `failed`（可重试、已降级；clone 树仍在也不归 `updated`
/// ——刷新失败不是「已更新」）。§5.14 拒绝（source 冲突 / refresh 改名 / re-add 悬挂引用）同样归 `failed`，
/// 但它**不是** clone/pull 失败——旧能力保持 active、不降级，见 [`ReconcileReport::failed`]。
///
/// **声明式 re-add 引用门**（#267）：账本 + clone 均缺失且 `installedPlugins` 安装意图仍指向该名 → 拒绝；
/// 仅 `enabledPlugins` 残留不阻断（首次声明式安装的合法期望态）。
pub async fn reconcile(
    registry: &mut SkillRegistry,
    home: &Path,
    declared: &Map<String, Value>,
    store: &dyn SkillGovernanceStore,
    options: ReconcileOptions<'_>,
) -> ReconcileReport {
    let timeout = options.timeout.unwrap_or(DEFAULT_GIT_TIMEOUT);
    let declared_mps = declared_marketplaces(declared);
    // #325 七次复审 🟡9：入口改 strict 读取（损坏账本 fail-closed，不触发 loose recovery 的 `.corrupt`
    // 改名/备份/空写）；Err 时整轮不应用任何声明（全部 declared 归 failed）。
    let known = match store.try_load_known_marketplaces() {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(
                error = %e,
                "reconcile: strict known_marketplaces read failed; aborting (fail-closed)"
            );
            return ReconcileReport {
                failed: declared_mps.iter().map(|(n, _)| n.clone()).collect(),
                ..Default::default()
            };
        }
    };
    let materialized = &known.marketplaces;
    // #267 re-add 门只读安装意图：reconcile 期间不会写 intent，循环外读一次即可（避免 N 次文件读）。
    let installed_intent = match store.try_load_installed_plugins_intent() {
        Ok(intent) => intent,
        Err(e) => {
            tracing::error!(
                error = %e,
                "reconcile: strict installed_plugins_intent read failed; aborting (fail-closed)"
            );
            return ReconcileReport {
                failed: declared_mps.iter().map(|(n, _)| n.clone()).collect(),
                ..Default::default()
            };
        }
    };

    let mut report = ReconcileReport::default();
    let empty_source = Value::Object(Map::new());

    for (name, decl) in &declared_mps {
        let source = decl.get("source").cloned().unwrap_or(Value::Null);

        let clone_dir = marketplace_skill_dir(home, name, &[]);
        let present_before = clone_dir.exists();
        let auto_update = decl
            .get("autoUpdate")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let plugin_filter = enabled_plugin_names_for(name, declared);

        // #325：账本缺失但 clone 存在 → 校验 clone origin 与声明源同源、清单合法后生成 rebind 计划
        // （不在校验前写账本）；任一不满足 → fail-closed（不 stage、不写账本、不动 clone/registry）。
        let mut record_owned: Option<KnownMarketplaceEntry> = materialized.get(name).cloned();
        let mut rebind_plan: Option<RebindPlan> = None;
        if record_owned.is_none() && present_before {
            match plan_missing_ledger_rebind(&clone_dir, home, &source, timeout, options.env).await
            {
                Ok(plan) => {
                    record_owned = Some(KnownMarketplaceEntry {
                        source: plan.source.clone(),
                        manifest_name_baseline: Some(plan.baseline.clone()),
                        ..KnownMarketplaceEntry::default()
                    });
                    rebind_plan = Some(plan);
                }
                Err((reason, detail)) => {
                    tracing::error!(
                        marketplace = %name,
                        reason = reason,
                        detail = %detail,
                        declared_source = %source_for_log(&source),
                        "reconcile: rejected marketplace ledger rebind \
                         (missing ledger with existing clone; must prove clone origin equals declared source)"
                    );
                    report.failed.push(name.clone());
                    continue;
                }
            }
        }
        let record = record_owned.as_ref();

        // §5.14 / #294：一名一源；声明面换源 MUST 拒绝（validation），MUST NOT 静默覆盖/替换。
        // 守卫在任何 unregister / rmtree / stage / pull 之前；旧注册、旧物化内容与旧能力保持 active。
        // 同源判定与 #272 注册面统一为 `compare_marketplace_sources`；reason 保持 #294 安全语义
        // （见 [`marketplace_source_rejection`]）。
        if let Some(reason) = record.and_then(|r| marketplace_source_rejection(&r.source, &source))
        {
            let registered = record.map_or(Value::Null, |r| r.source.clone());
            tracing::error!(
                marketplace = %name,
                reason = reason,
                registered_source = %source_for_log(&registered),
                declared_source = %source_for_log(&source),
                "reconcile: rejected marketplace source (different or unusable source; explicit remove + re-add required)"
            );
            report.failed.push(name.clone());
            continue;
        }

        let do_refresh = auto_update || options.refresh;

        // #267 / §5.14 remove/re-add 守卫：账本+clone 均缺失（= re-add / 新注册语义）时，若
        // `installedPlugins` 安装意图仍指向该名，MUST 拒绝——否则既有引用会按名称静默重绑到新 source。
        // 仅以**安装意图**为判据：declared `enabledPlugins` 是 reconcile 的期望态驱动（首次声明式安装
        // 同样携带），把它计入会把首次安装全部误拒；enabledPlugins 的引用守卫由 add 路径（claim）承担。
        if record.is_none() && !present_before {
            let refs = intent_reference_ids(name, &installed_intent, None);
            if !refs.is_empty() {
                let shown: Vec<String> = refs
                    .iter()
                    .map(|id| untrusted_name_for_display(id))
                    .collect();
                tracing::error!(
                    marketplace = %name,
                    reason = REASON_DANGLING_REFERENCES,
                    references = ?shown,
                    "reconcile: refused marketplace re-add with dangling install-intent references \
                     (remove them first; existing references must not silently rebind)"
                );
                report.failed.push(name.clone());
                continue;
            }
        }

        // #302 🟡5：跨 SDK 账本一致性——身份只看 `{type,url}`；写入账本 / 传给 stage 前剥离额外键
        // （python `same_source` 比较全部非 url 键，raw 额外键会造成假冲突）。声明源不可用时保留原值，
        // 让下游按既有失败路径报错（守卫/ stage 负责）。
        let source_for_stage = marketplace_clone_url(&source)
            .map(|url| {
                let mut normalized = Map::new();
                normalized.insert("type".to_string(), Value::String("git".to_string()));
                normalized.insert("url".to_string(), Value::String(url));
                Value::Object(normalized)
            })
            .unwrap_or_else(|_| {
                if source.is_object() {
                    source.clone()
                } else {
                    empty_source.clone()
                }
            });
        // #325：rebind 与全部 offline 分支 stage 均不传 recorder——stage 成功后经 `update_known_marketplaces`
        // 单点条件写（避免 recorder 先无条件覆盖并发源/元数据且写失败无法回滚）；staging 前快照 registry
        // 以便落账失败回滚。
        let offline_branch = !do_refresh && present_before;
        let baseline_snapshot: Option<String> =
            record.and_then(|r| r.manifest_name_baseline.clone());
        // #325 五次复审：失败分支统一可回滚 staging 前 registry 快照（含在线 refresh/clone 的守卫失败）。
        let registry_snapshot = Some(registry.clone());
        let mut offline_applied_baseline: Option<Option<String>> = None;
        let mut offline_stage_meta: Option<(Option<String>, Option<String>)> = None;
        let recorder: Option<&dyn KnownMarketplaceRecorder> =
            if rebind_plan.is_some() || offline_branch {
                None
            } else {
                Some(store.as_recorder())
            };
        // #267：产生新内容的路径（refresh 或 clone 缺失）一律走 #272 守卫原语（fetch → 预校验来料清单名 →
        // ff / staged swap），改名/缺失/非法/损坏清单在**提交前**拒绝；既有 clone + 非 refresh 保持离线
        // 复用（stage，不触网）。
        let outcome = if do_refresh || !present_before {
            let baseline = record.and_then(|r| r.manifest_name_baseline.clone());
            refresh_marketplace_clone(
                name,
                &source_for_stage,
                registry,
                home,
                baseline.as_deref(),
                auto_update,
                timeout,
                options.env,
                recorder,
                Some(&plugin_filter),
                do_refresh,
            )
            .await
        } else {
            // #325：离线复用先按 refresh 同一策略校验清单（name 策略 + `plugins` 数组结构），
            // 非法（损坏/缺 name/非法 name/plugins 非数组/有 baseline 时改名）归 `failed`（validation）。
            let baseline = baseline_snapshot.as_deref();
            match validate_marketplace_clone_offline_reuse(
                name,
                baseline,
                &source_for_stage,
                &clone_dir,
                home,
                timeout,
                options.env,
            )
            .await
            {
                Ok(decision) => {
                    offline_applied_baseline = Some(decision.applied_baseline.clone());
                    let staged = stage_marketplace_skills_checked(
                        name,
                        &source_for_stage,
                        registry,
                        home,
                        MarketplaceStageOptions {
                            plugin_filter: Some(&plugin_filter),
                            auto_update,
                            refresh: false,
                            timeout: Some(timeout),
                            env: options.env,
                            recorder,
                            offline: true,
                        },
                    )
                    .await;
                    // #325 五次复审 🟡7：守卫拒绝（如并发替换为 symlink）→ 结构化失败，归 failed 并恢复
                    // registry 快照，不写账本。
                    offline_stage_meta =
                        Some((staged.commit_sha.clone(), staged.manifest_digest.clone()));
                    MarketplaceStageOutcome {
                        registered: staged.registered,
                        failed_plugins: staged.failed_plugins,
                        changed: false,
                        failure: staged.failure,
                        failure_class: staged.failure_class,
                        advisory: decision.advisory,
                        applied_baseline: decision.applied_baseline,
                        commit_sha: staged.commit_sha,
                    }
                }
                Err(failure) => {
                    tracing::error!(
                        marketplace = %name,
                        error = %failure,
                        "reconcile: offline clone manifest rejected"
                    );
                    MarketplaceStageOutcome {
                        failure: Some(failure),
                        ..MarketplaceStageOutcome::default()
                    }
                }
            }
        };
        if let Some(line) = format_manifest_advisory(
            "reconcile",
            name,
            &outcome.advisory,
            outcome.applied_baseline.as_deref(),
        ) {
            tracing::warn!(
                marketplace = %name,
                applied_baseline = ?outcome.applied_baseline,
                advisory = %line,
                "reconcile: legacy manifest-name advisory"
            );
        }

        if let Some(failure) = &outcome.failure {
            // #325：rebind / legacy 基线持久化路径失败时恢复 staging 前 registry 快照。
            if let Some(snapshot) = &registry_snapshot {
                *registry = snapshot.clone();
            }
            if let Some(reason) = failure.manifest_identity_reason() {
                // §5.14：拒绝分支未提交任何内容——不注销 SKILL、不删 clone、不写账本；旧注册/内容/能力
                // 保持 active（validation，不进 degraded）。
                tracing::error!(
                    marketplace = %name,
                    reason = reason,
                    error = %failure,
                    "reconcile: rejected marketplace refresh by manifest identity pre-check \
                     (existing registration/content kept; explicit remove + re-add or migration required)"
                );
                report.failed.push(name.clone());
                continue;
            }
            // 非身份失败（fetch + staged 双失败 / I-O）：归 `failed`（可重试、已降级），与日志口径一致；
            // 不得归 `updated`——刷新失败不是「已更新」。
            tracing::error!(
                marketplace = %name,
                error = %failure,
                "reconcile: marketplace refresh/clone failed (degraded; retryable)"
            );
            report.failed.push(name.clone());
            continue;
        }

        // #325 五次复审：全部 offline 分支 stage 完成后统一：先重验 clone 路径/清单身份（防并发替换），
        // 再单次锁内 RMW 条件写（快照 baseline 未漂移时 compose 元数据 + applied_baseline，完整回读）；
        // 失败恢复 registry 快照、归 failed，账本保持不变。
        if offline_branch && rebind_plan.is_none() {
            if let Some(applied) = offline_applied_baseline.as_ref() {
                let snapshot_baseline = baseline_snapshot.as_deref();
                let (stage_commit_sha, stage_manifest_digest) =
                    offline_stage_meta.clone().unwrap_or((None, None));
                if let Err((reason, detail)) = recheck_offline_clone_before_persist(
                    name,
                    &source_for_stage,
                    snapshot_baseline,
                    applied.as_deref(),
                    stage_commit_sha.as_deref(),
                    stage_manifest_digest.as_deref(),
                    &clone_dir,
                    home,
                    timeout,
                    options.env,
                )
                .await
                {
                    tracing::error!(
                        marketplace = %name,
                        reason = reason,
                        detail = %detail,
                        "reconcile: offline clone changed before ledger persist"
                    );
                    if let Some(snapshot) = &registry_snapshot {
                        *registry = snapshot.clone();
                    }
                    report.failed.push(name.clone());
                    continue;
                }
                if let Err((reason, detail)) = persist_offline_entry(
                    store,
                    name,
                    &source_for_stage,
                    snapshot_baseline,
                    applied.as_deref(),
                    &clone_dir,
                    stage_commit_sha.as_deref(),
                    auto_update,
                    outcome.changed,
                ) {
                    tracing::error!(
                        marketplace = %name,
                        reason = reason,
                        detail = %detail,
                        "reconcile: failed to persist offline ledger entry (baseline/metadata)"
                    );
                    if let Some(snapshot) = &registry_snapshot {
                        *registry = snapshot.clone();
                    }
                    report.failed.push(name.clone());
                    continue;
                }
            }
        }

        // #325：账本缺失 rebind 的持久化延后到此——先重验 clone 状态（仓库根/origin/离线路径 HEAD/清单名），
        // 再在 store 的锁内 RMW 条件写入（缺失 → 插入；同源且 baseline 一致 → 幂等保留；冲突 fail-closed
        // 不覆盖），写后回读校验；失败恢复 registry 快照且不冒成功。
        if let Some(plan) = &rebind_plan {
            let restore_registry = |registry: &mut SkillRegistry| {
                if let Some(snapshot) = &registry_snapshot {
                    *registry = snapshot.clone();
                }
            };
            let head = match verify_rebind_clone_state(
                &clone_dir,
                home,
                plan,
                // 仅当本流程刚执行过守卫 refresh 且确实提交了新内容时 HEAD 才允许合法前进；
                // 其余情况（离线复用 / refresh 未变）HEAD 必须与计划时一致。
                do_refresh && outcome.changed,
                outcome.commit_sha.as_deref(),
                timeout,
                options.env,
            )
            .await
            {
                Ok(head) => head,
                Err((reason, detail)) => {
                    tracing::error!(
                        marketplace = %name,
                        reason = reason,
                        detail = %detail,
                        "reconcile: rejected marketplace ledger rebind (clone state changed during reconcile)"
                    );
                    restore_registry(registry);
                    report.failed.push(name.clone());
                    continue;
                }
            };
            let fields = MarketplaceEntryFields {
                source: &plan.source,
                manifest_name_baseline: Some(plan.baseline.as_str()),
                install_location: &clone_dir,
                commit_sha: Some(head.as_str()),
                auto_update,
                changed: outcome.changed,
            };
            let mut write_state: Option<RebindWriteState> = None;
            let mut expected_entry: Option<KnownMarketplaceEntry> = None;
            let write_name = name.clone();
            let update_result = store.try_update_known_marketplaces(&mut |data| {
                match data.marketplaces.get(&write_name) {
                    None => {
                        let composed = compose_known_marketplace_entry(None, fields);
                        data.marketplaces
                            .insert(write_name.clone(), composed.clone());
                        expected_entry = Some(composed);
                        write_state = Some(RebindWriteState::Inserted);
                        true
                    }
                    Some(existing) => {
                        // 二次复审：条件写严格使用 §5.14 注册身份（compare_marketplace_sources == Same）。
                        // SSH↔HTTPS 等价但语法不同的并发既有条目按 Conflict fail-closed——这是有意语义：
                        // 若接受，后续 reconcile 仍会按 §5.14 sourceChanged 拒绝，账本无法收敛；不得放宽为
                        // `same_source_url`。
                        let same_source =
                            compare_marketplace_sources(&existing.source, &plan.source)
                                == MarketplaceSourceRelation::Same;
                        let same_baseline = existing.manifest_name_baseline.as_deref()
                            == Some(plan.baseline.as_str());
                        if same_source && same_baseline {
                            expected_entry = Some(existing.clone());
                            write_state = Some(RebindWriteState::AlreadyConsistent);
                        } else {
                            write_state = Some(RebindWriteState::Conflict);
                        }
                        false
                    }
                }
            });
            if let Err(e) = update_result {
                tracing::error!(
                    marketplace = %name,
                    reason = REASON_LEDGER_REBIND_PERSIST_FAILED,
                    error = %e,
                    "reconcile: failed to persist rebound marketplaces ledger entry (conditional update failed)"
                );
                restore_registry(registry);
                report.failed.push(name.clone());
                continue;
            }
            match write_state {
                Some(RebindWriteState::Inserted | RebindWriteState::AlreadyConsistent) => {}
                Some(RebindWriteState::Conflict) => {
                    tracing::error!(
                        marketplace = %name,
                        reason = REASON_LEDGER_REBIND_CONFLICT,
                        "reconcile: rejected marketplace ledger rebind \
                         (conflicting ledger entry appeared concurrently; existing entry kept)"
                    );
                    restore_registry(registry);
                    report.failed.push(name.clone());
                    continue;
                }
                None => {
                    tracing::error!(
                        marketplace = %name,
                        reason = REASON_LEDGER_REBIND_PERSIST_FAILED,
                        "reconcile: failed to persist rebound marketplaces ledger entry \
                         (store update did not run)"
                    );
                    restore_registry(registry);
                    report.failed.push(name.clone());
                    continue;
                }
            }
            let stored = match store.try_load_known_marketplaces() {
                Ok(known) => known.marketplaces.get(name).cloned(),
                Err(e) => {
                    tracing::error!(
                        marketplace = %name,
                        reason = REASON_LEDGER_REBIND_PERSIST_FAILED,
                        error = %e,
                        "reconcile: failed to read back rebound marketplaces ledger entry (strict)"
                    );
                    restore_registry(registry);
                    report.failed.push(name.clone());
                    continue;
                }
            };
            let persisted = expected_entry.is_some() && stored == expected_entry;
            if !persisted {
                tracing::error!(
                    marketplace = %name,
                    reason = REASON_LEDGER_REBIND_PERSIST_FAILED,
                    "reconcile: failed to persist rebound marketplaces ledger entry (readback mismatch)"
                );
                restore_registry(registry);
                report.failed.push(name.clone());
                continue;
            }
            tracing::info!(
                marketplace = %name,
                source = %source_for_log(&plan.source),
                baseline = %plan.baseline,
                "reconcile: rebound missing marketplaces ledger entry from clone origin"
            );
        }

        // #325：registered_skills 只在成功（含 rebind 落账成功）之后汇总，失败路径不污染报告。
        report
            .registered_skills
            .extend(outcome.registered.iter().cloned());

        // 成功路径分类（失败已在上面 continue）。
        if !clone_dir.exists() {
            report.failed.push(name.clone());
        } else if !present_before {
            report.installed.push(name.clone());
        } else if do_refresh {
            report.updated.push(name.clone());
        } else {
            report.up_to_date.push(name.clone());
        }
    }

    report
}

// ===========================================================================
// 孤儿清理 / Orphan cleanup（§7.3，additive-only 唯一删除入口）
// ===========================================================================
/// 列出"所有 scope 都不再声明"的孤儿 marketplace（物化有、声明无）/ List orphan marketplaces。
///
/// 返回 `known_marketplaces.json` 中 key ∉ 声明集 的 marketplace 名（保持物化顺序）。
pub fn list_orphan_marketplaces(
    declared: &Map<String, Value>,
    store: &dyn SkillGovernanceStore,
) -> Vec<String> {
    let declared_names = declared_marketplace_names(declared);
    let known = store.load_known_marketplaces();
    known
        .marketplaces
        .keys()
        .filter(|name| !declared_names.contains(*name))
        .cloned()
        .collect()
}

/// `prune_marketplaces` 的细化结果（#325 二次复审）/ detailed prune result。
///
/// `pruned` 公开返回值只含 `removed`；`partial_clone_removed` 是内部可见的部分失败信号（clone 已删、
/// 外部树 IO 失败 → SKILL 已注销、账本保留），供 lifecycle/Computer/CLI 区分文案与标脏，不破公开 API。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PruneReport {
    /// 实际清空并删除账本条目的 marketplace 名。
    pub(crate) removed: Vec<String>,
    /// 部分 prune：clone 已删但外部树失败（SKILL 已注销、账本保留可重试）的 marketplace 名。
    pub(crate) partial_clone_removed: Vec<String>,
}

/// 清理孤儿 marketplace（clone 树 + 外部 plugin 树 + known_marketplaces 条目 + Registry SKILL）/ Prune。
///
/// y/N 确认交 CLI 层（#68）；本函数只**执行**清理（`names` 应为 [`list_orphan_marketplaces`] 的子集，
/// 经用户确认后传入）。非法名跳过；删除越界守卫见 `safe_rmtree`。**不**触碰 `installed_plugins.json`
/// （plugin 账本归 [`gc_plugins`]）。返回实际清理的 marketplace 名列表。
///
/// #325：删除前先对 clone 与外部树做安全预检（`removal_path_is_safe`，守卫同 `safe_rmtree`）——任一
/// 不通过则两者都不删，**保留** `known_marketplaces` 条目、SKILL 与账本（对齐 python
/// `prune_marketplaces`，避免半删）。预检通过但克隆已删 + 外部树 IO 失败的部分态：注销该 marketplace
/// 的 SKILL（registry 与已删 clone 一致）、**保留**账本条目以便重试收敛，并记明确的部分失败 ERROR，
/// 不计入返回列表。两者均清空成功后才删账本条目并计入返回列表。
pub fn prune_marketplaces(
    names: &[String],
    registry: &mut SkillRegistry,
    home: &Path,
    store: &dyn SkillGovernanceStore,
) -> Vec<String> {
    prune_marketplaces_detailed(names, registry, home, store).removed
}

/// [`prune_marketplaces`] 的 crate 内部细化入口（返回 removed + partial_clone_removed）。
pub(crate) fn prune_marketplaces_detailed(
    names: &[String],
    registry: &mut SkillRegistry,
    home: &Path,
    store: &dyn SkillGovernanceStore,
) -> PruneReport {
    let ext_root = home.join(SOURCE_MARKETPLACE).join(EXTERNAL_PLUGINS_NS);
    let mut report = PruneReport::default();
    for name in names {
        if !is_valid_marketplace_name(name) {
            tracing::warn!(marketplace = %name, "prune: invalid marketplace name, skipped");
            continue;
        }
        let clone_path = marketplace_skill_dir(home, name, &[]);
        let ext_path = ext_root.join(name);
        // #325：删除前对 clone 与外部树做安全预检——任一不通过则两者都不删（不触碰账本/SKILL），
        // 避免「clone 已被删、外部树因守卫拒删」的半态且重试无法收敛。
        if !removal_path_is_safe(&clone_path, home) || !removal_path_is_safe(&ext_path, home) {
            tracing::error!(
                marketplace = %name,
                "prune: removal preflight failed; keeping clone, external plugin tree, \
                 known_marketplaces entry and skills"
            );
            continue;
        }
        if !safe_rmtree(&clone_path, home) {
            tracing::error!(
                marketplace = %name,
                "prune: failed to remove marketplace clone tree; keeping known_marketplaces entry and skills"
            );
            continue;
        }
        if !safe_rmtree(&ext_path, home) {
            // #325：预检通过但 IO 失败 → clone 已删、外部树残留的部分态：技能路径已失效必须注销 SKILL
            // （registry 与磁盘一致），账本条目保留以便重试 remove 收敛；日志明确区分部分失败。
            unregister_marketplace_skills(registry, name, None);
            report.partial_clone_removed.push(name.clone());
            tracing::error!(
                marketplace = %name,
                partial = true,
                "prune: partial removal (clone removed but external plugin tree failed to remove); \
                 skills unregistered, ledger entry kept for retry"
            );
            continue;
        }
        unregister_marketplace_skills(registry, name, None);

        let drop_name = name.clone();
        store.update_known_marketplaces(&mut |data| {
            data.marketplaces.shift_remove(&drop_name);
        });
        report.removed.push(name.clone());
        tracing::info!(marketplace = %name, "prune: removed orphan marketplace");
    }
    report
}

/// 列出孤儿 plugin：账本有记录、但 pid **不在 `installedPlugins` 安装意图**（= 陈旧派生缓存）/ List orphan plugins。
///
/// v0.3.0（协议 §2.4）：孤儿判定改用**安装意图**而非 `enabledPlugins`——install 不再写 `enabledPlugins`，
/// `installed_disabled`（已装未启用）plugin 仍是**合法安装、非孤儿**，绝不能被 gc 误删。正常操作下 install/uninstall
/// 同步写意图与账本，故孤儿仅出现于账本被外部改动 / 迁移残留等。`_declared` 保留仅为 API 兼容（v0.3.0 起不参与判定）。
/// 返回保持物化顺序。
pub fn list_orphan_plugins(
    _declared: &Map<String, Value>,
    store: &dyn SkillGovernanceStore,
) -> Vec<String> {
    let intent = store.load_installed_plugins_intent();
    let installed = store.load_installed_plugins();
    installed
        .plugins
        .keys()
        .filter(|pid| !intent.installed_plugins.contains(*pid))
        .cloned()
        .collect()
}

/// §4.9.1-2 回收判据「无其他 plugin 依赖 X」项：除 `exclude_pid` 外全部 plugin 声明依赖的并集 /
/// union of every OTHER plugin's declared MCP deps。纯函数、只读账本自身字段（停摘自足）。
///
/// **不含同 pid 的 retained 记录**：`gc` 等整 pid 语义用本入口；`uninstall` 不论 scope 均走
/// [`other_plugin_mcp_deps_with_retained`]（全 scope 移除时传空 slice）；`disable` 不删记录、按整 plugin
/// 下线语义传空（#284）。
#[must_use]
pub fn other_plugin_mcp_deps(installed: &InstalledPlugins, exclude_pid: &str) -> HashSet<BundleId> {
    other_plugin_mcp_deps_with_retained(installed, exclude_pid, &[])
}

/// 同 [`other_plugin_mcp_deps`]，但并入 `exclude_pid` 本次**未被移除**的 `retained_records`（#284，与
/// python#262 同口径）/ Same as above plus this pid's retained (not removed) records。
///
/// 回收判据：X 回收 ⟺ **无任何剩余记录**（其他 plugin 的全部记录 + 同 pid retained 记录）声明依赖 X ∧ X 非
/// 用户声明。指定 scope 卸载只删一个 scope 时，retained 记录仍声明依赖 ⇒ X MUST 保留；整 pid 移除传空 slice。
#[must_use]
pub fn other_plugin_mcp_deps_with_retained(
    installed: &InstalledPlugins,
    exclude_pid: &str,
    retained_records: &[InstalledPluginRecord],
) -> HashSet<BundleId> {
    let mut out: HashSet<BundleId> = HashSet::new();
    for (pid, records) in &installed.plugins {
        if pid == exclude_pid {
            continue;
        }
        for rec in records {
            out.extend(rec.mcp_servers.iter().cloned());
        }
    }
    for rec in retained_records {
        out.extend(rec.mcp_servers.iter().cloned());
    }
    out
}

/// §4.9.1-2 回收判据（纯函数、零落盘状态）：**回收 X ⟺ 无其他 plugin 依赖 X ∧ X 非用户声明** /
/// recycle X ⟺ (no other plugin declares X) ∧ (X is not user-declared)。
///
/// D5 措辞（正式重写）：~~「只收回自己带入且无其他 plugin 仍依赖」~~ → 「只收回**无人再依赖 ∧ 非用户声明**」——
/// 原措辞把时点快照写进长期判据、是泄漏来源。
///
/// - `deps`：本次 disable/uninstall/gc 的 plugin 所声明的依赖（`ledger_mcp_deps_of` 产出）。
/// - `other_deps`：[`other_plugin_mcp_deps`] / [`other_plugin_mcp_deps_with_retained`] 产出。
/// - `non_plugin_declared`：**带 `origin` 的运行期权威配置集中 `origin != plugin` 的 bundle_id 集**
///   （durable scopes + flag `--mcp-config` + embed 构造入参）——Discussion #32 裁决。**MUST 传全集**：
///   退回只读 mcp.json 声明面会让经 flag/embed 挂载的用户/宿主 server 被误判「非用户声明」而**连坐**停摘
///   （#153 遗留缺口形状）。**MUST NOT** 用裸活跃集（无 origin ⇒ 三挂载路径同形）或「活跃集 ∖ 全 plugin
///   声明集」差集（对回收候选恒空 = 死代码，python 已实测证伪）。
///
/// 返回可回收的 bundle_id（保 `deps` 迭代序）。
#[must_use]
pub fn reclaimable_mcp_deps(
    deps: &[BundleId],
    other_deps: &HashSet<BundleId>,
    non_plugin_declared: &HashSet<BundleId>,
) -> Vec<BundleId> {
    deps.iter()
        .filter(|d| !other_deps.contains(*d) && !non_plugin_declared.contains(*d))
        .cloned()
        .collect()
}

/// 清理孤儿 plugin（独占外部 clone + installed_plugins 条目 + Registry SKILL + bundled MCP）/ GC plugins。
///
/// y/N 确认交 CLI 层（#68）；`plugin_ids` 应为 [`list_orphan_plugins`] 的子集（用户确认后传入）。每条记录的
/// `installPath` **仅当位于该 plugin 独占外部 clone `<home>/marketplace/.plugins/<mp>/<plugin>` 内**
/// 才删（`remove_plugin_install_path`）；共享 catalog clone 内的相对源 installPath 保留（归 marketplace
/// remove/prune，见 #271）。`bundledMcpServers` 汇总后经 `mcp_teardown` 回调停/摘（真正接线由 computer.py
/// 集成承担，本模块只触发回调）。返回实际清理的 plugin id 列表。
///
/// #325：任一独占外部 clone 删除失败（`InstallPathRemoval::Failed`）→ 该 pid 整条跳过（不注销 SKILL、
/// 不停摘 MCP、不删账本、不进返回列表；对齐 python `InstallPathRemovalError` fail-closed）；成功清理后
/// 同步从内存账本视图移除该 pid，使同批后续孤儿不再把已清理 pid 当成依赖者（共享 MCP 依赖可回收）。
///
/// #325 五次复审 🟡6：**账本移除为严格事务接口** [`SkillGovernanceStore::try_remove_installed_plugin`]
/// （gc 在任何 SKILL 注销 / MCP 停摘 / 内存视图移除 / `removed` 计数之前调用）：
/// - File store 在单把锁内走 strict RMW：损坏/读取失败 → `Err` 且不重写/不改名账本；写失败 → `Err`；
///   写成功即确认条目已移除；
/// - 默认外部/fake store：先 `update_installed_plugins`，再 `try_load_installed_plugins` 确认 pid 消失；
///   回读 `Err` 或仍含 pid → `Err`；
/// - 任一 `Err` → ERROR 诊断 + skip 该 pid：**保留账本、SKILL、MCP**（可重试）；独占外部 clone 可能已先删
///   （重试 gc 可收敛）。初始账本快照亦严格读取：损坏/不可读时整批 skip、零清理零重写。
pub async fn gc_plugins(
    plugin_ids: &[String],
    registry: &mut SkillRegistry,
    home: &Path,
    store: &dyn SkillGovernanceStore,
    non_plugin_bundle_ids: &HashSet<BundleId>,
    mcp_teardown: Option<&dyn McpTeardown>,
) -> Vec<String> {
    // #325 五次复审 🟡6：初始快照走严格读——账本损坏/不可读时直接 fail-closed 返回空，不触发损坏
    // 恢复改名 / 不按降级空账本误判，也不触碰任何 SKILL / MCP / 外部 clone。
    let mut installed = match store.try_load_installed_plugins() {
        Ok(view) => view,
        Err(e) => {
            tracing::error!(
                error = %e,
                "gc: failed to strictly load installed_plugins; skipping all (ledger, skills and MCP servers kept, retryable)"
            );
            return Vec::new();
        }
    };
    let mut removed: Vec<String> = Vec::new();
    for pid in plugin_ids {
        let Some(records) = installed.plugins.get(pid) else {
            continue;
        };
        // pid = "<plugin>@<mp>"；GC 清理用**宽松**解析（#314：保留手编非标准 pid key 的清理能力）——
        // 无 '@' / 非法 key → marketplace 空（无法识别独占 clone，installPath 保守保留）。严格治理 key
        // 解析统一走 `settings::schema::split_enabled_plugin_key`。
        let (plugin, marketplace) = pid.split_once('@').unwrap_or((pid.as_str(), ""));
        // 停摘自足：依赖名单在账本记录移除**之前**取得，且仅依赖账本自身字段——与 installPath 树是否删除无关
        // （#271 后共享 catalog 内的树不再被本函数删除）。
        let mut deps: Vec<BundleId> = Vec::new();
        let mut removal_failed = false;
        for rec in records {
            if let Some(install_path) = rec.install_path.as_deref().filter(|s| !s.is_empty()) {
                // #271：只删 plugin 独占外部 clone；共享 catalog 归 marketplace 级清理。
                if remove_plugin_install_path(Path::new(install_path), home, marketplace, plugin)
                    == InstallPathRemoval::Failed
                {
                    tracing::error!(
                        plugin = %pid,
                        path = %crate::settings::redaction::sanitize_source_path(install_path),
                        "gc: failed to remove exclusive plugin clone; keeping ledger entry, skills and MCP servers for retry"
                    );
                    removal_failed = true;
                    break;
                }
            }
            for id in &rec.mcp_servers {
                if !deps.contains(id) {
                    deps.push(id.clone());
                }
            }
        }
        if removal_failed {
            continue;
        }
        // #139/§4.9.1-2 回收判据：无其他 plugin 依赖 ∧ 非用户声明（`non_plugin_bundle_ids` 已含 durable/
        // flag/embed 全非-plugin 路径）。用户/宿主自有 server 永不连坐。
        // #325：已清理的 pid 已从 `installed.plugins` 移除（见下），同批后续 pid 不会把它计为依赖者。
        let other = other_plugin_mcp_deps(&installed, pid);
        let reclaim = reclaimable_mcp_deps(&deps, &other, non_plugin_bundle_ids);

        // #325 五次复审 🟡6：账本移除走严格事务接口（File store 锁内 strict RMW：损坏不重写、写失败 Err；
        // 默认 fake/custom store 更新后严格回读确认）。必须在注销 SKILL / 停摘 MCP / 内存视图移除之前；
        // Err → 保留账本 / SKILL / MCP 并 skip 该 pid（可重试）。
        if let Err(e) = store.try_remove_installed_plugin(pid) {
            tracing::error!(
                plugin = %pid,
                error = %e,
                "gc: failed to transactionally remove installed_plugins entry; keeping ledger, skills and MCP servers (retryable)"
            );
            continue;
        }
        installed.plugins.shift_remove(pid);

        // 无 '@' → marketplace 空（不注销）。
        if !marketplace.is_empty() {
            unregister_marketplace_skills(registry, marketplace, Some(plugin));
        }

        if let Some(teardown) = mcp_teardown {
            if !reclaim.is_empty() {
                teardown.teardown(reclaim.clone()).await;
            }
        }

        removed.push(pid.clone());
        tracing::info!(plugin = %pid, deps = ?deps, reclaimed = ?reclaim, "gc: removed orphan plugin");
    }
    removed
}

#[cfg(test)]
mod recycle_criterion_tests_139 {
    use super::*;

    fn bid(s: &str) -> BundleId {
        BundleId::try_from(s.to_string()).unwrap()
    }
    fn rec_with(ids: &[&str]) -> InstalledPluginRecord {
        InstalledPluginRecord {
            install_path: Some("/p".to_string()),
            mcp_servers: ids.iter().map(|s| bid(s)).collect(),
            extra: Map::new(),
        }
    }

    /// **F1 判据形状**：ledger 序列化为**纯 bundle_id 数组**——无 provenance、无 name、字段名 `mcpServers`。
    /// 与 python-sdk 磁盘格式逐字节一致。
    #[test]
    fn ledger_serializes_mcp_servers_as_pure_bundle_id_array_139() {
        let rec = rec_with(&["acme-audit", "shared-fs"]);
        let v = serde_json::to_value(&rec).unwrap();
        assert_eq!(
            v["mcpServers"],
            serde_json::json!(["acme-audit", "shared-fs"]),
            "F1：纯 bundle_id 数组"
        );
        assert!(
            v.get("bundledMcpServers").is_none(),
            "旧字段名 MUST NOT 出现（检测即丢弃，无 name→id 映射）"
        );
        // 无 provenance / 无 name：数组元素是裸字符串，不是对象。
        assert!(v["mcpServers"]
            .as_array()
            .unwrap()
            .iter()
            .all(Value::is_string));
    }

    /// **§4.9.1-2 四景**（Discussion #32）：回收 X ⟺ 无其他 plugin 依赖 X ∧ X 非用户声明。
    /// ① 无人依赖 ∧ 非用户声明 → 回收；② 其他 plugin 仍依赖 → 保留；③④ 用户/宿主声明（durable/flag/embed，
    /// 含碰撞景：同 bundle_id 既被 plugin 声明又被非-plugin 路径声明）→ **永不连坐**。
    #[test]
    fn reclaimable_criterion_four_scenarios_139() {
        let (x, y, z) = (bid("x"), bid("y"), bid("z"));
        let deps = vec![x.clone(), y.clone(), z.clone()];
        let other: HashSet<BundleId> = [y].into_iter().collect(); // ② B 仍依赖 y
        let non_plugin: HashSet<BundleId> = [z].into_iter().collect(); // ③④ 用户/宿主声明 z
        assert_eq!(
            reclaimable_mcp_deps(&deps, &other, &non_plugin),
            vec![x],
            "只回收「无其他 plugin 依赖 ∧ 非用户声明」者"
        );
    }

    /// **回归（#139 验收）**：A 引入 X → B 依赖 X → 卸载 A（**X 保留**）→ 卸载 B（**X 回收，不泄漏**）。
    #[test]
    fn ab_handoff_keeps_then_reclaims_shared_dep_139() {
        let x = bid("x");
        let mut installed = InstalledPlugins::default();
        installed
            .plugins
            .insert("a@mp".into(), vec![rec_with(&["x"])]);
        installed
            .plugins
            .insert("b@mp".into(), vec![rec_with(&["x"])]);

        // 卸载 A：B 仍声明依赖 X ⇒ 不回收（X 保留，B 不被打断）。
        let other_a = other_plugin_mcp_deps(&installed, "a@mp");
        assert!(other_a.contains(&x));
        assert!(
            reclaimable_mcp_deps(std::slice::from_ref(&x), &other_a, &HashSet::new()).is_empty(),
            "卸载 A 时 X MUST 保留（B 仍依赖）"
        );

        // A 记录移除后卸载 B：无人再依赖 ⇒ 回收（不泄漏成僵尸）。
        installed.plugins.shift_remove("a@mp");
        let other_b = other_plugin_mcp_deps(&installed, "b@mp");
        assert_eq!(
            reclaimable_mcp_deps(std::slice::from_ref(&x), &other_b, &HashSet::new()),
            vec![x],
            "卸载 B 时 X MUST 被回收（无人再依赖，不泄漏）"
        );
    }

    /// **永不连坐**：X 被 plugin 声明，同时经**非-plugin 路径**（user/project/local durable、flag `--mcp-config`、
    /// embed 宿主构造入参 —— 三者在 resolve 输出中皆 `origin != plugin`）声明 ⇒ 卸载该 plugin 时 X **不回收**。
    /// 这是 Discussion #32 裁决「判据锚 origin 权威集」的核心可观测后果（#147 让 embed 进入该集）。
    #[test]
    fn non_plugin_declared_never_collateral_including_embed_139() {
        let x = bid("x");
        // resolve 输出中 origin != plugin 的 bundle_id 集（durable / flag / embed 同源同域）。
        let non_plugin: HashSet<BundleId> = [x.clone()].into_iter().collect();
        assert!(
            reclaimable_mcp_deps(&[x], &HashSet::new(), &non_plugin).is_empty(),
            "碰撞景：origin != plugin ⇒ MUST NOT 回收（用户/宿主自有 server 永不连坐）"
        );
    }

    /// **旧格式检测即丢弃**：磁盘上的 `bundledMcpServers`（name 数组）反序列化后 **MUST NOT** 进入
    /// `mcp_servers`（无 name→id 映射）；它落进 `extra`，由 `discard_legacy_bundled_mcp_servers` 显式丢弃。
    #[test]
    fn legacy_bundled_name_array_is_not_mapped_into_mcp_servers_139() {
        let legacy = serde_json::json!({
            "installPath": "/p",
            "bundledMcpServers": ["Legacy.Name", "another"],
            "scope": "user"
        });
        let rec: InstalledPluginRecord = serde_json::from_value(legacy).unwrap();
        assert!(
            rec.mcp_servers.is_empty(),
            "旧 name 数组 MUST NOT 被映射成 bundle_id（丢弃 + 从意图重建）"
        );
        // 旧键落进 extra（故需 `discard_legacy_bundled_mcp_servers` 显式清理，否则会原样回写）。
        assert!(rec.extra.contains_key("bundledMcpServers"));
    }

    /// `other_plugin_mcp_deps` MUST 排除自身（否则自己的声明会让自己永不可回收 = 泄漏）。
    #[test]
    fn other_plugin_deps_excludes_self_139() {
        let mut installed = InstalledPlugins::default();
        installed
            .plugins
            .insert("a@mp".into(), vec![rec_with(&["only-mine"])]);
        assert!(
            other_plugin_mcp_deps(&installed, "a@mp").is_empty(),
            "排除自身 ⇒ 独占依赖可回收"
        );
    }

    /// **#284（mirror python#262）**：scoped uninstall 的同 pid retained 记录仍声明依赖 ⇒ 计入「仍有依赖者」，
    /// X 不可回收；retained 未声明 X ⇒ 照常回收（判据仍是「无任何剩余记录声明 ∧ 非用户声明」）。
    #[test]
    fn retained_records_are_dependents_284() {
        let x = bid("x");
        let mut installed = InstalledPlugins::default();
        installed
            .plugins
            .insert("a@mp".into(), vec![rec_with(&["x"])]);

        // retained（同 pid 另一 scope）仍声明 x → 不可回收。
        let retained = vec![rec_with(&["x"])];
        let other = other_plugin_mcp_deps_with_retained(&installed, "a@mp", &retained);
        assert!(other.contains(&x), "retained 记录仍声明依赖 ⇒ 计入依赖者");
        assert!(
            reclaimable_mcp_deps(std::slice::from_ref(&x), &other, &HashSet::new()).is_empty(),
            "retained 仍依赖 ⇒ X MUST 保留"
        );

        // retained 未声明 x → 无人再依赖，照常回收。
        let retained_without = vec![rec_with(&[])];
        let other = other_plugin_mcp_deps_with_retained(&installed, "a@mp", &retained_without);
        assert_eq!(
            reclaimable_mcp_deps(std::slice::from_ref(&x), &other, &HashSet::new()),
            vec![x],
            "无任何剩余记录声明 ⇒ X MUST 回收（无泄漏）"
        );
    }

    /// 2 参 `other_plugin_mcp_deps` 等价于 retained 空 slice——整 pid 移除的既有语义不变（#284 additive）。
    #[test]
    fn two_arg_helper_equals_empty_retained_284() {
        let mut installed = InstalledPlugins::default();
        installed
            .plugins
            .insert("a@mp".into(), vec![rec_with(&["x"])]);
        installed
            .plugins
            .insert("b@mp".into(), vec![rec_with(&["y"])]);
        assert_eq!(
            other_plugin_mcp_deps(&installed, "a@mp"),
            other_plugin_mcp_deps_with_retained(&installed, "a@mp", &[]),
            "2 参入口 MUST 委托空 retained"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::staging::KnownMarketplaceRecord;
    use smcp::A2CSkillRef;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tracing::instrument::WithSubscriber;

    // ---- 内存 store 替身 / in-memory store fake -------------------------------
    #[derive(Default)]
    struct MemStore {
        known: Mutex<KnownMarketplaces>,
        installed: Mutex<InstalledPlugins>,
        intent: Mutex<InstalledPluginsIntent>,
        known_update_calls: Mutex<usize>,
    }

    impl KnownMarketplaceRecorder for MemStore {
        fn record(&self, record: KnownMarketplaceRecord<'_>) {
            let mut known = self.known.lock().unwrap();
            let entry = known
                .marketplaces
                .entry(record.name.to_string())
                .or_default();
            entry.source = record.source.clone();
            entry.extra.insert(
                "installLocation".into(),
                Value::String(record.install_location.to_string_lossy().into_owned()),
            );
            if let Some(sha) = record.commit_sha {
                entry
                    .extra
                    .insert("commitSha".into(), Value::String(sha.to_string()));
            }
            entry
                .extra
                .insert("autoUpdate".into(), Value::Bool(record.auto_update));
        }

        /// #267：与真实 store 同语义——`Some` 覆盖、`None` 保留既有基线。
        fn record_with_baseline(&self, record: KnownMarketplaceRecord<'_>, baseline: Option<&str>) {
            let name = record.name.to_string();
            self.record(record);
            if let Some(b) = baseline {
                let mut known = self.known.lock().unwrap();
                known
                    .marketplaces
                    .entry(name)
                    .or_default()
                    .manifest_name_baseline = Some(b.to_string());
            }
        }
    }

    impl SkillGovernanceStore for MemStore {
        fn load_known_marketplaces(&self) -> KnownMarketplaces {
            self.known.lock().unwrap().clone()
        }
        fn update_known_marketplaces(&self, mutate: &mut dyn FnMut(&mut KnownMarketplaces)) {
            *self.known_update_calls.lock().unwrap() += 1;
            mutate(&mut self.known.lock().unwrap());
        }
        fn load_installed_plugins(&self) -> InstalledPlugins {
            self.installed.lock().unwrap().clone()
        }
        fn update_installed_plugins(&self, mutate: &mut dyn FnMut(&mut InstalledPlugins)) {
            mutate(&mut self.installed.lock().unwrap());
        }
        fn load_installed_plugins_intent(&self) -> InstalledPluginsIntent {
            self.intent.lock().unwrap().clone()
        }
        fn update_installed_plugins_intent(
            &self,
            mutate: &mut dyn FnMut(&mut InstalledPluginsIntent),
        ) {
            mutate(&mut self.intent.lock().unwrap());
        }
        fn as_recorder(&self) -> &dyn KnownMarketplaceRecorder {
            self
        }
    }

    /// #325：只覆写 `record`（不覆写 `record_with_baseline`，默认实现丢弃 baseline）的 fake store；
    /// `update_known_marketplaces`（必需 trait 方法）直接对内存账本执行闭包并计数，支持注入并发条目与
    /// 模拟写失败（丢弃更新）。
    struct InstrumentedStore {
        known: Mutex<KnownMarketplaces>,
        installed: Mutex<InstalledPlugins>,
        intent: Mutex<InstalledPluginsIntent>,
        record_calls: Mutex<usize>,
        update_calls: Mutex<usize>,
        /// 每次 update 闭包执行前目标条目是否已存在（断言「落账前不出现账本条目」）。
        target_present_before_update: Mutex<Vec<bool>>,
        target_name: String,
        /// 若 Some：update 闭包执行前插入该条目（模拟并发写入者）。
        inject_before_update: Mutex<Option<(String, KnownMarketplaceEntry)>>,
        /// true：update 丢弃全部修改（模拟写失败 / 未落盘）。
        drop_updates: Mutex<bool>,
        /// true：update_known_marketplaces 不调用闭包（模拟 store 失约；写状态保持 None）。
        skip_update_closure: Mutex<bool>,
        /// true：update_installed_plugins 丢弃修改（模拟账本落盘失败）。
        drop_installed_updates: Mutex<bool>,
        /// true：try_load_installed_plugins 返回 Err（模拟账本损坏/不可读）。
        fail_installed_readback: Mutex<bool>,
    }

    impl InstrumentedStore {
        fn new(target_name: &str) -> Self {
            Self {
                known: Mutex::new(KnownMarketplaces::default()),
                installed: Mutex::new(InstalledPlugins::default()),
                intent: Mutex::new(InstalledPluginsIntent::default()),
                record_calls: Mutex::new(0),
                update_calls: Mutex::new(0),
                target_present_before_update: Mutex::new(Vec::new()),
                target_name: target_name.to_string(),
                inject_before_update: Mutex::new(None),
                drop_updates: Mutex::new(false),
                skip_update_closure: Mutex::new(false),
                drop_installed_updates: Mutex::new(false),
                fail_installed_readback: Mutex::new(false),
            }
        }
        fn inject_before_update(&self, name: &str, entry: KnownMarketplaceEntry) {
            *self.inject_before_update.lock().unwrap() = Some((name.to_string(), entry));
        }
        fn set_drop_updates(&self, drop: bool) {
            *self.drop_updates.lock().unwrap() = drop;
        }
        fn set_skip_update_closure(&self, skip: bool) {
            *self.skip_update_closure.lock().unwrap() = skip;
        }
        fn set_drop_installed_updates(&self, drop: bool) {
            *self.drop_installed_updates.lock().unwrap() = drop;
        }
        fn set_fail_installed_readback(&self, fail: bool) {
            *self.fail_installed_readback.lock().unwrap() = fail;
        }
    }

    impl KnownMarketplaceRecorder for InstrumentedStore {
        fn record(&self, record: KnownMarketplaceRecord<'_>) {
            *self.record_calls.lock().unwrap() += 1;
            // 仅 record（无 record_with_baseline）：故意丢弃 baseline / commitSha / 时间戳，验证 rebind
            // 不依赖可选默认方法。
            let mut known = self.known.lock().unwrap();
            let entry = known
                .marketplaces
                .entry(record.name.to_string())
                .or_default();
            entry.source = record.source.clone();
            entry.extra.insert(
                "installLocation".into(),
                Value::String(record.install_location.to_string_lossy().into_owned()),
            );
        }
    }

    impl SkillGovernanceStore for InstrumentedStore {
        fn load_known_marketplaces(&self) -> KnownMarketplaces {
            self.known.lock().unwrap().clone()
        }
        fn update_known_marketplaces(&self, mutate: &mut dyn FnMut(&mut KnownMarketplaces)) {
            *self.update_calls.lock().unwrap() += 1;
            if *self.skip_update_closure.lock().unwrap() {
                return;
            }
            let drop = *self.drop_updates.lock().unwrap();
            let inject = self.inject_before_update.lock().unwrap().take();
            let mut data = self.known.lock().unwrap().clone();
            if let Some((name, entry)) = inject {
                data.marketplaces.insert(name, entry);
            }
            self.target_present_before_update
                .lock()
                .unwrap()
                .push(data.marketplaces.contains_key(&self.target_name));
            mutate(&mut data);
            if !drop {
                *self.known.lock().unwrap() = data;
            }
        }
        fn load_installed_plugins(&self) -> InstalledPlugins {
            self.installed.lock().unwrap().clone()
        }
        fn try_load_installed_plugins(
            &self,
        ) -> Result<InstalledPlugins, crate::settings::store::SettingsStoreError> {
            if *self.fail_installed_readback.lock().unwrap() {
                return Err(crate::settings::store::SettingsStoreError::Io {
                    path: std::path::PathBuf::from("fake-installed-plugins.json"),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "corrupt installed_plugins",
                    ),
                });
            }
            Ok(self.load_installed_plugins())
        }
        fn update_installed_plugins(&self, mutate: &mut dyn FnMut(&mut InstalledPlugins)) {
            let drop = *self.drop_installed_updates.lock().unwrap();
            let mut data = self.installed.lock().unwrap().clone();
            mutate(&mut data);
            if !drop {
                *self.installed.lock().unwrap() = data;
            }
        }
        fn load_installed_plugins_intent(&self) -> InstalledPluginsIntent {
            self.intent.lock().unwrap().clone()
        }
        fn update_installed_plugins_intent(
            &self,
            mutate: &mut dyn FnMut(&mut InstalledPluginsIntent),
        ) {
            mutate(&mut self.intent.lock().unwrap());
        }
        fn as_recorder(&self) -> &dyn KnownMarketplaceRecorder {
            self
        }
    }

    // ---- teardown 替身 / teardown fake ---------------------------------------
    struct RecordingTeardown {
        torn: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl McpTeardown for RecordingTeardown {
        async fn teardown(&self, servers: Vec<BundleId>) {
            self.torn
                .lock()
                .unwrap()
                .extend(servers.iter().map(|b| b.as_str().to_string()));
        }
    }

    fn mp_ref(name: &str, marketplace: &str, path: &Path) -> A2CSkillRef {
        A2CSkillRef {
            name: name.to_string(),
            source: format!("marketplace:{marketplace}"),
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

    fn declared(json: Value) -> Map<String, Value> {
        json.as_object().unwrap().clone()
    }

    // ---- 纯声明视图提取 / declared-view extraction ----------------------------
    #[test]
    fn declared_views_skip_invalid_and_disabled() {
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {
                "acme": {"source": {"type": "git", "url": "u"}},
                "Bad Name": {"source": {}},          // 非法名 → 跳过
                "weird": "not-an-object"               // 非对象 → 跳过
            },
            "enabledPlugins": {
                "audit@acme": true,
                "lint@acme": false,                    // 禁用：仍是「已声明」（非孤儿）
                "fmt@other": true
            }
        }));
        assert_eq!(
            declared_marketplace_names(&d),
            HashSet::from(["acme".to_string()])
        );
        // declared_plugin_ids 含 false 项（仅 key 缺失才算孤儿）。
        assert_eq!(
            declared_plugin_ids(&d),
            HashSet::from([
                "audit@acme".to_string(),
                "lint@acme".to_string(),
                "fmt@other".to_string()
            ])
        );
        // enabled (true) plugin names for acme：仅 audit（lint=false 排除，fmt@other 后缀不符）。
        assert_eq!(
            enabled_plugin_names_for("acme", &d),
            HashSet::from(["audit".to_string()])
        );
    }

    // ---- 意图引用匹配 / intent reference matching ----------------------------
    #[test]
    fn intent_reference_ids_union_intent_and_enabled_any_value() {
        let mut intent = InstalledPluginsIntent::default();
        for pid in ["audit@acme", "lint@team", "@acme"] {
            intent.installed_plugins.insert(pid.to_string());
        }
        let enabled = serde_json::json!({
            "audit@acme": true,   // 与 intent 重复 → 去重
            "fix@acme": false,    // false 也是意图引用（fail-closed）
            "fmt@other": true,    // 后缀不符 → 排除
        });
        assert_eq!(
            intent_reference_ids("acme", &intent, Some(&enabled)),
            vec!["audit@acme".to_string(), "fix@acme".to_string()]
        );

        // 无 settings 层 / settings 非对象 → 仅 intent 源（lint@team 后缀不符、@acme 空 plugin 均排除）。
        assert_eq!(
            intent_reference_ids("acme", &intent, None),
            vec!["audit@acme".to_string()]
        );
        assert_eq!(
            intent_reference_ids("acme", &intent, Some(&Value::Null)),
            vec!["audit@acme".to_string()]
        );
    }

    // ---- safe_rmtree 越界守卫 / guarded removal ------------------------------
    #[test]
    fn safe_rmtree_refuses_outside_home() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("f"), b"x").unwrap();
        // outside 不在 home 内 → 拒删，目录仍在。
        assert!(!safe_rmtree(&outside, &home), "盘外路径必须返回 false");
        assert!(outside.exists(), "盘外目录不应被删");

        let inside = home.join("marketplace").join("acme");
        std::fs::create_dir_all(&inside).unwrap();
        assert!(safe_rmtree(&inside, &home), "home 内目录应被删");
        assert!(!inside.exists(), "home 内目录应被删");
    }

    /// #325 🟡：悬空 symlink 与 stat 错误不得被当成「已删除」返回 true。
    #[cfg(unix)]
    #[test]
    fn safe_rmtree_refuses_dangling_symlink_and_stat_errors_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let mp = home.join("marketplace");
        std::fs::create_dir_all(&mp).unwrap();
        let dangling = mp.join("dangling");
        symlink(tmp.path().join("does-not-exist"), &dangling).unwrap();

        assert!(
            !safe_rmtree(&dangling, &home),
            "悬空 symlink 必须返回 false（不能当作已删除）"
        );
        assert!(
            std::fs::symlink_metadata(&dangling).is_ok(),
            "悬空 symlink 本身必须保留"
        );

        // 父段是普通文件 → symlink_metadata 报 ENOTDIR（非 NotFound）→ 拒绝。
        let file = home.join("afile");
        std::fs::write(&file, b"x").unwrap();
        assert!(
            !safe_rmtree(&file.join("sub"), &home),
            "stat 错误（ENOTDIR）必须返回 false"
        );
    }

    /// #325 🟡：中间路径段为 symlink（即使仍解析在 Home 内）必须拒删，防止误删共享树。
    #[cfg(unix)]
    #[test]
    fn safe_rmtree_refuses_intermediate_symlink_component_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let shared = home.join("marketplace/shared/acme");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("keep"), b"y").unwrap();
        let plugins = home.join("marketplace/.plugins");
        symlink(home.join("marketplace/shared"), &plugins).unwrap();

        let target = plugins.join("acme");
        assert!(
            !safe_rmtree(&target, &home),
            "中间路径段为 symlink 必须拒删"
        );
        assert!(
            shared.join("keep").exists(),
            "共享树不得被经中间 symlink 误删"
        );
        assert!(
            std::fs::symlink_metadata(&plugins).is_ok(),
            "symlink 自身保留"
        );
    }

    /// #325 🔴2：祖先为逃逸/悬空 symlink（叶子不存在）与盘外不存在路径都必须先过守卫 → `false`。
    #[cfg(unix)]
    #[test]
    fn safe_rmtree_refuses_symlinked_ancestor_even_when_leaf_missing_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();

        // 逃逸祖先 symlink + 不存在的后代叶子：NotFound 不得绕过守卫。
        symlink(&outside, home.join("escape")).unwrap();
        let escaped_leaf = home.join("escape/missing/deep");
        assert!(
            !safe_rmtree(&escaped_leaf, &home),
            "逃逸祖先 + 缺失叶子必须 false"
        );
        assert!(
            !removal_path_is_safe(&escaped_leaf, &home),
            "预检同样必须拒绝逃逸祖先 + 缺失叶子"
        );
        assert!(std::fs::symlink_metadata(home.join("escape")).is_ok());

        // 悬空祖先 symlink + 不存在的叶子。
        symlink(tmp.path().join("does-not-exist"), home.join("dangling")).unwrap();
        let dangling_leaf = home.join("dangling/sub");
        assert!(
            !safe_rmtree(&dangling_leaf, &home),
            "悬空祖先 + 缺失叶子必须 false"
        );
        assert!(std::fs::symlink_metadata(home.join("dangling")).is_ok());

        // 盘外不存在的路径：词法守卫先行 → false（即使文件系统上不存在）。
        let outside_missing = tmp.path().join("outside-missing/sub/deep");
        assert!(
            !safe_rmtree(&outside_missing, &home),
            "盘外不存在路径必须 false"
        );
        assert!(!removal_path_is_safe(&outside_missing, &home));
        // Home 根自身不得被删。
        assert!(!safe_rmtree(&home, &home), "不得删除 SKILL Home 根自身");
        assert!(home.exists());
    }

    /// #325 🔴2：clone 祖先为逃逸 symlink 且叶子缺失 → prune 必须拒绝并保留账本。
    #[cfg(unix)]
    #[test]
    fn prune_keeps_ledger_when_clone_ancestor_is_escaped_symlink_with_missing_leaf_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        // home/marketplace 指向盘外；acme 叶子在盘外不存在。
        symlink(&outside, home.join("marketplace")).unwrap();
        let store = MemStore::default();
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &serde_json::json!({"type": "git", "url": "u"}),
            install_location: &outside.join("acme"),
            commit_sha: None,
            auto_update: false,
            changed: false,
        });
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("p:s", "acme", &home));

        let removed = prune_marketplaces(&["acme".to_string()], &mut reg, &home, &store);
        assert!(
            removed.is_empty(),
            "缺失叶子 + 逃逸祖先不得报告已清理: {removed:?}"
        );
        assert!(
            store
                .load_known_marketplaces()
                .marketplaces
                .contains_key("acme"),
            "守卫拒绝必须保留账本条目"
        );
        assert!(reg.contains("p:s"), "守卫拒绝不得注销 SKILL");
        assert!(
            std::fs::symlink_metadata(home.join("marketplace")).is_ok(),
            "symlink 祖先不受影响"
        );
    }

    /// #271：删除谓词边界——只有独占外部 clone（含 `git-subdir` 后代）才删；共享 catalog / 兄弟目录 /
    /// 非法段一律保留。
    #[test]
    fn remove_plugin_install_path_boundaries_271() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ext_root = home.join("marketplace/.plugins/acme/audit");
        let catalog = home.join("marketplace/acme/plugins/audit");
        let elsewhere = home.join("elsewhere");
        for d in [&ext_root, &catalog, &elsewhere] {
            std::fs::create_dir_all(d).unwrap();
        }
        let ext_sub = ext_root.join("pkg/sub");
        std::fs::create_dir_all(&ext_sub).unwrap();
        let sibling = home.join("marketplace/.plugins/acme/audit2");
        std::fs::create_dir_all(&sibling).unwrap();

        // 保留：共享 catalog / 无关路径 / 兄弟 plugin / 空与非法段 / 空路径。
        assert_eq!(
            remove_plugin_install_path(&catalog, &home, "acme", "audit"),
            InstallPathRemoval::NotExclusive
        );
        assert!(catalog.exists());
        assert_eq!(
            remove_plugin_install_path(&elsewhere, &home, "acme", "audit"),
            InstallPathRemoval::NotExclusive
        );
        assert_eq!(
            remove_plugin_install_path(&sibling, &home, "acme", "audit"),
            InstallPathRemoval::NotExclusive
        );
        assert!(sibling.exists());
        assert_eq!(
            remove_plugin_install_path(Path::new(""), &home, "acme", "audit"),
            InstallPathRemoval::NotExclusive
        );
        assert_eq!(
            remove_plugin_install_path(&ext_root, &home, "", "audit"),
            InstallPathRemoval::NotExclusive
        );
        assert_eq!(
            remove_plugin_install_path(&ext_root, &home, "acme", ".."),
            InstallPathRemoval::NotExclusive
        );
        assert!(ext_root.exists());
        // `..` 穿越：归一后落在 ext root 外 → 保留（词法归一不放宽删除边界）。
        let traversal = ext_root.join("../../acme/plugins/audit");
        assert_eq!(
            remove_plugin_install_path(&traversal, &home, "acme", "audit"),
            InstallPathRemoval::NotExclusive
        );

        // 删除：ext 子目录 → 删整个独占 clone 根；共享 catalog 不受影响。
        assert_eq!(
            remove_plugin_install_path(&ext_sub, &home, "acme", "audit"),
            InstallPathRemoval::Removed
        );
        assert!(!ext_root.exists(), "subdir installPath → 删除独占 clone 根");
        assert!(catalog.exists());

        // 删除：ext 根本身（重建后）。
        std::fs::create_dir_all(&ext_root).unwrap();
        assert_eq!(
            remove_plugin_install_path(&ext_root, &home, "acme", "audit"),
            InstallPathRemoval::Removed
        );
        assert!(!ext_root.exists());

        // 缺失路径：词法命中，safe_rmtree no-op、不 panic。
        assert_eq!(
            remove_plugin_install_path(&ext_root, &home, "acme", "audit"),
            InstallPathRemoval::Removed
        );
    }

    /// #271：ext root 被植入指向 Home 外的 symlink 时，`safe_rmtree` 的 canonicalize 守卫拒删，目标存活。
    #[cfg(unix)]
    #[test]
    fn remove_plugin_install_path_refuses_symlinked_ext_root_escape_271() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), "keep").unwrap();
        let ext_root = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(ext_root.parent().unwrap()).unwrap();
        symlink(&outside, &ext_root).unwrap();

        assert_eq!(
            remove_plugin_install_path(&ext_root, &home, "acme", "audit"),
            InstallPathRemoval::Failed
        );
        assert!(
            outside.join("keep.txt").exists(),
            "symlink 目标（Home 外）MUST NOT 被删除"
        );
        assert!(ext_root.exists(), "symlink 本身保留（拒删越界路径）");
    }

    // ---- unregister by source / plugin prefix --------------------------------
    #[test]
    fn unregister_marketplace_skills_filters_by_source_and_plugin() {
        let mut reg = SkillRegistry::new();
        let p = Path::new("/tmp/x");
        reg.register(mp_ref("audit:code-review", "acme", p));
        reg.register(mp_ref("audit:lint", "acme", p));
        reg.register(mp_ref("other:thing", "acme", p));
        reg.register(mp_ref("audit:x", "beta", p)); // 不同 marketplace

        // 限定 plugin=audit @ acme → 仅注销 audit:* of acme。
        unregister_marketplace_skills(&mut reg, "acme", Some("audit"));
        assert!(!reg.contains("audit:code-review"));
        assert!(!reg.contains("audit:lint"));
        assert!(reg.contains("other:thing"), "其它 plugin 保留");
        assert!(reg.contains("audit:x"), "其它 marketplace 保留");

        // 不限定 plugin → 注销 acme 全部。
        unregister_marketplace_skills(&mut reg, "acme", None);
        assert!(!reg.contains("other:thing"));
        assert!(reg.contains("audit:x"));
    }

    // ---- 孤儿 marketplace：list + prune --------------------------------------
    #[test]
    fn list_and_prune_orphan_marketplaces() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let store = MemStore::default();
        // 物化两个 marketplace；声明只剩 acme → beta 为孤儿。
        for mp in ["acme", "beta"] {
            let dir = marketplace_skill_dir(&home, mp, &[]);
            std::fs::create_dir_all(&dir).unwrap();
            store.record(KnownMarketplaceRecord {
                name: mp,
                source: &serde_json::json!({"type": "git", "url": mp}),
                install_location: &dir,
                commit_sha: Some("deadbeef"),
                auto_update: false,
                changed: true,
            });
        }
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": "acme"}}}
        }));
        assert_eq!(
            list_orphan_marketplaces(&d, &store),
            vec!["beta".to_string()]
        );

        // registry 里 beta 的 SKILL 应被 prune 注销，clone 树被删，store 条目移除。
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("p:s", "beta", &home));
        let removed = prune_marketplaces(&["beta".to_string()], &mut reg, &home, &store);
        assert_eq!(removed, vec!["beta".to_string()]);
        assert!(!reg.contains("p:s"));
        assert!(!marketplace_skill_dir(&home, "beta", &[]).exists());
        assert!(!store
            .load_known_marketplaces()
            .marketplaces
            .contains_key("beta"));
        assert!(store
            .load_known_marketplaces()
            .marketplaces
            .contains_key("acme"));
    }

    /// #325：删除失败（符号链接逃逸被拒删）→ 保留账本条目、不报告已清理。
    #[cfg(unix)]
    #[test]
    fn prune_keeps_ledger_when_delete_fails() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        let mp_root = home.join("marketplace");
        std::fs::create_dir_all(&mp_root).unwrap();
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        symlink(&outside, &clone_dir).unwrap();

        let store = MemStore::default();
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &serde_json::json!({"type": "git", "url": "u"}),
            install_location: &clone_dir,
            commit_sha: None,
            auto_update: false,
            changed: false,
        });
        // 外部 plugin 树真实存在：clone 删除失败必须短路，不得继续删外部树。
        let ext_tree = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&ext_tree).unwrap();
        std::fs::write(ext_tree.join("keep"), b"y").unwrap();
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("p:s", "acme", &home));

        let removed = prune_marketplaces(&["acme".to_string()], &mut reg, &home, &store);
        assert!(removed.is_empty(), "删除失败不得报告已清理: {removed:?}");
        assert!(
            store
                .load_known_marketplaces()
                .marketplaces
                .contains_key("acme"),
            "删除失败必须保留账本条目"
        );
        assert!(
            reg.contains("p:s"),
            "删除失败不得注销 SKILL（对齐 python：清空成功后才注销）"
        );
        assert!(outside.join("keep").exists(), "盘外目标不得被删");
        assert!(
            ext_tree.join("keep").exists(),
            "clone 删除失败必须短路：外部 plugin 树不得被删"
        );
    }

    /// #325 🟡9：外部树预检失败（symlink 逃逸）→ clone 也不得删（预检先于任何删除），账本/SKILL 保留。
    #[cfg(unix)]
    #[test]
    fn prune_keeps_clone_when_external_tree_preflight_fails_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
        let ext_root = home.join("marketplace/.plugins");
        std::fs::create_dir_all(&ext_root).unwrap();
        symlink(&outside, ext_root.join("acme")).unwrap();

        let store = MemStore::default();
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &serde_json::json!({"type": "git", "url": "u"}),
            install_location: &clone_dir,
            commit_sha: None,
            auto_update: false,
            changed: false,
        });
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("p:s", "acme", &home));

        let removed = prune_marketplaces(&["acme".to_string()], &mut reg, &home, &store);
        assert!(
            removed.is_empty(),
            "外部树预检失败不得报告已清理: {removed:?}"
        );
        assert!(
            clone_dir.join("SENTINEL-CLONE").exists(),
            "外部树预检失败时 clone 也必须保留（不得半删）"
        );
        assert!(
            store
                .load_known_marketplaces()
                .marketplaces
                .contains_key("acme"),
            "账本条目保留"
        );
        assert!(reg.contains("p:s"), "SKILL 保留");
        assert!(outside.join("keep").exists(), "盘外目标不得被删");
    }

    /// #325 🟡9：clone 已删 + 外部树 IO 失败的部分态 → SKILL 注销（与已删 clone 一致）、账本保留可重试、
    /// 返回空（失败信号），日志明确区分部分失败。
    #[cfg(unix)]
    #[test]
    fn prune_partial_failure_unregisters_skills_and_keeps_ledger_325() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
        let ext_root = home.join("marketplace/.plugins/acme");
        let locked = ext_root.join("audit");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("keep"), b"y").unwrap();
        // 预检只看路径/类型（通过）；remove_dir_all 因不可写目录 IO 失败。
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        let store = MemStore::default();
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &serde_json::json!({"type": "git", "url": "u"}),
            install_location: &clone_dir,
            commit_sha: None,
            auto_update: false,
            changed: false,
        });
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("p:s", "acme", &home));
        let (logs, subscriber) = capture_subscriber();
        let removed = tracing::subscriber::with_default(subscriber, || {
            prune_marketplaces(&["acme".to_string()], &mut reg, &home, &store)
        });
        // 测试清理前恢复权限（临时目录 drop 需要可遍历/删除）。
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
        let logs_text = logs.contents();

        assert!(removed.is_empty(), "部分失败不得报告已清理: {removed:?}");
        assert!(!clone_dir.exists(), "clone 已删除");
        assert!(
            !reg.contains("p:s"),
            "clone 已删时 SKILL 必须注销（registry 与磁盘一致）"
        );
        assert!(
            store
                .load_known_marketplaces()
                .marketplaces
                .contains_key("acme"),
            "部分失败必须保留账本条目以便重试"
        );
        assert!(locked.join("keep").exists(), "外部树残留（IO 失败）");
        assert!(
            logs_text.contains("partial removal"),
            "日志必须明确区分部分失败: {logs_text}"
        );
    }

    // ---- 孤儿 plugin：list + gc（含 bundled MCP teardown）---------------------
    #[tokio::test]
    async fn list_and_gc_orphan_plugins_with_teardown() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        // 独占外部 clone 的正确布局：`.plugins/<mp>/<plugin>`（#271 后按此边界判定删除）。
        let install_path = home
            .join("marketplace")
            .join(".plugins")
            .join("acme")
            .join("audit");
        std::fs::create_dir_all(&install_path).unwrap();

        let store = MemStore::default();
        store.update_installed_plugins(&mut |data| {
            data.plugins.insert(
                "audit@acme".to_string(),
                vec![InstalledPluginRecord {
                    install_path: Some(install_path.to_string_lossy().into_owned()),
                    mcp_servers: vec![BundleId::try_from("audit-mcp".to_string()).unwrap()],
                    extra: Map::new(),
                }],
            );
            data.plugins.insert(
                "lint@acme".to_string(),
                vec![InstalledPluginRecord::default()],
            );
        });

        // v0.3.0：安装意图只含 lint@acme → 账本里的 audit@acme 无对应意图 = 孤儿（陈旧派生缓存）。
        // （enabledPlugins 不再参与孤儿判定：installed_disabled 仍是合法安装，绝不 gc。）
        store.update_installed_plugins_intent(&mut |i| {
            i.installed_plugins.insert("lint@acme".to_string());
        });
        let d = declared(serde_json::json!({}));
        assert_eq!(
            list_orphan_plugins(&d, &store),
            vec!["audit@acme".to_string()]
        );

        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("audit:code-review", "acme", &home));
        reg.register(mp_ref("lint:fmt", "acme", &home));
        let teardown = RecordingTeardown {
            torn: Mutex::new(Vec::new()),
        };
        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .await;
        assert_eq!(removed, vec!["audit@acme".to_string()]);
        // audit plugin 的 SKILL 注销、lint 保留。
        assert!(!reg.contains("audit:code-review"));
        assert!(reg.contains("lint:fmt"));
        // installPath 树删除、store 条目移除、bundled MCP 被 teardown。
        assert!(!install_path.exists());
        assert!(!store
            .load_installed_plugins()
            .plugins
            .contains_key("audit@acme"));
        assert_eq!(
            *teardown.torn.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
    }

    /// #325 🟡10：gc 独占外部 clone 删除失败 → 该 pid 整条跳过：账本 / SKILL / MCP 停摘均不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn gc_failed_removal_keeps_ledger_skills_and_skips_teardown_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ext_root = external_plugin_dir(&home, "acme", "audit");
        std::fs::create_dir_all(ext_root.parent().unwrap()).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        symlink(&outside, &ext_root).unwrap();

        let store = MemStore::default();
        // 四次复审：凭据形态 installPath（独占根后代）——失败日志必须脱敏，不得回显原路径。
        let cred_path = ext_root.join("alice:pw@host/sub?token=SECRET");
        store.update_installed_plugins(&mut |data| {
            data.plugins.insert(
                "audit@acme".to_string(),
                vec![InstalledPluginRecord {
                    install_path: Some(cred_path.to_string_lossy().into_owned()),
                    mcp_servers: vec![BundleId::try_from("audit-mcp".to_string()).unwrap()],
                    extra: Map::new(),
                }],
            );
        });
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("audit:code-review", "acme", &home));
        let teardown = RecordingTeardown {
            torn: Mutex::new(Vec::new()),
        };
        let (logs, subscriber) = capture_subscriber();

        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .with_subscriber(subscriber)
        .await;
        assert!(removed.is_empty(), "删除失败不得计入 removed: {removed:?}");
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("gc: failed to remove exclusive plugin clone"),
            "日志必须实际命中目标消息: {logs_text}"
        );
        assert!(
            !logs_text.contains("SECRET") && !logs_text.contains("pw@host"),
            "gc 失败日志不得回显凭据形态 installPath: {logs_text}"
        );
        assert!(
            store
                .load_installed_plugins()
                .plugins
                .contains_key("audit@acme"),
            "删除失败必须保留 installed_plugins 账本"
        );
        assert!(reg.contains("audit:code-review"), "删除失败不得注销 SKILL");
        assert!(
            teardown.torn.lock().unwrap().is_empty(),
            "删除失败不得停摘 MCP"
        );
        assert!(outside.join("keep").exists(), "盘外目标不得被删");
    }

    /// #325 🟡10：同批两个孤儿共享 MCP 依赖——清理首个后同步移除内存视图，次个可回收共享依赖。
    #[tokio::test]
    async fn gc_batch_shared_mcp_dep_reclaimed_after_first_removal_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let shared = BundleId::try_from("shared-mcp".to_string()).unwrap();
        let store = MemStore::default();
        store.update_installed_plugins(&mut |data| {
            for (pid, plugin) in [("a@mp", "a"), ("b@mp", "b")] {
                let install_path = external_plugin_dir(&home, "mp", plugin);
                std::fs::create_dir_all(&install_path).unwrap();
                data.plugins.insert(
                    pid.to_string(),
                    vec![InstalledPluginRecord {
                        install_path: Some(install_path.to_string_lossy().into_owned()),
                        mcp_servers: vec![shared.clone()],
                        extra: Map::new(),
                    }],
                );
            }
        });
        let mut reg = SkillRegistry::new();
        let teardown = RecordingTeardown {
            torn: Mutex::new(Vec::new()),
        };

        let removed = gc_plugins(
            &["a@mp".to_string(), "b@mp".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .await;
        assert_eq!(removed, vec!["a@mp".to_string(), "b@mp".to_string()]);
        assert_eq!(
            *teardown.torn.lock().unwrap(),
            vec!["shared-mcp".to_string()],
            "同批清理全部孤儿后共享 MCP 依赖必须被回收（且仅一次）"
        );
        assert!(
            store.load_installed_plugins().plugins.is_empty(),
            "两个孤儿账本条目均已移除"
        );
    }

    /// #325 二次复审 🟡9：gc 账本 update 被 store 丢弃（回读仍有 pid）→ 保留 pid、不停摘共享依赖、
    /// 不注销 SKILL、不报 removed。
    #[tokio::test]
    async fn gc_skips_pid_when_installed_ledger_update_not_persisted_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let shared = BundleId::try_from("shared-mcp".to_string()).unwrap();
        let store = InstrumentedStore::new("a@mp");
        store.update_installed_plugins(&mut |data| {
            for (pid, plugin) in [("a@mp", "a"), ("b@mp", "b")] {
                let install_path = external_plugin_dir(&home, "mp", plugin);
                std::fs::create_dir_all(&install_path).unwrap();
                data.plugins.insert(
                    pid.to_string(),
                    vec![InstalledPluginRecord {
                        install_path: Some(install_path.to_string_lossy().into_owned()),
                        mcp_servers: vec![shared.clone()],
                        extra: Map::new(),
                    }],
                );
            }
        });
        store.set_drop_installed_updates(true);
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("a:skill", "mp", &home));
        reg.register(mp_ref("b:skill", "mp", &home));
        let teardown = RecordingTeardown {
            torn: Mutex::new(Vec::new()),
        };
        // 共享 callsite：其他断言日志的 gc 用例挂了 capture_subscriber；本用例也挂，防并行下
        // tracing callsite interest 缓存为 never 令捕获用例偶发空日志。
        let (_logs, subscriber) = capture_subscriber();

        let removed = gc_plugins(
            &["a@mp".to_string(), "b@mp".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .with_subscriber(subscriber)
        .await;
        assert!(removed.is_empty(), "账本写失败不得报 removed: {removed:?}");
        assert!(
            teardown.torn.lock().unwrap().is_empty(),
            "账本写失败不得停摘共享 MCP 依赖"
        );
        assert!(
            reg.contains("a:skill") && reg.contains("b:skill"),
            "账本写失败不得注销 SKILL"
        );
        let ledger = store.load_installed_plugins();
        assert!(ledger.plugins.contains_key("a@mp"));
        assert!(ledger.plugins.contains_key("b@mp"));
    }

    /// #325 四次复审 🟡9：账本更新被丢弃 **且** 严格回读 Err（损坏/不可读）→ 不得把「降级空账本」当已删除；
    /// 保留账本、SKILL、MCP，不停摘、不报 removed。
    #[tokio::test]
    async fn gc_skips_pid_when_installed_readback_errors_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let shared = BundleId::try_from("shared-mcp".to_string()).unwrap();
        let store = InstrumentedStore::new("a@mp");
        store.update_installed_plugins(&mut |data| {
            for (pid, plugin) in [("a@mp", "a"), ("b@mp", "b")] {
                let install_path = external_plugin_dir(&home, "mp", plugin);
                std::fs::create_dir_all(&install_path).unwrap();
                data.plugins.insert(
                    pid.to_string(),
                    vec![InstalledPluginRecord {
                        install_path: Some(install_path.to_string_lossy().into_owned()),
                        mcp_servers: vec![shared.clone()],
                        extra: Map::new(),
                    }],
                );
            }
        });
        store.set_drop_installed_updates(true);
        store.set_fail_installed_readback(true);
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("a:skill", "mp", &home));
        reg.register(mp_ref("b:skill", "mp", &home));
        let teardown = RecordingTeardown {
            torn: Mutex::new(Vec::new()),
        };
        // 共享 callsite：同 gc 日志用例挂 capture_subscriber，防并行下 interest 缓存竞态。
        let (_logs, subscriber) = capture_subscriber();

        let removed = gc_plugins(
            &["a@mp".to_string(), "b@mp".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .with_subscriber(subscriber)
        .await;
        assert!(removed.is_empty(), "回读 Err 不得报 removed: {removed:?}");
        assert!(
            teardown.torn.lock().unwrap().is_empty(),
            "回读 Err 不得停摘共享 MCP 依赖"
        );
        assert!(
            reg.contains("a:skill") && reg.contains("b:skill"),
            "回读 Err 不得注销 SKILL"
        );
        let ledger = store.load_installed_plugins();
        assert!(ledger.plugins.contains_key("a@mp"));
        assert!(ledger.plugins.contains_key("b@mp"));
    }

    /// #325 五次复审 🟡6：File store 损坏账本 → gc 严格加载 fail-closed 返回空：账本逐字节不变、无
    /// `.corrupt` 改名/空文件重写、外部树/SKILL/MCP 全保留；直接事务方法同样 Err 不重写。
    #[cfg(unix)]
    #[tokio::test]
    async fn gc_file_store_corrupt_ledger_skips_without_rewrite_or_cleanup_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = crate::settings::store::FileSkillGovernanceStore::new(&home);
        let ext = external_plugin_dir(&home, "acme", "audit");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("keep"), b"x").unwrap();
        let ledger_path = crate::settings::store::installed_plugins_path(Some(&home), None);
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger_path, corrupt).unwrap();
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("audit:code-review", "acme", &home));
        let teardown = RecordingTeardown {
            torn: Mutex::new(Vec::new()),
        };
        let (logs, subscriber) = capture_subscriber();
        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .with_subscriber(subscriber)
        .await;
        assert!(removed.is_empty(), "{removed:?}");
        assert_eq!(
            std::fs::read(&ledger_path).unwrap(),
            corrupt,
            "损坏账本不得被重写/清空"
        );
        let sibling_names: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            sibling_names
                .iter()
                .all(|n| !n.contains("corrupt") && !n.ends_with(".bak")),
            "不得触发损坏改名/备份或写入空账本: {sibling_names:?}"
        );
        assert!(ext.join("keep").exists(), "外部树不得被清理");
        assert!(reg.contains("audit:code-review"), "SKILL 不得注销");
        assert!(teardown.torn.lock().unwrap().is_empty(), "不得停摘 MCP");
        assert!(
            logs.contents()
                .contains("failed to strictly load installed_plugins"),
            "{}",
            logs.contents()
        );

        let err = store
            .try_remove_installed_plugin("audit@acme")
            .expect_err("损坏账本严格事务必须 Err");
        assert!(!err.to_string().is_empty());
        assert_eq!(
            std::fs::read(&ledger_path).unwrap(),
            corrupt,
            "事务方法 Err 亦不得重写损坏账本"
        );
    }

    /// #325 五次复审 🟡6：File store 事务方法写失败 → Err（账本/SKILL/MCP 保留可重试）；移除锁障碍后
    /// 重试成功 → 账本条目移除、SKILL 注销、MCP 停摘。
    #[cfg(unix)]
    #[tokio::test]
    async fn gc_file_store_transaction_write_failure_then_success_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = crate::settings::store::FileSkillGovernanceStore::new(&home);
        let ext = external_plugin_dir(&home, "acme", "audit");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("keep"), b"x").unwrap();
        let pid = "audit@acme".to_string();
        crate::settings::store::update_installed_plugins(
            move |file| {
                file.account.plugins.insert(
                    pid,
                    vec![InstalledPluginRecord {
                        install_path: Some(ext.to_string_lossy().into_owned()),
                        mcp_servers: vec![BundleId::try_from("audit-mcp".to_string()).unwrap()],
                        extra: Map::new(),
                    }],
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        let ledger_path = crate::settings::store::installed_plugins_path(Some(&home), None);
        let lock_path = home.join("installed_plugins.json.lock");
        // 把旁车锁文件替换为目录 → 严格 RMW 获取锁/打开失败 → Err。
        let _ = std::fs::remove_file(&lock_path);
        std::fs::create_dir_all(&lock_path).unwrap();
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("audit:code-review", "acme", &home));
        let teardown = RecordingTeardown {
            torn: Mutex::new(Vec::new()),
        };
        let (logs, subscriber) = capture_subscriber();
        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .with_subscriber(subscriber)
        .await;
        assert!(removed.is_empty(), "写失败不得报 removed: {removed:?}");
        assert!(
            crate::settings::store::load_installed_plugins(Some(&home), None)
                .account
                .plugins
                .contains_key("audit@acme"),
            "写失败必须保留账本条目以便重试"
        );
        assert!(reg.contains("audit:code-review"), "写失败不得注销 SKILL");
        assert!(
            teardown.torn.lock().unwrap().is_empty(),
            "写失败不得停摘 MCP"
        );
        assert!(
            logs.contents()
                .contains("failed to transactionally remove installed_plugins entry"),
            "{}",
            logs.contents()
        );
        // 账本文件仍合法且未被清空。
        assert!(ledger_path.exists());

        // 移除锁障碍 → 重试 gc 成功收敛。
        std::fs::remove_dir_all(&lock_path).unwrap();
        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            Some(&teardown),
        )
        .await;
        assert_eq!(removed, vec!["audit@acme".to_string()]);
        assert!(
            !crate::settings::store::load_installed_plugins(Some(&home), None)
                .account
                .plugins
                .contains_key("audit@acme"),
            "成功重试后账本条目移除"
        );
        assert!(!reg.contains("audit:code-review"));
        assert_eq!(
            *teardown.torn.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
    }

    // ---- reconcile 四分支（真实 git，离线 file://）/ real-git integration ------
    fn git(args: &[&str], cwd: &Path) {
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

    fn make_marketplace_repo(root: &Path, url_skill_desc: &str) -> PathBuf {
        make_marketplace_repo_with_plugin(root, "audit", url_skill_desc)
    }

    /// 指定 plugin 名的 marketplace 仓库（多 marketplace 用例避免跨源同名 SKILL 冲突）。
    fn make_marketplace_repo_with_plugin(root: &Path, plugin: &str, skill_desc: &str) -> PathBuf {
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            // #272：清单顶层 name 与声明面 marketplace 名一致（reconcile 不读，但保持协议形状）。
            format!(
                r#"{{"name": "acme", "plugins": [{{"name": "{plugin}", "source": "./plugins/{plugin}"}}]}}"#
            ),
        )
        .unwrap();
        let skill = repo.join(format!("plugins/{plugin}/skills/code-review"));
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: code-review\ndescription: {skill_desc}\n---\nbody"),
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        repo
    }

    /// 同源上游更新：改写 plugin 的 SKILL 描述并提交（`refresh`/`autoUpdate` 收敛用）。
    fn commit_skill_desc(repo: &Path, plugin: &str, skill_desc: &str) {
        let skill = repo.join(format!("plugins/{plugin}/skills/code-review/SKILL.md"));
        std::fs::write(
            skill,
            format!("---\nname: code-review\ndescription: {skill_desc}\n---\nbody"),
        )
        .unwrap();
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "update"], repo);
    }

    /// #267：上游清单改名并提交（`autoUpdate` 改名拒绝 / clone 缺失重克隆用）。
    fn rewrite_manifest_name(repo: &Path, new_name: &str) {
        let path = repo.join(".tfrobot-plugin/marketplace.json");
        let text = std::fs::read_to_string(&path).unwrap();
        let text = text.replace("\"acme\"", &format!("\"{new_name}\""));
        assert!(
            text.contains(new_name),
            "fixture manifest name rewrite failed"
        );
        std::fs::write(path, text).unwrap();
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "rename"], repo);
    }

    /// `git -C <dir> rev-parse HEAD`（内容哨兵）。
    fn git_head(dir: &Path) -> String {
        let out = std::process::Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "rev-parse", "HEAD"])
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

    /// 手工 clone 一个 marketplace catalog 到 `<home>/marketplace/<name>`（rebind 夹具）。
    fn clone_catalog(home: &Path, url: &str, name: &str) -> PathBuf {
        let clone_dir = marketplace_skill_dir(home, name, &[]);
        std::fs::create_dir_all(clone_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", url, clone_dir.to_str().unwrap()], home);
        clone_dir
    }

    // ---- 日志捕获（结构化诊断断言）/ captured logs ---------------------------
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

    #[tokio::test]
    async fn reconcile_installs_then_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        // 首次：missing → installed + 注册 SKILL。
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);
        assert!(r1.updated.is_empty() && r1.up_to_date.is_empty() && r1.failed.is_empty());
        assert_eq!(r1.registered_skills, vec!["audit:code-review".to_string()]);
        assert!(reg.contains("audit:code-review"));

        // 二次：声明且已在、未刷新 → up_to_date（幂等，不重 clone）。
        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r2.up_to_date, vec!["acme".to_string()]);
        assert!(r2.installed.is_empty() && r2.updated.is_empty());
        assert_eq!(r2.registered_skills, vec!["audit:code-review".to_string()]);
    }

    /// #325：账本缺失 + clone 存在 → 以 clone 实际 `origin` 为权威显式 rebind（不是按声明源静默重写）。
    #[tokio::test]
    async fn reconcile_rebinds_missing_ledger_from_clone_origin() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(clone_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, clone_dir.to_str().unwrap()], &home);
        let head_before = git_head(&clone_dir);
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        let known = store.load_known_marketplaces();
        let entry = known
            .marketplaces
            .get("acme")
            .expect("rebind 必须显式写入账本条目");
        assert_eq!(
            entry.source,
            serde_json::json!({"type": "git", "url": url}),
            "账本源必须来自 clone origin"
        );
        assert_eq!(
            entry.manifest_name_baseline.as_deref(),
            Some("acme"),
            "rebind 必须从 clone 现清单钉住 manifestNameBaseline（保住 #272 改名守卫）"
        );
        assert_eq!(
            entry.extra.get("commitSha").and_then(Value::as_str),
            Some(head_before.as_str()),
            "rebind 落账 commitSha 必须与 clone HEAD 一致"
        );
        assert!(
            entry
                .extra
                .get("installLocation")
                .and_then(Value::as_str)
                .is_some(),
            "rebind 落账必须写 installLocation 等账本字段"
        );
        assert!(
            entry
                .extra
                .get("lastUpdated")
                .and_then(Value::as_str)
                .is_some(),
            "rebind 落账必须写 lastUpdated"
        );
        assert!(reg.contains("audit:code-review"));
        assert_eq!(
            git_head(&clone_dir),
            head_before,
            "rebind 不得 fetch/改写既有 clone"
        );
        assert!(
            logs.contents().contains("rebound"),
            "rebind 必须有显式诊断: {}",
            logs.contents()
        );
    }

    /// #325：账本缺失 + clone 存在，但声明源与 clone origin 不一致 → fail-closed（不 staging、不写账本）。
    #[tokio::test]
    async fn reconcile_rejects_rebind_when_declared_source_differs() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let repo_b = make_marketplace_repo(&tmp.path().join("b"), "from B");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let url_b = format!("file://{}", repo_b.display());
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(clone_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url_a, clone_dir.to_str().unwrap()], &home);
        std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_b}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        // 预置无关账本条目与 sentinel SKILL：拒绝必须零副作用。
        store.record(KnownMarketplaceRecord {
            name: "other",
            source: &serde_json::json!({"type": "git", "url": "other-url"}),
            install_location: &home,
            commit_sha: None,
            auto_update: false,
            changed: false,
        });
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();

        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.installed.is_empty() && r.updated.is_empty() && r.up_to_date.is_empty(),
            "拒绝不得落入其它桶: {r:?}"
        );
        let known = store.load_known_marketplaces();
        assert_eq!(
            known.marketplaces.len(),
            1,
            "声明源与 clone origin 不一致时不得写账本（仅保留既有 other）"
        );
        assert!(known.marketplaces.contains_key("other"));
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_source_mismatch"),
            "拒绝必须记录稳定 reason: {}",
            logs.contents()
        );
        assert!(!reg.contains("audit:code-review"));
        assert!(reg.contains("sentinel:s"), "拒绝不得触碰既有 registry");
        assert!(
            clone_dir.join("SENTINEL-CLONE").exists(),
            "不得触碰既有 clone"
        );
    }

    /// #325：账本缺失 + clone 存在但 origin 不可读（非 git 目录）→ fail-closed，不得按声明源重写账本。
    #[tokio::test]
    async fn reconcile_rejects_rebind_when_clone_origin_unreadable() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("NOT-A-GIT-REPO"), b"x").unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();

        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "origin 不可读时不得写账本"
        );
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_unavailable"),
            "拒绝必须记录稳定 reason: {}",
            logs.contents()
        );
        assert!(!reg.contains("audit:code-review"));
        assert!(clone_dir.exists(), "不得触碰既有目录");
    }

    /// #325 🔴：SDK 自身 SSH→HTTPS 回退产生的等价 clone origin 必须被 rebind 接受；
    /// 账本持久 source 用声明源（与后续声明可比较），baseline 钉住。
    #[tokio::test]
    async fn reconcile_rebinds_with_ssh_declared_and_https_origin_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let local_url = format!("file://{}", repo.display());
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(clone_dir.parent().unwrap()).unwrap();
        git(
            &["clone", "-q", &local_url, clone_dir.to_str().unwrap()],
            &home,
        );
        // 模拟 SSH 失败后 HTTPS 回退：clone 的 origin 是 HTTPS，声明源仍是 SSH。
        git(
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/acme/repo.git",
            ],
            &clone_dir,
        );
        let ssh_url = "git@github.com:acme/repo.git";
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": ssh_url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        let known = store.load_known_marketplaces();
        let entry = known.marketplaces.get("acme").expect("应 rebind 账本");
        assert_eq!(
            entry.source,
            serde_json::json!({"type": "git", "url": ssh_url}),
            "账本源必须是声明源（与后续声明可比较），不是原始 HTTPS origin"
        );
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert!(reg.contains("audit:code-review"));
        assert!(logs.contents().contains("rebound"), "{}", logs.contents());
        // 再次 reconcile（账本已在）必须同源收敛为 up_to_date，而非 source conflict。
        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r2.up_to_date, vec!["acme".to_string()], "{r2:?}");
        assert!(r2.failed.is_empty(), "{r2:?}");
    }

    /// #325 🔴：rebind 钉住 baseline 后，上游清单改名在 autoUpdate/refresh 必须被拒绝（不吞改名）。
    #[tokio::test]
    async fn reconcile_rebind_pins_baseline_and_rejects_manifest_rename_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(clone_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, clone_dir.to_str().unwrap()], &home);
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert_eq!(
            store
                .load_known_marketplaces()
                .marketplaces
                .get("acme")
                .and_then(|e| e.manifest_name_baseline.as_deref()),
            Some("acme")
        );

        // 上游改名 + 提交 → 带 autoUpdate 的 reconcile 必须拒绝 marketplace_manifest_name_changed。
        rewrite_manifest_name(&repo, "acme-v2");
        let d_auto = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}, "autoUpdate": true}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let (logs, subscriber) = capture_subscriber();
        let r2 = reconcile(
            &mut reg,
            &home,
            &d_auto,
            &store,
            ReconcileOptions::default(),
        )
        .with_subscriber(subscriber)
        .await;
        assert_eq!(r2.failed, vec!["acme".to_string()], "{r2:?}");
        assert!(r2.updated.is_empty(), "改名拒绝不得归 updated: {r2:?}");
        assert!(
            logs.contents()
                .contains("marketplace_manifest_name_changed"),
            "必须命中改名守卫: {}",
            logs.contents()
        );
        // 基线保持旧名（未被改名覆盖）。
        assert_eq!(
            store
                .load_known_marketplaces()
                .marketplaces
                .get("acme")
                .and_then(|e| e.manifest_name_baseline.as_deref()),
            Some("acme")
        );
    }

    /// #325 🔴：clone origin 匹配但清单不可读 → rebind fail-closed（不写账本、不 stage）。
    #[tokio::test]
    async fn reconcile_rejects_rebind_when_clone_manifest_invalid_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(clone_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, clone_dir.to_str().unwrap()], &home);
        // 破坏工作树清单（不提交；read_marketplace_manifest 读工作树）。
        std::fs::write(
            clone_dir.join(".tfrobot-plugin/marketplace.json"),
            "{ not json",
        )
        .unwrap();
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "清单非法时不得 rebind 写账本"
        );
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_manifest_invalid"),
            "必须记录稳定 reason: {}",
            logs.contents()
        );
        assert!(!reg.contains("audit:code-review"));
    }

    /// #325 🔴1：clone 目录自身非 git 仓库、父目录是 git 仓库（origin 恰好与声明源一致）→ 必须拒绝
    /// rebind（阻断父级仓库发现绕过）；不写账本、不注册。
    #[tokio::test]
    async fn reconcile_rejects_rebind_when_parent_is_git_repo_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = "https://github.com/acme/repo.git".to_string();
        // 父目录（home）是 git 仓库且 origin 与声明源同源：旧实现会经父级仓库发现误判为同源。
        git(&["init", "-q"], &home);
        git(&["remote", "add", "origin", &url], &home);
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(clone_dir.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            clone_dir.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
        )
        .unwrap();

        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.installed.is_empty() && r.updated.is_empty(),
            "{r:?}"
        );
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "父级仓库发现不得触发 rebind 写账本"
        );
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_unavailable"),
            "必须记录稳定 reason: {}",
            logs.contents()
        );
        assert!(!reg.contains("audit:code-review"));
        assert!(clone_dir.exists(), "不得触碰非 git 目录");
    }

    /// #325 🟡5：工作树清单被脏改（与 HEAD 不一致）→ rebind fail-closed（baseline 必须来自 HEAD）。
    #[tokio::test]
    async fn reconcile_rejects_rebind_when_worktree_manifest_differs_from_head_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        // 脏工作树改名（不提交）：HEAD 清单仍是 acme。
        let manifest_path = clone_dir.join(".tfrobot-plugin/marketplace.json");
        let text = std::fs::read_to_string(&manifest_path)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        std::fs::write(&manifest_path, text).unwrap();

        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(r.up_to_date.is_empty(), "{r:?}");
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "脏工作树不得 rebind 写账本"
        );
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_manifest_invalid"),
            "必须记录稳定 reason: {}",
            logs.contents()
        );
        assert!(!reg.contains("audit:code-review"));
    }

    /// #325 🔴3/🟡4/🟡7：只覆写 `record` 的 fake store（不覆写 `record_with_baseline`）也能正确 rebind；
    /// 落账单点经必需的 `update_known_marketplaces`，stage 不经 recorder、落账前账本无条目。
    #[tokio::test]
    async fn reconcile_rebind_uses_required_update_known_marketplaces_with_record_only_store_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        let head = git_head(&clone_dir);
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = InstrumentedStore::new("acme");
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        let known = store.load_known_marketplaces();
        let entry = known
            .marketplaces
            .get("acme")
            .expect("update_known_marketplaces 必须落账");
        assert_eq!(entry.source, serde_json::json!({"type": "git", "url": url}));
        assert_eq!(
            entry.manifest_name_baseline.as_deref(),
            Some("acme"),
            "不得依赖默认 record_with_baseline（它会丢弃 baseline）"
        );
        assert_eq!(
            entry.extra.get("commitSha").and_then(Value::as_str),
            Some(head.as_str())
        );
        assert!(entry
            .extra
            .get("installLocation")
            .and_then(Value::as_str)
            .is_some());
        assert_eq!(
            *store.record_calls.lock().unwrap(),
            0,
            "rebind stage 不得经 recorder 写账本（recorder=None）"
        );
        assert_eq!(
            *store.update_calls.lock().unwrap(),
            1,
            "rebind 必须单点经 update_known_marketplaces 落账"
        );
        assert_eq!(
            *store.target_present_before_update.lock().unwrap(),
            vec![false],
            "落账前不得出现账本条目"
        );
        assert_eq!(r.registered_skills, vec!["audit:code-review".to_string()]);
        assert!(reg.contains("audit:code-review"));
        assert!(logs.contents().contains("rebound"), "{}", logs.contents());
    }

    /// #325 🟡4/🟡7：rebind 落账失败（store 丢弃更新）→ 回滚 registry 快照、报告不冒成功、
    /// 不出现账本条目、不打印 rebound。
    #[tokio::test]
    async fn reconcile_rebind_failure_rolls_back_registry_and_report_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = InstrumentedStore::new("acme");
        store.set_drop_updates(true);
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.installed.is_empty() && r.updated.is_empty(),
            "{r:?}"
        );
        assert!(
            r.registered_skills.is_empty(),
            "落账失败不得汇总 registered_skills: {r:?}"
        );
        assert!(
            !reg.contains("audit:code-review"),
            "落账失败必须恢复 registry 快照"
        );
        assert!(reg.contains("sentinel:s"), "既有 registry 条目保留");
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "写失败时账本不得出现条目"
        );
        assert_eq!(*store.update_calls.lock().unwrap(), 1);
        assert_eq!(
            *store.target_present_before_update.lock().unwrap(),
            vec![false],
            "落账前不出现账本条目"
        );
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("marketplace_ledger_rebind_persist_failed"),
            "必须记录稳定 reason: {logs_text}"
        );
        assert!(
            !logs_text.contains("rebound missing marketplaces ledger entry from clone origin"),
            "写失败不得打印成功 rebound 诊断: {logs_text}"
        );
    }

    /// #325 🟡8：并发出现冲突账本条目（不同源 / baseline 不一致）→ fail-closed 不覆盖，registry 回滚。
    #[tokio::test]
    async fn reconcile_rebind_conflict_does_not_overwrite_existing_entry_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = InstrumentedStore::new("acme");
        let conflicting = KnownMarketplaceEntry {
            source: serde_json::json!({"type": "git", "url": "https://github.com/other/repo.git"}),
            manifest_name_baseline: Some("other".to_string()),
            extra: Map::new(),
        };
        store.inject_before_update("acme", conflicting.clone());
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(r.registered_skills.is_empty(), "{r:?}");
        assert!(
            !reg.contains("audit:code-review"),
            "冲突失败必须回滚 registry"
        );
        let known = store.load_known_marketplaces();
        let entry = known
            .marketplaces
            .get("acme")
            .expect("既有冲突条目必须保留");
        assert_eq!(entry.source, conflicting.source, "冲突条目不得被覆盖");
        assert_eq!(
            entry.manifest_name_baseline, conflicting.manifest_name_baseline,
            "冲突条目基线不得被覆盖"
        );
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_conflict"),
            "必须记录稳定 reason: {}",
            logs.contents()
        );
    }

    /// #325 🟡8：并发出现**同源且 baseline 一致**的条目 → 幂等保留、不覆盖其扩展字段、成功收敛。
    #[tokio::test]
    async fn reconcile_rebind_accepts_consistent_concurrent_entry_without_overwrite_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = InstrumentedStore::new("acme");
        let mut extra = Map::new();
        extra.insert("sentinelExtra".to_string(), Value::String("keep".into()));
        store.inject_before_update(
            "acme",
            KnownMarketplaceEntry {
                source: serde_json::json!({"type": "git", "url": url}),
                manifest_name_baseline: Some("acme".to_string()),
                extra,
            },
        );
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        let known = store.load_known_marketplaces();
        let entry = known.marketplaces.get("acme").expect("条目存在");
        assert_eq!(
            entry.extra.get("sentinelExtra").and_then(Value::as_str),
            Some("keep"),
            "同源且 baseline 一致的并发条目不得被覆盖"
        );
        assert!(reg.contains("audit:code-review"));
        assert_eq!(r.registered_skills, vec!["audit:code-review".to_string()]);
        assert!(logs.contents().contains("rebound"), "{}", logs.contents());
    }

    /// #325 🟡8：落账前重验 clone 状态——HEAD 变化（离线路径拒绝/refresh 允许）、origin 变化、脏改名均拒绝。
    #[tokio::test]
    async fn verify_rebind_clone_state_rejects_changed_head_or_origin_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        let declared_source = serde_json::json!({"type": "git", "url": url});
        let plan = plan_missing_ledger_rebind(
            &clone_dir,
            &home,
            &declared_source,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap();
        let head = verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            false,
            None,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap();
        assert_eq!(head, plan.head_sha);

        // 上游新提交 + clone 拉到新 HEAD → 离线路径拒绝；refresh 路径仅当期望 commit == 当前 HEAD 接受。
        commit_skill_desc(&repo, "audit", "updated");
        git(&["pull", "-q", "--ff-only"], &clone_dir);
        let new_head = git_head(&clone_dir);
        assert_ne!(new_head, plan.head_sha);
        let err = verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            false,
            None,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_LEDGER_REBIND_CLONE_CHANGED);
        let err = verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            true,
            None,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_LEDGER_REBIND_CLONE_CHANGED);
        let ok_head = verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            true,
            Some(new_head.as_str()),
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap();
        assert_eq!(ok_head, new_head);

        // origin 变化 → 拒绝。
        git(
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/evil/repo.git",
            ],
            &clone_dir,
        );
        let err = verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            true,
            Some(new_head.as_str()),
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_LEDGER_REBIND_CLONE_CHANGED);

        // 工作树脏改名 → 拒绝。
        git(&["remote", "set-url", "origin", &url], &clone_dir);
        let manifest_path = clone_dir.join(".tfrobot-plugin/marketplace.json");
        let text = std::fs::read_to_string(&manifest_path)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        std::fs::write(&manifest_path, text).unwrap();
        let err = verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            true,
            Some(new_head.as_str()),
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_LEDGER_REBIND_CLONE_CHANGED);
    }

    /// #325 四次复审 🟡5：仅篡改工作树 `plugins` 为**合法数组但内容不同**（顶层 name 不变，不提交）→
    /// 落账前重验必须命中「worktree != HEAD」完全相等分支（而非 plugins 非数组分支）。
    #[tokio::test]
    async fn verify_rebind_clone_state_rejects_worktree_plugins_tamper_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        let declared_source = serde_json::json!({"type": "git", "url": url});
        let plan = plan_missing_ledger_rebind(
            &clone_dir,
            &home,
            &declared_source,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap();
        assert!(verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            false,
            None,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .is_ok());

        // 仅改工作树 plugins 为合法数组（同 name acme，不同 plugin source；不提交）。
        let manifest_path = clone_dir.join(".tfrobot-plugin/marketplace.json");
        let mut value: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        value["plugins"] =
            serde_json::json!([{"name": "audit", "source": "./plugins/audit-tampered"}]);
        std::fs::write(&manifest_path, serde_json::to_string(&value).unwrap()).unwrap();
        let err = verify_rebind_clone_state(
            &clone_dir,
            &home,
            &plan,
            false,
            None,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_LEDGER_REBIND_CLONE_CHANGED);
        assert!(
            err.1.contains("differs from HEAD"),
            "必须命中 worktree != HEAD 分支: {err:?}"
        );
    }

    /// #325 四次复审 🟡5：plan 阶段同样要求工作树与 HEAD 完全一致——合法数组 plugins 篡改被拒。
    #[tokio::test]
    async fn plan_rebind_rejects_worktree_plugins_diff_with_valid_array_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        let declared_source = serde_json::json!({"type": "git", "url": url});
        let manifest_path = clone_dir.join(".tfrobot-plugin/marketplace.json");
        let mut value: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        value["plugins"] =
            serde_json::json!([{"name": "audit", "source": "./plugins/audit-tampered"}]);
        std::fs::write(&manifest_path, serde_json::to_string(&value).unwrap()).unwrap();
        let err = plan_missing_ledger_rebind(
            &clone_dir,
            &home,
            &declared_source,
            DEFAULT_GIT_TIMEOUT,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_LEDGER_REBIND_MANIFEST_INVALID);
        assert!(
            err.1.contains("differs from HEAD"),
            "plan 必须命中 worktree != HEAD 完全相等检查: {err:?}"
        );
    }

    /// #325 🔴3/🟡5/🟡8：rebind + autoUpdate 守卫 refresh：上游同清单名新提交被 ff，HEAD 合法前进，
    /// 落账 commitSha 取重验后的新 HEAD、autoUpdate 写入账本、内容与报告一致。
    #[tokio::test]
    async fn reconcile_rebind_auto_update_refreshes_and_persists_new_head_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        let old_head = git_head(&clone_dir);
        commit_skill_desc(&repo, "audit", "updated upstream");
        let new_head = git_head(&repo);
        assert_ne!(new_head, old_head);
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}, "autoUpdate": true}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;

        assert_eq!(r.updated, vec!["acme".to_string()], "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        assert_eq!(git_head(&clone_dir), new_head);
        let known = store.load_known_marketplaces();
        let entry = known.marketplaces.get("acme").expect("rebind 必须落账");
        assert_eq!(entry.source, serde_json::json!({"type": "git", "url": url}));
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert_eq!(
            entry.extra.get("commitSha").and_then(Value::as_str),
            Some(new_head.as_str()),
            "落账 commitSha 必须取重验后的新 HEAD"
        );
        assert_eq!(
            entry.extra.get("autoUpdate"),
            Some(&Value::Bool(true)),
            "autoUpdate 必须写入账本"
        );
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "updated upstream"
        );
        assert_eq!(r.registered_skills, vec!["audit:code-review".to_string()]);
        assert!(logs.contents().contains("rebound"), "{}", logs.contents());
    }

    /// #325 二次复审 🟡5：clone 目录叶子是 symlink（指向盘外仓库根）→ rebind 拒绝（不写账本不注册）。
    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_rejects_rebind_when_clone_is_leaf_symlink_to_outside_repo_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(&tmp.path().join("out"), "review code");
        let url = format!("file://{}", repo.display());
        git(&["remote", "add", "origin", &url], &repo);
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        symlink(&repo, &clone_dir).unwrap();
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(r.up_to_date.is_empty() && r.installed.is_empty(), "{r:?}");
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "leaf symlink 不得 rebind 写账本"
        );
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_unavailable"),
            "{}",
            logs.contents()
        );
        assert!(!reg.contains("audit:code-review"));
        assert!(std::fs::symlink_metadata(&clone_dir)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// #325 二次复审 🟡12：条件写严格按 §5.14（`compare_marketplace_sources == Same`）——SSH↔HTTPS 等价
    /// 但语法不同的并发条目按 Conflict fail-closed 不覆盖（有意语义，不放宽为 `same_source_url`）。
    #[tokio::test]
    async fn reconcile_rebind_conflict_rejects_equivalent_different_syntax_entry_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let local_url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &local_url, "acme");
        git(
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/acme/repo.git",
            ],
            &clone_dir,
        );
        let ssh_url = "git@github.com:acme/repo.git";
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": ssh_url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = InstrumentedStore::new("acme");
        let existing_source =
            serde_json::json!({"type": "git", "url": "https://github.com/acme/repo.git"});
        store.inject_before_update(
            "acme",
            KnownMarketplaceEntry {
                source: existing_source.clone(),
                manifest_name_baseline: Some("acme".to_string()),
                extra: Map::new(),
            },
        );
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(r.registered_skills.is_empty(), "{r:?}");
        assert!(
            !reg.contains("audit:code-review"),
            "冲突失败必须回滚 registry"
        );
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .expect("既有等价异形条目必须保留");
        assert_eq!(
            entry.source, existing_source,
            "SSH↔HTTPS 等价异形并发条目不得被覆盖"
        );
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_conflict"),
            "必须记录稳定 reason: {}",
            logs.contents()
        );
    }

    /// #325 二次复审 🟡13：冲突单因素矩阵——同源+不同 baseline / 不同源+同 baseline 均 Conflict 不覆盖。
    #[tokio::test]
    async fn reconcile_rebind_conflict_single_factor_matrix_325() {
        for same_source in [true, false] {
            let tmp = TempDir::new().unwrap();
            let repo = make_marketplace_repo(tmp.path(), "review code");
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let url = format!("file://{}", repo.display());
            clone_catalog(&home, &url, "acme");
            let d = declared(serde_json::json!({
                "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
                "enabledPlugins": {"audit@acme": true}
            }));
            let (existing_source, existing_baseline) = if same_source {
                (
                    serde_json::json!({"type": "git", "url": url}),
                    "other".to_string(),
                )
            } else {
                (
                    serde_json::json!({"type": "git", "url": "https://github.com/other/repo.git"}),
                    "acme".to_string(),
                )
            };
            let store = InstrumentedStore::new("acme");
            store.inject_before_update(
                "acme",
                KnownMarketplaceEntry {
                    source: existing_source.clone(),
                    manifest_name_baseline: Some(existing_baseline.clone()),
                    extra: Map::new(),
                },
            );
            let mut reg = SkillRegistry::new();
            let (logs, subscriber) = capture_subscriber();
            let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
                .with_subscriber(subscriber)
                .await;
            let case = if same_source {
                "同源+不同 baseline"
            } else {
                "不同源+同 baseline"
            };
            assert_eq!(r.failed, vec!["acme".to_string()], "{case}: {r:?}");
            assert!(r.registered_skills.is_empty(), "{case}: {r:?}");
            assert!(!reg.contains("audit:code-review"), "{case}: registry 回滚");
            let entry = store
                .load_known_marketplaces()
                .marketplaces
                .get("acme")
                .cloned()
                .expect("冲突条目保留");
            assert_eq!(entry.source, existing_source, "{case}: source 不被覆盖");
            assert_eq!(
                entry.manifest_name_baseline.as_deref(),
                Some(existing_baseline.as_str()),
                "{case}: baseline 不被覆盖"
            );
            assert!(
                logs.contents()
                    .contains("marketplace_ledger_rebind_conflict"),
                "{case}: {}",
                logs.contents()
            );
        }
    }

    /// #325 二次复审 🟡13：store 不调用 update 闭包（write_state=None）→ PERSIST_FAILED、registry 回滚、无账本。
    #[tokio::test]
    async fn reconcile_rebind_persist_failed_when_store_skips_update_closure_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = InstrumentedStore::new("acme");
        store.set_skip_update_closure(true);
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(r.registered_skills.is_empty(), "{r:?}");
        assert!(!reg.contains("audit:code-review"), "registry 必须回滚");
        assert!(reg.contains("sentinel:s"));
        assert!(store.load_known_marketplaces().marketplaces.is_empty());
        assert!(
            logs.contents()
                .contains("marketplace_ledger_rebind_persist_failed"),
            "{}",
            logs.contents()
        );
        assert!(
            !logs
                .contents()
                .contains("rebound missing marketplaces ledger entry from clone origin"),
            "{}",
            logs.contents()
        );
    }

    /// #325 二次复审 🟡13：rebind + refresh（autoUpdate）stage 失败（上游改名）→ registry 不变、不写账本。
    #[tokio::test]
    async fn reconcile_rebind_refresh_stage_failure_skips_ledger_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        rewrite_manifest_name(&repo, "acme-v2");
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}, "autoUpdate": true}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.updated.is_empty() && r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(store.load_known_marketplaces().marketplaces.is_empty());
        assert!(!reg.contains("audit:code-review"));
        assert!(reg.contains("sentinel:s"));
        assert!(
            logs.contents()
                .contains("marketplace_manifest_name_changed"),
            "{}",
            logs.contents()
        );
    }

    /// #325 二次复审 🟡13：rebind + refresh stage 成功注册新内容后落账前重验失败（并发改 origin）→
    /// 恢复 staging 前 registry 快照、不写账本、不冒成功。
    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_rebind_verify_failure_after_refresh_rolls_back_registry_325() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        commit_skill_desc(&repo, "audit", "updated upstream");
        let hook = clone_dir.join(".git/hooks/post-merge");
        let script = format!(
            "#!/bin/sh\ngit -C '{}' remote set-url origin https://github.com/evil/repo.git\n",
            clone_dir.display()
        );
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}, "autoUpdate": true}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.updated.is_empty() && r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(
            !reg.contains("audit:code-review"),
            "落账前重验失败必须回滚 staging 期间注册的新 SKILL"
        );
        assert!(reg.contains("sentinel:s"));
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "重验失败不得写账本"
        );
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("marketplace_ledger_rebind_clone_changed"),
            "必须记录稳定 reason: {logs_text}"
        );
        assert!(
            !logs_text.contains("rebound missing marketplaces ledger entry from clone origin"),
            "不得打印成功 rebound: {logs_text}"
        );
    }

    /// #325 四次复审 🟡10：rebind + refresh 校验/物化 commit X 后，并发把 HEAD 推进到 Y（name 仍 baseline、
    /// 工作树仍等于 HEAD）→ verify 必须拒绝（当前 HEAD != 本次物化 commit_sha）、回滚 registry、不写账本。
    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_rebind_verify_rejects_concurrent_head_advance_after_refresh_325() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        commit_skill_desc(&repo, "audit", "updated upstream");
        let validated_sha = git_head(&repo);
        let hook = clone_dir.join(".git/hooks/post-merge");
        let script = format!(
            "#!/bin/sh\nunset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX\ncd '{}' || exit 0\ngit -c user.name=t -c user.email=t@t commit --allow-empty -m concurrent\n",
            clone_dir.display()
        );
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}, "autoUpdate": true}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        let current_head = git_head(&clone_dir);
        assert_ne!(
            current_head, validated_sha,
            "post-merge hook 必须把并发 HEAD 推进到 Y"
        );
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.updated.is_empty() && r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(
            !reg.contains("audit:code-review"),
            "并发 HEAD 前进必须回滚 staging 注册的新 SKILL"
        );
        assert!(reg.contains("sentinel:s"));
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "并发 HEAD 前进不得落账"
        );
        let logs_text = logs.contents();
        assert!(
            logs_text.contains("marketplace_ledger_rebind_clone_changed"),
            "{logs_text}"
        );
        assert!(
            logs_text.contains("differs from validated/materialized commit"),
            "{logs_text}"
        );
    }

    /// 离线 reconcile 场景夹具：已有账本条目 + clone，按 `manifest_text` 改写工作树清单（`None` 保持
    /// 正常清单），返回 `(报告, registry 是否含 SKILL, 日志, 账本 baseline)`。
    async fn run_offline_manifest_case(
        manifest_text: Option<&str>,
        baseline: Option<&str>,
    ) -> (ReconcileReport, bool, String, Option<String>) {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        if let Some(text) = manifest_text {
            std::fs::write(clone_dir.join(".tfrobot-plugin/marketplace.json"), text).unwrap();
        }
        let store = MemStore::default();
        store.record_with_baseline(
            KnownMarketplaceRecord {
                name: "acme",
                source: &serde_json::json!({"type": "git", "url": url}),
                install_location: &clone_dir,
                commit_sha: None,
                auto_update: false,
                changed: false,
            },
            baseline,
        );
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        let has_skill = reg.contains("audit:code-review");
        let stored_baseline = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .and_then(|e| e.manifest_name_baseline.clone());
        (r, has_skill, logs.contents(), stored_baseline)
    }

    /// #325 🟡6：离线 reconcile 复用 refresh 的清单校验策略（name baseline 语义 + plugins 数组结构）。
    #[tokio::test]
    async fn reconcile_offline_validates_manifest_structure_and_name_policy_325() {
        let valid = r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#;

        // 正常（有 baseline）→ up_to_date + 注册。
        let (r, has, _logs, stored_baseline) = run_offline_manifest_case(None, Some("acme")).await;
        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(has, "正常清单应注册 SKILL");
        assert_eq!(stored_baseline.as_deref(), Some("acme"));

        // JSON 损坏 → failed。
        let (r, has, logs, _) = run_offline_manifest_case(Some("{ not json"), Some("acme")).await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(!has);
        assert!(logs.contains("marketplace_manifest_unreadable"), "{logs}");

        // 缺 name（有 baseline）→ failed。
        let (r, has, logs, _) = run_offline_manifest_case(
            Some(r#"{"plugins":[{"name":"audit","source":"./plugins/audit"}]}"#),
            Some("acme"),
        )
        .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(!has);
        assert!(logs.contains("marketplace_manifest_name_missing"), "{logs}");

        // name 非法（有 baseline）→ failed。
        let (r, has, logs, _) = run_offline_manifest_case(
            Some(r#"{"name":"Bad Name","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#),
            Some("acme"),
        )
        .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(!has);
        assert!(logs.contains("marketplace_manifest_name_invalid"), "{logs}");

        // plugins 非数组 → failed。
        let (r, has, logs, _) =
            run_offline_manifest_case(Some(r#"{"name":"acme","plugins":{}}"#), Some("acme")).await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(r.registered_skills.is_empty(), "{r:?}");
        assert!(!has);
        assert!(logs.contains("marketplace_manifest_unreadable"), "{logs}");

        // 有 baseline 时改名 → failed。
        let (r, _has, logs, _) = run_offline_manifest_case(
            Some(r#"{"name":"acme-v2","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#),
            Some("acme"),
        )
        .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(logs.contains("marketplace_manifest_name_changed"), "{logs}");

        // legacy baseline=None：正常清单照常 up_to_date + 注册，并把观测基线写入账本；
        // 清单名与注册名不同 → 接受并记 advisory，账本基线 = 观测名（与 advisory 一致）。
        let (r, has, _logs, stored_baseline) = run_offline_manifest_case(Some(valid), None).await;
        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(has, "legacy baseline=None 正常清单应注册 SKILL");
        assert_eq!(
            stored_baseline.as_deref(),
            Some("acme"),
            "legacy 离线复用必须持久化观测到的 baseline"
        );
        let (r, has, logs, stored_baseline) = run_offline_manifest_case(
            Some(r#"{"name":"other","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#),
            None,
        )
        .await;
        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(has);
        assert!(logs.contains("legacy manifest-name advisory"), "{logs}");
        assert_eq!(
            stored_baseline.as_deref(),
            Some("other"),
            "mismatch advisory 必须与账本基线一致"
        );
    }

    /// #325 二次复审 🔴3：legacy baseline=None 离线 up_to_date 后持久化 observed baseline；
    /// 随后上游改名 + refresh 必须被拒 `ManifestNameChanged`（#272 改名守卫恢复）。
    #[tokio::test]
    async fn reconcile_offline_legacy_persists_baseline_then_refresh_rename_rejected_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let clone_dir = clone_catalog(&home, &url, "acme");
        let store = MemStore::default();
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &serde_json::json!({"type": "git", "url": url}),
            install_location: &clone_dir,
            commit_sha: None,
            auto_update: false,
            changed: false,
        });
        assert_eq!(
            store
                .load_known_marketplaces()
                .marketplaces
                .get("acme")
                .and_then(|e| e.manifest_name_baseline.clone()),
            None,
            "前置：legacy baseline=None"
        );
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r.up_to_date, vec!["acme".to_string()], "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        assert_eq!(
            store
                .load_known_marketplaces()
                .marketplaces
                .get("acme")
                .and_then(|e| e.manifest_name_baseline.as_deref()),
            Some("acme"),
            "legacy 离线复用后账本必须记录观测 baseline"
        );

        // 上游改名 + 提交，随后 refresh（autoUpdate）必须按 baseline 拒绝改名（不得走 legacy 接受）。
        rewrite_manifest_name(&repo, "acme-v2");
        let d_auto = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}, "autoUpdate": true}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let (logs, subscriber) = capture_subscriber();
        let r2 = reconcile(
            &mut reg,
            &home,
            &d_auto,
            &store,
            ReconcileOptions::default(),
        )
        .with_subscriber(subscriber)
        .await;
        assert_eq!(r2.failed, vec!["acme".to_string()], "{r2:?}");
        assert!(r2.updated.is_empty(), "改名拒绝不得归 updated: {r2:?}");
        assert!(
            logs.contents()
                .contains("marketplace_manifest_name_changed"),
            "必须命中改名守卫: {}",
            logs.contents()
        );
        assert_eq!(
            store
                .load_known_marketplaces()
                .marketplaces
                .get("acme")
                .and_then(|e| e.manifest_name_baseline.as_deref()),
            Some("acme"),
            "改名拒绝后基线保持旧名"
        );
    }

    /// #325 二次复审 🔴3/🟡13：legacy 离线基线持久化失败（store 丢弃更新）→ 回滚 stage 注册、报告 failed、
    /// 不写账本/不冒 up_to_date。
    #[tokio::test]
    async fn reconcile_offline_legacy_baseline_persist_failure_rolls_back_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let store = InstrumentedStore::new("acme");
        let seed_url = url.clone();
        store.update_known_marketplaces(&mut |data| {
            data.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    source: serde_json::json!({"type": "git", "url": seed_url.clone()}),
                    manifest_name_baseline: None,
                    extra: Map::new(),
                },
            );
        });
        store.set_drop_updates(true);
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(
            !reg.contains("audit:code-review"),
            "基线落账失败必须回滚 stage 注册"
        );
        assert!(reg.contains("sentinel:s"));
        assert_eq!(
            store
                .load_known_marketplaces()
                .marketplaces
                .get("acme")
                .and_then(|e| e.manifest_name_baseline.clone()),
            None,
            "写失败时账本基线保持 None（不冒成功）"
        );
        assert!(
            logs.contents()
                .contains("marketplace_offline_baseline_persist_failed"),
            "{}",
            logs.contents()
        );
    }

    /// #325 四次复审 🔴4：`persist_offline_legacy_entry` 分支矩阵——缺失/异源/skip closure/同 baseline
    /// 幂等/不同 baseline 冲突/写失败（丢弃更新）→ 账本元数据未被改写。
    #[test]
    fn persist_offline_legacy_entry_branches_325() {
        let source = serde_json::json!({"type": "git", "url": "https://github.com/acme/repo.git"});
        let other_source =
            serde_json::json!({"type": "git", "url": "https://github.com/other/repo.git"});
        let location = Path::new("/tmp/fake-clone");
        let seed =
            |store: &InstrumentedStore, src: &Value, baseline: Option<&str>, sentinel: &str| {
                let src = src.clone();
                let baseline = baseline.map(str::to_string);
                let sentinel = sentinel.to_string();
                store.update_known_marketplaces(&mut |data| {
                    data.marketplaces.insert(
                        "acme".to_string(),
                        KnownMarketplaceEntry {
                            source: src.clone(),
                            manifest_name_baseline: baseline.clone(),
                            extra: Map::from_iter([(
                                "sentinel".to_string(),
                                Value::String(sentinel.clone()),
                            )]),
                        },
                    );
                });
            };

        // 条目缺失。
        let store = InstrumentedStore::new("acme");
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            Some("acme"),
            location,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("missing"), "{err:?}");
        assert!(store.load_known_marketplaces().marketplaces.is_empty());

        // 源变更（load 后并发改成 S2）→ 冲突不覆盖。
        let store = InstrumentedStore::new("acme");
        seed(&store, &other_source, None, "concurrent");
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            Some("acme"),
            location,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.source, other_source);
        assert_eq!(entry.manifest_name_baseline, None);
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("concurrent")
        );
        assert!(entry.extra.get("installLocation").is_none());

        // skip closure → 未调用闭包 fail-closed。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source, None, "keep");
        store.set_skip_update_closure(true);
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            Some("acme"),
            location,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("did not run"), "{err:?}");
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline, None);
        assert!(entry.extra.get("installLocation").is_none());

        // 已有同 observed baseline → 幂等（不覆盖元数据）。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source, Some("acme"), "keep");
        persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            Some("acme"),
            location,
            Some("deadbeef"),
            true,
            false,
        )
        .unwrap();
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("keep")
        );
        assert!(
            entry.extra.get("installLocation").is_none(),
            "幂等分支不得覆盖元数据"
        );

        // 已有不同 baseline → 冲突不覆盖。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source, Some("other"), "keep");
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            Some("acme"),
            location,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("other"));
        assert!(entry.extra.get("installLocation").is_none());

        // 写失败（丢弃更新）→ 回读失败；账本元数据未被改写（source/sentinel/baseline 原样）。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source, None, "keep");
        store.set_drop_updates(true);
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            Some("acme"),
            location,
            Some("deadbeef"),
            true,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline, None);
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("keep")
        );
        assert!(
            entry.extra.get("installLocation").is_none(),
            "写失败后账本元数据不得被改写"
        );
        assert!(entry.extra.get("commitSha").is_none());
    }

    /// #325 四次复审 🔴4：legacy 离线条件写成功时 compose 元数据（installLocation/commitSha/autoUpdate/
    /// lastUpdated/未知键保留）+ 观测 baseline。
    #[test]
    fn persist_offline_legacy_entry_composes_metadata_325() {
        let tmp = TempDir::new().unwrap();
        let location = tmp.path().join("marketplace/acme");
        std::fs::create_dir_all(&location).unwrap();
        let source = serde_json::json!({"type": "git", "url": "https://github.com/acme/repo.git"});
        let store = InstrumentedStore::new("acme");
        let seed_source = source.clone();
        store.update_known_marketplaces(&mut |data| {
            data.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    source: seed_source.clone(),
                    manifest_name_baseline: None,
                    extra: Map::from_iter([
                        ("sentinel".to_string(), Value::String("keep".to_string())),
                        (
                            "lastUpdated".to_string(),
                            Value::String("2020-01-01T00:00:00Z".to_string()),
                        ),
                    ]),
                },
            );
        });
        persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            Some("acme"),
            &location,
            Some("deadbeef"),
            true,
            false,
        )
        .unwrap();
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("keep"),
            "未知扩展键保留"
        );
        assert!(entry
            .extra
            .get("installLocation")
            .and_then(Value::as_str)
            .is_some());
        assert_eq!(
            entry.extra.get("commitSha").and_then(Value::as_str),
            Some("deadbeef")
        );
        assert_eq!(entry.extra.get("autoUpdate"), Some(&Value::Bool(true)));
        assert_eq!(
            entry.extra.get("lastUpdated").and_then(Value::as_str),
            Some("2020-01-01T00:00:00Z"),
            "changed=false 保留既有 lastUpdated"
        );
    }

    /// #325 五次复审 🔴2：observed_baseline=None 时回读必须比对**完整 composed 条目**（不能只比
    /// source+baseline，否则 store 丢弃写入仍假成功）。
    #[test]
    fn persist_offline_entry_observed_none_readback_full_equality_325() {
        let tmp = TempDir::new().unwrap();
        let location = tmp.path().join("marketplace/acme");
        std::fs::create_dir_all(&location).unwrap();
        let source = serde_json::json!({"type": "git", "url": "https://github.com/acme/repo.git"});
        let seed = |store: &InstrumentedStore, src: &Value| {
            let src = src.clone();
            store.update_known_marketplaces(&mut |data| {
                data.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        source: src.clone(),
                        manifest_name_baseline: None,
                        extra: Map::from_iter([(
                            "sentinel".to_string(),
                            Value::String("keep".to_string()),
                        )]),
                    },
                );
            });
        };

        // observed=None + 写丢弃 → 旧条目 source/baseline 相同但元数据不同；必须失败。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source);
        store.set_drop_updates(true);
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            None,
            &location,
            Some("deadbeef"),
            true,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline, None);
        assert!(entry.extra.get("installLocation").is_none());
        assert!(entry.extra.get("commitSha").is_none());

        // observed=None 成功 → compose 元数据写入（baseline 保持 None）。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source);
        persist_offline_entry(
            &store,
            "acme",
            &source,
            None,
            None,
            &location,
            Some("deadbeef"),
            true,
            false,
        )
        .unwrap();
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline, None);
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("keep")
        );
        assert!(entry
            .extra
            .get("installLocation")
            .and_then(Value::as_str)
            .is_some());
        assert_eq!(
            entry.extra.get("commitSha").and_then(Value::as_str),
            Some("deadbeef")
        );
        assert_eq!(entry.extra.get("autoUpdate"), Some(&Value::Bool(true)));
        assert!(entry.extra.contains_key("lastUpdated"));
    }

    /// #325 五次复审 🔴3：baseline Some 离线条件 RMW——同源+快照基线一致才 compose；基线漂移/异源/写失败
    /// 均 fail-closed 且不覆盖既有条目。
    #[test]
    fn persist_offline_entry_baseline_some_conditional_325() {
        let tmp = TempDir::new().unwrap();
        let location = tmp.path().join("marketplace/acme");
        std::fs::create_dir_all(&location).unwrap();
        let source = serde_json::json!({"type": "git", "url": "https://github.com/acme/repo.git"});
        let other_source =
            serde_json::json!({"type": "git", "url": "https://github.com/other/repo.git"});
        let seed =
            |store: &InstrumentedStore, src: &Value, baseline: Option<&str>, sentinel: &str| {
                let src = src.clone();
                let baseline = baseline.map(str::to_string);
                let sentinel = sentinel.to_string();
                store.update_known_marketplaces(&mut |data| {
                    data.marketplaces.insert(
                        "acme".to_string(),
                        KnownMarketplaceEntry {
                            source: src.clone(),
                            manifest_name_baseline: baseline.clone(),
                            extra: Map::from_iter([(
                                "sentinel".to_string(),
                                Value::String(sentinel.clone()),
                            )]),
                        },
                    );
                });
            };

        // 成功：快照 Some(acme)，compose 元数据并保留未知键。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source, Some("acme"), "keep");
        persist_offline_entry(
            &store,
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            &location,
            Some("deadbeef"),
            false,
            false,
        )
        .unwrap();
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("keep")
        );
        assert_eq!(
            entry.extra.get("commitSha").and_then(Value::as_str),
            Some("deadbeef")
        );

        // 基线漂移（快照 acme，当前 other）→ conflict 不覆盖。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source, Some("other"), "keep");
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            &location,
            Some("deadbeef"),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("other"));
        assert!(entry.extra.get("installLocation").is_none());

        // 异源（并发 S2）→ 冲突不覆盖。
        let store = InstrumentedStore::new("acme");
        seed(&store, &other_source, Some("acme"), "concurrent");
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            &location,
            Some("deadbeef"),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.source, other_source);
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("concurrent")
        );
        assert!(entry.extra.get("installLocation").is_none());

        // 写失败（丢弃更新）→ 完整条目回读不一致；元数据未改写。
        let store = InstrumentedStore::new("acme");
        seed(&store, &source, Some("acme"), "keep");
        store.set_drop_updates(true);
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            &location,
            Some("deadbeef"),
            true,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("keep")
        );
        assert!(entry.extra.get("installLocation").is_none());
        assert!(entry.extra.get("commitSha").is_none());
    }

    /// #325 五次复审 🟡9：offline persist 前 precheck——路径被替换为 leaf symlink / 清单身份变化均拒绝。
    #[cfg(unix)]
    #[tokio::test]
    async fn recheck_offline_clone_before_persist_rejects_escape_and_identity_change_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let source = serde_json::json!({"type": "git", "url": url});
        let timeout = Duration::from_secs(30);
        let clone_dir = clone_catalog(&home, &url, "acme");
        let head = git_head(&clone_dir);
        let manifest = read_marketplace_manifest(&clone_dir).unwrap();
        let digest = crate::skills::staging::manifest_digest(&manifest).unwrap();
        assert!(recheck_offline_clone_before_persist(
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            Some(&head),
            Some(&digest),
            &clone_dir,
            &home,
            timeout,
            None,
        )
        .await
        .is_ok());

        // 清单身份变化（name 改名，合法数组）→ 拒绝。
        rewrite_manifest_name(&repo, "acme-v2");
        let manifest_path = clone_dir.join(".tfrobot-plugin/marketplace.json");
        std::fs::write(
            &manifest_path,
            std::fs::read_to_string(repo.join(".tfrobot-plugin/marketplace.json")).unwrap(),
        )
        .unwrap();
        let err = recheck_offline_clone_before_persist(
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            Some(&head),
            Some(&digest),
            &clone_dir,
            &home,
            timeout,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("revalidation failed") || err.1.contains("identity changed"));

        // 路径被替换为叶子 symlink → 守卫拒绝。
        let other_tmp = TempDir::new().unwrap();
        let outside_repo = make_marketplace_repo(&other_tmp.path().join("out"), "review code");
        let home2 = other_tmp.path().join("home");
        std::fs::create_dir_all(home2.join("marketplace")).unwrap();
        let clone2 = marketplace_skill_dir(&home2, "acme", &[]);
        symlink(&outside_repo, &clone2).unwrap();
        let err = recheck_offline_clone_before_persist(
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            Some(&head),
            Some(&digest),
            &clone2,
            &home2,
            timeout,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("escapes SKILL Home"), "{err:?}");
    }

    /// #325 五次复审 🔴3：baseline Some 下离线 reconcile 遇到并发异源 S2 → 条件 RMW 冲突不覆盖、失败、
    /// registry 回滚、账本保持 S2。
    #[tokio::test]
    async fn reconcile_offline_baseline_some_concurrent_source_not_overwritten_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let store = InstrumentedStore::new("acme");
        let seed_url = url.clone();
        store.update_known_marketplaces(&mut |data| {
            data.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    source: serde_json::json!({"type": "git", "url": seed_url.clone()}),
                    manifest_name_baseline: Some("acme".to_string()),
                    extra: Map::from_iter([(
                        "sentinel".to_string(),
                        Value::String("keep".to_string()),
                    )]),
                },
            );
        });
        let concurrent_source =
            serde_json::json!({"type": "git", "url": "https://github.com/other/repo.git"});
        store.inject_before_update(
            "acme",
            KnownMarketplaceEntry {
                source: concurrent_source.clone(),
                manifest_name_baseline: Some("acme".to_string()),
                extra: Map::from_iter([(
                    "sentinel".to_string(),
                    Value::String("concurrent".to_string()),
                )]),
            },
        );
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(!reg.contains("audit:code-review"));
        assert!(reg.contains("sentinel:s"));
        assert!(
            logs.contents()
                .contains("marketplace_offline_baseline_persist_failed"),
            "{}",
            logs.contents()
        );
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.source, concurrent_source, "并发异源不得覆盖");
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("concurrent")
        );
        assert!(
            entry.extra.get("installLocation").is_none(),
            "stage 不得经 recorder 改写元数据"
        );
    }

    /// #325 五次复审 🔴3：baseline Some 离线元数据写失败（丢弃更新）被完整回读捕获 → 回滚 registry、
    /// failed、账本元数据未改写。
    #[tokio::test]
    async fn reconcile_offline_baseline_some_metadata_write_failure_rolled_back_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let store = InstrumentedStore::new("acme");
        let seed_url = url.clone();
        store.update_known_marketplaces(&mut |data| {
            data.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    source: serde_json::json!({"type": "git", "url": seed_url.clone()}),
                    manifest_name_baseline: Some("acme".to_string()),
                    extra: Map::from_iter([(
                        "sentinel".to_string(),
                        Value::String("keep".to_string()),
                    )]),
                },
            );
        });
        store.set_drop_updates(true);
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(!reg.contains("audit:code-review"), "必须回滚 stage 注册");
        assert!(reg.contains("sentinel:s"));
        assert!(
            logs.contents()
                .contains("marketplace_offline_baseline_persist_failed"),
            "{}",
            logs.contents()
        );
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("keep")
        );
        assert!(
            entry.extra.get("installLocation").is_none(),
            "写失败后账本元数据不得被改写"
        );
        assert!(entry.extra.get("commitSha").is_none());
    }

    /// #325 四次复审 🔴4：legacy 离线 stage 不传 recorder；并发在 load 后把条目改成异源 → 条件写冲突，
    /// 异源条目不被覆盖（无 source/元数据改写）、registry 回滚、报告 failed。
    #[tokio::test]
    async fn reconcile_offline_legacy_concurrent_source_change_not_overwritten_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        clone_catalog(&home, &url, "acme");
        let store = InstrumentedStore::new("acme");
        let seed_url = url.clone();
        store.update_known_marketplaces(&mut |data| {
            data.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    source: serde_json::json!({"type": "git", "url": seed_url.clone()}),
                    manifest_name_baseline: None,
                    extra: Map::from_iter([(
                        "sentinel".to_string(),
                        Value::String("keep".to_string()),
                    )]),
                },
            );
        });
        // 并发：load 后、持久化 update 前，账本被改成 S2/baseline=None + 不同 sentinel。
        let concurrent_source =
            serde_json::json!({"type": "git", "url": "https://github.com/other/repo.git"});
        store.inject_before_update(
            "acme",
            KnownMarketplaceEntry {
                source: concurrent_source.clone(),
                manifest_name_baseline: None,
                extra: Map::from_iter([(
                    "sentinel".to_string(),
                    Value::String("concurrent".to_string()),
                )]),
            },
        );
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(
            !reg.contains("audit:code-review"),
            "条件写冲突必须回滚 stage 注册"
        );
        assert!(reg.contains("sentinel:s"));
        assert!(
            logs.contents()
                .contains("marketplace_offline_baseline_persist_failed"),
            "{}",
            logs.contents()
        );
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.source, concurrent_source, "并发异源条目不得被覆盖");
        assert_eq!(entry.manifest_name_baseline, None);
        assert_eq!(
            entry.extra.get("sentinel").and_then(Value::as_str),
            Some("concurrent")
        );
        assert!(
            entry.extra.get("installLocation").is_none(),
            "stage 不得经 recorder 改写账本元数据"
        );
    }

    /// #325 四次复审 🟡2：离线复用对叶子 symlink clone 指盘外合法清单仓库 → 边界守卫拒绝（不读盘外
    /// 清单、不注册盘外 SKILL），归 failed、账本不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_offline_rejects_leaf_symlink_clone_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let outside_repo = make_marketplace_repo(&tmp.path().join("out"), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        symlink(&outside_repo, &clone_dir).unwrap();
        let url = format!("file://{}", outside_repo.display());
        let store = MemStore::default();
        store.record_with_baseline(
            KnownMarketplaceRecord {
                name: "acme",
                source: &serde_json::json!({"type": "git", "url": url}),
                install_location: &clone_dir,
                commit_sha: None,
                auto_update: false,
                changed: false,
            },
            Some("acme"),
        );
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(!reg.contains("audit:code-review"), "不得注册盘外 SKILL");
        let entry = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        assert!(
            logs.contents().contains("refresh/clone failed"),
            "{}",
            logs.contents()
        );
        assert!(std::fs::symlink_metadata(&clone_dir)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(outside_repo
            .join(".tfrobot-plugin/marketplace.json")
            .exists());
    }

    /// #325 四次复审 🔴1/🟡2：中间段 symlink 逃逸（home/marketplace → 盘外）+ 缺失叶子 clone→
    /// reconcile 不得在盘外创建 `.staging`/clone；归 failed、账本/registry 不变、盘外树无任何新建/删除。
    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_rejects_intermediate_symlink_escape_when_clone_missing_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, home.join("marketplace")).unwrap();
        let url = format!("file://{}", repo.display());
        let store = MemStore::default();
        store.record_with_baseline(
            KnownMarketplaceRecord {
                name: "acme",
                source: &serde_json::json!({"type": "git", "url": url}),
                install_location: &outside.join("acme"),
                commit_sha: None,
                auto_update: false,
                changed: false,
            },
            Some("acme"),
        );
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("sentinel:s", "other", &home));
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r.failed, vec!["acme".to_string()], "{r:?}");
        assert!(
            r.installed.is_empty() && r.up_to_date.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(!reg.contains("audit:code-review"));
        assert!(reg.contains("sentinel:s"));
        assert!(
            store
                .load_known_marketplaces()
                .marketplaces
                .contains_key("acme"),
            "账本条目保留"
        );
        let remainder: Vec<_> = std::fs::read_dir(&outside).unwrap().collect();
        assert!(
            remainder.is_empty(),
            "盘外不得出现任何新建/删除: {remainder:?}"
        );
        assert!(std::fs::symlink_metadata(home.join("marketplace"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// #325 二次复审 🟡4：refresh 路径共享清单结构校验——上游 `plugins:{}` 拒绝提交、不写账本、旧注册保留，
    /// 归 failed（不再报 updated）。
    #[tokio::test]
    async fn reconcile_refresh_rejects_non_array_plugins_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()], "{r1:?}");
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        let head_before = git_head(&clone_dir);
        let skill_md = clone_dir.join("plugins/audit/skills/code-review/SKILL.md");
        let before_content = std::fs::read_to_string(&skill_md).unwrap();
        let ledger_before = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned();

        // 上游提交 plugins 非数组（顶层 name 不变）。
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":{}}"#,
        )
        .unwrap();
        commit_skill_desc(&repo, "audit", "tampered upstream");

        let (logs, subscriber) = capture_subscriber();
        let r2 = reconcile(
            &mut reg,
            &home,
            &d,
            &store,
            ReconcileOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .with_subscriber(subscriber)
        .await;
        assert_eq!(r2.failed, vec!["acme".to_string()], "{r2:?}");
        assert!(
            r2.updated.is_empty() && r2.up_to_date.is_empty() && r2.installed.is_empty(),
            "{r2:?}"
        );
        assert_eq!(git_head(&clone_dir), head_before, "拒绝不得提交/ff 新内容");
        assert_eq!(
            std::fs::read_to_string(&skill_md).unwrap(),
            before_content,
            "旧 clone 内容保留"
        );
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "review code",
            "旧注册保留"
        );
        let ledger_after = store
            .load_known_marketplaces()
            .marketplaces
            .get("acme")
            .cloned();
        assert_eq!(ledger_after, ledger_before, "拒绝不得写账本");
        assert!(
            logs.contents().contains("marketplace_manifest_unreadable"),
            "必须记录稳定 reason: {}",
            logs.contents()
        );
    }

    #[tokio::test]
    async fn reconcile_source_changed_rejects_and_preserves_old_registration() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let repo_b = make_marketplace_repo(&tmp.path().join("b"), "from B");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let url_b = format!("file://{}", repo_b.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let r1 = reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);

        // 旧态哨兵：catalog clone 树、外部 plugin 树、该源 orphan SKILL。
        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        let skill_md = clone_dir.join("plugins/audit/skills/code-review/SKILL.md");
        assert!(std::fs::read_to_string(&skill_md)
            .unwrap()
            .contains("from A"));
        std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
        let ext_dir = home
            .join(SOURCE_MARKETPLACE)
            .join(EXTERNAL_PLUGINS_NS)
            .join("acme");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("SENTINEL-EXT"), b"keep").unwrap();
        reg.register(mp_ref("legacy:old", "acme", &clone_dir));

        // 声明面换源（同名不同源）→ §5.14 拒绝；旧注册 / 旧内容 / 旧能力保持不变。
        let d_b = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_b}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let r2 = reconcile(&mut reg, &home, &d_b, &store, ReconcileOptions::default()).await;
        assert_eq!(r2.failed, vec!["acme".to_string()]);
        assert!(
            r2.installed.is_empty() && r2.updated.is_empty() && r2.up_to_date.is_empty(),
            "拒绝不得落入其它桶：{r2:?}"
        );
        assert!(r2.skipped.is_empty(), "拒绝不得占用 trust 预留桶：{r2:?}");
        assert!(r2.registered_skills.is_empty());

        // 旧能力：registry 旧 SKILL（含 orphan）仍在，描述仍是旧源内容。
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
        assert!(reg.contains("legacy:old"), "旧源 orphan 不得被注销");
        // 旧内容：clone 树未被 wipe / 无新源内容；外部 plugin 树未被删。
        assert!(clone_dir.join("SENTINEL-CLONE").exists());
        assert!(ext_dir.join("SENTINEL-EXT").exists());
        assert!(std::fs::read_to_string(&skill_md)
            .unwrap()
            .contains("from A"));
        // 旧注册：账本 source 仍是 A（未被 recorder 静默改写）。
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"].source,
            serde_json::json!({"type": "git", "url": url_a})
        );
    }

    #[tokio::test]
    async fn reconcile_source_conflict_is_idempotent_and_old_source_converges() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let repo_b = make_marketplace_repo(&tmp.path().join("b"), "from B");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let url_b = format!("file://{}", repo_b.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let d_b = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_b}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // 连续两次声明 B 都拒绝（确定性、不污染后续）。
        for round in 0..2 {
            let r = reconcile(&mut reg, &home, &d_b, &store, ReconcileOptions::default()).await;
            assert_eq!(r.failed, vec!["acme".to_string()], "round {round}");
            assert!(r.updated.is_empty() && r.up_to_date.is_empty());
        }

        // 回到旧源 A → 正常收敛（up_to_date），旧注册未受损。
        let r3 = reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default()).await;
        assert_eq!(r3.up_to_date, vec!["acme".to_string()]);
        assert!(r3.failed.is_empty());
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
    }

    #[tokio::test]
    async fn reconcile_source_conflict_wins_over_refresh_and_never_pulls() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let repo_b = make_marketplace_repo(&tmp.path().join("b"), "from B");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let url_b = format!("file://{}", repo_b.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // 旧源上游有新内容：拒绝优先，既不得换到 B，也不得对旧 clone 执行 pull。
        commit_skill_desc(&repo_a, "audit", "from A v2");
        let d_b = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_b}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let r = reconcile(
            &mut reg,
            &home,
            &d_b,
            &store,
            ReconcileOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert!(r.updated.is_empty() && r.registered_skills.is_empty());
        let skill_md = marketplace_skill_dir(&home, "acme", &[])
            .join("plugins/audit/skills/code-review/SKILL.md");
        let text = std::fs::read_to_string(&skill_md).unwrap();
        assert!(
            text.contains("from A") && !text.contains("from A v2"),
            "拒绝不得触发 pull：{text}"
        );
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"].source,
            serde_json::json!({"type": "git", "url": url_a})
        );
    }

    #[tokio::test]
    async fn reconcile_source_conflict_fail_closed_on_malformed_declared_source() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // 声明缺失 / null / 非对象 → 无法证明同源 → fail-closed 拒绝，旧态保持。
        for decl in [
            serde_json::json!({}),
            serde_json::json!({"source": null}),
            serde_json::json!({"source": "not-an-object"}),
            serde_json::json!({"source": ["x"]}),
        ] {
            let mut mps = Map::new();
            mps.insert("acme".to_string(), decl.clone());
            let mut raw = Map::new();
            raw.insert("extraKnownMarketplaces".to_string(), Value::Object(mps));
            raw.insert(
                "enabledPlugins".to_string(),
                serde_json::json!({"audit@acme": true}),
            );
            let d = declared(Value::Object(raw));

            let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
            assert_eq!(r.failed, vec!["acme".to_string()], "decl={decl}");
            assert!(
                r.installed.is_empty() && r.updated.is_empty() && r.up_to_date.is_empty(),
                "decl={decl}"
            );
            assert_eq!(
                reg.resolve("audit:code-review").unwrap().description,
                "from A",
                "decl={decl}"
            );
            assert_eq!(
                store.load_known_marketplaces().marketplaces["acme"].source,
                serde_json::json!({"type": "git", "url": url_a}),
                "decl={decl}"
            );
        }
    }

    #[tokio::test]
    async fn reconcile_source_conflict_fail_closed_on_unrecorded_registered_source() {
        // 账本记录存在但 source 缺失 / 空对象（无法证明同源）→ fail-closed 拒绝，旧物化保持。
        for ledger_source in [serde_json::json!(null), serde_json::json!({})] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let store = MemStore::default();
            let mut reg = SkillRegistry::new();

            let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
            std::fs::create_dir_all(&clone_dir).unwrap();
            std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
            reg.register(mp_ref("audit:code-review", "acme", &clone_dir));
            store.record(KnownMarketplaceRecord {
                name: "acme",
                source: &ledger_source,
                install_location: &clone_dir,
                commit_sha: Some("deadbeef"),
                auto_update: false,
                changed: true,
            });

            let repo = make_marketplace_repo(&tmp.path().join("a"), "from A");
            let url_a = format!("file://{}", repo.display());
            let d = declared(serde_json::json!({
                "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
                "enabledPlugins": {"audit@acme": true}
            }));
            let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
            assert_eq!(r.failed, vec!["acme".to_string()], "ledger={ledger_source}");
            assert!(
                r.installed.is_empty() && r.updated.is_empty() && r.up_to_date.is_empty(),
                "ledger={ledger_source}"
            );
            assert!(clone_dir.join("SENTINEL-CLONE").exists());
            assert!(reg.contains("audit:code-review"));
            assert_eq!(
                store.load_known_marketplaces().marketplaces["acme"].source,
                ledger_source
            );
        }
    }

    #[tokio::test]
    async fn reconcile_source_conflict_fail_closed_on_equal_unusable_sources() {
        // 账本与声明「精确同形但都不可用」：无法证明同源 → fail-closed 拒绝，不得因同形放行后把空转
        // stage 误报成 up_to_date / updated。含对象形态（非 git / 非法 url）以钉死 marketplace_clone_url
        // 谓词——防实现被弱化为 `!source.is_object()` 后本用例仍绿。
        for unusable in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"type": "github", "url": "owner/repo"}),
            serde_json::json!({"type": "git", "url": "bogus"}),
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let store = MemStore::default();
            let mut reg = SkillRegistry::new();

            let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
            std::fs::create_dir_all(&clone_dir).unwrap();
            std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
            reg.register(mp_ref("audit:code-review", "acme", &clone_dir));
            store.record(KnownMarketplaceRecord {
                name: "acme",
                source: &unusable,
                install_location: &clone_dir,
                commit_sha: Some("deadbeef"),
                auto_update: false,
                changed: true,
            });

            let d = declared(serde_json::json!({
                "extraKnownMarketplaces": {"acme": {"source": unusable}},
                "enabledPlugins": {"audit@acme": true}
            }));
            let (logs, subscriber) = capture_subscriber();
            let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
                .with_subscriber(subscriber)
                .await;
            assert_eq!(r.failed, vec!["acme".to_string()], "source={unusable}");
            assert!(
                r.installed.is_empty() && r.updated.is_empty() && r.up_to_date.is_empty(),
                "不得把空转 stage 报成成功：{r:?}"
            );
            assert!(r.skipped.is_empty());
            assert!(r.registered_skills.is_empty());
            assert!(clone_dir.join("SENTINEL-CLONE").exists());
            assert!(reg.contains("audit:code-review"));
            // 账本 source 不得被改写（仍与声明同形的不可用值）。
            assert_eq!(
                store.load_known_marketplaces().marketplaces["acme"].source,
                unusable
            );
            let rendered = logs.contents();
            assert!(
                rendered.contains("marketplace_source_unusable"),
                "reason 应可区分不可用 source：{rendered}"
            );
        }
    }

    #[tokio::test]
    async fn reconcile_source_conflict_with_empty_registry_does_not_stage() {
        // 前置契约：拒绝分支不 stage——空 Registry 调用时旧 SKILL 不会出现（调用方须先跑 recovery 或
        // 传入既有 Registry），但账本与旧 clone 必须原样保持、不得凭空 clone 新源。
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = MemStore::default();
        let mut reg = SkillRegistry::new(); // 空 Registry（模拟启动对账未先跑 recovery）

        let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
        let source_a = serde_json::json!({"type": "git", "url": "file:///tmp/does-not-matter-a"});
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &source_a,
            install_location: &clone_dir,
            commit_sha: Some("deadbeef"),
            auto_update: false,
            changed: true,
        });

        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {
                "type": "git", "url": "file:///tmp/does-not-matter-b"
            }}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;

        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert!(
            r.installed.is_empty() && r.updated.is_empty() && r.up_to_date.is_empty(),
            "拒绝分支不得 stage：{r:?}"
        );
        assert!(r.registered_skills.is_empty());
        assert!(reg.is_empty(), "空 Registry 应保持为空（拒绝分支不注册）");
        assert!(clone_dir.join("SENTINEL-CLONE").exists());
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"].source,
            source_a
        );
    }

    #[tokio::test]
    async fn reconcile_source_conflict_wins_over_auto_update_and_never_pulls() {
        // 声明级 autoUpdate=true 同样不得绕过 §5.14 拒绝（守卫先于 do_refresh 计算）。
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let repo_b = make_marketplace_repo(&tmp.path().join("b"), "from B");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let url_b = format!("file://{}", repo_b.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        commit_skill_desc(&repo_a, "audit", "from A v2");
        let d_b = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {
                "source": {"type": "git", "url": url_b},
                "autoUpdate": true
            }},
            "enabledPlugins": {"audit@acme": true}
        }));
        let r = reconcile(&mut reg, &home, &d_b, &store, ReconcileOptions::default()).await;
        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert!(r.updated.is_empty() && r.registered_skills.is_empty());
        let skill_md = marketplace_skill_dir(&home, "acme", &[])
            .join("plugins/audit/skills/code-review/SKILL.md");
        let text = std::fs::read_to_string(&skill_md).unwrap();
        assert!(
            text.contains("from A") && !text.contains("from A v2"),
            "autoUpdate 也不得触发 pull：{text}"
        );
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"].source,
            serde_json::json!({"type": "git", "url": url_a})
        );
    }

    #[tokio::test]
    async fn reconcile_source_identity_ignores_extra_source_keys() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // #272 身份 = `{type,url}`；额外 `ref` / 未知键不参与同源判定（真实 settings 经
        // `validate_settings` 本就会剥掉额外键）。旧精确 `Value` 比较会误拒——本用例钉死 canonical 谓词。
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {
                "type": "git", "url": url_a, "ref": "main"
            }}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert!(r.failed.is_empty(), "额外 source 键不得触发换源拒绝：{r:?}");
        assert_eq!(r.up_to_date, vec!["acme".to_string()]);
        assert!(r.installed.is_empty() && r.updated.is_empty());
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
        // #302 🟡5：接受额外键后，账本仍须归一为 `{type,url}`（python `same_source` 比较全部非 url 键）。
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"].source,
            serde_json::json!({"type": "git", "url": url_a}),
            "账本 source 必须剥离额外键"
        );
    }

    /// #302 D5：autoUpdate / 显式 refresh 路径同样必须把账本 source 归一为 `{type,url}`。
    #[tokio::test]
    async fn reconcile_refresh_paths_normalize_source_with_extra_keys_302() {
        for (auto_update, explicit_refresh) in [(true, false), (false, true)] {
            let tmp = TempDir::new().unwrap();
            let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let url_a = format!("file://{}", repo_a.display());
            let store = MemStore::default();
            let mut reg = SkillRegistry::new();

            let d_a = declared(serde_json::json!({
                "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
                "enabledPlugins": {"audit@acme": true}
            }));
            assert_eq!(
                reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                    .await
                    .installed,
                vec!["acme".to_string()]
            );

            let mut entry = serde_json::json!({
                "source": {"type": "git", "url": url_a, "ref": "main"}
            });
            if auto_update {
                entry["autoUpdate"] = serde_json::json!(true);
            }
            let d = declared(serde_json::json!({
                "extraKnownMarketplaces": {"acme": entry},
                "enabledPlugins": {"audit@acme": true}
            }));
            let r = reconcile(
                &mut reg,
                &home,
                &d,
                &store,
                ReconcileOptions {
                    refresh: explicit_refresh,
                    ..Default::default()
                },
            )
            .await;
            assert!(
                r.failed.is_empty(),
                "auto={auto_update} refresh={explicit_refresh}: {r:?}"
            );
            assert_eq!(r.updated, vec!["acme".to_string()]);
            assert_eq!(
                store.load_known_marketplaces().marketplaces["acme"].source,
                serde_json::json!({"type": "git", "url": url_a}),
                "refresh 路径也必须剥离额外键（auto={auto_update} refresh={explicit_refresh}）"
            );
        }
    }

    #[tokio::test]
    async fn reconcile_accepts_canonically_equivalent_registered_source() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // 账本（不可信输入）source 带首尾空白：canonicalize 会 trim → Same。旧精确 `Value` 比较会误判换源。
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &serde_json::json!({"type": "git", "url": format!("  {url_a}  ")}),
            install_location: &marketplace_skill_dir(&home, "acme", &[]),
            commit_sha: Some("deadbeef"),
            auto_update: false,
            changed: true,
        });

        let r = reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default()).await;
        assert!(r.failed.is_empty(), "可证明等价不得拒绝：{r:?}");
        assert_eq!(r.up_to_date, vec!["acme".to_string()]);
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
    }

    /// #294 安全语义：`marketplace_source_unusable` 只留给「精确同形且不可克隆」；不同 URL 一律 conflict。
    #[test]
    fn marketplace_source_rejection_reason_priority_294() {
        let url_a = serde_json::json!({"type": "git", "url": "file:///tmp/a"});
        let url_b = serde_json::json!({"type": "git", "url": "file:///tmp/b"});
        assert_eq!(marketplace_source_rejection(&url_a, &url_a), None);
        // 额外 ref 键：身份只看 type+url → 不冲突。
        assert_eq!(
            marketplace_source_rejection(
                &url_a,
                &serde_json::json!({"type": "git", "url": "file:///tmp/a", "ref": "main"})
            ),
            None
        );
        // 不同 URL：即使声明侧不可克隆，仍是换源尝试 → conflict。
        assert_eq!(
            marketplace_source_rejection(&url_a, &url_b),
            Some(REASON_SOURCE_CONFLICT)
        );
        assert_eq!(
            marketplace_source_rejection(
                &url_a,
                &serde_json::json!({"type": "git", "url": "bogus"})
            ),
            Some(REASON_SOURCE_CONFLICT)
        );
        // Unverifiable（等价仓库不同写法）→ conflict（fail-closed）。
        assert_eq!(
            marketplace_source_rejection(
                &serde_json::json!({"type": "git", "url": "https://example.com/org/repo.git"}),
                &serde_json::json!({"type": "git", "url": "git@example.com:org/repo.git"})
            ),
            Some(REASON_SOURCE_CONFLICT)
        );
        // 精确同形且不可克隆 → unusable。
        let bogus = serde_json::json!({"type": "git", "url": "bogus"});
        assert_eq!(
            marketplace_source_rejection(&bogus, &bogus),
            Some(REASON_SOURCE_UNUSABLE)
        );
        let empty = serde_json::json!({});
        assert_eq!(
            marketplace_source_rejection(&empty, &empty),
            Some(REASON_SOURCE_UNUSABLE)
        );
        // `compare == Same` 但声明侧不可克隆（canonicalize 会 trim / 展开简写）→ 必须 fail-closed
        // （钉死 `|| unusable` 守卫；删掉它本组用例即红）。
        for declared in [
            serde_json::json!({"type": "git", "url": " file:///tmp/a "}),
            serde_json::json!({"type": "git", "url": "owner/repo"}),
        ] {
            let registered = if declared["url"] == "owner/repo" {
                serde_json::json!({"type": "git", "url": "https://github.com/owner/repo.git"})
            } else {
                serde_json::json!({"type": "git", "url": "file:///tmp/a"})
            };
            assert_eq!(
                marketplace_source_rejection(&registered, &declared),
                Some(REASON_SOURCE_CONFLICT),
                "Same-but-uncloneable declared source must fail closed: {declared}"
            );
        }
    }

    #[tokio::test]
    async fn reconcile_source_conflict_logs_stable_reason_and_redacts_credentials() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // 声明面带凭据 URL：日志必须给稳定 reason 且脱敏（归 reject 前置，不发网络请求）。
        // 用不会出现在临时路径 / 系统用户名中的唯一 token，避免 `!contains` 断言误报。
        let secret_url = "https://u294tok:SEKRETQW7@example.com/acme/repo.git";
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": secret_url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()]);

        let rendered = logs.contents();
        assert!(
            rendered.contains("marketplace_source_conflict"),
            "{rendered}"
        );
        assert!(
            rendered.contains("https://example.com/acme/repo.git"),
            "{rendered}"
        );
        for secret in ["u294tok", "SEKRETQW7"] {
            assert!(!rendered.contains(secret), "日志泄露 {secret}：{rendered}");
        }
    }

    #[tokio::test]
    async fn reconcile_after_explicit_prune_installs_new_source() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let repo_b = make_marketplace_repo(&tmp.path().join("b"), "from B");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let url_b = format!("file://{}", repo_b.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let d_b = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_b}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );
        assert_eq!(
            reconcile(&mut reg, &home, &d_b, &store, ReconcileOptions::default())
                .await
                .failed,
            vec!["acme".to_string()]
        );

        // 显式 remove（prune）后同名不同源 re-add：新注册成立，内容来自新源。
        let removed = prune_marketplaces(&["acme".to_string()], &mut reg, &home, &store);
        assert_eq!(removed, vec!["acme".to_string()]);
        assert!(!reg.contains("audit:code-review"));
        assert!(!store
            .load_known_marketplaces()
            .marketplaces
            .contains_key("acme"));

        // #267 已接受边界：`installedPlugins` 意图为空时，仅 `enabledPlugins` 残留（settings 期望态）不
        // 阻断 reconcile——首次声明式安装同样携带 enabledPlugins，不能据此推断「显式 remove 后 re-add」。
        // （安装意图残留的拒绝另测；显式 add 路径的完整引用守卫由 claim 承担。）
        let r3 = reconcile(&mut reg, &home, &d_b, &store, ReconcileOptions::default()).await;
        assert_eq!(r3.installed, vec!["acme".to_string()]);
        assert!(r3.failed.is_empty());
        // 新内容已物化（B 的 SKILL 描述）且启用 plugin 正常注册。
        let skill_md = marketplace_skill_dir(&home, "acme", &[])
            .join("plugins/audit/skills/code-review/SKILL.md");
        assert!(std::fs::read_to_string(&skill_md)
            .unwrap()
            .contains("from B"));
        assert_eq!(r3.registered_skills, vec!["audit:code-review".to_string()]);
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"].source,
            serde_json::json!({"type": "git", "url": url_b})
        );
    }

    #[tokio::test]
    async fn reconcile_source_conflict_does_not_abort_other_marketplaces() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let repo_b = make_marketplace_repo(&tmp.path().join("b"), "from B");
        let repo_beta =
            make_marketplace_repo_with_plugin(&tmp.path().join("beta"), "lint", "beta skill");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let url_b = format!("file://{}", repo_b.display());
        let url_beta = format!("file://{}", repo_beta.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // 同轮：acme 换源被拒 + 新 beta 正常安装（continue 不得变 break）。
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {
                "acme": {"source": {"type": "git", "url": url_b}},
                "beta": {"source": {"type": "git", "url": url_beta}}
            },
            "enabledPlugins": {"audit@acme": true, "lint@beta": true}
        }));
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert_eq!(r.installed, vec!["beta".to_string()]);
        assert!(
            reg.contains("lint:code-review"),
            "其它 marketplace 应照常安装"
        );
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
    }

    #[tokio::test]
    async fn reconcile_same_source_refresh_updates_content() {
        let tmp = TempDir::new().unwrap();
        let repo_a = make_marketplace_repo(&tmp.path().join("a"), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url_a = format!("file://{}", repo_a.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let d_a = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url_a}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        assert_eq!(
            reconcile(&mut reg, &home, &d_a, &store, ReconcileOptions::default())
                .await
                .installed,
            vec!["acme".to_string()]
        );

        // 同源上游更新 → refresh 正常收敛（不得被 §5.14 拒绝误伤）。
        commit_skill_desc(&repo_a, "audit", "from A v2");
        let r = reconcile(
            &mut reg,
            &home,
            &d_a,
            &store,
            ReconcileOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(r.updated, vec!["acme".to_string()]);
        assert!(r.failed.is_empty());
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A v2"
        );
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"].source,
            serde_json::json!({"type": "git", "url": url_a})
        );
    }

    #[tokio::test]
    async fn reconcile_failed_when_clone_unreachable() {
        // 失败降级铁律（§7.2）：clone 失败 → 不入 Registry、归 report.failed、不抛。
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let bad_url = format!("file://{}/nonexistent-repo", tmp.path().display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": bad_url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(
            r.failed,
            vec!["acme".to_string()],
            "clone 失败应归入 failed"
        );
        assert!(r.installed.is_empty() && r.updated.is_empty() && r.up_to_date.is_empty());
        assert!(r.registered_skills.is_empty(), "失败源不注册 SKILL");
        assert!(reg.is_empty(), "失败源对 Agent 不可见（不入 Registry）");
    }

    #[tokio::test]
    async fn reconcile_refresh_marks_updated() {
        // do_refresh 分支（refresh=true / autoUpdate）：已存在 clone 走 pull → updated。
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);

        // 显式 sync：refresh=true → 对已存在 clone pull → updated（非 sourceChanged、非 installed）。
        let r2 = reconcile(
            &mut reg,
            &home,
            &d,
            &store,
            ReconcileOptions {
                refresh: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            r2.updated,
            vec!["acme".to_string()],
            "refresh 应归入 updated"
        );
        assert!(r2.installed.is_empty() && r2.up_to_date.is_empty());
    }

    #[tokio::test]
    async fn reconcile_leaves_orphan_untouched() {
        // additive-only：materialized∖declared 的孤儿 → reconcile 完全不动（不进循环）。
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();

        // 预置孤儿 beta：store 记录 + clone 树 + registry SKILL（声明里没有 beta）。
        let beta_dir = marketplace_skill_dir(&home, "beta", &[]);
        std::fs::create_dir_all(&beta_dir).unwrap();
        store.record(KnownMarketplaceRecord {
            name: "beta",
            source: &serde_json::json!({"type": "git", "url": "beta"}),
            install_location: &beta_dir,
            commit_sha: Some("deadbeef"),
            auto_update: false,
            changed: true,
        });
        reg.register(mp_ref("legacy:s", "beta", &beta_dir));

        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;

        // acme 正常 installed；beta 三处（store / registry / clone 树）全不动。
        assert_eq!(r.installed, vec!["acme".to_string()]);
        assert!(
            !r.failed.contains(&"beta".to_string()) && !r.updated.contains(&"beta".to_string())
        );
        assert!(store
            .load_known_marketplaces()
            .marketplaces
            .contains_key("beta"));
        assert!(reg.contains("legacy:s"), "孤儿 SKILL 不应被 reconcile 注销");
        assert!(beta_dir.exists(), "孤儿 clone 树不应被 reconcile 删除");
    }

    #[tokio::test]
    async fn gc_without_teardown_callback() {
        // mcp_teardown = None：仍删 plugin + store 条目，不 panic。
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        // 独占外部 clone 的正确布局：`.plugins/<mp>/<plugin>`（#271 后按此边界判定删除）。
        let install_path = home
            .join("marketplace")
            .join(".plugins")
            .join("acme")
            .join("audit");
        std::fs::create_dir_all(&install_path).unwrap();
        let store = MemStore::default();
        store.update_installed_plugins(&mut |data| {
            data.plugins.insert(
                "audit@acme".to_string(),
                vec![InstalledPluginRecord {
                    install_path: Some(install_path.to_string_lossy().into_owned()),
                    mcp_servers: vec![BundleId::try_from("audit-mcp".to_string()).unwrap()],
                    extra: Map::new(),
                }],
            );
        });
        let mut reg = SkillRegistry::new();
        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            None,
        )
        .await;
        assert_eq!(removed, vec!["audit@acme".to_string()]);
        assert!(!install_path.exists());
        assert!(!store
            .load_installed_plugins()
            .plugins
            .contains_key("audit@acme"));
    }

    #[tokio::test]
    async fn gc_skips_unknown_pid() {
        // 未知 pid → continue（不在 installed）→ 返回空、store 不变。
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let removed = gc_plugins(
            &["ghost@nowhere".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            None,
        )
        .await;
        assert!(removed.is_empty());
        assert!(store.load_installed_plugins().plugins.is_empty());
    }

    #[tokio::test]
    async fn gc_pid_without_marketplace() {
        // pid 无 '@' → marketplace 空、不尝试注销 → 仍从 store 移除；无 marketplace 段 ⇒ 无法识别独占外部
        // clone，installPath 保守保留（#271：漏删优于误删）。
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let install_path = home
            .join("marketplace")
            .join(".plugins")
            .join("acme")
            .join("audit");
        std::fs::create_dir_all(&install_path).unwrap();
        let store = MemStore::default();
        store.update_installed_plugins(&mut |data| {
            data.plugins.insert(
                "local-only".to_string(),
                vec![InstalledPluginRecord {
                    install_path: Some(install_path.to_string_lossy().into_owned()),
                    mcp_servers: Vec::new(),
                    extra: Map::new(),
                }],
            );
        });
        let mut reg = SkillRegistry::new();
        let removed = gc_plugins(
            &["local-only".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            None,
        )
        .await;
        assert_eq!(removed, vec!["local-only".to_string()]);
        assert!(!store
            .load_installed_plugins()
            .plugins
            .contains_key("local-only"));
        assert!(
            install_path.exists(),
            "无 marketplace 段 → 无法识别独占外部 clone，installPath 保守保留"
        );
    }

    /// #271：相对源 plugin 的 installPath 在共享 catalog 内 → gc MUST NOT 删除（归 marketplace remove/prune）。
    #[tokio::test]
    async fn gc_relative_source_keeps_shared_catalog_271() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let install_path = home
            .join("marketplace")
            .join("acme")
            .join("plugins")
            .join("audit");
        std::fs::create_dir_all(install_path.join("skills/code-review")).unwrap();
        std::fs::write(install_path.join("skills/code-review/SKILL.md"), "x").unwrap();
        let sibling = install_path.parent().unwrap().join("shared-sentinel.txt");
        std::fs::write(&sibling, "keep").unwrap();

        let store = MemStore::default();
        store.update_installed_plugins(&mut |data| {
            data.plugins.insert(
                "audit@acme".to_string(),
                vec![InstalledPluginRecord {
                    install_path: Some(install_path.to_string_lossy().into_owned()),
                    mcp_servers: Vec::new(),
                    extra: Map::new(),
                }],
            );
        });
        let mut reg = SkillRegistry::new();
        reg.register(mp_ref("audit:code-review", "acme", &home));
        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            None,
        )
        .await;
        assert_eq!(removed, vec!["audit@acme".to_string()]);
        assert!(
            install_path.exists(),
            "共享 catalog 树 MUST NOT 被 plugin gc 删除（#271 方案 A）"
        );
        assert!(sibling.exists(), "兄弟 plugin 共用文件必须保留");
        assert!(!reg.contains("audit:code-review"));
        assert!(!store
            .load_installed_plugins()
            .plugins
            .contains_key("audit@acme"));
    }

    /// #271：git-subdir 的 installPath 是独占外部 clone 的后代 → 删除整个 clone 根（而非只删子目录）。
    #[tokio::test]
    async fn gc_external_git_subdir_record_removes_clone_root_271() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let ext_root = home
            .join("marketplace")
            .join(".plugins")
            .join("acme")
            .join("audit");
        let sub = ext_root.join("pkg").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(ext_root.join("root-marker.txt"), "x").unwrap();
        std::fs::write(sub.join("sub-marker.txt"), "x").unwrap();

        let store = MemStore::default();
        store.update_installed_plugins(&mut |data| {
            data.plugins.insert(
                "audit@acme".to_string(),
                vec![InstalledPluginRecord {
                    install_path: Some(sub.to_string_lossy().into_owned()),
                    mcp_servers: Vec::new(),
                    extra: Map::new(),
                }],
            );
        });
        let mut reg = SkillRegistry::new();
        let removed = gc_plugins(
            &["audit@acme".to_string()],
            &mut reg,
            &home,
            &store,
            &HashSet::new(),
            None,
        )
        .await;
        assert_eq!(removed, vec!["audit@acme".to_string()]);
        assert!(
            !ext_root.exists(),
            "git-subdir → 删除整个 plugin 独占外部 clone 根"
        );
    }

    #[test]
    fn prune_skips_invalid_name() {
        // 非法 marketplace 名 → 跳过、返回空。
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let removed = prune_marketplaces(&["Bad Name".to_string()], &mut reg, &home, &store);
        assert!(removed.is_empty(), "非法名不应被清理");
    }

    #[cfg(unix)]
    #[test]
    fn safe_rmtree_refuses_symlink_escape() {
        // Home 内指向盘外的 symlink → canonicalize 解析到盘外 → 拒删（对齐 Python resolve() + sandbox.rs）。
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let mp = home.join("marketplace");
        std::fs::create_dir_all(&mp).unwrap();
        // 盘外目标（含一份文件，便于断言未被删）。
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        // home 内的逃逸 symlink。
        let evil = mp.join("evil");
        symlink(&outside, &evil).unwrap();

        assert!(!safe_rmtree(&evil, &home), "符号链接逃逸必须返回 false");
        assert!(outside.join("keep").exists(), "符号链接逃逸目标不应被删");
        assert!(outside.exists());
    }

    // ── #267 marketplace 剩余身份守卫 / remaining identity guards ──────────────

    /// #267 item 2 反例：首次声明式安装（installed intent 空、enabledPlugins true）不得被引用门误拒。
    #[tokio::test]
    async fn reconcile_first_declarative_install_not_blocked_by_enabled_plugins_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default(); // 安装意图为空（首次声明式安装）
        let mut reg = SkillRegistry::new();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r.installed, vec!["acme".to_string()]);
        assert!(r.failed.is_empty());
        assert_eq!(r.registered_skills, vec!["audit:code-review".to_string()]);
        assert!(reg.contains("audit:code-review"));
    }

    /// #267 item 2：`remove --keep-plugins` 后（installed intent 仍含 `p@name`）reconcile 必须拒绝；
    /// 清除引用后同源 re-add 放行。
    #[tokio::test]
    async fn reconcile_readd_with_installed_intent_references_rejected_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        store.update_installed_plugins_intent(&mut |intent: &mut InstalledPluginsIntent| {
            intent.installed_plugins.insert("audit@acme".to_string());
        });
        let mut reg = SkillRegistry::new();

        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert!(
            r.installed.is_empty() && r.updated.is_empty() && r.registered_skills.is_empty(),
            "{r:?}"
        );
        assert!(
            !marketplace_skill_dir(&home, "acme", &[]).exists(),
            "拒绝分支不得 clone"
        );
        assert!(
            store.load_known_marketplaces().marketplaces.is_empty(),
            "拒绝分支不得写账本"
        );
        assert!(reg.is_empty(), "拒绝分支不得注册 SKILL");
        assert!(
            logs.contents().contains("marketplace_dangling_references"),
            "{}",
            logs.contents()
        );

        // 显式移除引用后 → 同源 re-add 成立。
        store.update_installed_plugins_intent(&mut |intent: &mut InstalledPluginsIntent| {
            intent.installed_plugins.shift_remove("audit@acme");
        });
        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r2.installed, vec!["acme".to_string()]);
        assert!(r2.failed.is_empty());
    }

    /// #267 item 1：reconcile autoUpdate 拉到改名后的来料清单 → 拒绝，旧注册/内容/能力/账本零变化。
    ///
    /// 注意：本用例与 [`reconcile_missing_clone_rejects_renamed_manifest_267`] 共享同一 `tracing` callsite；
    /// 两者都须挂 `capture_subscriber`，避免并行时先执行的一方在「无 subscriber（Interest::never）」下
    /// 注册 callsite、令后执行方的日志被全局 interest 缓存丢弃。
    #[tokio::test]
    async fn reconcile_auto_update_rejects_renamed_manifest_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {
                "source": {"type": "git", "url": url},
                "autoUpdate": true
            }},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);
        // 首次克隆即钉住 baseline（否则后续改名会被 legacy 分支吞掉）。
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"]
                .manifest_name_baseline
                .as_deref(),
            Some("acme")
        );
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        let head = git_head(&clone);
        let source_before = store.load_known_marketplaces().marketplaces["acme"]
            .source
            .clone();

        // 上游改名 + 改内容。
        rewrite_manifest_name(&repo, "acme-v2");
        commit_skill_desc(&repo, "audit", "from A v2");

        let (logs, subscriber) = capture_subscriber();
        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r2.failed, vec!["acme".to_string()]);
        assert!(
            r2.installed.is_empty() && r2.updated.is_empty() && r2.up_to_date.is_empty(),
            "{r2:?}"
        );
        assert!(r2.registered_skills.is_empty(), "{r2:?}");
        let rendered = logs.contents();
        assert!(
            rendered.contains("marketplace_manifest_name_changed"),
            "r2={r2:?} rendered={rendered:?}"
        );

        // 旧内容 / 旧能力 / 旧账本保持；无 wipe、无 staging/trash 残留。
        assert_eq!(git_head(&clone), head, "拒绝不得 pull / 换入新内容");
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
        let entry = &store.load_known_marketplaces().marketplaces["acme"];
        assert_eq!(entry.source, source_before);
        assert_eq!(entry.manifest_name_baseline.as_deref(), Some("acme"));
        for ns in [".staging", ".trash"] {
            let dir = home.join("marketplace").join(ns);
            assert!(
                dir.read_dir()
                    .map(|mut d| d.next().is_none())
                    .unwrap_or(true),
                "{ns} 残留：{dir:?}"
            );
        }
    }

    /// #267 item 1：clone 缺失 + 已注册 baseline，上游改名 → 拒绝且不换入新内容。
    #[tokio::test]
    async fn reconcile_missing_clone_rejects_renamed_manifest_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);

        let clone = marketplace_skill_dir(&home, "acme", &[]);
        std::fs::remove_dir_all(&clone).unwrap();
        rewrite_manifest_name(&repo, "acme-v2");

        // 与 autoUpdate 用例共享 callsite：必须同样挂 subscriber（见该用例注释）。
        let (logs, subscriber) = capture_subscriber();
        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r2.failed, vec!["acme".to_string()]);
        assert!(
            logs.contents()
                .contains("marketplace_manifest_name_changed"),
            "{}",
            logs.contents()
        );
        assert!(!clone.exists(), "改名拒绝不得换入新内容");
        assert!(
            store
                .load_known_marketplaces()
                .marketplaces
                .contains_key("acme"),
            "旧注册保留"
        );
    }

    /// #267 item 1 正向：同源上游更新（autoUpdate=true）正常收敛，不被改名守卫误伤。
    #[tokio::test]
    async fn reconcile_auto_update_same_source_converges_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {
                "source": {"type": "git", "url": url},
                "autoUpdate": true
            }},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);

        commit_skill_desc(&repo, "audit", "from A v2");
        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r2.updated, vec!["acme".to_string()]);
        assert!(r2.failed.is_empty());
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A v2"
        );
    }

    /// #267 审查 🟡7(c)：来料清单「缺 name / 非法 name / 损坏 JSON」在 baseline 已钉住时均归 failed，
    /// 各自输出稳定 reason，且 catalog/旧能力零推进（与改名同级的 §5.14 validation 拒绝）。
    #[tokio::test]
    async fn reconcile_manifest_identity_failures_classified_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {
                "source": {"type": "git", "url": url},
                "autoUpdate": true
            }},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        let head = git_head(&clone);
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");

        // 缺 name。
        std::fs::write(&manifest, r#"{"plugins": []}"#).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "missing-name"], &repo);
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert!(
            logs.contents()
                .contains("marketplace_manifest_name_missing"),
            "{}",
            logs.contents()
        );
        assert_eq!(git_head(&clone), head);

        // 非法 name。
        std::fs::write(&manifest, r#"{"name": "Bad Name", "plugins": []}"#).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "invalid-name"], &repo);
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert!(
            logs.contents()
                .contains("marketplace_manifest_name_invalid"),
            "{}",
            logs.contents()
        );
        assert_eq!(git_head(&clone), head);

        // 损坏 JSON（存在但不可读）。
        std::fs::write(&manifest, "{not-json").unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "corrupt"], &repo);
        let (logs, subscriber) = capture_subscriber();
        let r = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
            .with_subscriber(subscriber)
            .await;
        assert_eq!(r.failed, vec!["acme".to_string()]);
        assert!(
            logs.contents().contains("marketplace_manifest_unreadable"),
            "{}",
            logs.contents()
        );
        assert_eq!(git_head(&clone), head, "所有身份拒绝都不得推进 catalog");
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A",
            "旧能力保持 active"
        );
    }

    /// #267 审查 🟡3/🟡9：本地工作树被改成改名清单（上游 HEAD 未变）→ 不按脏内容注册；
    /// 上游来料合法 → staged swap 自愈回 HEAD 内容（same-commit 替换，HEAD 不推进），baseline 保持 HEAD。
    #[tokio::test]
    async fn reconcile_heals_dirty_worktree_manifest_rename_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {
                "source": {"type": "git", "url": url},
                "autoUpdate": true
            }},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);

        // 本地脏改动 clone 的工作树清单（上游 HEAD 不变 → same-commit 路径）。
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        let manifest = clone.join(".tfrobot-plugin/marketplace.json");
        let text = std::fs::read_to_string(&manifest)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        std::fs::write(&manifest, text).unwrap();
        let head = git_head(&clone);

        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r2.updated, vec!["acme".to_string()], "{r2:?}");
        assert!(r2.failed.is_empty(), "{r2:?}");
        // 工作树已自愈为 HEAD 清单（脏改名未被注册）。
        let healed = std::fs::read_to_string(&manifest).unwrap();
        assert!(
            healed.contains("\"acme\"") && !healed.contains("acme-v2"),
            "{healed}"
        );
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A"
        );
        assert_eq!(git_head(&clone), head, "同 commit 自愈不推进 HEAD");
        assert_eq!(
            store.load_known_marketplaces().marketplaces["acme"]
                .manifest_name_baseline
                .as_deref(),
            Some("acme"),
            "baseline 以 HEAD 裁决"
        );
    }

    /// #267 审查 🟡4：网络 / staged 双失败（clone 仍在）→ 归 `failed`（可重试、已降级），
    /// 不得与日志矛盾地归 `updated`；旧内容/能力保留。
    #[tokio::test]
    async fn reconcile_refresh_network_failure_with_existing_clone_is_failed_267() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "from A");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let d = declared(serde_json::json!({
            "extraKnownMarketplaces": {"acme": {
                "source": {"type": "git", "url": url},
                "autoUpdate": true
            }},
            "enabledPlugins": {"audit@acme": true}
        }));
        let store = MemStore::default();
        let mut reg = SkillRegistry::new();
        let r1 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r1.installed, vec!["acme".to_string()]);

        // 上游不可达：fetch + staged clone 均失败，但本地 clone 仍在。
        std::fs::remove_dir_all(&repo).unwrap();
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        let head = git_head(&clone);
        let r2 = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default()).await;
        assert_eq!(r2.failed, vec!["acme".to_string()], "{r2:?}");
        assert!(r2.updated.is_empty(), "刷新失败不得归 updated: {r2:?}");
        assert!(r2.installed.is_empty() && r2.up_to_date.is_empty());
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A",
            "旧能力保持 active（降级）"
        );
        assert_eq!(git_head(&clone), head);
    }

    /// #325 六次复审 🟡8：offline precheck 必须拒绝 plugins 内容变化（name 不变）、HEAD 前进、
    /// origin 变为异源；非 git legacy（expected_commit=None）仅凭路径+清单摘要接受。
    #[tokio::test]
    async fn recheck_offline_clone_before_persist_rejects_plugins_origin_and_head_changes_325() {
        let tmp = TempDir::new().unwrap();
        let repo = make_marketplace_repo(tmp.path(), "review code");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let source = serde_json::json!({"type": "git", "url": url});
        let timeout = Duration::from_secs(30);
        let clone_dir = clone_catalog(&home, &url, "acme");
        let head = git_head(&clone_dir);
        let manifest = read_marketplace_manifest(&clone_dir).unwrap();
        let digest = crate::skills::staging::manifest_digest(&manifest).unwrap();
        recheck_offline_clone_before_persist(
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            Some(&head),
            Some(&digest),
            &clone_dir,
            &home,
            timeout,
            None,
        )
        .await
        .expect("基线应通过 precheck");

        // 1) worktree plugins 内容变化（顶层 name 不变）→ 摘要不一致拒绝。
        let manifest_path = clone_dir.join(".tfrobot-plugin/marketplace.json");
        let mut mutated: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        mutated["plugins"] = serde_json::json!([{"name":"audit","source":"./plugins/elsewhere"}]);
        std::fs::write(&manifest_path, mutated.to_string()).unwrap();
        let err = recheck_offline_clone_before_persist(
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            Some(&head),
            Some(&digest),
            &clone_dir,
            &home,
            timeout,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("manifest content changed"), "{err:?}");
        std::fs::write(
            &manifest_path,
            std::fs::read(repo.join(".tfrobot-plugin/marketplace.json")).unwrap(),
        )
        .unwrap();

        // 2) HEAD 前进 → 拒绝。
        std::fs::write(clone_dir.join("new-file.txt"), b"x").unwrap();
        git(&["add", "-A"], &clone_dir);
        git(&["commit", "-qm", "bump"], &clone_dir);
        let new_head = git_head(&clone_dir);
        assert_ne!(new_head, head);
        let err = recheck_offline_clone_before_persist(
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            Some(&head),
            Some(&digest),
            &clone_dir,
            &home,
            timeout,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("HEAD changed"), "{err:?}");

        // 3) origin 变为异源 → 拒绝。
        git(
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/other/repo.git",
            ],
            &clone_dir,
        );
        let err = recheck_offline_clone_before_persist(
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            Some(&new_head),
            Some(&digest),
            &clone_dir,
            &home,
            timeout,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("origin differs"), "{err:?}");

        // 4) 非 git legacy：expected_commit=None + 摘要匹配接受；expected_commit=Some 拒绝。
        let home2 = tmp.path().join("home2");
        let clone2 = marketplace_skill_dir(&home2, "acme", &[]);
        std::fs::create_dir_all(clone2.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            clone2.join(".tfrobot-plugin/marketplace.json"),
            std::fs::read(repo.join(".tfrobot-plugin/marketplace.json")).unwrap(),
        )
        .unwrap();
        let manifest2 = read_marketplace_manifest(&clone2).unwrap();
        let digest2 = crate::skills::staging::manifest_digest(&manifest2).unwrap();
        let source2 = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
        recheck_offline_clone_before_persist(
            "acme",
            &source2,
            Some("acme"),
            Some("acme"),
            None,
            Some(&digest2),
            &clone2,
            &home2,
            timeout,
            None,
        )
        .await
        .expect("非 git legacy（stage 亦无 commit）按路径+摘要接受");
        let err = recheck_offline_clone_before_persist(
            "acme",
            &source2,
            Some("acme"),
            Some("acme"),
            Some("deadbeef"),
            Some(&digest2),
            &clone2,
            &home2,
            timeout,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(err.1.contains("no longer a git repository root"), "{err:?}");
    }

    /// #325 六次复审 🟡13：File store 真实字节级——known_marketplaces 条件 RMW/回读严格：
    /// Conflict/缺条目/损坏账本时字节不变（含未知顶层键）、无 `.corrupt` 备份、不新建空文件。
    #[test]
    fn file_store_known_marketplaces_strict_conditional_rmw_preserves_bytes_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let store = crate::settings::store::FileSkillGovernanceStore::new(&home);
        let path = crate::settings::store::known_marketplaces_path(Some(&home), None);
        let no_backup = || {
            let names: Vec<String> = std::fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains("corrupt") && !n.ends_with(".bak")),
                "不得生成损坏备份: {names:?}"
            );
        };
        let raw = b"// write-protection\n{\"version\":1,\"unknownTop\":{\"keep\":true},\"marketplaces\":{\"acme\":{\"source\":{\"type\":\"git\",\"url\":\"https://github.com/acme/repo.git\"},\"manifestNameBaseline\":\"other\"}}}\n";
        std::fs::write(&path, raw).unwrap();
        let source = serde_json::json!({"type": "git", "url": "https://github.com/acme/repo.git"});
        let location = tmp.path().join("marketplace/acme");
        std::fs::create_dir_all(&location).unwrap();
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            &location,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            raw,
            "Conflict 必须保持字节不变（含未知顶层键）"
        );
        no_backup();

        // persist=false 条件闭包不落盘。
        let mut seen = false;
        store
            .try_update_known_marketplaces(&mut |_data| {
                seen = true;
                false
            })
            .unwrap();
        assert!(seen);
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        no_backup();

        // 损坏账本：严格条件 RMW / 回读均 Err，字节不变、无备份、不重写。
        let corrupt = b"{ definitely not json";
        std::fs::write(&path, corrupt).unwrap();
        let err = store
            .try_update_known_marketplaces(&mut |_data| true)
            .unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        let err = store.try_load_known_marketplaces().unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        no_backup();
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            &location,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert_eq!(std::fs::read(&path).unwrap(), corrupt);
        no_backup();

        // 缺条目（文件不存在）：Conflict -> Err 且不新建空文件。
        std::fs::remove_file(&path).unwrap();
        let err = persist_offline_entry(
            &store,
            "acme",
            &source,
            Some("acme"),
            Some("acme"),
            &location,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.0, REASON_OFFLINE_BASELINE_PERSIST_FAILED);
        assert!(!path.exists(), "缺条目 Conflict 不得新建空账本");
        no_backup();
    }

    /// #325 七次复审 🟡9：reconcile 入口对真实 File store 损坏 known/intent 账本 fail-closed：
    /// 报告 declared 全 failed、不 backup/改名/新建、字节不变。
    #[tokio::test]
    async fn reconcile_file_store_corrupt_ledgers_fail_closed_without_backup_325() {
        for (case, filename) in [
            ("known", "known_marketplaces.json"),
            ("intent", "installed_plugins_intent.json"),
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let path = home.join(filename);
            let corrupt = b"{ definitely not valid json";
            std::fs::write(&path, corrupt).unwrap();
            let store = crate::settings::store::FileSkillGovernanceStore::new(&home);
            let declared = declared(serde_json::json!({
                "extraKnownMarketplaces": {
                    "acme": {"source": {"type": "git", "url": "https://example.com/acme.git"}}
                }
            }));
            let mut reg = SkillRegistry::new();
            let report = reconcile(
                &mut reg,
                &home,
                &declared,
                &store,
                ReconcileOptions::default(),
            )
            .await;
            assert_eq!(
                report.failed,
                vec!["acme".to_string()],
                "{case}: {report:?}"
            );
            assert!(
                report.installed.is_empty()
                    && report.updated.is_empty()
                    && report.up_to_date.is_empty(),
                "{case}: {report:?}"
            );
            assert!(reg.all_refs().is_empty(), "{case}");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                corrupt,
                "{case}: 损坏账本字节不得改变"
            );
            let names: Vec<String> = std::fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names.iter().all(|n| !n.contains("corrupt")
                    && !n.ends_with(".bak")
                    && (case == "intent" || n != "installed_plugins_intent.json")),
                "{case}: 不得 backup/改名/新建空文件: {names:?}"
            );
            if case == "known" {
                assert!(
                    !home.join("installed_plugins_intent.json").exists(),
                    "known 损坏早退不得新建 intent"
                );
            }
        }
    }

    /// #325 七次复审 🟡11：is_external_plugin_install_path canonical home + lexical missing tail /
    /// lexical home + canonical missing tail 均正确识别。
    #[cfg(unix)]
    #[test]
    fn is_external_plugin_install_path_canonical_home_with_missing_tail_325() {
        let tmp = TempDir::new().unwrap();
        let real_home = tmp.path().join("real/home");
        let audit_dir = real_home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&audit_dir).unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(tmp.path().join("real"), &alias).unwrap();
        let canonical_home = std::fs::canonicalize(&real_home).unwrap();
        let lexical_home = alias.join("home");

        // canonical home + lexical alias missing leaf。
        let lexical_missing = alias.join("home/marketplace/.plugins/acme/audit/missing-child/sub");
        assert!(is_external_plugin_install_path(
            &lexical_missing,
            &canonical_home,
            "acme",
            "audit"
        ));

        // lexical home + canonical missing leaf。
        let canonical_missing =
            canonical_home.join("marketplace/.plugins/acme/audit/another-missing");
        assert!(is_external_plugin_install_path(
            &canonical_missing,
            &lexical_home,
            "acme",
            "audit"
        ));

        let outside_missing = canonical_home.join("other/audit/missing");
        assert!(!is_external_plugin_install_path(
            &outside_missing,
            &lexical_home,
            "acme",
            "audit"
        ));
    }

    /// #325 七次复审 🟡14：默认 try_update_known_marketplaces 先在快照跑 work；persist=false 直接 Ok
    /// 不调用 update_known_marketplaces；true 再委托 update（非锁内原子语义）。
    #[test]
    fn default_try_update_known_marketplaces_skips_update_on_persist_false_325() {
        let store = MemStore::default();
        let mut work_calls = 0usize;
        store
            .try_update_known_marketplaces(&mut |data| {
                work_calls += 1;
                data.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        source: serde_json::json!({"type":"git","url":"https://example.com/acme.git"}),
                        ..Default::default()
                    },
                );
                false
            })
            .unwrap();
        assert_eq!(work_calls, 1, "preview 只运行一次 work");
        assert_eq!(
            *store.known_update_calls.lock().unwrap(),
            0,
            "persist=false 不得调用 update_known_marketplaces"
        );
        assert!(store.load_known_marketplaces().marketplaces.is_empty());

        let mut work_calls2 = 0usize;
        store
            .try_update_known_marketplaces(&mut |data| {
                work_calls2 += 1;
                data.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        source: serde_json::json!({"type":"git","url":"https://example.com/acme.git"}),
                        ..Default::default()
                    },
                );
                true
            })
            .unwrap();
        assert_eq!(
            *store.known_update_calls.lock().unwrap(),
            1,
            "persist=true 委托 update"
        );
        assert_eq!(
            work_calls2, 2,
            "default 非锁内：preview + update 各运行一次"
        );
        assert!(store
            .load_known_marketplaces()
            .marketplaces
            .contains_key("acme"));
    }

    /// #326 六轮：离线复用统一校验含 git 根；缺 manifest（legacy baseline=None）与非 git catalog 均
    /// fail-closed（不注册/不写账本、不半恢复）。
    #[tokio::test]
    async fn reconcile_offline_rejects_missing_manifest_legacy_and_non_git_catalog_326() {
        for (case, baseline, remove_git, remove_manifest) in [
            ("missing-manifest-legacy", None, false, true),
            ("non-git-catalog", Some("acme"), true, false),
        ] {
            let tmp = TempDir::new().unwrap();
            let repo = make_marketplace_repo(tmp.path(), "review code");
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let url = format!("file://{}", repo.display());
            let clone_dir = clone_catalog(&home, &url, "acme");
            if remove_git {
                std::fs::remove_dir_all(clone_dir.join(".git")).unwrap();
            }
            if remove_manifest {
                std::fs::remove_file(clone_dir.join(".tfrobot-plugin/marketplace.json")).unwrap();
            }
            let store = MemStore::default();
            store.record_with_baseline(
                KnownMarketplaceRecord {
                    name: "acme",
                    source: &serde_json::json!({"type": "git", "url": url}),
                    install_location: &clone_dir,
                    commit_sha: None,
                    auto_update: false,
                    changed: false,
                },
                baseline,
            );
            let d = declared(serde_json::json!({
                "extraKnownMarketplaces": {"acme": {"source": {"type": "git", "url": url}}},
                "enabledPlugins": {"audit@acme": true}
            }));
            let mut reg = SkillRegistry::new();
            // #326 九轮 🟡10：该用例与其它 offline 拒绝用例共享 tracing callsite；即使不读日志也必须挂
            // capture_subscriber（callsite interest 全局缓存，避免并行下其它用例偶发捕获为空）。
            let (_logs, subscriber) = capture_subscriber();
            let report = reconcile(&mut reg, &home, &d, &store, ReconcileOptions::default())
                .with_subscriber(subscriber)
                .await;
            assert_eq!(
                report.failed,
                vec!["acme".to_string()],
                "{case}: {report:?}"
            );
            assert!(
                report.up_to_date.is_empty()
                    && report.updated.is_empty()
                    && report.registered_skills.is_empty(),
                "{case}: {report:?}"
            );
            assert!(!reg.contains("audit:code-review"), "{case}");
            assert_eq!(
                *store.known_update_calls.lock().unwrap(),
                0,
                "{case}: 失败不得写账本"
            );
            assert_eq!(
                store
                    .load_known_marketplaces()
                    .marketplaces
                    .get("acme")
                    .and_then(|e| e.manifest_name_baseline.clone())
                    .as_deref(),
                baseline,
                "{case}: baseline 不变"
            );
        }
    }
}
