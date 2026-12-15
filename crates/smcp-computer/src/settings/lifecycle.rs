/*!
* 文件名: lifecycle.rs
* 作者: JQQ
* 创建日期: 2026/06/30
* 最后修改日期: 2026/06/30
* 版权: 2023 JQQ. All rights reserved.
* 依赖: serde_json, crate::settings::{installer,reconciler,scope,store}, crate::skills::{staging,...}
* 描述: marketplace 生命周期高层编排（add / refresh / remove）非 CLI 收口（#94）
*       Non-CLI marketplace lifecycle orchestration (add / refresh / remove).
*/

//! marketplace 高层编排核心（**非 CLI**、返回结构化结果）/ marketplace orchestration core。
//!
//! 协议依据 / Protocol: a2c-smcp-protocol §10.x（marketplace add/refresh/remove 编排、clone/对账、卸载级联）。
//!
//! ## 为什么独立成模块（#94 北极星 = #93 三层划分）
//!
//! marketplace add/refresh/remove 的 **stage + prune** 高层编排此前只活在
//! [`crate::cli::commands::marketplace`]（`#[cfg(feature = "cli")]`），且返回 CLI 退出码 `i32`——把"治理层
//! 高层入口"与"CLI 表现层"耦死，GUI/Tauri 产品 client 必须启用 `cli` feature 才能驱动 marketplace。本模块把
//! 该编排抬到 **非 CLI** 层，返回结构化 [`GovernanceError`] / Outcome：
//!
//! - [`Computer`](crate::computer::Computer) 级方法（`add_marketplace` 等）= 取写锁 + 调本模块 + `mark_skills_dirty`。
//! - CLI handler = 信任门（user-scope，**不**属 `skill_home` 治理边界）+ 结构化结果 → 退出码映射。
//!
//! 两者是**兄弟薄封装**，共享本模块这一份编排真相（DRY）。本模块**不**碰 trust（user settings，§16
//! `known_marketplaces.json` 不带 trusted 字段）、**不**碰 `mark_skills_dirty`（去抖器属 `Computer` 运行态）。

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::settings::installer::{
    uninstall_plugin_detailed, McpInstallHooks, PluginInstallError, UninstallOptions,
};
use crate::settings::policy::resolve_policy_settings;
use crate::settings::reconciler::{
    intent_reference_ids, prune_marketplaces_detailed, SkillGovernanceStore,
};
use crate::settings::redaction::{
    git_source_for_error, known_git_source_for_display, redact_git_urls_in_text,
    sanitize_settings_reason, untrusted_name_for_display, REDACTED_GIT_SOURCE,
};
use crate::settings::scope::{resolve_settings, EnvMap, ResolveSettingsArgs};
use crate::settings::store::{
    installed_marketplace_order_from_installed, load_installed_plugins_intent_strict,
    load_installed_plugins_strict_gc, load_known_marketplaces_strict,
    preflight_governance_stores_strict, resolve_install_location,
    update_known_marketplaces_checked_strict, FileSkillGovernanceStore, SettingsStoreError,
};
#[cfg(test)]
use crate::settings::store::{
    load_installed_plugins, load_installed_plugins_intent, load_known_marketplaces,
};
use crate::settings::{is_valid_git_url, is_valid_marketplace_name, KnownMarketplaceEntry};
use crate::skills::staging::{
    commit_prepared_marketplace, dir_resolves_within, git_remote_origin,
    materialize_marketplace_clone, prepare_marketplace_add, probe_existing_clone_for_offline_reuse,
    refresh_marketplace_clone, require_manifest_plugins_array, same_source_url,
    validate_existing_clone_reuse_target, MarketplaceFailureClass, MarketplaceMaterializeOptions,
    PreparedMarketplaceAdd, DEFAULT_GIT_TIMEOUT,
};
use crate::skills::{
    compare_marketplace_sources, marketplace_skill_dir, normalize_repo_shorthand,
    read_marketplace_manifest, MarketplaceSourceRelation, MarketplaceStageError, SkillRegistry,
    GITHUB_HOST,
};

// ---------------------------------------------------------------------------
// 错误 / Errors
// ---------------------------------------------------------------------------
/// marketplace/plugin 生命周期编排失败（**结构化、非退出码**）/ Structured governance lifecycle failure。
///
/// CLI handler 据各变体映射退出码（`CloneFailed` → 网络错 2，其余 → 用户错 1）+ 拼装用户面文案；GUI/Tauri
/// client 直接消费结构化变体。所有字符串载荷均可安全进入公开 `Debug` / `Display`：URL 型输入先脱敏，
/// 名称错误只携名称，clone 错误只携 marketplace 名。
#[derive(Debug, thiserror::Error)]
pub enum GovernanceError {
    /// 既非合法 git URL 也非 `owner/repo` 简写 / not a well-formed git URL or `owner/repo` shorthand。
    #[error("not a well-formed git url or owner/repo shorthand: {0:?}")]
    InvalidUrl(String),
    /// 非法 marketplace 名（显式期望名不合严格 kebab）/ invalid marketplace name。
    #[error("invalid marketplace name: {0:?}")]
    InvalidName(String),
    /// 清单名缺失/非法、期望名不匹配等 #272 校验失败 / manifest-identity validation failure。
    #[error(transparent)]
    Validation(#[from] MarketplaceStageError),
    /// marketplace 名已存在（同名不同源，add 拒绝覆盖；提示 remove 旧源）/ name already exists。
    #[error(
        "marketplace name conflict: {0:?} is already registered from a different source; remove it first"
    )]
    DuplicateMarketplace(String),
    /// 同名但无法证明是否同源（fail-closed）/ same name, source equivalence unverifiable。
    #[error(
        "cannot verify whether this source matches the registered source for {0:?}; refusing (fail-closed)"
    )]
    SourceEquivalenceUnknown(String),
    /// 同一 source 已用另一注册名注册（拒绝一源多名）/ source already registered under another name。
    #[error(
        "this source is already registered as marketplace {existing:?}; remove it before adding under another name"
    )]
    SourceAlreadyRegistered { existing: String },
    /// remove 后同名 re-add，但仍存在 `<plugin>@<name>` 意图引用 / dangling plugin references。
    #[error(
        "marketplace name {name:?} is still referenced by installed or enabled plugins: {plugin_ids:?}"
    )]
    MarketplaceNameReferenced {
        name: String,
        plugin_ids: Vec<String>,
    },
    /// 未知 marketplace（refresh/remove 目标不存在）/ unknown marketplace。
    #[error("unknown marketplace: {0:?}")]
    UnknownMarketplace(String),
    /// clone/refresh 失败，载荷为 marketplace 名（stage 降级未落 `known_marketplaces`）/ clone failed。
    #[error("clone/refresh failed for marketplace {0:?} (see logs)")]
    CloneFailed(String),
    /// plugin 卸载级联失败（remove marketplace 级联期）/ plugin uninstall cascade failed。
    #[error(transparent)]
    Plugin(#[from] PluginInstallError),
    /// 治理账本持久化失败（锁 / I/O）/ governance ledger persistence failed。
    #[error(transparent)]
    Store(#[from] SettingsStoreError),
}

// ---------------------------------------------------------------------------
// 结构化结果 / Structured outcomes
// ---------------------------------------------------------------------------
/// `add_marketplace` 成功结果 / successful add outcome。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceAddOutcome {
    /// 解析后的 marketplace 名 / resolved marketplace name。
    pub name: String,
    /// 归一后的 git URL / normalized git URL。
    pub url: String,
    /// 注册的 SKILL 名（`no_clone` → 空）/ registered SKILL names (empty when `no_clone`)。
    pub skills: Vec<String>,
    /// 仅注册意图、未 clone（`--no-clone`）/ registered intent only, not cloned。
    pub no_clone: bool,
    /// 本次是否实际改变了状态（同源重复 add 幂等 → `false`）/ whether anything actually changed。
    pub changed: bool,
    /// 本次是否**新建**了注册（幂等 / 自愈路径 → `false`）/ whether this call created the registration。
    pub created: bool,
    /// #326 十轮 🔴1：本次是否复用了**既有**目录 clone（known 缺失但目录已有同源健康 clone）。
    ///
    /// `created == true` 且 `reused_existing == true` 表示本次新建 known 注册但**不拥有**该目录树；
    /// 任何补偿/清理调用方都不得 prune/删除复用目录及其用户文件（CLI trust 落盘已提前到提交前钩子）。
    pub reused_existing: bool,
    /// 幂等 add 是否顺带更新了账本旗标（如 `--auto-update`）/ whether flags were updated on an idempotent add。
    pub flags_updated: bool,
}

/// 单个 marketplace 的 refresh 结果分类 / per-marketplace refresh classification。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshStatus {
    /// commit 变化（拉到新内容）/ commit changed。
    Updated,
    /// commit 未变 / unchanged。
    Unchanged,
    /// 目标 marketplace 不在 `known_marketplaces`（视为失败）/ target not known (treated as failed)。
    Missing,
    /// 来料清单名与基线不一致 / 缺失 / 非法 → 拒绝，旧注册与内容保留（#272）。
    Rejected,
    /// stage/守卫/IO 失败（已回滚旧 clone/registry；不得静默按 Unchanged 汇报）。
    Failed,
}

impl RefreshStatus {
    /// 稳定串形（对齐既有 CLI/JSON 文案）/ stable string form。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RefreshStatus::Updated => "updated",
            RefreshStatus::Unchanged => "unchanged",
            RefreshStatus::Missing => "missing",
            RefreshStatus::Rejected => "rejected",
            RefreshStatus::Failed => "failed",
        }
    }
}

/// refresh 行的结构化诊断类别 / structured refresh diagnostic codes。
///
/// `#[non_exhaustive]`（#325 八次复审 🟡12）：后续可新增诊断码而不造成下游穷举 `match` 编译破坏；
/// 下游匹配 MUST 保留通配分支。v0.5.3 新增 [`RefreshDiagnosticCode::ManifestPathUnsafe`] 与
/// [`RefreshDiagnosticCode::ManifestStructureInvalid`]。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshDiagnosticCode {
    /// 来料清单名与基线不一致（拒绝）。
    ManifestNameChanged,
    /// 来料清单顶层 `name` 缺失（拒绝 / legacy 保留旧名）。
    ManifestNameMissing,
    /// 来料清单顶层 `name` 非法（拒绝 / legacy 保留旧名）。
    ManifestNameInvalid,
    /// 来料清单存在但不可读/损坏（保留旧内容；给行诊断，避免静默 unchanged）。
    ManifestUnreadable,
    /// 来料清单路径不安全（symlink/逃逸，路径守卫拒绝）/ manifest path unsafe。
    ManifestPathUnsafe,
    /// 来料清单结构非法（`plugins` 缺失/非数组）/ manifest structure invalid。
    ManifestStructureInvalid,
    /// legacy 注册首次 refresh 记录基线（清单名与注册名不同；advisory）。
    LegacyManifestNameMismatch,
    /// legacy 注册 refresh 遇清单缺失顶层 name（保留旧名；advisory）。
    LegacyManifestNameMissing,
    /// legacy 注册 refresh 遇清单顶层 name 非法（保留旧名；advisory）。
    LegacyManifestNameInvalid,
    /// 治理状态文件 strict 读失败（refresh fail-closed，不写任何文件）。
    GovernanceStateUnreadable,
    /// 既有 marketplace 工作目录不是匹配 source 的托管 git clone（拒绝替换保留用户内容）。
    WorkDirUnmanaged,
}

impl RefreshDiagnosticCode {
    /// 稳定串形 / stable string form。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            RefreshDiagnosticCode::ManifestNameChanged => "manifest_name_changed",
            RefreshDiagnosticCode::ManifestNameMissing => "manifest_name_missing",
            RefreshDiagnosticCode::ManifestNameInvalid => "manifest_name_invalid",
            RefreshDiagnosticCode::ManifestUnreadable => "manifest_unreadable",
            RefreshDiagnosticCode::ManifestPathUnsafe => "manifest_path_unsafe",
            RefreshDiagnosticCode::ManifestStructureInvalid => "manifest_structure_invalid",
            RefreshDiagnosticCode::LegacyManifestNameMismatch => "legacy_manifest_name_mismatch",
            RefreshDiagnosticCode::LegacyManifestNameMissing => "legacy_manifest_name_missing",
            RefreshDiagnosticCode::LegacyManifestNameInvalid => "legacy_manifest_name_invalid",
            RefreshDiagnosticCode::GovernanceStateUnreadable => "governance_state_unreadable",
            RefreshDiagnosticCode::WorkDirUnmanaged => "workdir_unmanaged",
        }
    }
}

/// 逐 marketplace refresh 诊断（已脱敏、可展示）/ per-row refresh diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceRefreshDiagnostic {
    /// 结构化类别 / structured code。
    pub code: RefreshDiagnosticCode,
    /// 可展示文案 / display message。
    pub message: String,
}

/// `refresh_marketplaces` 的逐 marketplace 行 / one row per marketplace refreshed。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceRefreshRow {
    /// marketplace 名 / marketplace name。
    pub name: String,
    /// 刷新分类 / refresh classification。
    pub status: RefreshStatus,
    /// 注册的 SKILL 数 / number of SKILLs registered。
    pub skills: usize,
    /// 拒绝 / legacy advisory 的结构化诊断 / structured diagnostic.
    pub diagnostic: Option<MarketplaceRefreshDiagnostic>,
}

/// `remove_marketplace` 成功结果 / successful remove outcome。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceRemoveOutcome {
    /// 被移除的 marketplace 名 / removed marketplace name。
    pub name: String,
    /// 实际 prune 的 marketplace 名 / actually-pruned marketplace names。
    ///
    /// #325：合法名但磁盘树删除失败（越界/符号链接逃逸/IO）时为空——账本条目保留；预检拒绝时 SKILL
    /// 也保留，clone 已删+外部树失败的部分态则 SKILL 已注销（registry 与磁盘一致）。调用方（CLI/GUI）
    /// 据此视为失败（CLI 返回用户错且不撤销 trust），重试 remove 可收敛。
    pub pruned: Vec<String>,
    /// 级联卸载的 plugin id / cascaded-uninstalled plugin ids。
    pub uninstalled_plugins: Vec<String>,
    /// 是否保留 installed plugin 记录为孤儿 / kept installed plugin records as orphans。
    pub kept_plugins: bool,
}

// ---------------------------------------------------------------------------
// 选项 / Params
// ---------------------------------------------------------------------------
/// `add_marketplace` 编排参数（**不含** trust / confirm / json——那些是 CLI 表现层）/ add params。
#[derive(Default)]
pub struct AddMarketplaceParams<'a> {
    /// **期望清单名**（D6 B：仅作校验，不覆盖清单 `name`）/ expected manifest name (validation only)。
    ///
    /// #272 起注册名恒为 marketplace.json 顶层 `name`；本字段不匹配时返回 `Validation` 错误。
    pub name: Option<&'a str>,
    /// 物化记录的 autoUpdate / autoUpdate flag。
    pub auto_update: bool,
    /// 仅注册意图、不 clone（#272 起要求已有 catalog + 显式期望名）/ register intent only。
    pub no_clone: bool,
    /// 引用守卫的 cwd 锚（project/local `enabledPlugins`；`None` → 进程 cwd）。
    pub config_cwd: Option<&'a Path>,
    /// 引用守卫的 flag 层 settings 文件（`--settings`；`None` = 无 flag 层，#267）。
    ///
    /// `Computer::add_marketplace` 包装时由实例的 `normalized_flag_settings_path()` **覆盖**；本字段
    /// 供自由函数调用方 / CLI / 测试注入。
    pub flag_settings_path: Option<&'a Path>,
    /// 引用守卫的 policy 层视图（`None` → 由 `env` 经 `resolve_policy_settings` 现解析，#267）。
    ///
    /// `Computer::add_marketplace` 包装时由实例 policy 视图**覆盖**（宿主不得注入空/过期视图绕过守卫）；
    /// 本字段供自由函数调用方 / 测试注入（注入即视为 hermetic 测试来源）。
    pub policy_settings: Option<&'a Map<String, Value>>,
}

/// `remove_marketplace` 编排参数 / remove params。
#[derive(Default)]
pub struct RemoveMarketplaceParams<'a> {
    /// 仅 prune clone、保留 installed plugin 记录（=孤儿）/ keep installed plugin records as orphans。
    pub keep_plugins: bool,
    /// 级联卸载所需 MCP 注入回调（提供 `remove_server`）/ MCP hooks for cascade uninstall。
    pub hooks: Option<&'a dyn McpInstallHooks>,
}

// ---------------------------------------------------------------------------
// 身份解析（纯函数）/ Identity resolution (pure)
// ---------------------------------------------------------------------------
/// 归一 marketplace git URL：完整 URL 原样；裸 `owner/repo` 简写按 GitHub 糖展开 / normalize a git URL。
#[must_use]
pub fn normalize_marketplace_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if is_valid_git_url(raw) {
        return Some(raw.to_string());
    }
    normalize_repo_shorthand(raw, GITHUB_HOST).ok()
}

/// 从 git URL 末段派生严格-kebab marketplace 名（去 `.git`、非字母数字折叠为 `-`）/ derive a kebab name。
///
/// **#272 legacy 工具**：`add_marketplace` 不再使用 URL 派生名（注册名取清单顶层 `name`）；本函数
/// 保留供存量诊断 / 迁移工具使用（release notes 标注行为未变、用途收窄）。
///
/// #285：仅对 [`is_valid_git_url`] 认可且 known display 非占位符的源派生；派生段含 `:`/`@`/`%`
/// （userinfo 形态与 percent-encoded 残形）时返回 `None`。因此 hostless scheme、`host:repo`、
/// `SSH://host/repo`、`file:/abs/repo` 等旧可派生形态不再产出名称（公开 API 行为收窄，见 PR /
/// release notes）。
#[must_use]
pub fn default_marketplace_name(url: &str) -> Option<String> {
    let raw = url.trim();
    // #285：仅对合法 Git URL 派生；hostless/畸形（含公开函数直调）不得从 path slug 凭据。
    if !is_valid_git_url(raw) {
        return None;
    }
    // #285：与展示面同口径——known display 为占位符的源不得派生名称（scp/file 的 userinfo
    // 形态；`file:///tmp/user@host/repo` 会保守拒绝，与 #279 一致）。
    if known_git_source_for_display(raw) == REDACTED_GIT_SOURCE {
        return None;
    }
    let segment = if raw.contains("://") {
        // #327：URL 词法与 scheme 白名单走单一权威（`smcp::utils::git_url`）。
        smcp::utils::git_url::git_url_last_path_segment(raw)?
    } else {
        // #327：scp-like 词法走单一权威 parser（校验 / 命名派生 / SSH→HTTPS 重写共用同一正则；
        // 展示另走严格白名单 `scp_like_source_for_display`）。
        let scp = smcp::utils::git_url::parse_scp_like(raw)?;
        scp.path
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/')
            .rsplit('/')
            .find(|part| !part.is_empty())?
            .to_string()
    };
    let seg = segment.strip_suffix(".git").unwrap_or(&segment);
    // #285：派生段含 userinfo 形态（`:`/`@`）或 percent-encoded 残形（`%`）时 fail-closed。
    if seg.contains([':', '@', '%']) {
        return None;
    }

    // `re.sub(r"[^a-z0-9]+", "-", seg.lower()).strip("-")`：小写后非 [a-z0-9] 连续段折叠为单 `-`。
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in seg.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    (!slug.is_empty() && is_valid_marketplace_name(&slug)).then_some(slug)
}

/// add 请求（归一 URL + 期望清单名）/ Add request: normalized URL + expected manifest name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceAddRequest {
    /// 归一后的 git URL / normalized git URL。
    pub url: String,
    /// 期望清单名（D6 B：仅校验，不派生、不覆盖）/ expected manifest name。
    pub expected_name: Option<String>,
}

/// 归一 URL 并校验期望名单（**纯函数、不触盘、不派生名**）/ Normalize URL + validate expected name。
///
/// #272：注册名必须来自清单顶层 `name`，本函数只做 URL 归一与期望名语法校验。
///
/// # Errors
/// URL 非法 → [`GovernanceError::InvalidUrl`]；期望名非法 → [`GovernanceError::InvalidName`]。
pub fn resolve_marketplace_add_request(
    git_url: &str,
    expected_name: Option<&str>,
) -> Result<MarketplaceAddRequest, GovernanceError> {
    let url = normalize_marketplace_url(git_url)
        .ok_or_else(|| GovernanceError::InvalidUrl(git_source_for_error(git_url)))?;
    let expected_name = match expected_name {
        Some(name) if is_valid_marketplace_name(name) => Some(name.to_string()),
        Some(name) => return Err(GovernanceError::InvalidName(redact_git_urls_in_text(name))),
        None => None,
    };
    Ok(MarketplaceAddRequest { url, expected_name })
}

// ---------------------------------------------------------------------------
// 内部辅助 / Internal helpers
// ---------------------------------------------------------------------------
/// 由 `home` / `env` 装配文件式治理存储（prune/recorder 共用）/ assemble the file governance store。
fn make_store(home: &Path, env: Option<&EnvMap>) -> FileSkillGovernanceStore {
    match env {
        Some(e) => FileSkillGovernanceStore::with_env(home, e.clone()),
        None => FileSkillGovernanceStore::new(home),
    }
}

/// `known_marketplaces.json` 是否已含该名 / whether the ledger already knows this marketplace name。
/// strict 版本的存在性查询：损坏 known 直接返回 Err（CLI 据此传播结构化错误，不误报 unknown）。
pub(crate) fn marketplace_name_taken_strict(
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
) -> Result<bool, SettingsStoreError> {
    Ok(load_known_marketplaces_strict(Some(home), env)?
        .account
        .marketplaces
        .contains_key(name))
}

#[must_use]
pub fn marketplace_name_taken(home: &Path, env: Option<&EnvMap>, name: &str) -> bool {
    match marketplace_name_taken_strict(home, env, name) {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "marketplace_name_taken: known_marketplaces.json strict read failed; treating as not registered"
            );
            false
        }
    }
}

// ---------------------------------------------------------------------------
// 编排：add / refresh / remove
// ---------------------------------------------------------------------------
/// 注册认领结果 / registration claim result。
#[derive(Debug, Clone, PartialEq, Eq)]
enum RegistrationClaim {
    /// 同名同源已注册（幂等；`flags_updated` = 本次顺带更新了 autoUpdate 等旗标）。
    Idempotent {
        /// 本次是否更新了账本旗标（决定事件/回显）。
        flags_updated: bool,
        /// claim 前 autoUpdate 原值（自愈失败时精确回滚旗标用）。
        prior_auto_update: Option<Value>,
    },
    /// 本次插入账本 / inserted by this call。
    Inserted,
}

/// 引用守卫：列出指向 `name` 的 `<plugin>@<name>` 意图引用（install intent ∪ 五层 settings）/ intent refs。
///
/// 不论 `enabledPlugins` 值为 true / false 都算意图引用（fail-closed，协议 §5.14 remove/re-add 守卫）。
///
/// # 层覆盖（#267）
/// `enabledPlugins` 走**五层**合并视图（user < project < local < flag < policy）：
/// - `flag_settings_path`（`--settings`，次高）由调用方注入；`None` = 无 flag 层；
/// - `policy_settings` 由调用方注入（已按 policy scope 校验的 first-source-wins 视图）；`None` 时本函数
///   经 [`resolve_policy_settings`] 按 `env` 现解析（与 `Computer::resolved_runtime_settings` 同源）。
///
/// # 锁纪律（#267）
/// 本函数会读 settings 文件 / policy plist——**必须在 `known_marketplaces` 账本锁之外调用**；锁内只允许
/// 对结果 `refs.is_empty()` 做判定（见 [`claim_marketplace_registration`]）。
fn marketplace_intent_references(
    home: &Path,
    env: Option<&EnvMap>,
    config_cwd: Option<&Path>,
    name: &str,
    flag_settings_path: Option<&Path>,
    policy_settings: Option<&Map<String, Value>>,
) -> Result<Vec<String>, GovernanceError> {
    let intent = load_installed_plugins_intent_strict(Some(home), env)?.account;
    let cwd = config_cwd
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    // policy 视图：调用方注入优先（测试 hermetic）；否则按 env 现解析（与 Computer 同源）。
    let resolved_policy;
    let policy = match policy_settings {
        Some(p) => p,
        None => {
            resolved_policy = resolve_policy_settings(env, None, None);
            &resolved_policy
        }
    };
    let settings = resolve_settings(ResolveSettingsArgs {
        cwd: cwd.as_deref(),
        env,
        flag_settings_path,
        policy_settings: Some(policy),
    });
    let refs = intent_reference_ids(name, &intent, settings.settings.get("enabledPlugins"));
    Ok(refs
        .into_iter()
        .map(|id| untrusted_name_for_display(&id))
        .collect())
}

/// 在账本文件锁内认领注册名（#272「注册提交点」）/ Claim the registration name under the ledger lock。
///
/// 锁内完成：同名同源 → 幂等；同名不可判定同源 → fail-closed；同源旧名 → 拒绝；残留引用 → 拒绝；
/// 否则插入账本（`manifestNameBaseline = name`）。clone 在锁外，锁内不信任任何预检。
///
/// # 锁纪律（#267）
/// `references` 由调用方在**账本锁之外**解析（五层 settings 读取昂贵且可能嵌套文件锁）；锁内只做
/// `is_empty()` 判定，不在此重新解析 settings。
#[allow(clippy::too_many_arguments)]
fn claim_marketplace_registration(
    home: &Path,
    env: Option<&EnvMap>,
    final_dir: &Path,
    name: &str,
    source: &Value,
    auto_update: bool,
    references: &[String],
    skip_reference_guard: bool,
) -> Result<RegistrationClaim, GovernanceError> {
    let target = resolve_install_location(final_dir);
    let decision = update_known_marketplaces_checked_strict(Some(home), env, |file| {
        let mut persist = false;
        let decision: Result<RegistrationClaim, GovernanceError> = (|| {
            if let Some(existing) = file.account.marketplaces.get(name) {
                // 同名：只有可证明同源才幂等；不同 / 无法判定一律 fail-closed 拒绝（§5.14）。
                if compare_marketplace_sources(&existing.source, source)
                    != MarketplaceSourceRelation::Same
                {
                    return Err(GovernanceError::DuplicateMarketplace(name.to_string()));
                }
                // 幂等 add 也应用本次 `--auto-update`（不静默丢弃用户意图）；记录 claim 前原值供
                // 自愈失败时回滚（#325 七次复审 🟡5）。
                let prior_auto_update = existing.extra.get("autoUpdate").cloned();
                let needs_auto = auto_update
                    && existing.extra.get("autoUpdate").and_then(Value::as_bool) != Some(true);
                if needs_auto {
                    if let Some(entry) = file.account.marketplaces.get_mut(name) {
                        entry
                            .extra
                            .insert("autoUpdate".to_string(), Value::Bool(true));
                    }
                    persist = true;
                }
                return Ok(RegistrationClaim::Idempotent {
                    flags_updated: needs_auto,
                    prior_auto_update,
                });
            }
            if let Some(existing) = file
                .account
                .marketplaces
                .iter()
                .find(|(n, e)| {
                    n.as_str() != name
                        && compare_marketplace_sources(&e.source, source)
                            == MarketplaceSourceRelation::Same
                })
                .map(|(n, _)| n.clone())
            {
                return Err(GovernanceError::SourceAlreadyRegistered {
                    existing: untrusted_name_for_display(&existing),
                });
            }
            // no_clone 已用 catalog origin 证明同源：重注册是恢复既有绑定，不是换源，豁免引用守卫
            // （§5.14 只要求「同名不同源」拒绝）。
            if !skip_reference_guard && !references.is_empty() {
                return Err(GovernanceError::MarketplaceNameReferenced {
                    name: name.to_string(),
                    plugin_ids: references.to_vec(),
                });
            }
            let mut extra = Map::new();
            extra.insert("installLocation".to_string(), Value::String(target.clone()));
            if auto_update {
                extra.insert("autoUpdate".to_string(), Value::Bool(true));
            }
            file.account.marketplaces.insert(
                name.to_string(),
                KnownMarketplaceEntry {
                    source: source.clone(),
                    manifest_name_baseline: Some(name.to_string()),
                    extra,
                },
            );
            Ok(RegistrationClaim::Inserted)
        })();
        if matches!(decision, Ok(RegistrationClaim::Inserted)) {
            persist = true;
        }
        (decision, persist)
    })?;
    decision
}

/// swap 失败补偿：删除本次刚插入的账本项（仅当 source 仍相同）/ Compensate a failed registration swap。
fn rollback_marketplace_registration(
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
    source: &Value,
) {
    let _ = update_known_marketplaces_checked_strict(Some(home), env, |file| {
        if let Some(existing) = file.account.marketplaces.get(name) {
            if compare_marketplace_sources(&existing.source, source)
                == MarketplaceSourceRelation::Same
            {
                file.account.marketplaces.shift_remove(name);
                return ((), true);
            }
        }
        ((), false)
    });
}

/// 幂等 add 自愈失败时恢复 `autoUpdate` 旗标为 claim 前原值（#325 七次复审 🟡5）：仅当账本条目仍同源。
fn rollback_marketplace_auto_update(
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
    source: &Value,
    prior_auto_update: Option<&Value>,
) {
    let _ = update_known_marketplaces_checked_strict(Some(home), env, |file| {
        let Some(existing) = file.account.marketplaces.get_mut(name) else {
            return ((), false);
        };
        if compare_marketplace_sources(&existing.source, source) != MarketplaceSourceRelation::Same
        {
            return ((), false);
        }
        match prior_auto_update {
            Some(previous) => {
                existing
                    .extra
                    .insert("autoUpdate".to_string(), previous.clone());
            }
            None => {
                existing.extra.remove("autoUpdate");
            }
        }
        ((), true)
    });
}

/// clone 失败保留网络错分类（CLI → 退出码 2）；其余 staging 错误归 validation。
fn map_add_clone_error(error: MarketplaceStageError) -> GovernanceError {
    match error {
        // 注册名尚未知，载荷为空串。
        MarketplaceStageError::CloneFailed { marketplace } => {
            GovernanceError::CloneFailed(marketplace)
        }
        other => GovernanceError::Validation(other),
    }
}

async fn prepare_add_clone(
    source: &Value,
    expected_name: Option<&str>,
    home: &Path,
    env: Option<&EnvMap>,
) -> Result<PreparedMarketplaceAdd, GovernanceError> {
    prepare_marketplace_add(source, expected_name, home, None, env)
        .await
        .map_err(map_add_clone_error)
}

/// 查找 `known_marketplaces` 中与请求 source 同源的全部已注册名（按名字典序；#326 十二轮 🟡12）。
///
/// 返回 `(注册名, manifest_name_baseline)`；add 按序探测所有同源注册目录（首个缺失/不可复用继续下一个）。
fn known_marketplaces_for_source(
    home: &Path,
    env: Option<&EnvMap>,
    source: &Value,
) -> Result<Vec<(String, Option<String>)>, GovernanceError> {
    let known = load_known_marketplaces_strict(Some(home), env)?;
    let mut matches: Vec<(String, Option<String>)> = known
        .account
        .marketplaces
        .iter()
        .filter(|(name, entry)| {
            is_valid_marketplace_name(name)
                && compare_marketplace_sources(&entry.source, source)
                    == MarketplaceSourceRelation::Same
        })
        .map(|(name, entry)| (name.clone(), entry.manifest_name_baseline.clone()))
        .collect();
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(matches)
}

/// 扫描 `<home>/marketplace/*` 查找可非破坏性复用的本地同源健康 clone（#326 十轮 🟡4/🟡5/十一轮 🟡6/🟡9）。
///
/// 仅在无显式 `--name` 且 known 无同源注册名时调用（避免大 home 幂等 add 逐目录 git 探测）；
/// 候选按名字典序确定性选取首个可复用者；不相关/不可复用目录的探测错误跳过，不阻断新 source 添加。
/// 清单名与目录名必须一致（baseline=目录名）。
async fn find_reusable_local_marketplace_clone(
    source: &Value,
    home: &Path,
    env: Option<&EnvMap>,
) -> Option<(String, std::path::PathBuf)> {
    let root = home.join(crate::skills::SOURCE_MARKETPLACE);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return None;
    };
    let mut candidates: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            is_valid_marketplace_name(&name).then_some(name)
        })
        .collect();
    candidates.sort();
    for name in candidates {
        let dir = marketplace_skill_dir(home, &name, &[]);
        if !dir.is_dir() {
            continue;
        }
        if matches!(
            probe_existing_clone_for_offline_reuse(
                &name,
                Some(&name),
                source,
                &dir,
                home,
                DEFAULT_GIT_TIMEOUT,
                env,
            )
            .await,
            Ok(Some(_))
        ) {
            return Some((name, dir));
        }
    }
    None
}

/// 读取既有 clone 清单的顶层注册名（结构非法/缺失按具体错误区分，供复用分支 fail-closed）。
fn read_existing_clone_manifest_name(clone_dir: &Path) -> Result<String, MarketplaceStageError> {
    let manifest = read_marketplace_manifest(clone_dir)
        .map_err(|_| MarketplaceStageError::ManifestUnreadable)?;
    crate::skills::manifest::marketplace_manifest_name(&manifest).map_err(|e| match e {
        crate::skills::manifest::ManifestNameError::Missing => {
            MarketplaceStageError::ManifestNameMissing
        }
        crate::skills::manifest::ManifestNameError::Invalid => {
            MarketplaceStageError::ManifestNameInvalid
        }
    })
}

/// 添加 marketplace（clone/读清单定名 + 锁内认领 + swap + 注册）——非 CLI 高层入口 / add a marketplace。
///
/// 信任门由 CLI/产品 client 在调用前自理（user-scope 决策，不属 `skill_home` 治理边界）。
///
/// # Errors
/// 见 [`GovernanceError`]（非法 URL/名、清单名校验失败、同名冲突、clone/账本失败）。
pub async fn add_marketplace(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    git_url: &str,
    params: AddMarketplaceParams<'_>,
) -> Result<MarketplaceAddOutcome, GovernanceError> {
    add_marketplace_with_guard(registry, home, env, git_url, params, |_| Ok(())).await
}

/// #326 十一/十二轮 🔴1：带提交前钩子的 add 实现（CLI 用它在任何 known/registry/.plugins 写入前先落 trust；
/// 钩子失败则中止 add，保证 trust 写失败时 known/registry/.plugins 三个治理面与外部树零净变更；此前
/// prepare 阶段可能已做临时 staging clone，由 Drop 清理并移除空 `.staging` 父目录）。
pub(crate) async fn add_marketplace_with_guard<F>(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    git_url: &str,
    params: AddMarketplaceParams<'_>,
    before_commit: F,
) -> Result<MarketplaceAddOutcome, GovernanceError>
where
    F: FnOnce(&str) -> Result<(), GovernanceError>,
{
    // #326 八轮 🔴1：公开 add 入口 strict preflight（known/intent/ledger）——损坏 fail-closed、不改名不空写，
    // 且先于 clone/staging/任何盘写入。
    preflight_governance_stores_strict(Some(home), env)?;
    let request = resolve_marketplace_add_request(git_url, params.name)?;
    let source = json!({ "type": "git", "url": request.url.clone() });
    if params.no_clone {
        let Some(expected) = request.expected_name.clone() else {
            return Err(MarketplaceStageError::ManifestNameMissing.into());
        };
        let final_dir = marketplace_skill_dir(home, &expected, &[]);
        // #325 六次复审 🟡11：no_clone 读取清单/读 origin 前先守卫 final_dir（不再先读后守卫；
        // symlink/普通文件/逃逸 → fail-closed，不读盘外）。
        if !dir_resolves_within(&final_dir, home) {
            tracing::error!(
                marketplace = %untrusted_name_for_display(&expected),
                "no_clone: catalog path escapes SKILL Home or is symlink; refusing"
            );
            return Err(GovernanceError::SourceEquivalenceUnknown(expected));
        }
        let manifest = read_marketplace_manifest(&final_dir)
            .map_err(|_| GovernanceError::Validation(MarketplaceStageError::ManifestUnreadable))?;
        require_manifest_plugins_array(&manifest).map_err(GovernanceError::Validation)?;
        let name = crate::skills::manifest::marketplace_manifest_name(&manifest).map_err(|e| {
            GovernanceError::Validation(match e {
                crate::skills::manifest::ManifestNameError::Missing => {
                    MarketplaceStageError::ManifestNameMissing
                }
                crate::skills::manifest::ManifestNameError::Invalid => {
                    MarketplaceStageError::ManifestNameInvalid
                }
            })
        })?;
        if name != expected {
            return Err(MarketplaceStageError::ExpectedNameMismatch {
                expected,
                actual: name,
            }
            .into());
        }
        let Some(origin) = git_remote_origin(&final_dir, DEFAULT_GIT_TIMEOUT, env).await else {
            return Err(GovernanceError::SourceEquivalenceUnknown(name));
        };
        let origin_source = json!({ "type": "git", "url": origin.clone() });
        if !same_source_url(&request.url, &origin)
            && compare_marketplace_sources(&origin_source, &source)
                != MarketplaceSourceRelation::Same
        {
            return Err(GovernanceError::SourceEquivalenceUnknown(name));
        }
        // #326 十一轮 🔴1：提交前钩子（trust 持久化）先于账本认领。
        before_commit(&name)?;
        let claim = claim_marketplace_registration(
            home,
            env,
            &final_dir,
            &name,
            &source,
            params.auto_update,
            // 同源已证（catalog origin）：恢复既有绑定，豁免引用守卫（无需解析五层引用）。
            &[],
            true,
        )?;
        let (flags_updated, inserted) = match claim {
            RegistrationClaim::Idempotent { flags_updated, .. } => (flags_updated, false),
            RegistrationClaim::Inserted => (false, true),
        };
        return Ok(MarketplaceAddOutcome {
            name,
            url: request.url,
            skills: Vec::new(),
            no_clone: true,
            changed: inserted,
            created: inserted,
            reused_existing: false,
            flags_updated,
        });
    }

    // #326 十轮 🟡4/🟡5/十一轮 🟡5/🟡6/🟡9/十二轮 🟡1/🟡12：先解析 known 同源注册名 / 显式 --name 作为探测目标；
    // 按序探测所有同源注册目录（缺失/空目录继续下一个），命中健康 clone 即零 clone 复用；
    // 探测终态本地错误（清单改名/缺失/不可读/git 身份）直接上抛，绝不回退 clone 或 git-only 幂等成功。
    let expected_name = request.expected_name.as_deref();
    let candidate: Option<(String, std::path::PathBuf)> = if let Some(name) = expected_name {
        let dir = marketplace_skill_dir(home, name, &[]);
        match probe_existing_clone_for_offline_reuse(
            name,
            Some(name),
            &source,
            &dir,
            home,
            DEFAULT_GIT_TIMEOUT,
            env,
        )
        .await
        {
            Ok(Some(_)) => Some((name.to_string(), dir)),
            Ok(None) => None,
            Err(e) => return Err(e.into()),
        }
    } else {
        let known_targets = known_marketplaces_for_source(home, env, &source)?;
        if known_targets.is_empty() {
            find_reusable_local_marketplace_clone(&source, home, env).await
        } else {
            let mut found = None;
            for (target_name, baseline) in known_targets {
                let dir = marketplace_skill_dir(home, &target_name, &[]);
                match probe_existing_clone_for_offline_reuse(
                    &target_name,
                    Some(&target_name),
                    &source,
                    &dir,
                    home,
                    DEFAULT_GIT_TIMEOUT,
                    env,
                )
                .await
                {
                    Ok(Some(_)) => {
                        found = Some((target_name, dir));
                        break;
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        // legacy 旧名注册（无 baseline）且清单顶层名已迁移：保持一源一名语义，
                        // 直接拒绝（不触网 clone、不误报幂等成功）；其余终态本地错误原样上抛。
                        if baseline.is_none()
                            && matches!(e, MarketplaceStageError::ManifestNameChanged { .. })
                        {
                            return Err(GovernanceError::SourceAlreadyRegistered {
                                existing: untrusted_name_for_display(&target_name),
                            });
                        }
                        return Err(e.into());
                    }
                }
            }
            found
        }
    };
    let replay_existing = candidate.is_some();
    let mut prepared: Option<PreparedMarketplaceAdd> = if candidate.is_some() {
        None
    } else {
        Some(prepare_add_clone(&source, request.expected_name.as_deref(), home, env).await?)
    };
    let name = if let Some((candidate_name, _)) = &candidate {
        candidate_name.clone()
    } else {
        prepared
            .as_ref()
            .expect("prepared clone present when no reusable candidate")
            .manifest_name
            .clone()
    };
    let final_dir = marketplace_skill_dir(home, &name, &[]);
    // #325 六次复审 🟡11：入口先守卫 final_dir（在 claim / exists() 幂等早返回之前）——
    // symlink/普通文件/逃逸 fail-closed，不把 symlink 当既有 clone 幂等成功。
    if !dir_resolves_within(&final_dir, home) {
        tracing::error!(
            marketplace = %name,
            "add: final marketplace path escapes SKILL Home or is symlink; refusing"
        );
        return Err(GovernanceError::Validation(
            MarketplaceStageError::WorkDirIo { marketplace: name },
        ));
    }
    // #267 锁纪律：五层 settings 引用在账本锁**之外**解析；锁内只判空。
    let references = marketplace_intent_references(
        home,
        env,
        params.config_cwd,
        &name,
        params.flag_settings_path,
        params.policy_settings,
    )?;
    // #326 十一轮 🔴1：提交前钩子（trust 持久化）先于账本认领 / swap / 外部 plugin 树物化。
    before_commit(&name)?;
    let claim = claim_marketplace_registration(
        home,
        env,
        &final_dir,
        &name,
        &source,
        params.auto_update,
        &references,
        // #326 十轮 🟡4：复用既有同源健康 clone（清单名+origin 已证）是恢复既有绑定，豁免引用守卫；
        // 普通新注册仍强制引用守卫（remove/re-add 不得静默重绑）。
        replay_existing,
    )?;
    let store = make_store(home, env);
    match claim {
        RegistrationClaim::Idempotent {
            flags_updated,
            prior_auto_update,
        } => {
            // #326 十一轮 🟡9：本地候选探测已证明目录为匹配 source 的健康 clone（含 worktree），
            // 幂等早返回无需重复 git 根+origin 探测。
            if replay_existing {
                return Ok(MarketplaceAddOutcome {
                    name,
                    url: request.url,
                    skills: Vec::new(),
                    no_clone: false,
                    changed: false,
                    created: false,
                    reused_existing: false,
                    flags_updated,
                });
            }
            // #326 八轮 🟡7/十轮 🟡8/十二轮 🟡1：幂等 add 早返回前做清单/baseline-aware 健康探测
            // （与复用路径同口径：清单身份 + git 根/origin；接受合法 worktree）；空目录/缺失走 staged
            // swap 自愈，损坏/改名/非 git 非空/异源 fail-closed 保留用户内容，不再仅凭 git 身份误报成功。
            match probe_existing_clone_for_offline_reuse(
                &name,
                Some(&name),
                &source,
                &final_dir,
                home,
                DEFAULT_GIT_TIMEOUT,
                env,
            )
            .await
            {
                Ok(Some(_)) => {
                    return Ok(MarketplaceAddOutcome {
                        name,
                        url: request.url,
                        skills: Vec::new(),
                        no_clone: false,
                        changed: false,
                        created: false,
                        reused_existing: false,
                        flags_updated,
                    });
                }
                Ok(None) => {}
                Err(e) => {
                    if flags_updated {
                        rollback_marketplace_auto_update(
                            home,
                            env,
                            &name,
                            &source,
                            prior_auto_update.as_ref(),
                        );
                    }
                    return Err(e.into());
                }
            }
            let prepared = match prepared.take() {
                Some(p) => p,
                None => {
                    match prepare_add_clone(&source, request.expected_name.as_deref(), home, env)
                        .await
                    {
                        Ok(p) => p,
                        Err(e) => {
                            if flags_updated {
                                rollback_marketplace_auto_update(
                                    home,
                                    env,
                                    &name,
                                    &source,
                                    prior_auto_update.as_ref(),
                                );
                            }
                            return Err(e);
                        }
                    }
                }
            };
            if prepared.manifest_name != name {
                if flags_updated {
                    rollback_marketplace_auto_update(
                        home,
                        env,
                        &name,
                        &source,
                        prior_auto_update.as_ref(),
                    );
                }
                return Err(GovernanceError::Validation(
                    MarketplaceStageError::ExpectedNameMismatch {
                        expected: name,
                        actual: prepared.manifest_name,
                    },
                ));
            }
            let snapshot = registry.clone();
            let committed = match commit_prepared_marketplace(
                prepared,
                home,
                &source,
                DEFAULT_GIT_TIMEOUT,
                env,
            )
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    if flags_updated {
                        rollback_marketplace_auto_update(
                            home,
                            env,
                            &name,
                            &source,
                            prior_auto_update.as_ref(),
                        );
                    }
                    return Err(e.into());
                }
            };
            let staged = materialize_marketplace_clone(
                &name,
                &source,
                &committed.dir,
                registry,
                home,
                MarketplaceMaterializeOptions {
                    auto_update: params.auto_update,
                    changed: true,
                    refresh: false,
                    env,
                    recorder: Some(store.as_recorder()),
                    manifest_name_baseline: None,
                    plugin_filter: None,
                },
            )
            .await;
            if let Some(failure) = staged.failure {
                *registry = snapshot;
                if let Err(rb) = committed.rollback() {
                    tracing::error!(
                        marketplace = %name,
                        error = %rb,
                        "add self-heal rollback failed after materialize failure"
                    );
                }
                if flags_updated {
                    rollback_marketplace_auto_update(
                        home,
                        env,
                        &name,
                        &source,
                        prior_auto_update.as_ref(),
                    );
                }
                return Err(GovernanceError::Validation(failure));
            }
            let skills = staged.registered;
            committed.discard_trash();
            Ok(MarketplaceAddOutcome {
                name,
                url: request.url,
                skills,
                no_clone: false,
                changed: true,
                created: false,
                reused_existing: false,
                flags_updated,
            })
        }
        RegistrationClaim::Inserted => {
            let snapshot = registry.clone();
            // #326 九/十轮 🟡8/十二轮 🟡8：known 缺失但目录已有匹配 source 的健康 clone（含用户文件/本地提交）时优先
            // 复用并登记，不 swap 覆盖；无法证明托管/异源则 fail-closed 保留旧目录。候选探测已证明托管同源
            // 且清单名匹配时直接复用（单次 root+origin 探测），不重复校验/manifest 读取。
            let existing_managed = if replay_existing {
                true
            } else {
                match validate_existing_clone_reuse_target(
                    &final_dir,
                    &name,
                    &source,
                    DEFAULT_GIT_TIMEOUT,
                    env,
                )
                .await
                {
                    Ok(managed) => managed,
                    Err(e) => {
                        rollback_marketplace_registration(home, env, &name, &source);
                        return Err(e.into());
                    }
                }
            };
            if existing_managed {
                if !replay_existing {
                    // 现有 clone 的清单身份也须与本次注册名一致；可读但改名 → ManifestNameChanged（非 Unreadable），
                    // 缺失/非法/不可读按具体错误 fail-closed 保留旧树。
                    let existing_manifest_name = match read_existing_clone_manifest_name(&final_dir)
                    {
                        Ok(n) => n,
                        Err(e) => {
                            rollback_marketplace_registration(home, env, &name, &source);
                            return Err(GovernanceError::Validation(e));
                        }
                    };
                    if existing_manifest_name != name {
                        rollback_marketplace_registration(home, env, &name, &source);
                        return Err(GovernanceError::Validation(
                            MarketplaceStageError::ManifestNameChanged {
                                marketplace: name.clone(),
                                baseline: name.clone(),
                                incoming: existing_manifest_name,
                            },
                        ));
                    }
                }
                // 复用既有 clone（不 swap/不删用户文件或本地提交）；丢弃仅用于 name 解析的 staging clone。
                drop(prepared.take());
                let staged = materialize_marketplace_clone(
                    &name,
                    &source,
                    &final_dir,
                    registry,
                    home,
                    MarketplaceMaterializeOptions {
                        auto_update: params.auto_update,
                        changed: true,
                        refresh: false,
                        env,
                        recorder: Some(store.as_recorder()),
                        manifest_name_baseline: Some(&name),
                        plugin_filter: None,
                    },
                )
                .await;
                if let Some(failure) = staged.failure {
                    *registry = snapshot;
                    rollback_marketplace_registration(home, env, &name, &source);
                    return Err(GovernanceError::Validation(failure));
                }
                let skills = staged.registered;
                return Ok(MarketplaceAddOutcome {
                    name,
                    url: request.url,
                    skills,
                    no_clone: false,
                    changed: true,
                    created: true,
                    reused_existing: true,
                    flags_updated: false,
                });
            }
            let prepared = match prepared.take() {
                Some(p) => p,
                None => {
                    match prepare_add_clone(&source, request.expected_name.as_deref(), home, env)
                        .await
                    {
                        Ok(p) => p,
                        Err(e) => {
                            rollback_marketplace_registration(home, env, &name, &source);
                            return Err(e);
                        }
                    }
                }
            };
            if prepared.manifest_name != name {
                rollback_marketplace_registration(home, env, &name, &source);
                return Err(GovernanceError::Validation(
                    MarketplaceStageError::ExpectedNameMismatch {
                        expected: name,
                        actual: prepared.manifest_name,
                    },
                ));
            }
            let committed = match commit_prepared_marketplace(
                prepared,
                home,
                &source,
                DEFAULT_GIT_TIMEOUT,
                env,
            )
            .await
            {
                Ok(c) => c,
                Err(e) => {
                    rollback_marketplace_registration(home, env, &name, &source);
                    return Err(e.into());
                }
            };
            let staged = materialize_marketplace_clone(
                &name,
                &source,
                &committed.dir,
                registry,
                home,
                MarketplaceMaterializeOptions {
                    auto_update: params.auto_update,
                    changed: true,
                    refresh: false,
                    env,
                    recorder: Some(store.as_recorder()),
                    manifest_name_baseline: Some(&name),
                    plugin_filter: None,
                },
            )
            .await;
            if let Some(failure) = staged.failure {
                *registry = snapshot;
                let rb = committed.rollback();
                rollback_marketplace_registration(home, env, &name, &source);
                if let Err(rb) = rb {
                    tracing::error!(
                        marketplace = %name,
                        error = %rb,
                        "add rollback failed after materialize failure"
                    );
                }
                return Err(GovernanceError::Validation(failure));
            }
            let skills = staged.registered;
            committed.discard_trash();
            Ok(MarketplaceAddOutcome {
                name,
                url: request.url,
                skills,
                no_clone: false,
                changed: true,
                created: true,
                reused_existing: false,
                flags_updated: false,
            })
        }
    }
}

/// 刷新 marketplace（先 fetch 校验来料清单，再 ff / 重 clone 提交；逐 marketplace 对账分类）/ refresh。
///
/// #272：提交前用 `git show FETCH_HEAD:<manifest>` 校验清单名（shallow clone 会先 `--unshallow` 以支持
/// ff）；改名/缺失/非法 → [`RefreshStatus::Rejected`] + 诊断，旧注册/内容/能力保留。守卫/物化/IO 失败 →
/// [`RefreshStatus::Failed`]（已回滚旧 clone/registry，不再静默归 unchanged）。清单结构非法（`plugins`
/// 缺失/非数组）→ Rejected + `manifest_structure_invalid`；路径不安全（symlink/逃逸）→ Failed +
/// `manifest_path_unsafe`；仅内容损坏保留旧内容并给 `ManifestUnreadable` 诊断（unchanged）。
///
/// `target == "all"` → 全部已知 marketplace；否则单个目标。未知目标 → [`RefreshStatus::Missing`] 行
/// （**不**整体报错，对齐既有 CLI 语义：refresh 永远成功，失败逐行汇报）。
pub async fn refresh_marketplaces(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    target: &str,
) -> Vec<MarketplaceRefreshRow> {
    // #326 八轮 🔴1：公开 refresh 入口 strict preflight + strict 载入（损坏 fail-closed、不改名不空写）。
    let (mps, intent) = match (|| -> Result<_, SettingsStoreError> {
        preflight_governance_stores_strict(Some(home), env)?;
        let known = load_known_marketplaces_strict(Some(home), env)?;
        let intent = load_installed_plugins_intent_strict(Some(home), env)?;
        Ok((known.account, intent.account))
    })() {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(
                error = %e,
                target = %untrusted_name_for_display(target),
                "marketplace refresh: governed state strict preflight failed; fail-closed (no writes)"
            );
            return vec![MarketplaceRefreshRow {
                name: untrusted_name_for_display(target),
                status: RefreshStatus::Failed,
                skills: 0,
                diagnostic: Some(MarketplaceRefreshDiagnostic {
                    code: RefreshDiagnosticCode::GovernanceStateUnreadable,
                    message: sanitize_settings_reason(&e.to_string()),
                }),
            }];
        }
    };
    let names: Vec<String> = if target == "all" {
        // #275：已装 plugin 的 marketplace 先 stage（installed intent 顺序），其余后置；避免仅添加的
        // 源凭 known_marketplaces 载入序抢占同名 SKILL 所有权。
        let priority = installed_marketplace_order_from_installed(&intent.installed_plugins);
        let mut names: Vec<String> = priority
            .into_iter()
            .filter(|m| mps.marketplaces.contains_key(m))
            .collect();
        for name in mps.marketplaces.keys() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    } else {
        vec![target.to_string()]
    };

    let mut rows: Vec<MarketplaceRefreshRow> = Vec::new();
    for nm in &names {
        let Some(rec) = mps.marketplaces.get(nm) else {
            rows.push(MarketplaceRefreshRow {
                name: untrusted_name_for_display(nm),
                status: RefreshStatus::Missing,
                skills: 0,
                diagnostic: None,
            });
            continue;
        };
        let baseline = rec.manifest_name_baseline.clone();
        let source = rec.source.clone();
        let auto = rec
            .extra
            .get("autoUpdate")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let store = make_store(home, env);
        let outcome = refresh_marketplace_clone(
            nm,
            &source,
            registry,
            home,
            baseline.as_deref(),
            auto,
            DEFAULT_GIT_TIMEOUT,
            env,
            Some(store.as_recorder()),
            // CLI `marketplace refresh`：全量 plugin、外部 plugin 源重 clone（既有语义）。
            None,
            true,
        )
        .await;
        let (status, diagnostic) = match &outcome.failure {
            None => {
                let status = if outcome.changed {
                    RefreshStatus::Updated
                } else {
                    RefreshStatus::Unchanged
                };
                let diagnostic =
                    outcome
                        .advisory
                        .as_ref()
                        .map(|(kind, message)| MarketplaceRefreshDiagnostic {
                            code: match kind {
                                crate::skills::staging::ManifestAdvisory::Mismatch => {
                                    RefreshDiagnosticCode::LegacyManifestNameMismatch
                                }
                                crate::skills::staging::ManifestAdvisory::Missing => {
                                    RefreshDiagnosticCode::LegacyManifestNameMissing
                                }
                                crate::skills::staging::ManifestAdvisory::Invalid => {
                                    RefreshDiagnosticCode::LegacyManifestNameInvalid
                                }
                            },
                            message: redact_git_urls_in_text(message),
                        });
                (status, diagnostic)
            }
            Some(failure @ MarketplaceStageError::ManifestNameChanged { .. }) => (
                RefreshStatus::Rejected,
                Some(MarketplaceRefreshDiagnostic {
                    code: RefreshDiagnosticCode::ManifestNameChanged,
                    message: failure.to_string(),
                }),
            ),
            Some(failure @ MarketplaceStageError::ManifestNameMissing) => (
                RefreshStatus::Rejected,
                Some(MarketplaceRefreshDiagnostic {
                    code: RefreshDiagnosticCode::ManifestNameMissing,
                    message: failure.to_string(),
                }),
            ),
            Some(failure @ MarketplaceStageError::ManifestNameInvalid) => (
                RefreshStatus::Rejected,
                Some(MarketplaceRefreshDiagnostic {
                    code: RefreshDiagnosticCode::ManifestNameInvalid,
                    message: failure.to_string(),
                }),
            ),
            // #325 七次复审 🟡15：路径不安全/结构非法与内容损坏分开映射（独立诊断码）。
            Some(failure)
                if outcome.failure_class == Some(MarketplaceFailureClass::ManifestPathUnsafe) =>
            {
                (
                    RefreshStatus::Failed,
                    Some(MarketplaceRefreshDiagnostic {
                        code: RefreshDiagnosticCode::ManifestPathUnsafe,
                        message: failure.to_string(),
                    }),
                )
            }
            Some(failure)
                if outcome.failure_class
                    == Some(MarketplaceFailureClass::ManifestStructureInvalid) =>
            {
                (
                    RefreshStatus::Rejected,
                    Some(MarketplaceRefreshDiagnostic {
                        code: RefreshDiagnosticCode::ManifestStructureInvalid,
                        message: failure.to_string(),
                    }),
                )
            }
            Some(failure @ MarketplaceStageError::SwapTargetUnmanaged { .. }) => (
                RefreshStatus::Failed,
                Some(MarketplaceRefreshDiagnostic {
                    code: RefreshDiagnosticCode::WorkDirUnmanaged,
                    message: failure.to_string(),
                }),
            ),
            // 清单存在但损坏：旧内容保留（状态维持 unchanged），但必须给出可见诊断。
            Some(failure @ MarketplaceStageError::ManifestUnreadable) => (
                RefreshStatus::Unchanged,
                Some(MarketplaceRefreshDiagnostic {
                    code: RefreshDiagnosticCode::ManifestUnreadable,
                    message: failure.to_string(),
                }),
            ),
            Some(failure) => {
                // #325 六次复审 🔴5：守卫/IO 失败必须给出失败状态（已回滚旧 clone/registry），
                // 不得静默归 Unchanged。
                tracing::error!(
                    marketplace = %untrusted_name_for_display(nm),
                    error = %failure,
                    "marketplace refresh failed"
                );
                (RefreshStatus::Failed, None)
            }
        };
        rows.push(MarketplaceRefreshRow {
            name: untrusted_name_for_display(nm),
            status,
            skills: outcome.registered.len(),
            diagnostic,
        });
    }
    rows
}

/// 移除 marketplace（默认级联卸载其下 installed plugin + prune clone；`keep_plugins` 仅 prune）/ remove。
///
/// trust 撤销由 CLI 在调用后自理（user-scope，best-effort，不属本编排）。
///
/// #325：合法名的 prune 被拒/失败时 [`MarketplaceRemoveOutcome::pruned`] 为空——调用方据此判失败（CLI
/// 返回用户错且不撤销 trust），重试 remove 可收敛。预检拒绝时账本、SKILL、clone 与外部树全保留；
/// clone 已删但外部树 IO 失败的部分态：SKILL 已注销（与已删 clone 一致）、账本条目保留可重试。
/// 内部详细入口 `remove_marketplace_detailed` 额外暴露 `partial_clone_removed` 供 CLI/Computer 区分
/// 文案与标脏（不破公开 `MarketplaceRemoveOutcome` 签名）。
///
/// # Errors
/// 未知 marketplace → [`GovernanceError::UnknownMarketplace`]。**级联卸载 fail-closed**（二次复审）：
/// 任一 victim `uninstall_plugin` 返回 `Err`（含 `InstallPathRemovalFailed`）→ 立即返回
/// [`GovernanceError::Plugin`]，**不进入 prune**、保留 marketplace 账本/SKILL/trust；此前已成功卸载的
/// victim 不回滚（磁盘与账本保持一致），后续 victim 不再尝试。
///
/// 除 `InstallPathRemovalFailed` 外的 Err（如 `McpHookError` / 账本写错）同样可能在失败前已有前序
/// victim 级联卸载成功，**且失败 victim 自身也可能已部分变更**（独占 clone 已删 / hook 停摘尝试 /
/// 账本或 intent 写入等）——已发生的 plugin 级变更不回滚，错误返回后重试 remove 可收敛（内部入口
/// `remove_marketplace_detailed` 的 `RemoveMarketplaceFailure::mutated_plugins` 携带该信息供
/// Computer/REPL/CLI 标脏与文案）。
pub async fn remove_marketplace(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
    params: RemoveMarketplaceParams<'_>,
    non_plugin_bundle_ids: &std::collections::HashSet<crate::mcp_clients::model::BundleId>,
) -> Result<MarketplaceRemoveOutcome, GovernanceError> {
    match remove_marketplace_detailed(registry, home, env, name, params, non_plugin_bundle_ids)
        .await
    {
        Ok((outcome, _)) => Ok(outcome),
        Err(failure) => Err(failure.error),
    }
}

/// `remove_marketplace_detailed` 的失败明细（四次复审 + 五次复审 mutated）：保留公开错误 + 失败前已成功
/// 卸载的 victim + 已发生任何部分变更的 victim（含失败 victim 自身 mutated），供 Computer/REPL/CLI 标脏/
/// 广播与文案计数（公开签名不变）。
#[derive(Debug)]
pub(crate) struct RemoveMarketplaceFailure {
    /// 公开结构化错误。
    pub error: GovernanceError,
    /// 失败前已成功卸载的 plugin id。
    pub uninstalled_plugins: Vec<String>,
    /// 失败前已发生任意本地变更的 plugin id（成功卸载的 + 失败但 mutated 的 victim）。
    pub mutated_plugins: Vec<String>,
}

/// [`remove_marketplace`] 的 crate 内部细化入口：成功返回公开 outcome + 部分 prune 的 marketplace 名列表
/// （clone 已删、外部树失败；SKILL 已注销、账本保留）；失败返回 [`RemoveMarketplaceFailure`]（含已卸载
/// 的 victim 明细）。
#[allow(clippy::result_large_err)]
pub(crate) async fn remove_marketplace_detailed(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
    params: RemoveMarketplaceParams<'_>,
    non_plugin_bundle_ids: &std::collections::HashSet<crate::mcp_clients::model::BundleId>,
) -> Result<(MarketplaceRemoveOutcome, Vec<String>), RemoveMarketplaceFailure> {
    // #326 八轮 🔴1：公开 remove 入口 strict preflight（known/intent/ledger）——损坏 fail-closed、零写入。
    let (known, installed) = match (|| -> Result<_, SettingsStoreError> {
        preflight_governance_stores_strict(Some(home), env)?;
        let known = load_known_marketplaces_strict(Some(home), env)?;
        let installed = load_installed_plugins_strict_gc(Some(home), env)?;
        Ok((known.account, installed.account))
    })() {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(
                error = %e,
                "remove_marketplace: governed state strict preflight failed; fail-closed (no writes)"
            );
            return Err(RemoveMarketplaceFailure {
                error: GovernanceError::Store(e),
                uninstalled_plugins: Vec::new(),
                mutated_plugins: Vec::new(),
            });
        }
    };
    if !known.marketplaces.contains_key(name) {
        return Err(RemoveMarketplaceFailure {
            error: GovernanceError::UnknownMarketplace(untrusted_name_for_display(name)),
            uninstalled_plugins: Vec::new(),
            mutated_plugins: Vec::new(),
        });
    }

    let valid_name = is_valid_marketplace_name(name);
    let mut uninstalled: Vec<String> = Vec::new();
    let mut mutated_plugins: Vec<String> = Vec::new();
    if !params.keep_plugins && valid_name {
        let suffix = format!("@{name}");
        let victims: Vec<String> = installed
            .plugins
            .keys()
            .filter(|pid| pid.ends_with(&suffix))
            .cloned()
            .collect();
        // #139 回收判据数据源由调用方（`Computer::remove_marketplace`）经
        // `non_plugin_declared_bundle_ids` 供给**全集**（durable + flag + embed + 实例 config_dir/config_env）——
        // 本自由函数无 Computer 实例，MUST NOT 自行以残缺声明面重算（漏 embed/flag/config_dir ⇒ 连坐用户/
        // 宿主自有 server，#139「永不连坐」）。
        for pid in &victims {
            // 二次复审：级联卸载遇任何 Err 立即 fail-closed 返回（不进入 prune；marketplace 账本/SKILL
            // 保留）。已成功卸载的前序 victim 不回滚；后序 victim 不再尝试。四次/五次复审：错误携带已
            // 成功卸载 + 已部分变更（含失败 victim 自身 mutated）明细，供调用方标脏/广播与文案。
            match uninstall_plugin_detailed(
                pid,
                registry,
                home,
                UninstallOptions {
                    scope: None,
                    keep_servers: false,
                    env,
                },
                non_plugin_bundle_ids,
                params.hooks,
            )
            .await
            {
                Ok(outcome) => {
                    if outcome.mutated {
                        mutated_plugins.push(pid.clone());
                    }
                    if outcome.removed {
                        uninstalled.push(pid.clone());
                    }
                }
                Err(failure) => {
                    if failure.mutated {
                        mutated_plugins.push(pid.clone());
                    }
                    return Err(RemoveMarketplaceFailure {
                        error: GovernanceError::Plugin(failure.error),
                        uninstalled_plugins: uninstalled,
                        mutated_plugins,
                    });
                }
            }
        }
    }

    let store = make_store(home, env);
    let mut partial_clone_removed: Vec<String> = Vec::new();
    let pruned = if valid_name {
        let prune_report = prune_marketplaces_detailed(&[name.to_string()], registry, home, &store);
        partial_clone_removed = prune_report.partial_clone_removed;
        prune_report.removed
    } else {
        // 手编账本可能含非法 key。它不能安全映射为文件系统路径，也不能原样传入 reconciler tracing；
        // 仅按精确原始 key 删除账本记录，公开 outcome 使用脱敏展示值，plugin 记录留待显式 GC。
        let drop_name = name.to_string();
        store.update_known_marketplaces(&mut |data| {
            data.marketplaces.shift_remove(&drop_name);
        });
        vec![untrusted_name_for_display(name)]
    };
    Ok((
        MarketplaceRemoveOutcome {
            name: untrusted_name_for_display(name),
            pruned,
            uninstalled_plugins: uninstalled,
            kept_plugins: params.keep_plugins || !valid_name,
        },
        partial_clone_removed,
    ))
}

#[cfg(test)]
mod tests {
    // 注意：本模块是**非 CLI** 层，测试**不得**依赖 cli-gated 的 `crate::cli::commands::test_env`，否则
    // `cargo test-ws`（默认特性、无 cli）将无法编译——而这恰会反噬本特性"GUI 无需 cli feature"的目标。
    // marketplace 账本（known_marketplaces.json）落在 `home`（skill_home）内，故 `env = None` 即完全 hermetic。
    use super::*;
    use crate::settings::store::update_known_marketplaces;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tracing::instrument::WithSubscriber;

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

    #[test]
    fn normalize_url_passthrough_and_shorthand() {
        assert_eq!(
            normalize_marketplace_url("https://github.com/acme/skills.git"),
            Some("https://github.com/acme/skills.git".to_string())
        );
        assert_eq!(
            normalize_marketplace_url("acme/skills"),
            Some("https://github.com/acme/skills.git".to_string())
        );
        assert_eq!(normalize_marketplace_url("not a url"), None);
        // #285：hostless 不得归一为合法 URL，也不得回落成 owner/repo 简写。
        assert_eq!(
            normalize_marketplace_url("ssh:///alice:PW_LEAK@example.com"),
            None
        );
        assert_eq!(
            normalize_marketplace_url("ssh:/alice:PW_LEAK@example.com"),
            None
        );
        assert_eq!(normalize_marketplace_url("ssh:/foo"), None);
    }

    #[test]
    fn default_name_derivation() {
        assert_eq!(
            default_marketplace_name("https://github.com/acme/My_Skills.git"),
            Some("my-skills".to_string())
        );
        assert_eq!(
            default_marketplace_name("git@github.com:acme/cool-repo.git"),
            Some("cool-repo".to_string())
        );
        assert_eq!(
            default_marketplace_name(
                "https://user:PW_SECRET@example.com/acme/repo.git?token=QUERY#FRAGMENT"
            ),
            Some("repo".to_string())
        );
        assert_eq!(
            default_marketplace_name("https://user:PW_SECRET@example.com?token=QUERY#FRAGMENT"),
            None
        );
        // #285：hostless 公开函数直调也不得从 path 派生（防凭据 slug）。
        assert_eq!(
            default_marketplace_name("ssh:///alice:PW_LEAK@example.com"),
            None
        );
        assert_eq!(
            default_marketplace_name("ssh:/alice:PW_LEAK@example.com"),
            None
        );
        assert_eq!(
            default_marketplace_name("git:///alice:PW_LEAK@example.com"),
            None
        );
        assert_eq!(
            default_marketplace_name("ssh://example.com/org/repo.git"),
            Some("repo".to_string())
        );
        // #285 复审：合法 URL 但派生段含 userinfo 形态 → None（防 file:/scp-like 凭据 slug）。
        assert_eq!(
            default_marketplace_name("file:///alice:PW_LEAK@example.com"),
            None
        );
        assert_eq!(
            default_marketplace_name("git@host:alice:PW_LEAK@example.com"),
            None
        );
        // 声明源经 known display 守卫早退为 None（path 含 `:`/`@`/`%` 的凭据形态与 percent-encoded 变体）。
        assert_eq!(default_marketplace_name("git@host:alice:PW_LEAK"), None);
        assert_eq!(
            default_marketplace_name("git@host:alice%3APW_LEAK%40example.com"),
            None
        );
        // #327：path 取 host 后首个冒号、`?`/`#` 截断——query 内冒号不误当 host 分隔符。
        assert_eq!(
            default_marketplace_name("git@host:acme/repo.git?token=a:b"),
            Some("repo".to_string())
        );
        assert_eq!(default_marketplace_name("file:///alice:PW_LEAK"), None);
        assert_eq!(
            default_marketplace_name("file:///alice%3APW_LEAK%40example.com"),
            None
        );
        assert_eq!(
            default_marketplace_name("file:///abs/path/repo"),
            Some("repo".to_string())
        );
        // 收窄集合 pin（公开 API 行为变更）：旧实现可派生、新守卫拒绝。
        assert_eq!(default_marketplace_name("host:repo"), None);
        assert_eq!(default_marketplace_name("SSH://host/repo"), None);
        assert_eq!(default_marketplace_name("file:/abs/repo"), None);
    }

    #[test]
    fn resolve_add_request_normalizes_url_and_expected_name() {
        // 非法 URL → InvalidUrl。
        assert!(matches!(
            resolve_marketplace_add_request("not a url", None),
            Err(GovernanceError::InvalidUrl(_))
        ));
        // 合法 URL 归一；无期望名（注册名由清单决定）→ None。
        let request = resolve_marketplace_add_request("acme/skills", None).unwrap();
        assert_eq!(request.url, "https://github.com/acme/skills.git");
        assert!(request.expected_name.is_none());
        // 显式名 = 期望清单名（仅校验，不覆盖）。
        let request = resolve_marketplace_add_request("acme/skills", Some("custom")).unwrap();
        assert_eq!(request.expected_name.as_deref(), Some("custom"));
        assert_eq!(request.url, "https://github.com/acme/skills.git");
    }

    #[tokio::test]
    async fn invalid_explicit_name_never_exposes_git_credentials_or_touches_disk() {
        const SECRET_URL: &str =
            "https://cnb:FAKE_TOKEN@example.com/org/repo.git?token=QUERY#token=FRAGMENT";
        let dir = tempdir().unwrap();
        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            dir.path(),
            None,
            SECRET_URL,
            AddMarketplaceParams {
                name: Some("Turingfocus"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(
            &err,
            GovernanceError::InvalidName(name) if name == "Turingfocus"
        ));
        let public_forms = format!("{err}\n{err:?}");
        for secret in ["cnb", "FAKE_TOKEN", "QUERY", "FRAGMENT", SECRET_URL] {
            assert!(
                !public_forms.contains(secret),
                "public error form leaked {secret:?}: {public_forms}"
            );
        }
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "identity validation must fail before any filesystem write"
        );
    }

    #[test]
    fn credentialed_explicit_name_and_pathless_default_are_safe_errors() {
        let explicit_errors = [
            "key=https://user:PW_SECRET@example.com/name",
            "x=https://public.example/a=https://user2:PW_TWO@secret.example/repo.git",
            "key=用户@example.com:org/repo.git",
            "x=https://example.com/r.git?token=;QUERY_SECRET",
            "x=https://example.com/r.git?token=QUERY_QUOTE'LEAK_SECRET",
            "x=https://alice:PW_ONE'PW_TWO@example.com/repo.git",
            "x=alice@my_host:org/repo.git",
            "x=用户@例子.公司:org/repo.git",
        ]
        .map(|name| resolve_marketplace_add_request("acme/skills", Some(name)).unwrap_err());

        for error in explicit_errors {
            let rendered = format!("{error}\n{error:?}");
            for secret in [
                "user",
                "PW_SECRET",
                "QUERY",
                "FRAGMENT",
                "user2",
                "PW_TWO",
                "用户",
                "QUERY_SECRET",
                "QUERY_QUOTE",
                "LEAK_SECRET",
                "PW_ONE",
                "alice",
            ] {
                assert!(!rendered.contains(secret), "{rendered}");
            }
        }
    }

    #[test]
    fn invalid_url_payload_is_safe_for_display_and_debug() {
        for raw in [
            "cnb:FAKE_TOKEN@example.com/org/repo.git",
            "ftp://cnb:FAKE_TOKEN",
            "ssh:alice:PW_LEAK@example.com",
            "git:alice:PW_LEAK@host/repo.git",
            "ssh:alice%3APW_LEAK%40example.com",
            "ssh:/alice:PW_LEAK@host",
            "ssh:///alice:PW_LEAK@host",
            "git:///alice:PW_LEAK@host",
            "file:alice:PW_LEAK@host",
        ] {
            let err = resolve_marketplace_add_request(raw, Some("valid-name")).unwrap_err();
            assert!(matches!(
                &err,
                GovernanceError::InvalidUrl(source) if source == "<redacted-git-source>"
            ));
            let public_forms = format!("{err}\n{err:?}");
            for secret in ["cnb", "FAKE_TOKEN", "alice", "PW_LEAK"] {
                assert!(!public_forms.contains(secret), "{public_forms}");
            }
        }
    }

    #[tokio::test]
    async fn add_no_clone_requires_existing_catalog_and_matching_manifest() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut registry = SkillRegistry::new();
        let repo = dir.path().join("repo");
        let source = build_repo(&repo, "skills");
        let url = source["url"].as_str().unwrap().to_string();

        // ① 无 catalog + 显式期望名 → validation（D5：不凭空占名）。
        let err = add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            &url,
            AddMarketplaceParams {
                name: Some("skills"),
                no_clone: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                &err,
                GovernanceError::Validation(MarketplaceStageError::ManifestUnreadable)
            ),
            "{err:?}"
        );
        assert!(!marketplace_name_taken(home, None, "skills"));

        // ② 无期望名 → validation（无法在注册前确定清单名）。
        let err = add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            &url,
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
                GovernanceError::Validation(MarketplaceStageError::ManifestNameMissing)
            ),
            "{err:?}"
        );

        // ③ 已有 catalog（账本丢失后重建）：先正常 add 再删账本 → no_clone 只回填账本。
        add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .unwrap();
        let ledger = crate::settings::store::known_marketplaces_path(Some(home), None);
        std::fs::remove_file(&ledger).unwrap();
        let outcome = add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            &url,
            AddMarketplaceParams {
                name: Some("skills"),
                no_clone: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.name, "skills");
        assert!(outcome.no_clone && outcome.changed);
        assert!(outcome.skills.is_empty());
        assert!(marketplace_name_taken(home, None, "skills"));
        let rec = load_known_marketplaces(Some(home), None)
            .account
            .marketplaces
            .get("skills")
            .cloned()
            .unwrap();
        assert_eq!(rec.manifest_name_baseline.as_deref(), Some("skills"));
    }

    /// #325 🔴1：no_clone 重注册的 origin 读取同样限定 clone 自身为 git 仓库根——catalog 非 git 仓库、
    /// 父目录是含同源 origin 的 git 仓库 → 必须拒绝（SourceEquivalenceUnknown），不得写账本。
    #[tokio::test]
    async fn add_no_clone_rejects_catalog_inside_parent_git_repo_325() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let catalog = home.join("marketplace/skills");
        std::fs::create_dir_all(catalog.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            catalog.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"skills","plugins":[]}"#,
        )
        .unwrap();
        // 父目录（home）是 git 仓库且 origin 与请求 URL 同源（旧实现会经父级仓库发现误判同源）。
        git(&["init", "-q"], home);
        git(&["add", "-A"], home);
        git(&["commit", "-qm", "init", "--allow-empty"], home);
        git(
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/skills.git",
            ],
            home,
        );

        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            "https://github.com/acme/skills.git",
            AddMarketplaceParams {
                name: Some("skills"),
                no_clone: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, GovernanceError::SourceEquivalenceUnknown(name) if name == "skills"),
            "{err:?}"
        );
        assert!(
            !marketplace_name_taken(home, None, "skills"),
            "父级仓库发现不得触发 no_clone 写账本"
        );
    }

    #[tokio::test]
    async fn add_same_name_different_source_is_rejected_and_same_source_is_idempotent() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut registry = SkillRegistry::new();
        let repo_a = dir.path().join("repo-a");
        let repo_b = dir.path().join("repo-b");
        // 仓库名不同、清单名相同（都以清单 name 为唯一注册键）。
        let src_a = build_repo(&repo_a, "skills");
        let src_b = build_repo(&repo_b, "skills");
        let url_a = src_a["url"].as_str().unwrap().to_string();
        let url_b = src_b["url"].as_str().unwrap().to_string();

        let first = add_marketplace(
            &mut registry,
            home,
            None,
            &url_a,
            AddMarketplaceParams::default(),
        )
        .await
        .unwrap();
        assert!(first.changed);
        assert_eq!(first.name, "skills");

        // 同源重复 add → 幂等（无写入、内容不变）。
        let again = add_marketplace(
            &mut registry,
            home,
            None,
            &url_a,
            AddMarketplaceParams::default(),
        )
        .await
        .unwrap();
        assert!(!again.changed);
        assert!(again.skills.is_empty());

        // 同名不同源 → DuplicateMarketplace，既有注册与内容保持不变。
        let err = add_marketplace(
            &mut registry,
            home,
            None,
            &url_b,
            AddMarketplaceParams::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, GovernanceError::DuplicateMarketplace(n) if n == "skills"),
            "{err:?}"
        );
        let rec = load_known_marketplaces(Some(home), None)
            .account
            .marketplaces
            .get("skills")
            .cloned()
            .unwrap();
        assert_eq!(rec.source["url"].as_str(), Some(url_a.as_str()));
        assert_eq!(rec.manifest_name_baseline.as_deref(), Some("skills"));
        assert!(registry.contains("audit:code-review"));
    }

    #[tokio::test]
    async fn remove_unknown_is_structured_error() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut registry = SkillRegistry::new();
        assert!(matches!(
            remove_marketplace(
                &mut registry,
                home,
                None,
                "ghost",
                RemoveMarketplaceParams::default(),
                &std::collections::HashSet::new(),
            )
            .await,
            Err(GovernanceError::UnknownMarketplace(n)) if n == "ghost"
        ));
    }

    #[tokio::test]
    async fn unknown_marketplace_and_refresh_target_are_safe_public_values() {
        let dir = tempdir().unwrap();
        let mut registry = SkillRegistry::new();
        let target = "x=https://user:PW_SECRET@example.com/repo.git";

        let error = remove_marketplace(
            &mut registry,
            dir.path(),
            None,
            target,
            RemoveMarketplaceParams::default(),
            &std::collections::HashSet::new(),
        )
        .await
        .unwrap_err();
        let rows = refresh_marketplaces(&mut registry, dir.path(), None, target).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RefreshStatus::Missing);

        for rendered in [
            format!("{error}\n{error:?}"),
            format!("{:?}\n{}", rows[0], rows[0].name),
        ] {
            for secret in ["user", "PW_SECRET"] {
                assert!(!rendered.contains(secret), "{rendered}");
            }
        }
    }

    #[tokio::test]
    async fn remove_hand_edited_invalid_key_deletes_exact_record_without_log_leak() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let raw_name = "x=https://alice:PW_REMOVE@example.com/repo.git";
        update_known_marketplaces(
            |data| {
                data.account.marketplaces.insert(
                    raw_name.to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": "https://example.com/repo.git"}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();

        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(logs.clone())
            .finish();
        let mut registry = SkillRegistry::new();
        let outcome = remove_marketplace(
            &mut registry,
            home,
            None,
            raw_name,
            RemoveMarketplaceParams::default(),
            &std::collections::HashSet::new(),
        )
        .with_subscriber(subscriber)
        .await
        .unwrap();

        assert!(!marketplace_name_taken(home, None, raw_name));
        assert!(outcome.kept_plugins, "非法 key 不得映射到级联删除路径");
        let rendered = format!("{outcome:?}\n{}", logs.contents());
        for secret in ["alice", "PW_REMOVE"] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }

    #[tokio::test]
    async fn remove_after_ledger_seed_prunes_entry() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut registry = SkillRegistry::new();
        update_known_marketplaces(
            |data| {
                data.account.marketplaces.insert(
                    "skills".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": "https://example.com/skills.git"}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        assert!(marketplace_name_taken(home, None, "skills"));

        let outcome = remove_marketplace(
            &mut registry,
            home,
            None,
            "skills",
            RemoveMarketplaceParams {
                keep_plugins: true,
                hooks: None,
            },
            &std::collections::HashSet::new(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.name, "skills");
        assert!(outcome.kept_plugins);
        assert!(!marketplace_name_taken(home, None, "skills"));
    }

    /// #325 🔴：合法名 prune 删除失败（clone 为逃逸 symlink）→ `pruned` 为空（失败信号）、账本保留。
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_prune_failure_reports_empty_pruned_and_keeps_ledger_325() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let mp_root = home.join("marketplace");
        std::fs::create_dir_all(&mp_root).unwrap();
        symlink(&outside, mp_root.join("skills")).unwrap();
        update_known_marketplaces(
            |data| {
                data.account.marketplaces.insert(
                    "skills".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": "https://example.com/skills.git"}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        let mut registry = SkillRegistry::new();
        let outcome = remove_marketplace(
            &mut registry,
            home,
            None,
            "skills",
            RemoveMarketplaceParams {
                keep_plugins: true,
                hooks: None,
            },
            &std::collections::HashSet::new(),
        )
        .await
        .unwrap();
        assert!(
            outcome.pruned.is_empty(),
            "删除失败时 pruned 必须为空（显式失败信号）"
        );
        assert!(
            marketplace_name_taken(home, None, "skills"),
            "账本条目必须保留"
        );
    }

    #[tokio::test]
    async fn refresh_unknown_target_yields_missing_row() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut registry = SkillRegistry::new();
        let rows = refresh_marketplaces(&mut registry, home, None, "ghost").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "ghost");
        assert_eq!(rows[0].status, RefreshStatus::Missing);
    }

    /// #325 二次复审 🔴1：级联卸载遇 `InstallPathRemovalFailed`（symlink / 非目录独占 clone）→
    /// remove_marketplace 立即返回 `Err(GovernanceError::Plugin)`，不进入 prune；installed/intent/MCP/
    /// skills/marketplace 账本/clone 全不变，盘外目标不动。
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_cascade_uninstall_failure_aborts_before_prune_325() {
        use std::os::unix::fs::symlink;
        for use_symlink in [true, false] {
            let dir = tempdir().unwrap();
            let home = dir.path();
            update_known_marketplaces(
                |data| {
                    data.account.marketplaces.insert(
                        "acme".to_string(),
                        KnownMarketplaceEntry {
                            manifest_name_baseline: None,
                            source: json!({"type": "git", "url": "https://example.com/acme.git"}),
                            extra: Map::new(),
                        },
                    );
                },
                Some(home),
                None,
            )
            .unwrap();
            let clone_dir = marketplace_skill_dir(home, "acme", &[]);
            std::fs::create_dir_all(&clone_dir).unwrap();
            std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
            let ext_root = home.join("marketplace/.plugins/acme/audit");
            std::fs::create_dir_all(ext_root.parent().unwrap()).unwrap();
            let outside = dir.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("keep"), b"x").unwrap();
            if use_symlink {
                symlink(&outside, &ext_root).unwrap();
            } else {
                std::fs::write(&ext_root, b"not-a-dir").unwrap();
            }
            crate::settings::store::update_installed_plugins(
                |file| {
                    file.account.plugins.insert(
                        "audit@acme".to_string(),
                        vec![crate::settings::reconciler::InstalledPluginRecord {
                            install_path: Some(ext_root.to_string_lossy().into_owned()),
                            mcp_servers: vec![crate::mcp_clients::model::BundleId::try_from(
                                "audit-mcp".to_string(),
                            )
                            .unwrap()],
                            extra: Map::new(),
                        }],
                    );
                },
                Some(home),
                None,
            )
            .unwrap();
            crate::settings::store::update_installed_plugins_intent(
                |file| {
                    file.account
                        .installed_plugins
                        .insert("audit@acme".to_string());
                },
                Some(home),
                None,
            )
            .unwrap();
            let mut registry = SkillRegistry::new();
            registry.register(smcp::A2CSkillRef {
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
            let hooks = RecordingHooks {
                removed: Mutex::new(Vec::new()),
            };
            let err = remove_marketplace(
                &mut registry,
                home,
                None,
                "acme",
                RemoveMarketplaceParams {
                    keep_plugins: false,
                    hooks: Some(&hooks),
                },
                &std::collections::HashSet::new(),
            )
            .await
            .expect_err("级联卸载失败必须返回 Err");
            let case = if use_symlink {
                "symlink"
            } else {
                "regular-file"
            };
            assert!(
                matches!(
                    &err,
                    GovernanceError::Plugin(PluginInstallError::InstallPathRemovalFailed { plugin_id, .. })
                        if plugin_id == "audit@acme"
                ),
                "{case}: {err:?}"
            );
            assert!(
                marketplace_name_taken(home, None, "acme"),
                "{case}: marketplace 账本保留（未进入 prune）"
            );
            assert!(
                clone_dir.join("SENTINEL-CLONE").exists(),
                "{case}: clone 保留（未 prune）"
            );
            assert!(is_installed(home, "audit@acme"), "{case}: plugin 账本保留");
            assert!(
                load_installed_plugins_intent(Some(home), None)
                    .account
                    .installed_plugins
                    .contains("audit@acme"),
                "{case}: intent 保留"
            );
            assert!(registry.contains("audit:code-review"), "{case}: SKILL 保留");
            assert!(
                hooks.removed.lock().unwrap().is_empty(),
                "{case}: MCP 不得停摘"
            );
            if use_symlink {
                assert!(std::fs::symlink_metadata(&ext_root)
                    .unwrap()
                    .file_type()
                    .is_symlink());
                assert!(outside.join("keep").exists(), "{case}: 盘外目标不动");
            } else {
                assert_eq!(std::fs::read(&ext_root).unwrap(), b"not-a-dir");
            }
        }
    }

    /// #325 二次复审 🔴1：多 victim——遇错中止后续与 prune；已成功卸载的首个 victim 不回滚。
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_cascade_uninstall_aborts_after_success_not_rolled_back_325() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        update_known_marketplaces(
            |data| {
                data.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": "https://example.com/acme.git"}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        let clone_dir = marketplace_skill_dir(home, "acme", &[]);
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL-CLONE"), b"keep").unwrap();
        // 第一个 victim a@acme：正常独占外部 clone（可删）。
        let ext_a = home.join("marketplace/.plugins/acme/a");
        std::fs::create_dir_all(&ext_a).unwrap();
        std::fs::write(ext_a.join("marker"), b"a").unwrap();
        // 第二个 victim b@acme：独占外部 clone 为逃逸 symlink（删除失败）。
        let ext_b = home.join("marketplace/.plugins/acme/b");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        symlink(&outside, &ext_b).unwrap();
        crate::settings::store::update_installed_plugins(
            |file| {
                for (pid, ext, mcp) in [("a@acme", &ext_a, "a-mcp"), ("b@acme", &ext_b, "b-mcp")] {
                    file.account.plugins.insert(
                        pid.to_string(),
                        vec![crate::settings::reconciler::InstalledPluginRecord {
                            install_path: Some(ext.to_string_lossy().into_owned()),
                            mcp_servers: vec![crate::mcp_clients::model::BundleId::try_from(
                                mcp.to_string(),
                            )
                            .unwrap()],
                            extra: Map::new(),
                        }],
                    );
                }
            },
            Some(home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                for pid in ["a@acme", "b@acme"] {
                    file.account.installed_plugins.insert(pid.to_string());
                }
            },
            Some(home),
            None,
        )
        .unwrap();
        let mut registry = SkillRegistry::new();
        for (name, path) in [("a:code", &ext_a), ("b:code", &ext_b)] {
            registry.register(smcp::A2CSkillRef {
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
        let hooks = RecordingHooks {
            removed: Mutex::new(Vec::new()),
        };
        let err = remove_marketplace(
            &mut registry,
            home,
            None,
            "acme",
            RemoveMarketplaceParams {
                keep_plugins: false,
                hooks: Some(&hooks),
            },
            &std::collections::HashSet::new(),
        )
        .await
        .expect_err("第二个 victim 失败必须中止");
        assert!(
            matches!(
                &err,
                GovernanceError::Plugin(PluginInstallError::InstallPathRemovalFailed { plugin_id, .. })
                    if plugin_id == "b@acme"
            ),
            "{err:?}"
        );
        // 已成功卸载的 a@acme 不回滚。
        assert!(!is_installed(home, "a@acme"));
        assert!(!load_installed_plugins_intent(Some(home), None)
            .account
            .installed_plugins
            .contains("a@acme"));
        assert!(!ext_a.exists());
        assert!(!registry.contains("a:code"));
        assert_eq!(*hooks.removed.lock().unwrap(), vec!["a-mcp".to_string()]);
        // 失败的 b@acme 全保留且未停摘。
        assert!(is_installed(home, "b@acme"));
        assert!(load_installed_plugins_intent(Some(home), None)
            .account
            .installed_plugins
            .contains("b@acme"));
        assert!(std::fs::symlink_metadata(&ext_b)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(registry.contains("b:code"));
        assert!(!hooks.removed.lock().unwrap().contains(&"b-mcp".to_string()));
        // 未进入 prune：marketplace 账本与 clone 保留，盘外目标不动。
        assert!(marketplace_name_taken(home, None, "acme"));
        assert!(clone_dir.join("SENTINEL-CLONE").exists());
        assert!(outside.join("keep").exists());
    }

    /// #325 二次复审 🟡5：no_clone 读取 origin 前校验边界——catalog 叶子是 symlink 指向盘外仓库根
    /// （含同源 origin）→ 拒绝 SourceEquivalenceUnknown，不写账本。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_no_clone_rejects_catalog_leaf_symlink_to_outside_repo_325() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let outside_repo = dir.path().join("outside-repo");
        let _ = build_repo(&outside_repo, "skills");
        git(
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/skills.git",
            ],
            &outside_repo,
        );
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let catalog = home.join("marketplace/skills");
        symlink(&outside_repo, &catalog).unwrap();
        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            "https://github.com/acme/skills.git",
            AddMarketplaceParams {
                name: Some("skills"),
                no_clone: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&err, GovernanceError::SourceEquivalenceUnknown(name) if name == "skills"),
            "{err:?}"
        );
        assert!(
            !marketplace_name_taken(home, None, "skills"),
            "leaf symlink 不得触发 no_clone 写账本"
        );
        assert!(std::fs::symlink_metadata(&catalog)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(outside_repo
            .join(".tfrobot-plugin/marketplace.json")
            .exists());
    }

    /// #325 四次复审 🔴1：普通 add（非 no_clone）在 home/marketplace 为逃逸 symlink + 缺失叶子时拒绝，
    /// 盘外树零新建/删除、无账本写入。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_rejects_intermediate_symlink_escape_without_writing_outside_325() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, home.join("marketplace")).unwrap();
        let repo = dir.path().join("repo");
        let source = build_repo(&repo, "skills");
        let url = source["url"].as_str().unwrap().to_string();
        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect_err("逃逸 symlink 下 add 必须失败");
        assert!(
            matches!(
                err,
                GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{err:?}"
        );
        assert!(
            std::fs::read_dir(&outside).unwrap().next().is_none(),
            "盘外树不得有任何新建/删除"
        );
        assert!(!marketplace_name_taken(home, None, "skills"));
        assert!(std::fs::symlink_metadata(home.join("marketplace"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    // ── 真实 git fixture + 记录式 hooks（级联卸载 / refresh 分类测试用）─────────────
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

    /// 构造 marketplace 源仓库（audit plugin：1 skill + 清单顶层 `marketplace` 名）→ git source value。
    fn build_repo(repo: &Path, marketplace: &str) -> Value {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            format!(
                r#"{{"name": "{marketplace}", "plugins": [{{"name": "audit", "source": "./plugins/audit"}}]}}"#
            ),
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        json!({"type": "git", "url": format!("file://{}", repo.display())})
    }

    /// 记录式 `McpInstallHooks` 替身：记录 `remove_server` 调用（级联卸载断言用）/ recording hooks。
    struct RecordingHooks {
        removed: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait::async_trait]
    impl McpInstallHooks for RecordingHooks {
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
            self.removed.lock().unwrap().push(id.as_str().to_string());
            Ok(())
        }
    }

    /// 直接向 `installed_plugins.json` 写一条记录（绕过 install，专测 remove 级联）/ seed an install record。
    fn seed_installed(home: &Path, pid: &str, bundled: &[&str]) {
        let pid = pid.to_string();
        let bundled: Vec<crate::mcp_clients::model::BundleId> = bundled
            .iter()
            .map(|s| crate::mcp_clients::model::BundleId::try_from(s.to_string()).unwrap())
            .collect();
        crate::settings::store::update_installed_plugins(
            move |file| {
                file.account.plugins.insert(
                    pid,
                    vec![crate::settings::reconciler::InstalledPluginRecord {
                        install_path: None,
                        mcp_servers: bundled,
                        extra: Map::new(),
                    }],
                );
            },
            Some(home),
            None,
        )
        .unwrap();
    }

    fn is_installed(home: &Path, pid: &str) -> bool {
        load_installed_plugins(Some(home), None)
            .account
            .plugins
            .contains_key(pid)
    }

    // ---- 🔴1：remove_marketplace 级联卸载（keep_plugins=false 默认主路径）+ 跨 mp 隔离 ----
    #[tokio::test]
    async fn remove_marketplace_cascade_uninstalls_and_isolates_other_marketplace() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut registry = SkillRegistry::new();
        // 两个 marketplace：skills（待移除，下挂 audit@skills 带 bundled server）+ my-skills（须保留 x@my-skills）。
        // 直接播种账本（remove 不要求 clone 存在）。
        update_known_marketplaces(
            |data| {
                for name in ["skills", "my-skills"] {
                    data.account.marketplaces.insert(
                        name.to_string(),
                        KnownMarketplaceEntry {
                            manifest_name_baseline: None,
                            source: json!({
                                "type": "git",
                                "url": format!("https://example.com/{name}.git")
                            }),
                            extra: Map::new(),
                        },
                    );
                }
            },
            Some(home),
            None,
        )
        .unwrap();
        seed_installed(home, "audit@skills", &["audit-mcp"]);
        seed_installed(home, "x@my-skills", &["x-mcp"]); // 后缀 @my-skills，不应被 @skills 命中

        let hooks = RecordingHooks {
            removed: std::sync::Mutex::new(Vec::new()),
        };
        let outcome = remove_marketplace(
            &mut registry,
            home,
            None,
            "skills",
            RemoveMarketplaceParams {
                keep_plugins: false,
                hooks: Some(&hooks),
            },
            &std::collections::HashSet::new(),
        )
        .await
        .unwrap();

        // ① 级联卸载命中 audit@skills；② bundled server 经 hook 摘除；③ prune 命中 skills。
        assert_eq!(
            outcome.uninstalled_plugins,
            vec!["audit@skills".to_string()]
        );
        assert!(!outcome.kept_plugins);
        assert_eq!(
            *hooks.removed.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
        assert_eq!(outcome.pruned, vec!["skills".to_string()]);
        // 账本：audit@skills 已删、known_marketplaces["skills"] 已 prune。
        assert!(!is_installed(home, "audit@skills"));
        assert!(!marketplace_name_taken(home, None, "skills"));
        // 负向：x@my-skills（@ 锚点防跨 mp 误删）仍在；my-skills 仍在。
        assert!(
            is_installed(home, "x@my-skills"),
            "@ 锚点应防跨 marketplace 误删"
        );
        assert!(marketplace_name_taken(home, None, "my-skills"));
    }

    // ---- 🔴2：refresh_marketplaces 的 Unchanged / Updated 分类（target=="all" + commitSha 对比）----
    #[tokio::test]
    async fn refresh_marketplaces_classifies_unchanged_then_updated() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let repo = dir.path().join("repo");
        let source = build_repo(&repo, "acme");
        let url = source
            .get("url")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let mut registry = SkillRegistry::new();

        // 真实 clone 落账。
        add_marketplace(
            &mut registry,
            home,
            Some(&test_env(home)),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // refresh("all")：源未变 → commitSha 不变 → Unchanged。
        let rows = refresh_marketplaces(&mut registry, home, None, "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "acme");
        assert_eq!(
            rows[0].status,
            RefreshStatus::Unchanged,
            "源未变应 Unchanged"
        );

        // 源仓库再提交一笔 → commitSha 变 → refresh 应 Updated。
        std::fs::write(
            repo.join("plugins/audit/skills/code-review/SKILL.md"),
            "---\nname: code-review\ndescription: v2\n---\nbody2",
        )
        .unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "v2"], &repo);
        let rows2 = refresh_marketplaces(&mut registry, home, None, "all").await;
        assert_eq!(
            rows2[0].status,
            RefreshStatus::Updated,
            "源更新后应 Updated"
        );
    }

    // ---- 🟡3a：尾段仅 ".git" → URL 派生工具返回 None（legacy helper；add 不再派生名）----
    #[test]
    fn default_name_dotgit_only_tail_is_none() {
        assert_eq!(default_marketplace_name("https://example.com/.git"), None);
    }

    // ---- 🟡3b：clone 不可达（stage 降级未落账）→ CloneFailed ----
    #[tokio::test]
    async fn add_unreachable_source_is_clone_failed() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let mut registry = SkillRegistry::new();
        let bad = format!("file://{}/nonexistent-repo.git", dir.path().display());
        let err = add_marketplace(
            &mut registry,
            home,
            None,
            &bad,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        // #272：clone 在读完清单前发生，注册名尚未知（空串）；仍须保持网络错分类。
        assert!(matches!(
            &err,
            GovernanceError::CloneFailed(name) if name.is_empty()
        ));
        // 降级铁律：未落 known_marketplaces。
        assert!(!marketplace_name_taken(home, None, "acme"));
    }

    // ---- #275：跨 marketplace 同名 plugin（add-after-enable / refresh-all）----------------

    fn build_plugin_repo(repo: &Path, plugin: &str, description: &str) -> Value {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        // 清单顶层 name 取仓库目录名（调用方按 `<repo-stem>` 注册 marketplace）。
        let marketplace = repo
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("test-marketplace");
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            format!(
                r#"{{"name": "{marketplace}", "plugins": [{{"name": "{plugin}", "source": "./plugins/{plugin}"}}]}}"#
            ),
        )
        .unwrap();
        let skill = repo.join(format!("plugins/{plugin}/skills/code-review"));
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: code-review\ndescription: {description}\n---\nbody"),
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        json!({"type": "git", "url": format!("file://{}", repo.display())})
    }

    fn test_env(dir: &Path) -> EnvMap {
        let cfg = dir.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            cfg.to_string_lossy().into_owned(),
        );
        env
    }

    async fn add_mp(
        registry: &mut SkillRegistry,
        home: &Path,
        env: &EnvMap,
        name: &str,
        url: &str,
    ) {
        add_marketplace(
            registry,
            home,
            Some(env),
            url,
            AddMarketplaceParams {
                name: Some(name),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    /// 序 2（add-after-enable）：先 enable `alpha@mp-a`，再 add 含同名 plugin 的 mp-b →
    /// add 成功但不得改写先到 SKILL 的 source；冲突入 registry 记录，intent 不新增 mp-b。
    #[tokio::test]
    async fn add_after_enable_preserves_first_plugin_source() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo_a = dir.path().join("mp-a");
        let repo_b = dir.path().join("mp-b");
        let src_a = build_plugin_repo(&repo_a, "alpha", "from mp-a");
        let src_b = build_plugin_repo(&repo_b, "alpha", "from mp-b");
        let url_a = src_a
            .get("url")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let url_b = src_b
            .get("url")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        let mut reg = SkillRegistry::new();
        add_mp(&mut reg, home, &env, "mp-a", &url_a).await;
        crate::settings::installer::install_plugin(
            "alpha@mp-a",
            &mut reg,
            home,
            crate::settings::installer::InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        crate::settings::installer::enable_plugin(
            "alpha@mp-a",
            &mut reg,
            home,
            crate::settings::installer::EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            reg.resolve("alpha:code-review").unwrap().source,
            "marketplace:mp-a"
        );

        add_mp(&mut reg, home, &env, "mp-b", &url_b).await;
        assert_eq!(
            reg.resolve("alpha:code-review").unwrap().source,
            "marketplace:mp-a",
            "add 不得静默改写先到 plugin 的 SKILL source"
        );
        assert!(reg.source_conflicts().iter().any(|c| {
            c.name == "alpha:code-review"
                && c.kept_source == "marketplace:mp-a"
                && c.rejected_source == "marketplace:mp-b"
        }));
        let intent = crate::settings::store::load_installed_plugins_intent(Some(home), Some(&env))
            .account
            .installed_plugins;
        assert!(intent.contains("alpha@mp-a"));
        assert!(!intent.contains("alpha@mp-b"));
    }

    /// 序 3（refresh-all）：两源同名；同源内容 refresh 仍生效（取 mp-a 新 description），
    /// 跨源仍被拒（source 不变），intent/enabled 不变。
    #[tokio::test]
    async fn refresh_all_preserves_first_source_and_updates_same_source() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo_a = dir.path().join("mp-a");
        let repo_b = dir.path().join("mp-b");
        let src_a = build_plugin_repo(&repo_a, "alpha", "from mp-a");
        let src_b = build_plugin_repo(&repo_b, "alpha", "from mp-b");
        let url_a = src_a
            .get("url")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();
        let url_b = src_b
            .get("url")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        let mut reg = SkillRegistry::new();
        add_mp(&mut reg, home, &env, "mp-a", &url_a).await;
        crate::settings::installer::install_plugin(
            "alpha@mp-a",
            &mut reg,
            home,
            crate::settings::installer::InstallOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        crate::settings::installer::enable_plugin(
            "alpha@mp-a",
            &mut reg,
            home,
            crate::settings::installer::EnableOptions {
                env: Some(&env),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        add_mp(&mut reg, home, &env, "mp-b", &url_b).await;

        // 同源内容 refresh：mp-a 更新 description 并 commit。
        std::fs::write(
            repo_a.join("plugins/alpha/skills/code-review/SKILL.md"),
            "---\nname: code-review\ndescription: v2\n---\nbody2",
        )
        .unwrap();
        git(&["add", "-A"], &repo_a);
        git(&["commit", "-qm", "v2"], &repo_a);

        refresh_marketplaces(&mut reg, home, Some(&env), "all").await;
        let kept = reg.resolve("alpha:code-review").unwrap();
        assert_eq!(
            kept.source, "marketplace:mp-a",
            "跨源 refresh 不得改写 source"
        );
        assert_eq!(kept.description, "v2", "同源内容 refresh 仍须生效");
        let intent = crate::settings::store::load_installed_plugins_intent(Some(home), Some(&env))
            .account
            .installed_plugins;
        assert!(intent.contains("alpha@mp-a"));
        assert!(!intent.contains("alpha@mp-b"));
    }

    struct FailingRemoveHooks {
        attempted: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl McpInstallHooks for FailingRemoveHooks {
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
                "boom {}",
                id.as_str()
            )))
        }
    }

    /// #325 五次复审 🔴1：级联首个 victim（无前序成功）hook 失败但自身已删 clone → 失败明细
    /// `mutated_plugins` 必须包含该 pid，`uninstalled_plugins` 为空；账本/intent/SKILL 保留。
    #[tokio::test]
    async fn remove_marketplace_first_victim_hook_error_lists_mutated_pid_325() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        update_known_marketplaces(
            |data| {
                data.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": "https://example.com/acme.git"}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        let clone_dir = marketplace_skill_dir(home, "acme", &[]);
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL"), b"keep").unwrap();
        let ext = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("keep"), b"y").unwrap();
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::reconciler::InstalledPluginRecord {
                        install_path: Some(ext.to_string_lossy().into_owned()),
                        mcp_servers: vec![crate::mcp_clients::model::BundleId::try_from(
                            "audit-mcp".to_string(),
                        )
                        .unwrap()],
                        extra: Map::new(),
                    }],
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@acme".to_string());
            },
            Some(home),
            None,
        )
        .unwrap();
        let mut registry = SkillRegistry::new();
        registry.register(smcp::A2CSkillRef {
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
        let hooks = FailingRemoveHooks {
            attempted: Mutex::new(Vec::new()),
        };
        let failure = remove_marketplace_detailed(
            &mut registry,
            home,
            None,
            "acme",
            RemoveMarketplaceParams {
                keep_plugins: false,
                hooks: Some(&hooks),
            },
            &std::collections::HashSet::new(),
        )
        .await
        .expect_err("hook 失败必须 Err");
        assert!(
            matches!(
                failure.error,
                GovernanceError::Plugin(PluginInstallError::Hook(_))
            ),
            "{:?}",
            failure.error
        );
        assert!(
            failure.uninstalled_plugins.is_empty(),
            "首个 victim 未成功卸载: {:?}",
            failure.uninstalled_plugins
        );
        assert_eq!(
            failure.mutated_plugins,
            vec!["audit@acme".to_string()],
            "失败 victim 自身已发生变更必须进入 mutated_plugins"
        );
        assert!(!ext.exists(), "clone 已删 → 真实部分变更");
        assert_eq!(
            *hooks.attempted.lock().unwrap(),
            vec!["audit-mcp".to_string()]
        );
        assert!(is_installed(home, "audit@acme"));
        assert!(load_installed_plugins_intent(Some(home), None)
            .account
            .installed_plugins
            .contains("audit@acme"));
        assert!(
            registry.contains("audit:code-review"),
            "账本失败前不注销 SKILL"
        );
        assert!(marketplace_name_taken(home, None, "acme"));
        assert!(clone_dir.join("SENTINEL").exists());
    }

    /// #325 五次复审 🔴1：首个 victim 在独占 clone 已删后账本写失败 → 失败明细 `mutated_plugins`
    /// 包含该 pid；账本/intent/SKILL/marketplace 保留、不进入 prune。
    #[tokio::test]
    async fn remove_marketplace_first_victim_ledger_write_error_lists_mutated_pid_325() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        update_known_marketplaces(
            |data| {
                data.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": "https://example.com/acme.git"}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        let clone_dir = marketplace_skill_dir(home, "acme", &[]);
        std::fs::create_dir_all(&clone_dir).unwrap();
        std::fs::write(clone_dir.join("SENTINEL"), b"keep").unwrap();
        let ext = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("keep"), b"y").unwrap();
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::reconciler::InstalledPluginRecord {
                        install_path: Some(ext.to_string_lossy().into_owned()),
                        mcp_servers: Vec::new(),
                        extra: Map::new(),
                    }],
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@acme".to_string());
            },
            Some(home),
            None,
        )
        .unwrap();
        let mut registry = SkillRegistry::new();
        registry.register(smcp::A2CSkillRef {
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
        // 账本锁换成目录 → clone 已删后账本写失败。
        let lock = home.join("installed_plugins.json.lock");
        let _ = std::fs::remove_file(&lock);
        std::fs::create_dir_all(&lock).unwrap();
        let failure = remove_marketplace_detailed(
            &mut registry,
            home,
            None,
            "acme",
            RemoveMarketplaceParams {
                keep_plugins: false,
                hooks: None,
            },
            &std::collections::HashSet::new(),
        )
        .await
        .expect_err("账本写失败必须 Err");
        assert!(
            matches!(
                failure.error,
                GovernanceError::Plugin(PluginInstallError::Store(_))
            ),
            "{:?}",
            failure.error
        );
        assert!(failure.uninstalled_plugins.is_empty());
        assert_eq!(failure.mutated_plugins, vec!["audit@acme".to_string()]);
        assert!(!ext.exists(), "clone 已删 → 真实部分变更");
        assert!(is_installed(home, "audit@acme"), "账本保留");
        assert!(load_installed_plugins_intent(Some(home), None)
            .account
            .installed_plugins
            .contains("audit@acme"));
        assert!(registry.contains("audit:code-review"));
        assert!(marketplace_name_taken(home, None, "acme"));
        assert!(clone_dir.join("SENTINEL").exists());
    }

    fn build_git_plugin_repo(repo: &Path) -> String {
        let skill = repo.join("skills/code-review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    fn build_git_plugin_marketplace_repo(repo: &Path, plugin_url: &str) -> String {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            json!({
                "name": "acme",
                "plugins": [{"name": "audit", "source": {"source": "url", "url": plugin_url}}]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(repo.join("catalog-version.txt"), b"v1").unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    fn commit_catalog_version(repo: &Path, version: &str) {
        std::fs::write(repo.join("catalog-version.txt"), version).unwrap();
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", version], repo);
    }

    fn rev_parse(dir: &Path, reference: &str) -> String {
        let out = std::process::Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "rev-parse", reference])
            .output()
            .expect("git available");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// #325 六次复审 🔴2：new add 遇 `.plugins` symlink 守卫失败 → 回滚 clone/claim/registry，
    /// 账本/意图/盘外树零残留。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_marketplace_new_rolls_back_on_plugins_symlink_guard_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("acme/audit")).unwrap();
        std::fs::write(outside.join("acme/audit/KEEP"), b"KEEP").unwrap();
        symlink(&outside, home.join("marketplace/.plugins")).unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let url = build_git_plugin_marketplace_repo(&tmp.path().join("repo"), &plugin_url);
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect_err("`.plugins` symlink 必须使 add fail-closed");
        assert!(
            matches!(
                err,
                GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{err:?}"
        );
        assert!(registry.all_refs().is_empty(), "registry 不得残留 SKILL");
        assert!(
            !marketplace_name_taken(&home, Some(&env), "acme"),
            "claim 必须回滚"
        );
        assert!(load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins
            .is_empty());
        assert!(!home.join("marketplace/acme").exists(), "新 clone 必须移除");
        assert_eq!(fs::read(outside.join("acme/audit/KEEP")).unwrap(), b"KEEP");
        assert!(std::fs::symlink_metadata(home.join("marketplace/.plugins"))
            .unwrap()
            .file_type()
            .is_symlink());
        let trash = home.join("marketplace/.trash");
        assert!(
            !trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none(),
            "失败回滚不得遗留 trash/marker"
        );
    }

    /// #325 六次复审 🔴2：幂等自愈（clone 缺失）遇 `.plugins` symlink → 回滚新 clone/registry，
    /// 既有账本条目与盘外树不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_marketplace_idempotent_self_heal_rolls_back_on_plugins_symlink_guard_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let url = build_git_plugin_marketplace_repo(&tmp.path().join("repo"), &plugin_url);
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect("首次 add 应成功");
        let known_before = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .expect("账本条目");
        // 使 clone 缺失（自愈分支）+ `.plugins` 指向盘外树。
        std::fs::remove_dir_all(home.join("marketplace/acme")).unwrap();
        std::fs::remove_dir_all(home.join("marketplace/.plugins")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("acme/audit")).unwrap();
        std::fs::write(outside.join("acme/audit/KEEP"), b"KEEP").unwrap();
        symlink(&outside, home.join("marketplace/.plugins")).unwrap();

        let mut reg2 = SkillRegistry::new();
        let err = add_marketplace(
            &mut reg2,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect_err("自愈 staging 守卫失败必须 Err");
        assert!(
            matches!(
                err,
                GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{err:?}"
        );
        assert!(reg2.all_refs().is_empty(), "自愈失败必须回滚 registry");
        assert!(
            !home.join("marketplace/acme").exists(),
            "自愈新 clone 必须移除"
        );
        let known_after = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .expect("既有账本条目保留");
        assert_eq!(known_after, known_before, "账本条目不得被改写");
        assert!(load_installed_plugins_intent(Some(&home), Some(&env))
            .account
            .installed_plugins
            .is_empty());
        assert_eq!(fs::read(outside.join("acme/audit/KEEP")).unwrap(), b"KEEP");
        let trash = home.join("marketplace/.trash");
        assert!(!trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none());
    }

    /// #325 六次复审 🟡11：同源幂等 add 早返回前守卫 final_dir——symlink / 普通文件 final_dir 必须
    /// 拒绝（不得 Ok changed=false，也不得读盘外 manifest）；no_clone 普通文件同理。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_marketplace_guards_final_dir_before_idempotent_early_return_and_no_clone_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let repo = tmp.path().join("repo");
        let source = build_repo(&repo, "acme");
        let url = source["url"].as_str().unwrap().to_string();
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let known_before = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        let clone = home.join("marketplace/acme");
        let outside = tmp.path().join("outside-clone");
        std::fs::rename(&clone, &outside).unwrap();
        symlink(&outside, &clone).unwrap();

        let mut reg_symlink = SkillRegistry::new();
        let err = add_marketplace(
            &mut reg_symlink,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect_err("symlink final_dir 必须拒绝");
        assert!(
            matches!(
                err,
                GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{err:?}"
        );
        assert!(reg_symlink.all_refs().is_empty());
        assert!(std::fs::symlink_metadata(&clone)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(outside.join(".tfrobot-plugin/marketplace.json").exists());
        assert_eq!(
            load_known_marketplaces(Some(&home), Some(&env))
                .account
                .marketplaces
                .get("acme")
                .cloned()
                .unwrap(),
            known_before
        );

        std::fs::remove_file(&clone).unwrap();
        std::fs::write(&clone, b"plain-file").unwrap();
        let mut reg_file = SkillRegistry::new();
        let err = add_marketplace(
            &mut reg_file,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect_err("普通文件 final_dir 必须拒绝");
        assert!(
            matches!(
                err,
                GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&clone).unwrap(), b"plain-file");
        assert_eq!(
            load_known_marketplaces(Some(&home), Some(&env))
                .account
                .marketplaces
                .get("acme")
                .cloned()
                .unwrap(),
            known_before
        );

        // no_clone：final_dir 为普通文件 → 守卫先于 manifest 读取拒绝，文件不变。
        let no_clone_dir = home.join("marketplace/skills");
        std::fs::write(&no_clone_dir, b"plain-no-clone").unwrap();
        let mut reg_nc = SkillRegistry::new();
        let err = add_marketplace(
            &mut reg_nc,
            &home,
            Some(&env),
            "https://github.com/acme/skills.git",
            AddMarketplaceParams {
                name: Some("skills"),
                no_clone: true,
                ..Default::default()
            },
        )
        .await
        .expect_err("no_clone 普通文件 final_dir 必须拒绝");
        assert!(
            matches!(err, GovernanceError::SourceEquivalenceUnknown(ref name) if name == "skills"),
            "{err:?}"
        );
        assert_eq!(std::fs::read(&no_clone_dir).unwrap(), b"plain-no-clone");
        assert!(!marketplace_name_taken(&home, Some(&env), "skills"));
    }

    /// #325 六次复审 🔴5：已有 clone + `.plugins` symlink + refresh（ff）→ 旧 clone HEAD/内容、
    /// SKILL、账本、registry 全部还原；状态 Failed（非 Unchanged）；盘外不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_marketplaces_plugins_guard_failure_rolls_back_ff_and_reports_failed_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let repo = tmp.path().join("repo");
        let url = build_git_plugin_marketplace_repo(&repo, &plugin_url);
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let clone = home.join("marketplace/acme");
        let old_head = rev_parse(&clone, "HEAD");
        assert_eq!(
            std::fs::read_to_string(clone.join("catalog-version.txt")).unwrap(),
            "v1"
        );
        let known_before = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        commit_catalog_version(&repo, "v2");

        // 用 `.plugins` 逃逸 symlink 触发 stage 守卫失败。
        std::fs::remove_dir_all(home.join("marketplace/.plugins")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("acme/audit")).unwrap();
        std::fs::write(outside.join("acme/audit/KEEP"), b"KEEP").unwrap();
        symlink(&outside, home.join("marketplace/.plugins")).unwrap();

        let rows = refresh_marketplaces(&mut registry, &home, Some(&env), "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].status,
            RefreshStatus::Failed,
            "guard/IO 失败必须非成功状态: {rows:?}"
        );
        assert_eq!(rows[0].skills, 0);
        assert_eq!(rev_parse(&clone, "HEAD"), old_head, "ff 失败必须还原 HEAD");
        assert_eq!(
            std::fs::read_to_string(clone.join("catalog-version.txt")).unwrap(),
            "v1",
            "工作树必须还原为 refresh 前内容"
        );
        assert!(
            registry.contains("audit:code-review"),
            "registry 必须恢复 staging 前快照"
        );
        assert_eq!(
            load_known_marketplaces(Some(&home), Some(&env))
                .account
                .marketplaces
                .get("acme")
                .cloned()
                .unwrap(),
            known_before,
            "账本不得改写"
        );
        assert_eq!(fs::read(outside.join("acme/audit/KEEP")).unwrap(), b"KEEP");
        assert!(std::fs::symlink_metadata(home.join("marketplace/.plugins"))
            .unwrap()
            .file_type()
            .is_symlink());
        let trash = home.join("marketplace/.trash");
        assert!(!trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none());
    }

    /// #325 六次复审 🔴5：非 git 旧 clone（staged swap 路径）+ `.plugins` symlink + refresh →
    /// 旧 clone 从 trash 还原、新 clone 移除、marker 清理、状态 Failed。
    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_marketplaces_plugins_guard_failure_rolls_back_swap_and_reports_failed_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let old_clone = home.join("marketplace/acme");
        std::fs::create_dir_all(&old_clone).unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let repo = tmp.path().join("repo");
        let url = build_git_plugin_marketplace_repo(&repo, &plugin_url);
        std::fs::create_dir_all(old_clone.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            old_clone.join(".tfrobot-plugin/marketplace.json"),
            std::fs::read_to_string(repo.join(".tfrobot-plugin/marketplace.json")).unwrap(),
        )
        .unwrap();
        std::fs::write(old_clone.join("OLD-SENTINEL"), b"old").unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(outside.join("acme/audit")).unwrap();
        std::fs::write(outside.join("acme/audit/KEEP"), b"KEEP").unwrap();
        symlink(&outside, home.join("marketplace/.plugins")).unwrap();
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            None,
        )
        .unwrap();
        let known_before = load_known_marketplaces(Some(&home), None)
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        let mut registry = SkillRegistry::new();
        let sentinel = smcp::A2CSkillRef {
            name: "sentinel:skill".to_string(),
            source: "marketplace:other".to_string(),
            uri: None,
            path: home.to_string_lossy().into_owned(),
            description: "d".to_string(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: None,
            skill_metadata: None,
        };
        registry.register(sentinel);
        let before_refs = registry.all_refs();

        let rows = refresh_marketplaces(&mut registry, &home, None, "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RefreshStatus::Failed, "{rows:?}");
        assert!(
            old_clone.join("OLD-SENTINEL").exists(),
            "旧 clone 必须从 trash 还原"
        );
        assert!(old_clone.join(".tfrobot-plugin/marketplace.json").exists());
        assert!(
            !old_clone.join("catalog-version.txt").exists(),
            "新 clone 必须移除"
        );
        assert_eq!(
            registry.all_refs(),
            before_refs,
            "registry 必须恢复 staging 前快照"
        );
        assert_eq!(
            load_known_marketplaces(Some(&home), None)
                .account
                .marketplaces
                .get("acme")
                .cloned()
                .unwrap(),
            known_before
        );
        let trash = home.join("marketplace/.trash");
        assert!(
            !trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none(),
            "回滚成功必须清理 trash 与 sidecar marker"
        );
        assert_eq!(fs::read(outside.join("acme/audit/KEEP")).unwrap(), b"KEEP");
    }

    /// #325 六次复审 🟡7：add 对损坏 JSON / 缺 `plugins` 数组的清单 fail-closed：
    /// 无账本/registry/意图/clone 残留。
    #[tokio::test]
    async fn add_marketplace_rejects_corrupt_or_missing_plugins_manifest_325() {
        for (case, content) in [
            ("corrupt-json", "{ not valid json"),
            ("missing-plugins-array", r#"{"name":"acme"}"#),
        ] {
            let tmp = tempdir().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(home.join("marketplace")).unwrap();
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
            std::fs::write(repo.join(".tfrobot-plugin/marketplace.json"), content).unwrap();
            git(&["init", "-q"], &repo);
            git(&["add", "-A"], &repo);
            git(&["commit", "-qm", "init"], &repo);
            let url = format!("file://{}", repo.display());
            let env = test_env(&home);
            let mut registry = SkillRegistry::new();
            let err = add_marketplace(
                &mut registry,
                &home,
                Some(&env),
                &url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .expect_err("清单不可读/非数组必须 Err");
            assert!(
                matches!(
                    err,
                    GovernanceError::Validation(MarketplaceStageError::ManifestUnreadable)
                ),
                "{case}: {err:?}"
            );
            assert!(registry.all_refs().is_empty(), "{case}");
            assert!(
                !marketplace_name_taken(&home, Some(&env), "acme"),
                "{case}: 不得写账本"
            );
            assert!(
                !home.join("marketplace/acme").exists(),
                "{case}: 不得残留 clone"
            );
            assert!(load_installed_plugins_intent(Some(&home), Some(&env))
                .account
                .installed_plugins
                .is_empty());
        }
    }

    #[cfg(unix)]
    fn attach_evil_local_plugin(repo: &Path, outside_skills: &Path) {
        use std::os::unix::fs::symlink;
        let evil = repo.join("plugins/evil");
        std::fs::create_dir_all(&evil).unwrap();
        symlink(outside_skills, evil.join("skills")).unwrap();
    }

    fn write_acme_manifest_repo(repo: &Path, plugins: Value) {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            json!({"name": "acme", "plugins": plugins}).to_string(),
        )
        .unwrap();
    }

    fn git_marketplace_entry(plugin_url: &str) -> Value {
        json!({"name": "audit", "source": {"source": "url", "url": plugin_url}})
    }

    fn evil_marketplace_entry() -> Value {
        json!({"name": "evil", "source": "./plugins/evil"})
    }

    fn commit_repo_all(repo: &Path, message: &str) {
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", message], repo);
    }

    /// #325 七次复审 🔴1：new add 先 clone Git plugin a，再遇 plugin b 的 skills symlink guard failure →
    /// 外部 plugin 树事务回滚（删除新建树、清理空父目录），registry/账本/catalog 零残留。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_marketplace_new_rolls_back_external_plugin_tree_on_later_guard_failure_325() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let outside = tmp.path().join("outside-skills");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("KEEP"), b"KEEP").unwrap();
        let repo = tmp.path().join("repo");
        attach_evil_local_plugin(&repo, &outside);
        write_acme_manifest_repo(
            &repo,
            json!([git_marketplace_entry(&plugin_url), evil_marketplace_entry()]),
        );
        std::fs::write(repo.join("catalog-version.txt"), b"v1").unwrap();
        git(&["init", "-q"], &repo);
        commit_repo_all(&repo, "init");
        let url = format!("file://{}", repo.display());

        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect_err("后续 plugin 守卫失败必须使 add fail-closed");
        assert!(
            matches!(
                err,
                GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{err:?}"
        );
        assert!(registry.all_refs().is_empty());
        assert!(!marketplace_name_taken(&home, Some(&env), "acme"));
        assert!(!home.join("marketplace/acme").exists());
        assert!(
            !home.join("marketplace/.plugins/acme").exists(),
            "新建外部 plugin 树与空父目录必须回滚"
        );
        assert_eq!(fs::read(outside.join("KEEP")).unwrap(), b"KEEP");
        let trash = home.join("marketplace/.trash");
        assert!(!trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none());
    }

    /// #325 七次复审 🔴1 + 🟡5：幂等自愈先替换既有外部 tree（非 git 脏目录→re-clone A），后续 plugin
    /// guard failure → 还原旧树、回滚 registry/catalog 与 claim 写入的 autoUpdate=true。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_marketplace_idempotent_self_heal_restores_external_tree_and_auto_update_325() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let outside = tmp.path().join("outside-skills");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("KEEP"), b"KEEP").unwrap();
        let repo = tmp.path().join("repo");
        write_acme_manifest_repo(&repo, json!([git_marketplace_entry(&plugin_url)]));
        std::fs::write(repo.join("catalog-version.txt"), b"v1").unwrap();
        git(&["init", "-q"], &repo);
        commit_repo_all(&repo, "init");
        let url = format!("file://{}", repo.display());
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect("首次 add 应成功");
        let known_before = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        // 使外部旧树非 git + 哨兵；删除 catalog clone 触发幂等自愈。
        let ext_dir = home.join("marketplace/.plugins/acme/audit");
        std::fs::remove_dir_all(ext_dir.join(".git")).unwrap();
        std::fs::write(ext_dir.join("OLD-SENTINEL"), b"old-ext").unwrap();
        std::fs::remove_dir_all(home.join("marketplace/acme")).unwrap();
        // 上游加入恶意 plugin b（skills symlink）并推进版本。
        attach_evil_local_plugin(&repo, &outside);
        write_acme_manifest_repo(
            &repo,
            json!([git_marketplace_entry(&plugin_url), evil_marketplace_entry()]),
        );
        commit_repo_all(&repo, "evil");

        let mut reg2 = SkillRegistry::new();
        let err = add_marketplace(
            &mut reg2,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                auto_update: true,
                ..Default::default()
            },
        )
        .await
        .expect_err("自愈 materialize 失败必须 Err");
        assert!(
            matches!(
                err,
                GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{err:?}"
        );
        assert!(reg2.all_refs().is_empty());
        assert!(
            !home.join("marketplace/acme").exists(),
            "自愈新 clone 必须移除"
        );
        assert_eq!(
            fs::read(ext_dir.join("OLD-SENTINEL")).unwrap(),
            b"old-ext",
            "旧外部 plugin 树必须还原"
        );
        assert!(!ext_dir.join(".git").exists(), "不得保留新 clone");
        let known_after = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .expect("既有账本条目保留");
        assert_eq!(
            known_after, known_before,
            "失败必须回滚 claim 写入的 autoUpdate=true（恢复 claim 前快照）"
        );
        assert_eq!(fs::read(outside.join("KEEP")).unwrap(), b"KEEP");
        let trash = home.join("marketplace/.trash");
        assert!(!trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none());
    }

    /// #325 七次复审 🔴1：refresh ff 路径先替换外部 Git plugin tree，后续 plugin guard failure →
    /// 外部旧树还原、catalog HEAD/内容/registry/账本全部还原，状态 Failed。
    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_marketplaces_guard_failure_restores_external_tree_ff_325() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let outside = tmp.path().join("outside-skills");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("KEEP"), b"KEEP").unwrap();
        let repo = tmp.path().join("repo");
        write_acme_manifest_repo(&repo, json!([git_marketplace_entry(&plugin_url)]));
        std::fs::write(repo.join("catalog-version.txt"), b"v1").unwrap();
        git(&["init", "-q"], &repo);
        commit_repo_all(&repo, "init");
        let url = format!("file://{}", repo.display());
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let clone = home.join("marketplace/acme");
        let old_head = rev_parse(&clone, "HEAD");
        let ext_dir = home.join("marketplace/.plugins/acme/audit");
        std::fs::write(ext_dir.join("OLD-SENTINEL"), b"old-ext").unwrap();
        let known_before = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();

        attach_evil_local_plugin(&repo, &outside);
        write_acme_manifest_repo(
            &repo,
            json!([git_marketplace_entry(&plugin_url), evil_marketplace_entry()]),
        );
        std::fs::write(repo.join("catalog-version.txt"), b"v2").unwrap();
        commit_repo_all(&repo, "v2");

        let rows = refresh_marketplaces(&mut registry, &home, Some(&env), "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RefreshStatus::Failed, "{rows:?}");
        assert_eq!(rev_parse(&clone, "HEAD"), old_head, "ff 必须回滚到旧 HEAD");
        assert_eq!(
            std::fs::read_to_string(clone.join("catalog-version.txt")).unwrap(),
            "v1"
        );
        assert_eq!(
            fs::read(ext_dir.join("OLD-SENTINEL")).unwrap(),
            b"old-ext",
            "外部旧 plugin 树必须还原"
        );
        assert!(registry.contains("audit:code-review"), "registry 快照恢复");
        assert_eq!(
            load_known_marketplaces(Some(&home), Some(&env))
                .account
                .marketplaces
                .get("acme")
                .cloned()
                .unwrap(),
            known_before
        );
        assert_eq!(fs::read(outside.join("KEEP")).unwrap(), b"KEEP");
        let trash = home.join("marketplace/.trash");
        assert!(!trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none());
    }

    /// #325 七次复审 🔴1：refresh staged swap 路径先把旧 catalog 换入 trash，再替换外部 Git plugin
    /// tree，后续 plugin guard failure → 外部旧树/catalog/旧 registry/账本全部还原，状态 Failed。
    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_marketplaces_guard_failure_restores_external_tree_swap_325() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let old_clone = home.join("marketplace/acme");
        std::fs::create_dir_all(old_clone.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            old_clone.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        std::fs::write(old_clone.join("OLD-CATALOG"), b"old-catalog").unwrap();
        let ext_dir = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(ext_dir.join("OLD-SENTINEL"), b"old-ext").unwrap();
        let plugin_url = build_git_plugin_repo(&tmp.path().join("plugin-repo"));
        let outside = tmp.path().join("outside-skills");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("KEEP"), b"KEEP").unwrap();
        let repo = tmp.path().join("repo");
        attach_evil_local_plugin(&repo, &outside);
        write_acme_manifest_repo(
            &repo,
            json!([git_marketplace_entry(&plugin_url), evil_marketplace_entry()]),
        );
        std::fs::write(repo.join("catalog-version.txt"), b"v2").unwrap();
        git(&["init", "-q"], &repo);
        commit_repo_all(&repo, "v2");
        let url = format!("file://{}", repo.display());
        let env = test_env(&home);
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        let known_before = load_known_marketplaces(Some(&home), Some(&env))
            .account
            .marketplaces
            .get("acme")
            .cloned()
            .unwrap();
        let mut registry = SkillRegistry::new();
        registry.register(smcp::A2CSkillRef {
            name: "sentinel:skill".to_string(),
            source: "marketplace:other".to_string(),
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

        let rows = refresh_marketplaces(&mut registry, &home, Some(&env), "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RefreshStatus::Failed, "{rows:?}");
        assert_eq!(
            fs::read(old_clone.join("OLD-CATALOG")).unwrap(),
            b"old-catalog",
            "旧 catalog 必须从 trash 还原"
        );
        assert!(old_clone.join(".tfrobot-plugin/marketplace.json").is_file());
        assert_eq!(
            fs::read(ext_dir.join("OLD-SENTINEL")).unwrap(),
            b"old-ext",
            "外部旧 plugin 树必须还原"
        );
        assert!(!ext_dir.join(".git").exists());
        assert!(registry.contains("sentinel:skill"));
        assert_eq!(registry.all_refs().len(), 1, "registry 必须恢复快照");
        assert_eq!(
            load_known_marketplaces(Some(&home), Some(&env))
                .account
                .marketplaces
                .get("acme")
                .cloned()
                .unwrap(),
            known_before
        );
        let trash = home.join("marketplace/.trash");
        assert!(!trash.exists() || std::fs::read_dir(&trash).unwrap().next().is_none());
    }

    /// #325 七次复审 🟡6：no_clone add 清单 plugins 缺失/非数组 → ManifestUnreadable，不写账本。
    #[tokio::test]
    async fn add_no_clone_rejects_missing_or_nonarray_plugins_manifest_325() {
        for (case, content) in [
            ("missing", r#"{"name":"acme"}"#),
            ("nonarray", r#"{"name":"acme","plugins":{}}"#),
        ] {
            let tmp = tempdir().unwrap();
            let home = tmp.path().join("home");
            let catalog = marketplace_skill_dir(&home, "acme", &[]);
            std::fs::create_dir_all(catalog.join(".tfrobot-plugin")).unwrap();
            std::fs::write(catalog.join(".tfrobot-plugin/marketplace.json"), content).unwrap();
            let env = test_env(&home);
            let mut registry = SkillRegistry::new();
            let err = add_marketplace(
                &mut registry,
                &home,
                Some(&env),
                "https://example.com/acme.git",
                AddMarketplaceParams {
                    name: Some("acme"),
                    no_clone: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    GovernanceError::Validation(MarketplaceStageError::ManifestUnreadable)
                ),
                "{case}: {err:?}"
            );
            assert!(
                !marketplace_name_taken(&home, Some(&env), "acme"),
                "{case}: 不得写账本"
            );
        }
    }

    /// #325 七次复审 🟡15：上游 manifest 变 symlink → refresh 判 Failed + manifest_path_unsafe（非 Unchanged），
    /// 旧 clone 保留。
    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_marketplaces_manifest_symlink_reports_path_unsafe_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo = tmp.path().join("repo");
        write_acme_manifest_repo(&repo, json!([]));
        git(&["init", "-q"], &repo);
        commit_repo_all(&repo, "init");
        let url = format!("file://{}", repo.display());
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let clone = home.join("marketplace/acme");
        let old_head = rev_parse(&clone, "HEAD");
        let outside = tmp.path().join("outside-manifest.json");
        std::fs::write(&outside, r#"{"name":"acme","plugins":[]}"#).unwrap();
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        std::fs::remove_file(&manifest).unwrap();
        symlink(&outside, &manifest).unwrap();
        commit_repo_all(&repo, "manifest-symlink");

        let rows = refresh_marketplaces(&mut registry, &home, Some(&env), "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RefreshStatus::Failed, "{rows:?}");
        assert_eq!(
            rows[0].diagnostic.as_ref().expect("diagnostic").code,
            RefreshDiagnosticCode::ManifestPathUnsafe
        );
        assert_eq!(rev_parse(&clone, "HEAD"), old_head, "旧 clone 必须保留");
        assert!(read_marketplace_manifest(&clone).is_ok());
    }

    /// #325 七次复审 🟡15：上游 manifest plugins 非数组 → refresh 判 Rejected +
    /// manifest_structure_invalid（独立于内容损坏的 unchanged），旧 clone 保留。
    #[tokio::test]
    async fn refresh_marketplaces_plugins_nonarray_reports_structure_invalid_325() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo = tmp.path().join("repo");
        write_acme_manifest_repo(&repo, json!([]));
        git(&["init", "-q"], &repo);
        commit_repo_all(&repo, "init");
        let url = format!("file://{}", repo.display());
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let clone = home.join("marketplace/acme");
        let old_head = rev_parse(&clone, "HEAD");
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":{}}"#,
        )
        .unwrap();
        commit_repo_all(&repo, "plugins-nonarray");

        let rows = refresh_marketplaces(&mut registry, &home, Some(&env), "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RefreshStatus::Rejected, "{rows:?}");
        assert_eq!(
            rows[0].diagnostic.as_ref().expect("diagnostic").code,
            RefreshDiagnosticCode::ManifestStructureInvalid
        );
        assert_eq!(rev_parse(&clone, "HEAD"), old_head, "旧 clone 必须保留");
        let manifest = read_marketplace_manifest(&clone).unwrap();
        assert!(manifest.get("plugins").is_some_and(Value::is_array));
    }

    /// #325 八次复审 🟡7：上游把 `.tfrobot-plugin` 目录换成 symlink → commit 清单读取按 tree entry
    /// mode 识别为路径不安全（Failed + manifest_path_unsafe），不得误归 Rejected/manifest_name_missing。
    #[cfg(unix)]
    #[tokio::test]
    async fn refresh_marketplaces_manifest_ancestor_symlink_reports_path_unsafe_325() {
        use std::os::unix::fs::symlink;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo = tmp.path().join("repo");
        write_acme_manifest_repo(&repo, json!([]));
        git(&["init", "-q"], &repo);
        commit_repo_all(&repo, "init");
        let url = format!("file://{}", repo.display());
        let env = test_env(&home);
        let mut registry = SkillRegistry::new();
        add_marketplace(
            &mut registry,
            &home,
            Some(&env),
            &url,
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let clone = home.join("marketplace/acme");
        let old_head = rev_parse(&clone, "HEAD");
        let outside = tmp.path().join("outside-manifest-dir");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        std::fs::remove_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        symlink(&outside, repo.join(".tfrobot-plugin")).unwrap();
        commit_repo_all(&repo, "ancestor-symlink");

        let rows = refresh_marketplaces(&mut registry, &home, Some(&env), "all").await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RefreshStatus::Failed, "{rows:?}");
        assert_eq!(
            rows[0].diagnostic.as_ref().expect("diagnostic").code,
            RefreshDiagnosticCode::ManifestPathUnsafe
        );
        assert_eq!(rev_parse(&clone, "HEAD"), old_head, "旧 clone 必须保留");
        assert!(read_marketplace_manifest(&clone).is_ok());
    }
    /// #326 七轮 🔴2：`marketplace add` staged swap 遇既有非 git 非空目录必须 fail-closed 保留内容。
    #[tokio::test]
    async fn add_over_existing_non_git_nonempty_dir_fails_closed_preserves_files_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let existing = home.join("marketplace/acme");
        std::fs::create_dir_all(&existing).unwrap();
        let sentinel = existing.join("USER-KEEP.txt");
        std::fs::write(&sentinel, b"important user content").unwrap();
        let mut registry = SkillRegistry::new();
        let env = test_env(home);
        let err = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            src["url"].as_str().unwrap(),
            AddMarketplaceParams {
                name: Some("acme"),
                ..Default::default()
            },
        )
        .await
        .expect_err("non-git non-empty existing catalog must fail closed");
        assert!(
            matches!(err, GovernanceError::Validation(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"important user content",
            "用户内容必须保留"
        );
        assert!(
            !existing.join(".tfrobot-plugin/marketplace.json").exists(),
            "不得半写入/替换既有目录"
        );
        assert!(
            !home.join("marketplace/.trash").exists()
                || std::fs::read_dir(home.join("marketplace/.trash"))
                    .map(|mut rd| rd.next().is_none())
                    .unwrap_or(true),
            "fail-closed 不应留下 trash 副本"
        );
        assert!(registry.is_empty());
        assert!(load_known_marketplaces(Some(home), Some(&env))
            .account
            .marketplaces
            .is_empty());
    }
    /// #326 八轮 🔴1：原生 lifecycle add/refresh/remove 入口 strict preflight——corrupt known/intent/ledger
    /// 一律 fail-closed、零写入、字节不变、无备份。
    #[tokio::test]
    async fn lifecycle_entries_corrupt_state_strict_zero_write_326() {
        for filename in [
            "known_marketplaces.json",
            "installed_plugins_intent.json",
            "installed_plugins.json",
        ] {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let target = home.join(filename);
            let corrupt = b"{ definitely not valid json";
            fs::write(&target, corrupt).unwrap();
            let mut registry = SkillRegistry::new();

            let err = add_marketplace(
                &mut registry,
                home,
                None,
                "https://example.com/acme.git",
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, GovernanceError::Store(_)),
                "{filename}: {err:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);

            let rows = refresh_marketplaces(&mut registry, home, None, "all").await;
            assert_eq!(rows.len(), 1, "{filename}: {rows:?}");
            assert_eq!(rows[0].status, RefreshStatus::Failed, "{filename}");
            assert_eq!(
                rows[0].diagnostic.as_ref().expect("diagnostic").code,
                RefreshDiagnosticCode::GovernanceStateUnreadable,
                "{filename}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);

            let err = remove_marketplace(
                &mut registry,
                home,
                None,
                "acme",
                RemoveMarketplaceParams::default(),
                &std::collections::HashSet::new(),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, GovernanceError::Store(_)),
                "{filename}: {err:?}"
            );
            assert_eq!(fs::read(&target).unwrap(), corrupt);
            let names: Vec<String> = fs::read_dir(home)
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

    /// #326 八轮 🟡7：幂等 add 对既有空目录走 staged swap 自愈；非 git 非空目录 fail-closed 保留内容。
    #[tokio::test]
    async fn add_idempotent_empty_and_non_git_dirs_health_gate_326() {
        // empty dir self-heal
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let repo = dir.path().join("repo");
            let src = build_repo(&repo, "acme");
            let url = src["url"].as_str().unwrap().to_string();
            let source = json!({"type": "git", "url": url});
            update_known_marketplaces(
                |f| {
                    f.account.marketplaces.insert(
                        "acme".to_string(),
                        KnownMarketplaceEntry {
                            manifest_name_baseline: Some("acme".to_string()),
                            source: source.clone(),
                            extra: Map::new(),
                        },
                    );
                },
                Some(home),
                None,
            )
            .unwrap();
            fs::create_dir_all(home.join("marketplace/acme")).unwrap();
            let mut registry = SkillRegistry::new();
            let env = test_env(home);
            let outcome = add_marketplace(
                &mut registry,
                home,
                Some(&env),
                &url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .expect("empty existing dir should self-heal");
            assert!(outcome.changed && !outcome.created, "{outcome:?}");
            assert!(home
                .join("marketplace/acme/.tfrobot-plugin/marketplace.json")
                .is_file());
            assert!(registry.contains("audit:code-review"));
        }
        // non-git nonempty dir fail-closed preserve
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let repo = dir.path().join("repo");
            let src = build_repo(&repo, "acme");
            let url = src["url"].as_str().unwrap().to_string();
            let source = json!({"type": "git", "url": url});
            update_known_marketplaces(
                |f| {
                    f.account.marketplaces.insert(
                        "acme".to_string(),
                        KnownMarketplaceEntry {
                            manifest_name_baseline: Some("acme".to_string()),
                            source: source.clone(),
                            extra: Map::new(),
                        },
                    );
                },
                Some(home),
                None,
            )
            .unwrap();
            let existing = home.join("marketplace/acme");
            fs::create_dir_all(&existing).unwrap();
            fs::write(existing.join("USER-KEEP.txt"), b"important user content").unwrap();
            let mut registry = SkillRegistry::new();
            let env = test_env(home);
            let err = add_marketplace(
                &mut registry,
                home,
                Some(&env),
                &url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .expect_err("non-git nonempty existing dir must fail closed");
            assert!(
                matches!(
                    err,
                    GovernanceError::Validation(MarketplaceStageError::SwapTargetUnmanaged { .. })
                ),
                "{err:?}"
            );
            assert_eq!(
                fs::read(existing.join("USER-KEEP.txt")).unwrap(),
                b"important user content"
            );
            assert!(!existing.join(".tfrobot-plugin/marketplace.json").exists());
            assert!(registry.is_empty());
            assert!(load_known_marketplaces(Some(home), Some(&env))
                .account
                .marketplaces
                .contains_key("acme"));
        }
    }

    /// #326 八轮 🔴2：refresh 遇无关 git 仓（origin 不匹配）→ Failed + WorkDirUnmanaged 诊断，旧树保留。
    #[tokio::test]
    async fn refresh_unmanaged_git_repo_reports_diagnostic_and_preserves_tree_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        let existing = home.join("marketplace/acme");
        fs::create_dir_all(&existing).unwrap();
        git(&["init", "-q"], &existing);
        git(
            &["remote", "add", "origin", "https://example.com/other.git"],
            &existing,
        );
        fs::write(existing.join("KEEP-ME.txt"), b"keep").unwrap();
        let mut registry = SkillRegistry::new();
        let rows = refresh_marketplaces(&mut registry, home, None, "all").await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].status, RefreshStatus::Failed, "{rows:?}");
        let diag = rows[0].diagnostic.as_ref().expect("diagnostic");
        assert_eq!(diag.code, RefreshDiagnosticCode::WorkDirUnmanaged);
        assert!(
            diag.message.contains("managed git clone"),
            "{}",
            diag.message
        );
        assert_eq!(fs::read(existing.join("KEEP-ME.txt")).unwrap(), b"keep");
        assert!(fs::read_dir(existing)
            .unwrap()
            .any(|e| e.unwrap().file_name() == "KEEP-ME.txt"));
    }
    /// #326 九轮 🟡8：known 缺失但目录已有同源健康 clone（含用户未跟踪文件/本地提交）时 add 复用并登记，
    /// 不 swap/discard；本地提交与用户文件保持。
    #[tokio::test]
    async fn add_inserted_reuses_existing_managed_clone_preserving_local_changes_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        let final_dir = home.join("marketplace/acme");
        fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, final_dir.to_str().unwrap()], home);
        fs::write(final_dir.join("LOCAL-COMMIT.txt"), b"local commit").unwrap();
        git(&["add", "-A"], &final_dir);
        git(&["commit", "-qm", "local change"], &final_dir);
        fs::write(final_dir.join("USER-KEEP.txt"), b"important user content").unwrap();
        let head_before = rev_parse(&final_dir, "HEAD");

        let mut registry = SkillRegistry::new();
        let outcome = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("existing managed same-source clone should be reused");
        assert!(
            outcome.changed && outcome.created && outcome.reused_existing,
            "{outcome:?}"
        );
        assert_eq!(rev_parse(&final_dir, "HEAD"), head_before);
        assert_eq!(
            fs::read(final_dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content",
            "未跟踪用户文件必须保留"
        );
        assert_eq!(
            fs::read(final_dir.join("LOCAL-COMMIT.txt")).unwrap(),
            b"local commit",
            "本地提交内容必须保留"
        );
        assert!(registry.contains("audit:code-review"));
        assert!(
            load_known_marketplaces_strict(Some(home), Some(&env))
                .unwrap()
                .account
                .marketplaces
                .contains_key("acme"),
            "复用路径仍须登记 known_marketplaces"
        );
    }

    /// #326 十轮 🟡4：known 缺失 + 既有同源健康 clone，同时 installedPlugins 存在 `<plugin>@<name>`
    /// 引用——复用既有绑定（origin+清单名已证）应豁免引用守卫并成功登记，不误报 MarketplaceNameReferenced。
    #[tokio::test]
    async fn add_reuses_existing_same_source_clone_with_installed_reference_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        let final_dir = home.join("marketplace/acme");
        fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, final_dir.to_str().unwrap()], home);
        fs::write(final_dir.join("USER-KEEP.txt"), b"important user content").unwrap();
        let head_before = rev_parse(&final_dir, "HEAD");
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@acme".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();

        let mut registry = SkillRegistry::new();
        let outcome = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("same-source healthy existing clone should be reused despite intent reference");
        assert!(
            outcome.changed && outcome.created && outcome.reused_existing,
            "{outcome:?}"
        );
        assert_eq!(rev_parse(&final_dir, "HEAD"), head_before);
        assert_eq!(
            fs::read(final_dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content"
        );
        assert!(registry.contains("audit:code-review"));
        assert!(
            load_installed_plugins_intent_strict(Some(home), Some(&env))
                .unwrap()
                .account
                .installed_plugins
                .contains("audit@acme"),
            "既有安装意图引用不得被改写/删除"
        );
        assert!(load_known_marketplaces_strict(Some(home), Some(&env))
            .unwrap()
            .account
            .marketplaces
            .contains_key("acme"));
    }

    /// #326 十轮 🟡5：复用本地同源 clone **先于任何上游 clone**——上游源不可用（删除）时 add 仍成功
    /// （零 clone），且重复 add 幂等同样不触网。
    #[tokio::test]
    async fn add_reuses_local_clone_without_cloning_when_upstream_unavailable_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        let final_dir = home.join("marketplace/acme");
        fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, final_dir.to_str().unwrap()], home);
        fs::write(final_dir.join("LOCAL-COMMIT.txt"), b"local commit").unwrap();
        git(&["add", "-A"], &final_dir);
        git(&["commit", "-qm", "local change"], &final_dir);
        fs::write(final_dir.join("USER-KEEP.txt"), b"important user content").unwrap();
        let head_before = rev_parse(&final_dir, "HEAD");
        // 上游 source 不可达：若实现仍先 prepare clone，则本用例会 CloneFailed。
        fs::remove_dir_all(&repo).unwrap();

        let mut registry = SkillRegistry::new();
        let outcome = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("local same-source clone must be reused without touching upstream");
        assert!(
            outcome.changed && outcome.created && outcome.reused_existing,
            "{outcome:?}"
        );
        assert_eq!(rev_parse(&final_dir, "HEAD"), head_before);
        assert_eq!(
            fs::read(final_dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content"
        );
        assert_eq!(
            fs::read(final_dir.join("LOCAL-COMMIT.txt")).unwrap(),
            b"local commit"
        );
        assert!(registry.contains("audit:code-review"));

        let mut registry2 = SkillRegistry::new();
        let again = add_marketplace(
            &mut registry2,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("idempotent add must also reuse healthy local clone without cloning");
        assert!(
            !again.changed && !again.created && !again.reused_existing,
            "{again:?}"
        );
        assert_eq!(rev_parse(&final_dir, "HEAD"), head_before);
    }

    /// #326 十轮 🟡8：非破坏性复用校验接受合法 git worktree（`.git` regular gitfile）；
    /// add 复用/幂等 add 均复用而不 swap/改写 worktree 外部 gitdir，用户文件保留。
    #[tokio::test]
    async fn add_worktree_clone_reuse_and_idempotent_accepts_gitfile_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        git(&["remote", "add", "origin", &url], &repo);
        let final_dir = home.join("marketplace/acme");
        fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
        git(
            &["worktree", "add", "-q", final_dir.to_str().unwrap()],
            &repo,
        );
        assert!(
            final_dir.join(".git").is_file(),
            "worktree must carry regular gitfile"
        );
        fs::write(final_dir.join("USER-KEEP.txt"), b"important user content").unwrap();
        let head_before = rev_parse(&final_dir, "HEAD");

        let mut registry = SkillRegistry::new();
        let outcome = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("known-missing worktree clone should be reused non-destructively");
        assert!(
            outcome.changed && outcome.created && outcome.reused_existing,
            "{outcome:?}"
        );
        assert!(
            final_dir.join(".git").is_file(),
            "worktree gitfile untouched"
        );
        assert_eq!(
            fs::read(final_dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content"
        );

        let mut registry2 = SkillRegistry::new();
        let again = add_marketplace(
            &mut registry2,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("idempotent add must accept legal worktree clone");
        assert!(!again.changed && !again.created, "{again:?}");
        assert!(
            final_dir.join(".git").is_file(),
            "worktree gitfile still untouched"
        );
        assert_eq!(rev_parse(&final_dir, "HEAD"), head_before);
        assert_eq!(
            fs::read(final_dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content"
        );
    }

    /// #326 十轮 🟡10：复用分支遇到**可读但改名**的既有清单 → ManifestNameChanged（非 Unreadable），
    /// 回滚本次 known 注册、保留旧目录与用户文件。
    #[tokio::test]
    async fn add_reuse_readable_manifest_name_mismatch_returns_name_changed_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        let final_dir = home.join("marketplace/acme");
        fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, final_dir.to_str().unwrap()], home);
        let manifest_path = final_dir.join(".tfrobot-plugin/marketplace.json");
        let mut manifest: Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest["name"] = json!("acme-renamed");
        fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        fs::write(final_dir.join("USER-KEEP.txt"), b"important user content").unwrap();

        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect_err("readable renamed manifest on reuse path must fail closed");
        match err {
            GovernanceError::Validation(MarketplaceStageError::ManifestNameChanged {
                marketplace,
                baseline,
                incoming,
            }) => {
                assert_eq!(marketplace, "acme");
                assert_eq!(baseline, "acme");
                assert_eq!(incoming, "acme-renamed");
            }
            other => panic!("expected ManifestNameChanged, got {other:?}"),
        }
        assert_eq!(
            fs::read(final_dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&manifest_path).unwrap()).unwrap()
                ["name"],
            json!("acme-renamed"),
            "既有清单内容不得被改写"
        );
        assert!(registry.is_empty());
        assert!(
            !load_known_marketplaces_strict(Some(home), Some(&env))
                .unwrap()
                .account
                .marketplaces
                .contains_key("acme"),
            "失败须回滚本次 known 注册"
        );
    }

    /// #326 十一轮 🟡6：known 已有同源注册名时优先按 known 指向的目录判定（幂等优先），
    /// 不被字典序更小的另一同源孤立目录抢先导致 SourceAlreadyRegistered。
    #[tokio::test]
    async fn add_idempotent_prefers_known_same_source_over_orphan_local_dir_326() {
        for zeta_exists in [true, false] {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            let repo = dir.path().join("repo");
            let src = build_repo(&repo, "zeta");
            let url = src["url"].as_str().unwrap().to_string();
            fs::create_dir_all(home.join("marketplace")).unwrap();
            if zeta_exists {
                git(
                    &[
                        "clone",
                        "-q",
                        &url,
                        home.join("marketplace/zeta").to_str().unwrap(),
                    ],
                    home,
                );
            }
            // 同源孤立目录 alpha（字面序 < zeta）；若扫描先选中会触发 SourceAlreadyRegistered。
            let alpha = home.join("marketplace/alpha");
            git(&["clone", "-q", &url, alpha.to_str().unwrap()], home);
            let alpha_manifest = alpha.join(".tfrobot-plugin/marketplace.json");
            let mut m: Value =
                serde_json::from_str(&fs::read_to_string(&alpha_manifest).unwrap()).unwrap();
            m["name"] = json!("alpha");
            fs::write(&alpha_manifest, serde_json::to_string(&m).unwrap()).unwrap();
            git(&["add", "-A"], &alpha);
            git(&["commit", "-qm", "rename alpha"], &alpha);
            update_known_marketplaces(
                {
                    let source = src.clone();
                    move |f| {
                        f.account.marketplaces.insert(
                            "zeta".to_string(),
                            KnownMarketplaceEntry {
                                manifest_name_baseline: Some("zeta".to_string()),
                                source,
                                extra: Map::new(),
                            },
                        );
                    }
                },
                Some(home),
                Some(&env),
            )
            .unwrap();

            let mut registry = SkillRegistry::new();
            let outcome = add_marketplace(
                &mut registry,
                home,
                Some(&env),
                &url,
                AddMarketplaceParams::default(),
            )
            .await
            .expect("known same-source entry must be selected instead of orphan alpha");
            if zeta_exists {
                assert!(
                    !outcome.changed && !outcome.created && !outcome.reused_existing,
                    "{outcome:?}"
                );
            } else {
                assert!(
                    outcome.changed && !outcome.created && !outcome.reused_existing,
                    "{outcome:?}"
                );
                assert!(
                    home.join("marketplace/zeta").is_dir(),
                    "known zeta self-healed"
                );
            }
            assert!(
                serde_json::from_str::<Value>(&fs::read_to_string(&alpha_manifest).unwrap())
                    .unwrap()["name"]
                    == json!("alpha"),
                "orphan alpha directory manifest must remain untouched"
            );
            assert!(
                load_known_marketplaces_strict(Some(home), Some(&env))
                    .unwrap()
                    .account
                    .marketplaces
                    .contains_key("zeta"),
                "known registration remains zeta"
            );
        }
    }

    /// #326 十一轮 🟡5：`--name`/known 目标本地终态错误直接返回 Validation 身份/路径错误，
    /// 不回退 clone 报 CloneFailed。
    #[tokio::test]
    async fn add_probe_terminal_local_errors_propagate_validation_326() {
        // renamed same-source clone（source 离线）。
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            let repo = dir.path().join("repo");
            let src = build_repo(&repo, "acme");
            let url = src["url"].as_str().unwrap().to_string();
            let final_dir = home.join("marketplace/acme");
            fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
            git(&["clone", "-q", &url, final_dir.to_str().unwrap()], home);
            let manifest_path = final_dir.join(".tfrobot-plugin/marketplace.json");
            let mut manifest: Value =
                serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
            manifest["name"] = json!("acme-renamed");
            fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
            fs::remove_dir_all(&repo).unwrap();
            let mut registry = SkillRegistry::new();
            let err = add_marketplace(
                &mut registry,
                home,
                Some(&env),
                &url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .expect_err("renamed local clone must propagate ManifestNameChanged");
            assert!(
                matches!(
                    err,
                    GovernanceError::Validation(MarketplaceStageError::ManifestNameChanged { .. })
                ),
                "{err:?}"
            );
            assert!(final_dir.is_dir());
        }
        // non-git non-empty dir。
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            let existing = home.join("marketplace/acme");
            fs::create_dir_all(&existing).unwrap();
            fs::write(existing.join("USER-KEEP.txt"), b"keep").unwrap();
            let missing_url = format!("file://{}", dir.path().join("missing").display());
            let mut registry = SkillRegistry::new();
            let err = add_marketplace(
                &mut registry,
                home,
                Some(&env),
                &missing_url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .expect_err("non-git non-empty dir must propagate unmanaged error");
            assert!(
                matches!(
                    err,
                    GovernanceError::Validation(MarketplaceStageError::SwapTargetUnmanaged { .. })
                ),
                "{err:?}"
            );
            assert_eq!(fs::read(existing.join("USER-KEEP.txt")).unwrap(), b"keep");
        }
        // symlink final_dir。
        #[cfg(unix)]
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            fs::create_dir_all(home.join("marketplace")).unwrap();
            let outside = dir.path().join("outside");
            fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, home.join("marketplace/acme")).unwrap();
            let missing_url = format!("file://{}", dir.path().join("missing").display());
            let mut registry = SkillRegistry::new();
            let err = add_marketplace(
                &mut registry,
                home,
                Some(&env),
                &missing_url,
                AddMarketplaceParams {
                    name: Some("acme"),
                    ..Default::default()
                },
            )
            .await
            .expect_err("symlink final dir must propagate WorkDirIo");
            assert!(
                matches!(
                    err,
                    GovernanceError::Validation(MarketplaceStageError::WorkDirIo { .. })
                ),
                "{err:?}"
            );
        }
    }

    /// #326 九轮 🟡13：broken symlink final_dir 在 refresh/add 均 fail-closed，symlink 与盘外目标不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn broken_symlink_final_dir_refresh_and_add_fail_closed_326() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let missing_target = dir.path().join("missing-target");
        let link = home.join("marketplace/acme");
        symlink(&missing_target, &link).unwrap();

        let mut registry = SkillRegistry::new();
        let err = add_marketplace(
            &mut registry,
            home,
            None,
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect_err("broken symlink final dir must fail closed on add");
        assert!(matches!(err, GovernanceError::Validation(_)), "{err:?}");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "broken symlink 必须保留"
        );
        assert!(!missing_target.exists());
        assert!(registry.is_empty());

        update_known_marketplaces(
            move |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        let names_before: Vec<String> = fs::read_dir(home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let rows = refresh_marketplaces(&mut registry, home, None, "all").await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].status, RefreshStatus::Failed, "{rows:?}");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "broken symlink 必须保留"
        );
        assert!(!missing_target.exists());
        let names_after: Vec<String> = fs::read_dir(home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names_after, names_before, "refresh 不得新增文件/备份");
    }

    /// #326 十二轮 🔴1：known 同源目标的本地清单终态错误（改名/字段缺失/文件缺失/损坏）在源在线与离线
    /// 都必须直接返回 validation（退出码 1）：不得回退 clone 报 CloneFailed，也不得以 git-only 幂等成功
    /// 掩盖损坏/改名清单；既有目录与清单原样保留、零克隆/零注册。
    #[tokio::test]
    async fn add_known_same_source_terminal_manifest_errors_online_offline_326() {
        for offline in [false, true] {
            for case in ["renamed", "missing-name", "deleted", "corrupt"] {
                let dir = tempdir().unwrap();
                let home = dir.path();
                let env = test_env(home);
                let repo = dir.path().join("repo");
                let src = build_repo(&repo, "acme");
                let url = src["url"].as_str().unwrap().to_string();
                let final_dir = home.join("marketplace/acme");
                fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
                git(&["clone", "-q", &url, final_dir.to_str().unwrap()], home);
                update_known_marketplaces(
                    {
                        let source = src.clone();
                        move |f| {
                            f.account.marketplaces.insert(
                                "acme".to_string(),
                                KnownMarketplaceEntry {
                                    manifest_name_baseline: Some("acme".to_string()),
                                    source,
                                    extra: Map::new(),
                                },
                            );
                        }
                    },
                    Some(home),
                    Some(&env),
                )
                .unwrap();
                let manifest_path = final_dir.join(".tfrobot-plugin/marketplace.json");
                let mutated = match case {
                    "renamed" => {
                        let mut m: Value =
                            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap())
                                .unwrap();
                        m["name"] = json!("acme-renamed");
                        let text = serde_json::to_string(&m).unwrap();
                        fs::write(&manifest_path, &text).unwrap();
                        Some(text)
                    }
                    "missing-name" => {
                        let mut m: Value =
                            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap())
                                .unwrap();
                        m.as_object_mut().unwrap().remove("name");
                        let text = serde_json::to_string(&m).unwrap();
                        fs::write(&manifest_path, &text).unwrap();
                        Some(text)
                    }
                    "deleted" => {
                        fs::remove_file(&manifest_path).unwrap();
                        None
                    }
                    _ => {
                        let text = "{ not valid json".to_string();
                        fs::write(&manifest_path, &text).unwrap();
                        Some(text)
                    }
                };
                if offline {
                    fs::remove_dir_all(&repo).unwrap();
                }
                let mut registry = SkillRegistry::new();
                let err = add_marketplace(
                    &mut registry,
                    home,
                    Some(&env),
                    &url,
                    AddMarketplaceParams::default(),
                )
                .await
                .expect_err("known terminal local manifest error must propagate");
                match (case, err) {
                    (
                        "renamed",
                        GovernanceError::Validation(MarketplaceStageError::ManifestNameChanged {
                            marketplace,
                            baseline,
                            incoming,
                        }),
                    ) => {
                        assert_eq!(marketplace, "acme");
                        assert_eq!(baseline, "acme");
                        assert_eq!(incoming, "acme-renamed");
                    }
                    (
                        "missing-name",
                        GovernanceError::Validation(MarketplaceStageError::ManifestNameMissing),
                    ) => {}
                    (
                        "deleted" | "corrupt",
                        GovernanceError::Validation(MarketplaceStageError::ManifestUnreadable),
                    ) => {}
                    (case, other) => {
                        panic!("offline={offline} case={case}: unexpected error {other:?}")
                    }
                }
                assert!(registry.is_empty(), "offline={offline} case={case}");
                assert!(
                    load_known_marketplaces_strict(Some(home), Some(&env))
                        .unwrap()
                        .account
                        .marketplaces
                        .get("acme")
                        .is_some_and(|e| e.manifest_name_baseline.as_deref() == Some("acme")),
                    "offline={offline} case={case}: known unchanged"
                );
                if let Some(text) = mutated {
                    assert_eq!(
                        fs::read_to_string(&manifest_path).unwrap(),
                        text,
                        "offline={offline} case={case}: mutated manifest preserved"
                    );
                } else {
                    assert!(!manifest_path.exists());
                }
                assert!(final_dir.is_dir());
                assert!(
                    !home.join("marketplace/.staging").exists(),
                    "offline={offline} case={case}: no staging residue"
                );
            }
        }
    }

    /// #326 十二轮 🟡12：known 有多个同源注册条目时按序探测——首目录缺失继续下一个健康 clone，
    /// 离线 add 不再退化为 CloneFailed。
    #[tokio::test]
    async fn add_probes_all_same_source_known_targets_in_order_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "zeta");
        let url = src["url"].as_str().unwrap().to_string();
        let zeta_dir = home.join("marketplace/zeta");
        fs::create_dir_all(zeta_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, zeta_dir.to_str().unwrap()], home);
        // 离线：删除上游，若探测未继续到健康 zeta 则会 CloneFailed。
        fs::remove_dir_all(&repo).unwrap();
        update_known_marketplaces(
            {
                let source = src.clone();
                move |f| {
                    for name in ["alpha", "zeta"] {
                        f.account.marketplaces.insert(
                            name.to_string(),
                            KnownMarketplaceEntry {
                                manifest_name_baseline: Some(name.to_string()),
                                source: source.clone(),
                                extra: Map::new(),
                            },
                        );
                    }
                }
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        let mut registry = SkillRegistry::new();
        let outcome = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("second healthy same-source known target must be reused offline");
        assert!(
            !outcome.changed && !outcome.created && !outcome.reused_existing,
            "{outcome:?}"
        );
        assert_eq!(
            outcome.name, "zeta",
            "probe must continue from missing alpha to healthy zeta"
        );
        assert!(!home.join("marketplace/alpha").exists());
        assert!(home.join("marketplace/zeta").is_dir());
        assert!(!home.join("marketplace/.staging").exists());
    }

    /// #326 十二轮 🟡8：候选探测已证明托管同源+清单名匹配后 Inserted 复用路径不再重复
    /// root/origin 探测（remote get-url 仅一次、show-toplevel 仅 probe + materialize 各一次）。
    #[cfg(unix)]
    #[tokio::test]
    async fn add_reuse_inserted_single_probe_git_call_count_326() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let repo = dir.path().join("repo");
        let src = build_repo(&repo, "acme");
        let url = src["url"].as_str().unwrap().to_string();
        let final_dir = home.join("marketplace/acme");
        fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url, final_dir.to_str().unwrap()], home);

        let real_git = String::from_utf8(
            std::process::Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let real_git = real_git.trim().to_string();
        let fakebin = dir.path().join("fakebin");
        fs::create_dir_all(&fakebin).unwrap();
        let shim = fakebin.join("git");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GIT_CALL_LOG\"\nexec '{real_git}' \"$@\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.path().join("git.log");
        let mut env = test_env(home);
        env.insert(
            "PATH".to_string(),
            format!(
                "{}:{}",
                fakebin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        env.insert(
            "GIT_CALL_LOG".to_string(),
            log.to_string_lossy().into_owned(),
        );

        let mut registry = SkillRegistry::new();
        let outcome = add_marketplace(
            &mut registry,
            home,
            Some(&env),
            &url,
            AddMarketplaceParams::default(),
        )
        .await
        .expect("existing healthy clone reused");
        assert!(outcome.created && outcome.reused_existing, "{outcome:?}");
        assert!(registry.contains("audit:code-review"));
        let calls = fs::read_to_string(&log).unwrap();
        let origin_calls = calls
            .lines()
            .filter(|l| l.contains("remote get-url"))
            .count();
        let root_calls = calls
            .lines()
            .filter(|l| l.contains("rev-parse --show-toplevel"))
            .count();
        assert_eq!(
            origin_calls, 1,
            "origin probe must happen once for reused Inserted path: {calls}"
        );
        assert_eq!(
            root_calls, 2,
            "root probe once in probe + once in materialize head check: {calls}"
        );
    }
}
