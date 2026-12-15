/*!
* 文件名: mod.rs
* 作者: JQQ
* 创建日期: 2026/06/10
* 最后修改日期: 2026/06/10
* 版权: 2023 JQQ. All rights reserved.
* 依赖: clap, console, serde_json, async-trait
* 描述: CLI 命令核心（治理层子命令 marketplace/plugin/settings/skill 共用接缝）
*       CLI command core — shared seams for the governance subcommands.
*
* 对标 Python `a2c_smcp/computer/cli/commands/__init__.py`：把 marketplace / plugin / settings / skill
* 命令业务逻辑抽成显式资源（`registry` / `home` / `env` + flags）的 handler，便于隔离单测；REPL 经各模块
* 的 `repl_dispatch`（#54）把活跃 `Computer` 的 registry / home / session 绑定进去，Typer 非交互（#54）则构造
* 轻量上下文（不 boot Computer）。本模块只放跨命令共享的接缝：
*   - `CliMcpHooks`：从活跃 `Computer` 装配 installer / 卸载级联所需的 MCP 注入回调（对标 Python
*     `build_mcp_callbacks` / `McpCallbacks`；Rust 后端把四回调统一进 `McpInstallHooks` trait）。
*   - `Confirm`：异步 y/N 信任/卸载确认闸门（REPL 接 session prompt；Typer 非交互传 `None`）。
*   - `flag_value` / `resolved_settings`：REPL 行解析与六层合并视图。
*/

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use console::style;
use serde_json::{Map, Value};

use crate::computer::{Computer, Session};
use crate::inputs::load_plugin_inputs;
use crate::mcp_clients::bundle_id::resolve_bundle_id;
use crate::mcp_clients::model::{BundleId, MCPServerConfig, ServerName};
use crate::settings::installer::{McpHookError, McpInstallHooks};
use crate::settings::scope::EnvMap;
use crate::settings::{
    resolve_policy_settings, resolve_settings, FileSkillGovernanceStore, ResolveSettingsArgs,
    ResolvedSettings,
};
use crate::skills::manifest::{MCP_INPUTS_FILENAME, MCP_SERVERS_SUBDIR};

pub mod handler;
pub mod marketplace;
pub mod plugin;
pub mod settings;
pub mod skill;

// REPL 适配器复用既有 handler 的运行时类型 / re-export for the REPL entry & interactive loop。
pub use handler::{
    rejoin_intent_cancelled_notice, CliConfig, CommandError, CommandHandler, JoinSocketRoomFailure,
    JoinSocketRoomOutcome,
};

// ── 退出码语义（§4.6）/ Exit code semantics ──────────────────────────────────
/// 成功 / success。
pub const EXIT_OK: i32 = 0;
/// 用户错（校验 / 未安装 / 冲突 / 中止 / 只读层）/ user error。
pub const EXIT_USER_ERROR: i32 = 1;
/// 网络错（clone/stage 失败）/ network error。
pub const EXIT_NETWORK_ERROR: i32 = 2;
/// 部分完成（marketplace migrate 有 unresolved/blocked/失活诊断）/ partial migration。
pub const EXIT_PARTIAL: i32 = 3;

// ── 输出辅助 / output helpers ────────────────────────────────────────────────
/// 结构化 JSON 输出（`--json`）/ pretty-print a JSON value。
pub(crate) fn print_json(value: &Value) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => println!("{text}"),
        Err(_) => println!("{value}"),
    }
}

/// 绿色 ✓ 成功行 / green success line。
pub(crate) fn msg_ok(s: &str) {
    println!("{}", style(format!("✓ {s}")).green());
}

/// 红色 ✗ 错误行 / red error line。
pub(crate) fn msg_err(s: &str) {
    println!("{}", style(format!("✗ {s}")).red());
}

/// 黄色提示行（usage / 警告）/ yellow hint line。
pub(crate) fn msg_warn(s: &str) {
    println!("{}", style(s).yellow());
}

/// 暗色次要行 / dim secondary line。
pub(crate) fn msg_dim(s: &str) {
    println!("{}", style(s).dim());
}

/// 绿色 ✓ 成功行 + 返回 [`EXIT_OK`]（handler 收尾糖）/ success line returning EXIT_OK。
pub(crate) fn ok_msg(msg: &str) -> i32 {
    msg_ok(msg);
    EXIT_OK
}

/// 扁平错误输出 + 返回退出码（`--json` → `{"error": msg}`；否则红色 ✗）/ flat error output returning a code。
///
/// marketplace / settings / skill 共用（对标 Python 各模块 `_err(msg, json_output)`）；plugin 的
/// `{error, message}` 变体单列（额外 `error_code`）/ shared flat shape; plugin uses its own variant。
pub(crate) fn err_flat(msg: &str, json_output: bool, code: i32) -> i32 {
    if json_output {
        print_json(&serde_json::json!({ "error": msg }));
    } else {
        msg_err(msg);
    }
    code
}

/// 由 `home` / `env` 装配文件式治理存储（marketplace/plugin 命令的 prune/gc/recorder 共用）/ file store。
pub(crate) fn file_store(home: &Path, env: Option<&EnvMap>) -> FileSkillGovernanceStore {
    match env {
        Some(e) => FileSkillGovernanceStore::with_env(home, e.clone()),
        None => FileSkillGovernanceStore::new(home),
    }
}

// ── 异步确认闸门 / async confirm gate ────────────────────────────────────────
/// 信任 / 卸载 / gc 的异步 y/N 确认回调（对标 Python `ConfirmFn = Callable[[str], Awaitable[bool]]`）。
///
/// handler 只传**待确认目标**（marketplace add=url、remove=name、gc=孤儿列表串），由实现方（REPL session
/// prompt / 测试 mock）决定提示语与读取方式。Typer 非交互传 `None`（marketplace add 退回「须 --trust」）。
#[async_trait]
pub trait Confirm: Send + Sync {
    /// 展示 `target` 并询问是否继续 / show `target` and ask whether to proceed。
    async fn confirm(&self, target: &str) -> bool;
}

// ── REPL 行解析接缝 / shared REPL parse seam ──────────────────────────────────
/// 取 `--flag value` 形态的值（**不支持** `--flag=value`，REPL 简化）/ extract a `--flag value` pair。
///
/// 四个命令模块（marketplace / skill / plugin / settings）的 REPL dispatcher 共用，避免 4 处分叉。
pub fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let idx = args.iter().position(|a| a == flag)?;
    let next = args.get(idx + 1)?;
    if next.starts_with("--") {
        None
    } else {
        Some(next.clone())
    }
}

/// 五层合并 settings（含 policy first-source-wins）/ five-layer merged settings incl. policy。
///
/// plugin（`enabledPlugins` / gc 声明视图）与 settings（merged show / get）共用。policy 层承载企业
/// allowed/deniedMcpServers（POLICY_ONLY 字段，批准门控须读到），故统一注入。#98：project/local 锚定
/// `cwd`（注入接缝，`None` → 进程 cwd）。
pub fn resolved_settings(
    cwd: Option<&Path>,
    env: Option<&EnvMap>,
    flag_path: Option<&Path>,
) -> Map<String, Value> {
    resolved_settings_with_errors(cwd, env, flag_path).settings
}

/// 同 [`resolved_settings`]，但**保留校验错误**（scope 越权 / 字段级判废）/ same, but keeps errors。
///
/// #143：scope 越权过滤（[`POLICY_ONLY_FIELDS`](crate::settings::POLICY_ONLY_FIELDS) /
/// [`TRUSTED_SCOPE_ONLY_FIELDS`](crate::settings::TRUSTED_SCOPE_ONLY_FIELDS)）**静默丢弃字段**——若调用方
/// 连错误也丢，用户就只能看到「我的 settings 莫名不生效」。协议指南 §2.1/§3 要求**响亮失败、不静默忽略**，
/// 故需要本变体把 `errors` 交给能呈现的调用方（如 boot 批准流程）。
///
/// [`resolved_settings`] 保留为薄封装：多数调用方（`settings show` / plugin 视图等）只关心合并值。
pub fn resolved_settings_with_errors(
    cwd: Option<&Path>,
    env: Option<&EnvMap>,
    flag_path: Option<&Path>,
) -> ResolvedSettings {
    let policy = resolve_policy_settings(env, None, None);
    resolve_settings(ResolveSettingsArgs {
        cwd,
        env,
        flag_settings_path: flag_path,
        policy_settings: Some(&policy),
    })
}

/// 从合并 settings 提取 `enabledPlugins` map（缺失/非对象 → 空 map；#326 共享 helper，skill/plugin 共用）。
pub(crate) fn enabled_plugins_map_from_settings(
    settings: &Map<String, Value>,
) -> Map<String, Value> {
    match settings.get("enabledPlugins") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    }
}

/// 解析 enabledPlugins 并把校验错误格式化为可展示诊断（#326：plugin/skill CLI 视图共用，避免静默吞错）。
///
/// #326 复审：只调用一次 [`resolved_settings_with_errors`]，enabled 视图与诊断来自同一份解析结果
/// （禁止先 view 再 errors 二次解析）。
pub(crate) fn enabled_plugins_with_diagnostics(
    cwd: Option<&Path>,
    env: Option<&EnvMap>,
    flag_path: Option<&Path>,
) -> (Map<String, Value>, Vec<String>) {
    let resolved = resolved_settings_with_errors(cwd, env, flag_path);
    let enabled = enabled_plugins_map_from_settings(&resolved.settings);
    let diagnostics = format_settings_errors(&resolved.errors);
    (enabled, diagnostics)
}

/// 把 settings 校验错误格式化为人读警示行（**纯函数**，供 boot 批准流程与 `settings show` 共用）/ format.
///
/// #143：scope 越权过滤（policy-only / 审批门 enable 方向判据）**静默丢弃字段** —— 若连错误也不呈现，用户
/// 只会看到「我的 settings 莫名不生效」。抽为纯函数以便**单测文案与 scope/field 拼装**，杜绝未来重构把「呈现」
/// 半程静默回退成吞错误（呈现行为无法在 `run_mcp_approval` 这类 `Session`-泛型异步副作用函数里直接断言）。
#[must_use]
pub fn format_settings_errors(errors: &[crate::settings::SettingsValidationError]) -> Vec<String> {
    errors
        .iter()
        .map(|e| {
            // #267：marketplace 声明错误在**所有呈现面**统一脱敏（settings show/get、boot 批准流程、
            // 治理重挂 flag 错误）——与恢复报告的 `marketplace_declaration_errors` 同一口径。
            let sanitized = crate::settings::recovery::sanitize_marketplace_declaration_error(e);
            let (field, reason) = match &sanitized {
                Some(dto) => (dto.field.clone(), dto.reason.clone()),
                // #314：非 marketplace 字段族（enabledPlugins / servers / inputs）与全部 reason 统一走
                // 展示漏斗（幂等防御；校验出口已脱敏，此处兜住外部直接构造的 error）。
                None => {
                    let sanitized = crate::settings::schema::sanitize_settings_error_for_display(e);
                    (sanitized.field, sanitized.reason)
                }
            };
            format!("⚠ settings.json[{}]: {field} — {reason}", e.scope.as_str())
        })
        .collect()
}

// ── MCP 注入回调装配（对标 build_mcp_callbacks / McpCallbacks）/ MCP hooks wiring ──
/// 从活跃 `Computer` 装配 installer / 卸载级联所需的 MCP 注入回调 / wire MCP hooks from a live Computer。
///
/// Python 把 `existing_server_names` / `register_server` / `remove_server` 三回调装进 `McpCallbacks`
/// dataclass，`inject_inputs` 单独传；Rust 后端把四者统一进 [`McpInstallHooks`] trait——故本结构一次实现
/// 四方法，既供 install/enable（existing+register+inject）也供 uninstall/disable/marketplace-remove 级联
/// （remove）。`plugin` / `marketplace` 上下文用于 `inject_inputs` 把 `<plugin_root>/mcp-servers/inputs.json`
/// 前缀化为 `<plugin>@<marketplace>/<id>` 注入 Computer 输入池（§9.3 D2）；卸载级联无需注入时传 `None`。
///
/// `existing_server_names` 须同步返回（trait 约束），故在构造期**快照**当前 server 名集合——installer 的冲突
/// 闸门在注册任何 bundled server 之前一次性读取，快照语义与之吻合。**本实例成功挂载/摘除的 server 会同步
/// 更新该集合**（#286 复审 🟡3）：CLI `plugin enable` 逐记录循环复用同一 hooks，后一条记录必须看见前一条
/// 刚挂的 server（existing-wins 跳过），否则会重复注册并在失败回滚时误摘。
///
/// **重挂场景**（[`new_remount`](Self::new_remount)，#100 治理恢复）：单次 `reconcile_governance` 会跨**多个**
/// plugin 逐 server 回调，但本 hooks 只能持一份上下文。故 `roots`（`install_path → (plugin, marketplace)`）在
/// 构造期从 `collect_enabled_bundled_servers` 建索引，[`inject_inputs`](McpInstallHooks::inject_inputs) 据
/// `plugin_root` **按记录归属**前缀化注入（对齐 Python `_inject(record)` 从 record 取归属）；install/enable 单
/// plugin 场景 `roots` 为空、回退到构造期绑定的 `plugin`/`marketplace`。
pub struct CliMcpHooks<'a, S: Session> {
    comp: &'a Computer<S>,
    /// 既有 server 集：`bundle_id → display 名`（依赖预检输入；#139 由 name 集改 bundle_id 键）。
    /// 构造期快照 + 本实例挂载/摘除的增量（#286 复审 🟡3：CLI 逐记录 enable 复用同一实例）。
    existing: std::sync::Mutex<HashMap<BundleId, ServerName>>,
    plugin: Option<String>,
    marketplace: Option<String>,
    /// 重挂归属索引：`install_path → (plugin, marketplace)`（单 plugin 场景为空）/ remount ownership index。
    roots: HashMap<PathBuf, (String, String)>,
}

impl<'a, S: Session> CliMcpHooks<'a, S> {
    /// 快照当前 server 名 + 绑定 plugin/marketplace 上下文 / snapshot server names + bind context。
    pub async fn new(
        comp: &'a Computer<S>,
        plugin: Option<String>,
        marketplace: Option<String>,
    ) -> CliMcpHooks<'a, S> {
        let existing = comp
            .list_mcp_servers()
            .await
            .iter()
            .map(|cfg| (resolve_bundle_id(cfg), cfg.name().to_string()))
            .collect();
        CliMcpHooks {
            comp,
            existing: std::sync::Mutex::new(existing),
            plugin,
            marketplace,
            roots: HashMap::new(),
        }
    }

    /// 治理重挂用 hooks（#100）：从 ledger 派生 `install_path → 归属` 索引 + 快照当前 server 名 / remount hooks。
    ///
    /// `roots` 用**调用方传入的同一份 `declared`** 建索引——[`run_governance_remount`] 把该 `declared` 同时喂给
    /// [`Computer::reconcile_governance`](crate::computer::Computer::reconcile_governance)，故 `roots` 键
    /// （`install_path`）与 `reconcile_governance` 传给 `inject_inputs` 的路径**逐字对齐**（含 flag scope 一致）。
    pub async fn new_remount(
        comp: &'a Computer<S>,
        declared: &Map<String, Value>,
    ) -> CliMcpHooks<'a, S> {
        let home = comp.skill_home();
        let mut roots: HashMap<PathBuf, (String, String)> = HashMap::new();
        for rec in crate::settings::recovery::collect_enabled_bundled_servers(&home, None, declared)
        {
            roots
                .entry(rec.install_path)
                .or_insert((rec.plugin, rec.marketplace));
        }
        let existing = comp
            .list_mcp_servers()
            .await
            .iter()
            .map(|cfg| (resolve_bundle_id(cfg), cfg.name().to_string()))
            .collect();
        CliMcpHooks {
            comp,
            existing: std::sync::Mutex::new(existing),
            plugin: None,
            marketplace: None,
            roots,
        }
    }
}

#[async_trait]
impl<S: Session> McpInstallHooks for CliMcpHooks<'_, S> {
    fn existing_servers(&self) -> HashMap<BundleId, ServerName> {
        self.existing.lock().expect("existing mutex").clone()
    }

    /// 本 hook 的既有集恒为**运行期已挂载**（构造期快照自 manager + 本实例 register/remove 增量），
    /// 显式声明为挂载权威（#286 复审 🟡5）。
    fn mounted_servers(&self) -> std::collections::HashSet<BundleId> {
        self.existing
            .lock()
            .expect("existing mutex")
            .keys()
            .cloned()
            .collect()
    }

    async fn register_server(&self, cfg: MCPServerConfig) -> Result<(), McpHookError> {
        // 无 scope 路径（trait 必需方法 + 外部直接调用）：走公开 [`Computer::mount_server`]（裸 input 仅全局解析）。
        // plugin-bound 注册走 [`Self::register_server_with_input_scope`]。
        // #113 S6：治理物化走**运行期挂载**（不落盘）——bundled server 归属 ledger 意图，不得写入 project mcp.json。
        let bid = resolve_bundle_id(&cfg);
        let name = cfg.name().to_string();
        self.comp
            .mount_server(cfg)
            .await
            .map_err(|e| McpHookError(e.to_string()))?;
        self.existing
            .lock()
            .expect("existing mutex")
            .insert(bid, name);
        Ok(())
    }

    async fn register_server_with_input_scope(
        &self,
        cfg: MCPServerConfig,
        plugin_id: Option<&str>,
    ) -> Result<(), McpHookError> {
        // §5.11（a2c-smcp-protocol v0.3.1）：把既有 plugin_id（`<plugin>@<marketplace>`，enable/reconcile 透传）
        // 派生为 [`PluginScope`]，透传进 scope-aware [`Computer::mount_server_with_scope`]，使 plugin-bound server
        // 裸 `${input:<id>}` 按 `<P>@<M>/<id>` → 全局 `<id>` 序解析。分叉二裁决：客户端用标准生命周期即无感，
        // scope 从自有 ledger 派生、**不**经客户端可见 API。plugin_id 非法/None → 退化为无 scope（mount_server）。
        let bid = resolve_bundle_id(&cfg);
        let name = cfg.name().to_string();
        let scope = plugin_id.and_then(crate::inputs::plugin_pool::PluginScope::from_plugin_id);
        self.comp
            .mount_server_with_scope(cfg, scope)
            .await
            .map_err(|e| McpHookError(e.to_string()))?;
        self.existing
            .lock()
            .expect("existing mutex")
            .insert(bid, name);
        Ok(())
    }

    async fn remove_server(&self, id: &BundleId) -> Result<(), McpHookError> {
        // #113 S6：治理级联停摘走**运行期卸载**（不删 config 声明）——bundled server 本不在用户 config 层。
        // #139/#141：按 bundle_id 精确停摘，经合并后的 `unmount_server(&BundleId)`（R4：库层收 bundle_id）。
        // 治理级联本就幂等（账本条目可能早已不活跃）——`false`（本无实例）不是错误，忽略回执即可。
        self.comp
            .unmount_server(id)
            .await
            .map(|_| ())
            .map_err(|e| McpHookError(e.to_string()))?;
        // 成功停摘（含本无实例）→ 从既有集移除，保持「现有集」语义（#286 复审 🟡3）。
        self.existing.lock().expect("existing mutex").remove(id);
        Ok(())
    }

    async fn inject_inputs(&self, plugin_root: &Path) -> Result<(), McpHookError> {
        // 归属上下文：优先按 `install_path` 查重挂归属索引（一 hooks 跨多 plugin，#100）；回退构造期绑定的单
        // plugin 上下文（install/enable）。二者皆无（卸载级联）→ no-op。
        let (plugin, marketplace) = if let Some((p, m)) = self.roots.get(plugin_root) {
            (p.as_str(), m.as_str())
        } else if let (Some(p), Some(m)) = (&self.plugin, &self.marketplace) {
            (p.as_str(), m.as_str())
        } else {
            return Ok(());
        };
        let inputs_json = plugin_root
            .join(MCP_SERVERS_SUBDIR)
            .join(MCP_INPUTS_FILENAME);
        for inp in load_plugin_inputs(&inputs_json, plugin, marketplace) {
            self.comp
                .add_or_update_input(inp)
                .await
                .map_err(|e| McpHookError(e.to_string()))?;
        }
        Ok(())
    }
}

/// 启动期治理重挂（#100 / python-sdk#117 设计 Y 的 client 接线**参考实现**）/ boot-time governance remount。
///
/// `boot_up` 已恢复 bundled SKILL（skills-only，§4.8 #93 边界：SDK 不擅自拉 MCP 进程）；此处 CLI 作为**参考
/// client** 经公共 API [`Computer::reconcile_governance`] 显式重挂 enabled bundled MCP server（外部 client /
/// 未来 GUI 照抄本函数）。对齐 Python `cli/commands/plugin.py::run_governance_remount`：
/// - `existing_server_names` 取自活跃 `Computer`（[`CliMcpHooks::new_remount`] 构造期快照）→ 同名冲突由
///   `reconcile_governance` 内部 **skip+WARN**（用户配置胜）；bundled **免批准**（§5.10 不走 project 信任门）；
/// - inputs 注入先于 register（bundled server `${input:}` 经 D2 前缀回退解析，与 install/enable 流一致）；
/// - `declared` 为 **flag-aware** 合并视图（`resolved_settings(_, _, flag_path)`，对齐 Python
///   `run_governance_remount(flag_config=...)`）：`--settings`-scope 的 `enabledPlugins=false` 在重挂阶段生效；
///   同一份 `declared` 既建归属索引又驱动重挂 → `roots` 键与迭代集对齐；
/// - 单 server 失败不阻断；marketplace 降级仅 WARN；整体**非阻塞**（与 `a2c-computer run` 启动隔离策略一致）。
/// - #248 复审：`flag_path` **MUST** 是 `Computer::normalized_flag_settings_path()` 的返回值（归一失败传
///   `None`）；不得传原始 `--settings` 串——相对串会按调用方 cwd 解析，仓库可植入 `<cwd>/~alice/...`
///   冒充受信 flag 层（该路径参与治理重挂的信任判定）。
///
/// [`Computer::reconcile_governance`]: crate::computer::Computer::reconcile_governance
pub async fn run_governance_remount<S: Session>(comp: &Computer<S>, flag_path: Option<&Path>) {
    let resolved = resolved_settings_with_errors(None, None, flag_path);
    // #143/#248：flag 层普通校验错误（scope 越权 / 字段判废）照常呈现，不静默；readRoots /
    // landingRoot 已由 Computer 运行期消费 flag 层（rust-sdk#248），不再有「运行期不生效」诊断。
    if flag_path.is_some() {
        let flag_errors: Vec<_> = resolved
            .errors
            .iter()
            .filter(|e| e.scope == crate::settings::SettingsScope::Flag)
            .cloned()
            .collect();
        for line in format_settings_errors(&flag_errors) {
            eprintln!("{line}");
        }
    }
    let declared = resolved.settings;
    let hooks = CliMcpHooks::new_remount(comp, &declared).await;
    let report = comp
        .reconcile_governance(Some(&hooks), Some(&declared))
        .await;
    if !report.restored_skills.is_empty() {
        msg_ok(&format!(
            "governance recovery: {} skill(s) restored",
            report.restored_skills.len()
        ));
    }
    for name in &report.remounted_servers {
        msg_ok(&format!("restored bundled MCP server {name:?}"));
    }
    for marketplace in &report.failed_marketplaces {
        msg_warn(&format!(
            "⚠ marketplace {marketplace:?} degraded during governance recovery (skills/servers not restored)"
        ));
    }
    for line in governance_store_read_failure_lines(&report) {
        msg_warn(&line);
    }
    // #295：声明面换源被拒（§5.14）——注册源保持生效，故与上面的 degraded 文案分开。
    for conflict in &report.marketplace_source_conflicts {
        msg_warn(&marketplace_source_conflict_line(conflict));
    }
    // #267：settings 校验阶段被丢弃的非法 marketplace 声明——让「有声明但不可用」可见。
    for error in &report.marketplace_declaration_errors {
        msg_warn(&marketplace_declaration_error_line(error));
    }
}

/// #326 七/八轮：治理状态文件 strict 读失败提示行（file 展示脱敏；reason 已 token 级脱敏，二次
/// `sanitize_settings_reason` 幂等保真）。
fn governance_store_read_failure_line(
    failure: &crate::settings::GovernanceStoreReadFailure,
) -> String {
    format!(
        "⚠ governance state read failed ({}): {} — recovery degraded; file left untouched for manual repair/retry",
        crate::settings::redaction::untrusted_name_for_display(&failure.file),
        crate::settings::redaction::sanitize_settings_reason(&failure.reason)
    )
}

/// CLI 用的失败行列表（按 file 去重，防止重复告警）。
fn governance_store_read_failure_lines(
    report: &crate::settings::GovernanceRecoveryReport,
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut lines = Vec::new();
    for failure in &report.store_read_failures {
        if seen.insert(failure.file.as_str()) {
            lines.push(governance_store_read_failure_line(failure));
        }
    }
    lines
}

/// #295 声明面换源被拒（§5.14）的 CLI 提示行（纯格式化，供单测——呈现半程的可断言守护同 #143）/
/// source-conflict warning line.
///
/// 判据是 `compare_marketplace_sources != Same`，既覆盖「确实不同源」也覆盖「无法证明等价」（scp vs https
/// 等写法差异 → fail-closed），故文案写「differs from, or cannot be proven equivalent to」而非断言不同。
/// 不断言 `skills restored`：disabled-only / 未安装的冲突不会恢复任何 skill。仅展示注册名（不含源 URL）。
fn marketplace_source_conflict_line(
    conflict: &crate::settings::MarketplaceSourceConflict,
) -> String {
    format!(
        "⚠ marketplace {:?}: declared source differs from, or cannot be proven equivalent to, the \
         registered source; declaration rejected (keeping the registered source; remove + re-add the \
         marketplace to switch sources)",
        conflict.marketplace
    )
}

/// #267 非法 marketplace 声明被 settings 校验丢弃的 CLI 提示行（纯格式化，供单测）/
/// invalid marketplace declaration warning line.
///
/// `field` / `reason` 已在 `MarketplaceDeclarationError` 构造点脱敏并清洗控制字符；本函数只拼装。
fn marketplace_declaration_error_line(
    error: &crate::settings::MarketplaceDeclarationError,
) -> String {
    format!(
        "⚠ settings.json[{}]: {} — {} (declaration ignored; existing registration unchanged)",
        error.scope.as_str(),
        error.field,
        error.reason
    )
}

/// hermetic 测试环境映射：user settings 落 `home/.config`（XDG_CONFIG_HOME）、HOME 兜底，避免污染真实用户配置。
/// 供 marketplace / plugin / settings / skill 各命令模块的测试共用 / shared hermetic env fixture for command tests。
#[cfg(test)]
pub(crate) fn test_env(home: &Path) -> std::collections::HashMap<String, String> {
    let mut env = std::collections::HashMap::new();
    env.insert(
        "XDG_CONFIG_HOME".to_string(),
        home.join("xdg-config").to_string_lossy().into_owned(),
    );
    env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::{Computer, SilentSession};
    use crate::settings::{SettingsScope, SettingsValidationError};

    /// Discussion#82 / 架构师条件 3：生产 CLI hook 的 `remove_server` 是**运行期 unmount**——
    /// 用户 mcp.json 声明逐字节不变（durable 条目不被 plugin 回滚删除）。
    #[tokio::test]
    async fn cli_mcp_hooks_remove_server_is_runtime_only_82() {
        let dir = tempfile::tempdir().unwrap();
        let env = test_env(dir.path());
        let comp = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(dir.path().join("home"))
            .with_blob_cache_root(dir.path().join("blob"))
            .with_config_dir(dir.path().join("config"))
            .with_config_env(env.clone());
        let mcp_path = crate::settings::user_mcp_config_path(Some(&env));
        std::fs::create_dir_all(mcp_path.parent().unwrap()).unwrap();
        let before = br#"{"servers":{"figma-mcp":{"type":"stdio","server_parameters":{"command":"user-cmd"}}}}"#;
        std::fs::write(&mcp_path, before).unwrap();

        let hooks = CliMcpHooks::new(&comp, None, None).await;
        let bid = BundleId::try_from("figma-mcp".to_string()).unwrap();
        hooks.remove_server(&bid).await.unwrap();
        assert_eq!(
            std::fs::read(&mcp_path).unwrap(),
            before,
            "生产 hook remove_server 不得改 durable mcp.json"
        );
    }

    /// #295：冲突提示文案需覆盖「无法证明等价」的 fail-closed 情形（scp vs https 等写法差异），
    /// 不得断言「源不同」；且只展示注册名、不带 URL。
    #[test]
    fn marketplace_source_conflict_line_covers_unverifiable_and_omits_urls() {
        let conflict = crate::settings::MarketplaceSourceConflict {
            marketplace: "acme".to_string(),
            registered_source_display: "https://example.com/acme.git".to_string(),
            declared_source_display: "<redacted-git-source>".to_string(),
        };
        let line = marketplace_source_conflict_line(&conflict);
        assert!(line.contains("cannot be proven equivalent to"), "{line}");
        assert!(line.contains("\"acme\""), "{line}");
        assert!(line.contains("remove + re-add"), "{line}");
        assert!(!line.contains("https://"), "提示不得回显源 URL：{line}");
        assert!(
            !line.contains("skills restored"),
            "提示不得承诺恢复：{line}"
        );
    }

    /// #267：非法声明提示行含 scope/field/reason 与「旧注册不变」承诺；DTO 已在构造点脱敏。
    #[test]
    fn marketplace_declaration_error_line_pins_fields_and_scope() {
        let error = crate::settings::MarketplaceDeclarationError {
            scope: SettingsScope::User,
            marketplace: Some("acme".to_string()),
            field: "extraKnownMarketplaces.acme.source.url".to_string(),
            reason: "malformed git url".to_string(),
            source_path: Some("/tmp/settings.json".to_string()),
        };
        let line = marketplace_declaration_error_line(&error);
        assert!(line.contains("[user]"), "{line}");
        assert!(
            line.contains("extraKnownMarketplaces.acme.source.url"),
            "{line}"
        );
        assert!(line.contains("malformed git url"), "{line}");
        assert!(line.contains("existing registration unchanged"), "{line}");
    }

    /// #267：所有 settings 错误呈现面对 marketplace 声明错误共用同一脱敏口径。
    #[test]
    fn format_settings_errors_sanitizes_marketplace_declaration_fields() {
        let secret = "https://user:PW_SECRET@example.com/repo.git";
        let errors = vec![SettingsValidationError {
            scope: SettingsScope::User,
            field: format!("extraKnownMarketplaces.{secret}.source.url\u{202E}"),
            reason: format!("malformed git url: {secret}\nFAKE\u{1b}"),
            source_path: None,
        }];
        let lines = format_settings_errors(&errors);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("extraKnownMarketplaces."),
            "前缀必须保留：{}",
            lines[0]
        );
        for needle in ["PW_SECRET", "\n", "\u{1b}", "\u{202E}"] {
            assert!(
                !lines[0].contains(needle),
                "未清洗 {needle:?}：{}",
                lines[0]
            );
        }
    }

    /// #143：`format_settings_errors` 的文案与 scope/field 拼装（呈现半程的可断言守护——`run_mcp_approval`
    /// 是 `Session`-泛型异步副作用函数，无法直接断言其打印；抽纯函数即为此）。
    #[test]
    fn format_settings_errors_pins_scope_field_reason() {
        let errors = vec![
            SettingsValidationError {
                scope: SettingsScope::Project,
                field: "enableAllProjectMcpServers".to_string(),
                reason: "approval-gate field not allowed in the project scope (filtered)"
                    .to_string(),
                source_path: None,
            },
            SettingsValidationError {
                scope: SettingsScope::User,
                field: "allowedMcpServers".to_string(),
                reason: "policy-only field not allowed outside the policy scope (filtered)"
                    .to_string(),
                source_path: None,
            },
        ];
        let lines = format_settings_errors(&errors);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].contains("[project]"),
            "须含 scope，实得 {}",
            lines[0]
        );
        assert!(
            lines[0].contains("enableAllProjectMcpServers"),
            "须含 field"
        );
        assert!(lines[0].contains("project scope"), "须含 reason");
        assert!(lines[1].contains("[user]") && lines[1].contains("allowedMcpServers"));
        // 空输入 → 空输出（无噪音）。
        assert!(format_settings_errors(&[]).is_empty());
    }

    /// #314：非 marketplace field/reason 的编码凭据形态同样必须脱敏（此前仅 marketplace 声明走漏斗）。
    #[test]
    fn format_settings_errors_redacts_non_marketplace_encoded_fields_and_reason() {
        let errors = vec![
            SettingsValidationError {
                scope: SettingsScope::User,
                field: "enabledPlugins.alice%3Apw%40mp".to_string(),
                reason: "key must be '<plugin>@<marketplace>' (strict kebab)".to_string(),
                source_path: None,
            },
            SettingsValidationError {
                scope: SettingsScope::User,
                field: "readRoots[0]".to_string(),
                reason: "invalid path: POSIX path must be absolute: \"/team/alice%3Apw%40host/x\""
                    .to_string(),
                source_path: None,
            },
            SettingsValidationError {
                scope: SettingsScope::User,
                field: "enabledPlugins.Bad_Name@mp".to_string(),
                reason: "key must be '<plugin>@<marketplace>' (strict kebab)".to_string(),
                source_path: None,
            },
            SettingsValidationError {
                scope: SettingsScope::User,
                field: "readRoots[1]".to_string(),
                reason: "invalid path: POSIX path must be absolute: \"relative/path\"".to_string(),
                source_path: None,
            },
        ];
        let lines = format_settings_errors(&errors);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("enabledPlugins."), "{}", lines[0]);
        assert!(
            !lines[0].contains('%') && !lines[0].contains("pw"),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("readRoots[0]") && lines[1].contains("invalid path:"),
            "{}",
            lines[1]
        );
        assert!(
            !lines[1].contains('%') && !lines[1].contains("alice"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("enabledPlugins.Bad_Name@mp"),
            "干净非法键保持可读：{}",
            lines[2]
        );
        assert!(
            lines[3].contains("readRoots[1]") && lines[3].contains("\"relative/path\""),
            "干净相对路径保持可读：{}",
            lines[3]
        );
    }

    fn cli_computer() -> Computer<SilentSession> {
        Computer::new(
            "test-friday",
            SilentSession::new("cli-test"),
            None,
            None,
            false,
            false,
        )
    }

    #[test]
    fn flag_value_extracts_pair_and_rejects_flag_like_value() {
        let args: Vec<String> = ["--name", "acme", "--trust", "--scope"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(flag_value(&args, "--name"), Some("acme".to_string()));
        // --trust 后跟 --scope（flag-like）→ None；末尾 flag 无值 → None。
        assert_eq!(flag_value(&args, "--trust"), None);
        assert_eq!(flag_value(&args, "--scope"), None);
        assert_eq!(flag_value(&args, "--missing"), None);
    }

    #[tokio::test]
    async fn cli_mcp_hooks_snapshots_existing_server_names() {
        // 回调装配：空 Computer → 快照为空；占位上下文不触发注入。
        let comp = cli_computer();
        let hooks = CliMcpHooks::new(&comp, Some("figma".into()), Some("acme".into())).await;
        assert!(hooks.existing_servers().is_empty());
        // inject 无 inputs.json → no-op（不 panic）。
        let tmp = std::env::temp_dir();
        assert!(hooks.inject_inputs(&tmp).await.is_ok());
    }

    #[tokio::test]
    async fn cli_hooks_register_with_input_scope_threads_scope_into_render() {
        // §5.11 wiring（#155）：register_server_with_input_scope(Some(plugin_id)) 经 CliMcpHooks override →
        // mount_server_with_scope 保存 raw config，实际 start 时按 plugin scope 解析裸 `${input:}`。池里仅
        // scoped def（无值/默认/resolver）→ start 上抛 Missing(scoped)。若 wiring 断了（退化为无
        // scope 的 register_server），裸 "token" 查不到 scoped 池条目 → 占位符字面保留 → start Ok。
        use crate::mcp_clients::model::{
            MCPServerConfig, MCPServerInput, PromptStringInput, StdioServerConfig,
            StdioServerParameters,
        };
        use std::collections::HashMap;

        let mut inputs = HashMap::new();
        inputs.insert(
            "figma@acme/token".to_string(),
            MCPServerInput::PromptString(PromptStringInput {
                id: "figma@acme/token".to_string(),
                description: String::new(),
                default: None,
                password: Some(false),
            }),
        );
        let td = tempfile::TempDir::new().unwrap();
        let comp = Computer::new(
            "wiring",
            SilentSession::new("t"),
            Some(inputs),
            None,
            false,
            false,
        )
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"));
        comp.boot_up().await.unwrap();
        let hooks = CliMcpHooks::new(&comp, Some("figma".into()), Some("acme".into())).await;
        let cfg = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "s".to_string(),
            bundle_id: None,
            disabled: false,
            forbidden_tools: vec![],
            tool_meta: HashMap::new(),
            default_tool_meta: None,
            vrl: None,
            server_parameters: StdioServerParameters {
                command: "echo".to_string(),
                args: vec!["${input:token}".to_string()],
                env: HashMap::new(),
                cwd: None,
            },
        });
        let bundle_id = crate::mcp_clients::bundle_id::resolve_bundle_id(&cfg);
        hooks
            .register_server_with_input_scope(cfg, Some("figma@acme"))
            .await
            .expect("mount only records the raw declaration");
        let msg = comp
            .start_mcp_client(&bundle_id)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("figma@acme/token"),
            "scoped id should surface in error, got: {msg}"
        );
        comp.shutdown().await.unwrap();
    }

    /// #286 复审 N1：`CliMcpHooks` 的既有集**随本实例 register/remove 活更新**（CLI 逐记录 enable 复用
    /// 同一实例时，后一条记录须看见前一条刚挂的 server；否则 existing-wins 失效、失败回滚误摘前序成果）。
    #[tokio::test]
    async fn cli_hooks_existing_tracks_live_register_and_remove_286() {
        use crate::mcp_clients::model::{
            MCPServerConfig, StdioServerConfig, StdioServerParameters,
        };
        use std::collections::HashMap;

        let td = tempfile::TempDir::new().unwrap();
        let comp = Computer::new(
            "live-existing",
            SilentSession::new("t"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"));
        comp.boot_up().await.unwrap();
        let hooks = CliMcpHooks::new(&comp, None, None).await;
        assert!(hooks.existing_servers().is_empty());

        let cfg = MCPServerConfig::Stdio(StdioServerConfig {
            env_file: None,
            connect_timeout_secs: None,
            name: "live-srv".to_string(),
            bundle_id: None,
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
        let bid = crate::mcp_clients::bundle_id::resolve_bundle_id(&cfg);
        hooks.register_server(cfg).await.expect("mount");
        assert!(
            hooks.existing_servers().contains_key(&bid),
            "register 成功后 MUST 进入既有集（existing-wins 依赖）"
        );
        hooks.remove_server(&bid).await.expect("unmount");
        assert!(
            !hooks.existing_servers().contains_key(&bid),
            "remove 成功后 MUST 离开既有集"
        );
        comp.shutdown().await.unwrap();
    }

    /// #100 item1：`new_remount` 从 ledger 建 `install_path → 归属` 索引；`inject_inputs` **按记录归属**
    /// 前缀化注入（plugin/marketplace 绑定为 `None`，仅靠 `roots` 才能命中——证明多-plugin 重挂正确前缀）。
    #[tokio::test]
    async fn new_remount_indexes_ownership_and_inject_uses_per_root_context() {
        use crate::settings::store::update_installed_plugins;
        use crate::settings::InstalledPluginRecord;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        // 造 plugin 安装树：<home>/plug/mcp-servers/{a-mcp.json, inputs.json}。
        let install_path = home.join("plug");
        let servers = install_path.join("mcp-servers");
        std::fs::create_dir_all(&servers).unwrap();
        std::fs::write(
            servers.join("a-mcp.json"),
            r#"{"type":"stdio","name":"a-mcp","server_parameters":{"command":"node","args":["${input:tok}"]}}"#,
        )
        .unwrap();
        std::fs::write(
            servers.join("inputs.json"),
            r#"[{"id":"tok","type":"PromptString","description":"t"}]"#,
        )
        .unwrap();

        // seed ledger（env=None → 与 new_remount / collect 的读取路径一致）。
        update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "remounttest@acme".to_string(),
                    vec![InstalledPluginRecord {
                        install_path: Some(install_path.to_string_lossy().into_owned()),
                        mcp_servers: vec![BundleId::try_from("a-mcp".to_string()).unwrap()],
                        extra: Map::from_iter([("scope".to_string(), json!("user"))]),
                    }],
                );
            },
            Some(home),
            None,
        )
        .unwrap();

        let comp = cli_computer().with_skill_home(home.to_path_buf());

        // v0.3.0：seed 安装意图 + 显式启用（absent 不再默认启用），hermetic 不读真实用户配置。
        crate::settings::store::update_installed_plugins_intent(
            |f| {
                f.account
                    .installed_plugins
                    .insert("remounttest@acme".to_string());
            },
            Some(home),
            None,
        )
        .unwrap();
        let declared = json!({ "enabledPlugins": { "remounttest@acme": true } })
            .as_object()
            .unwrap()
            .clone();
        // new_remount 建归属索引：install_path → (plugin, marketplace)。
        let hooks = CliMcpHooks::new_remount(&comp, &declared).await;
        assert_eq!(
            hooks.roots.get(&install_path),
            Some(&("remounttest".to_string(), "acme".to_string())),
            "roots 应按 install_path 索引记录归属"
        );

        // inject_inputs 靠 roots 归属前缀化入池（绑定 plugin/marketplace=None，若不查 roots 则会 no-op）。
        hooks.inject_inputs(&install_path).await.unwrap();
        assert!(
            comp.get_input("remounttest@acme/tok")
                .await
                .unwrap()
                .is_some(),
            "应按记录归属前缀化注入 <plugin>@<marketplace>/<id>"
        );
    }

    /// #100 item1/3：**多 plugin 同批重挂**——各 `install_path` 的 inputs 按**各自**归属前缀化，前缀不串。
    #[tokio::test]
    async fn new_remount_multi_plugin_prefixes_do_not_cross() {
        use crate::settings::store::update_installed_plugins;
        use crate::settings::InstalledPluginRecord;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        // 两个 plugin 安装树，各含**同 id** `tok` 的 input，但归属不同 → 前缀须区分。
        let mk = |name: &str| -> std::path::PathBuf {
            let root = home.join(name);
            let servers = root.join("mcp-servers");
            std::fs::create_dir_all(&servers).unwrap();
            std::fs::write(
                servers.join(format!("{name}-mcp.json")),
                format!(r#"{{"type":"stdio","name":"{name}-mcp","server_parameters":{{"command":"node"}}}}"#),
            )
            .unwrap();
            std::fs::write(
                servers.join("inputs.json"),
                r#"[{"id":"tok","type":"PromptString","description":"t"}]"#,
            )
            .unwrap();
            root
        };
        let alpha_root = mk("alpha");
        let beta_root = mk("beta");

        update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "alpha@m1".to_string(),
                    vec![InstalledPluginRecord {
                        install_path: Some(alpha_root.to_string_lossy().into_owned()),
                        mcp_servers: vec![BundleId::try_from("alpha-mcp".to_string()).unwrap()],
                        extra: Map::from_iter([("scope".to_string(), json!("user"))]),
                    }],
                );
                file.account.plugins.insert(
                    "beta@m2".to_string(),
                    vec![InstalledPluginRecord {
                        install_path: Some(beta_root.to_string_lossy().into_owned()),
                        mcp_servers: vec![BundleId::try_from("beta-mcp".to_string()).unwrap()],
                        extra: Map::from_iter([("scope".to_string(), json!("user"))]),
                    }],
                );
            },
            Some(home),
            None,
        )
        .unwrap();

        let comp = cli_computer().with_skill_home(home.to_path_buf());
        // v0.3.0：seed 安装意图 + 两 plugin 显式启用。
        crate::settings::store::update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("alpha@m1".to_string());
                f.account.installed_plugins.insert("beta@m2".to_string());
            },
            Some(home),
            None,
        )
        .unwrap();
        let declared = json!({ "enabledPlugins": { "alpha@m1": true, "beta@m2": true } })
            .as_object()
            .unwrap()
            .clone();
        let hooks = CliMcpHooks::new_remount(&comp, &declared).await;

        // 两根各自归属正确（不混）。
        assert_eq!(
            hooks.roots.get(&alpha_root),
            Some(&("alpha".to_string(), "m1".to_string()))
        );
        assert_eq!(
            hooks.roots.get(&beta_root),
            Some(&("beta".to_string(), "m2".to_string()))
        );

        // 各根注入 → 同 id `tok` 落到**各自**前缀键，不串。
        hooks.inject_inputs(&alpha_root).await.unwrap();
        hooks.inject_inputs(&beta_root).await.unwrap();
        assert!(comp.get_input("alpha@m1/tok").await.unwrap().is_some());
        assert!(comp.get_input("beta@m2/tok").await.unwrap().is_some());
    }
    /// #326 七/八轮：治理状态 strict 读失败提示行走显式字段文案（非 sentinel）；正常 malformed record
    /// 诊断保真（`audit@acme` 不被整句打成占位符），凭据 token 仍脱敏；重复 file 去重单行。
    #[test]
    fn governance_store_read_failure_line_contract_326() {
        let failure = crate::settings::GovernanceStoreReadFailure {
            file: "known_marketplaces.json".to_string(),
            reason: "parse error at https://u:secret@example.com/repo.git".to_string(),
        };
        let line = governance_store_read_failure_line(&failure);
        assert!(line.contains("known_marketplaces.json"), "{line}");
        assert!(line.contains("recovery degraded"), "{line}");
        assert!(line.contains("left untouched"), "{line}");
        assert!(
            !line.contains("<governance-store-read-failed>"),
            "不得泄露内部 sentinel: {line}"
        );
        assert!(
            !line.contains("u:secret") && !line.contains("secret"),
            "凭据 token 必须脱敏: {line}"
        );
        let malformed = crate::settings::GovernanceStoreReadFailure {
            file: "installed_plugins.json".to_string(),
            reason: "settings store I/O error on /tmp/x: plugins entry \"audit@acme\" is invalid"
                .to_string(),
        };
        let line = governance_store_read_failure_line(&malformed);
        assert!(
            line.contains("plugins entry \"audit@acme\" is invalid"),
            "malformed record 诊断必须保真: {line}"
        );
        assert!(
            !line.contains("<redacted-git-source>"),
            "正常 record 诊断不得整句脱敏: {line}"
        );
        let report = crate::settings::GovernanceRecoveryReport {
            store_read_failures: vec![failure.clone(), failure],
            ..Default::default()
        };
        let lines = governance_store_read_failure_lines(&report);
        assert_eq!(lines.len(), 1, "重复 file 只输出一行: {lines:?}");
    }
}
