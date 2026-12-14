/*!
* 文件名: mod.rs
* 作者: JQQ
* 创建日期: 2025/12/16
* 最后修改日期: 2026/06/10
* 版权: 2023 JQQ. All rights reserved.
* 依赖: clap, tokio, console, rustyline
* 描述: CLI 模块入口 + 治理层子命令树 + 根级全局 flag 透传 / CLI entry + governance subcommand tree.
*
* 对标 Python `a2c_smcp/computer/cli/main.py`：根回调采集全局 flag（`--settings` / `--approve-all-mcp`）
* 经 [`RootState`] 透传给**所有**子命令（含 `settings`）——修 #97「flag scope 恒空」bug（此前仅 `run` 路径拿到）。
* #98：`--add-dir` 已随 workdir 概念瘦身移除；project/local scope 锚定进程 cwd。
* 非交互子命令（marketplace/plugin/settings/skill）不 boot Computer，离线经 `rebuild_registry` 构上下文；
* `run`（默认）进 REPL：建 Computer、banner、启动期 MCP 批准框、交互循环。
*/

use clap::{Parser, Subcommand};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::computer::{Computer, SilentSession};

pub mod approval;
pub mod banner;
pub mod commands;
pub mod completer;
pub mod help;
mod interactive;
pub mod progress;
pub mod repl;
mod utils;

use commands::marketplace::{
    marketplace_add, marketplace_info, marketplace_list, marketplace_migrate, marketplace_refresh,
    marketplace_remove, marketplace_set, MarketplaceAddOptions, MarketplaceRemoveOptions,
};
use commands::plugin::{
    plugin_disable, plugin_enable_with_paths, plugin_gc, plugin_info_with_settings, plugin_install,
    plugin_list_with_settings, plugin_uninstall, PluginInstallOptions,
};
use commands::settings::{settings_edit, settings_get, settings_set, settings_show};
use commands::skill::{rebuild_registry_with_context, skill_info, skill_list};
use commands::CommandHandler;
use progress::clone_spinner;

/// A2C-SMCP Computer CLI - 计算机客户端命令行工具
#[derive(Parser, Debug)]
#[command(name = "smcp-computer")]
#[command(about = "A2C-SMCP Computer CLI - 计算机客户端命令行工具", long_about = None)]
#[command(version = env!("CARGO_PKG_VERSION"))]
pub struct Args {
    /// 是否自动连接 / Auto connect
    #[arg(long, default_value = "true")]
    pub auto_connect: bool,

    /// 是否自动重连 / Auto reconnect
    #[arg(long, default_value = "true")]
    pub auto_reconnect: bool,

    /// 自动回房遇到 4101（本 role 席位被占）时的有界退避总预算（秒）；0 = 单次尝试。
    /// 缺省用 SDK 默认 60s（覆盖 socket.io 默认最长回收窗口 45s 并留余量）。
    /// Bounded backoff budget (seconds) for automatic rejoin after 4101; 0 = single attempt.
    #[arg(long, value_name = "SECS")]
    pub office_rejoin_budget: Option<u64>,

    /// Socket.IO 服务器URL，例如 https://host:port
    #[arg(long)]
    pub url: Option<String>,

    /// Socket.IO 命名空间（默认: /smcp）
    #[arg(long, default_value = "/smcp")]
    pub namespace: String,

    /// 连接面鉴权令牌，注入 Socket.IO CONNECT `auth` dict 的 `token` 字段（`{"token": <auth>}`，
    /// 对齐 server 默认）。#86 起鉴权走 auth dict（非 HTTP header）。CLI 暂固定 `token` 字段名——
    /// 若部署方把 server `api_key_name` 覆盖为非 `token`，请改用库 API（`ConnectOptions.auth_payload`）。
    /// Connection-auth token → Socket.IO CONNECT `auth` dict `token` field.
    #[arg(long)]
    pub auth: Option<String>,

    /// 请求头参数，形如 key:value,foo:bar
    #[arg(long)]
    pub headers: Option<String>,

    /// 关闭彩色输出
    #[arg(long)]
    pub no_color: bool,

    /// flag scope settings.json 路径（次高，仅低于 policy；F6，协议 §2.5）/ flag-scope settings.json file
    #[arg(long)]
    pub settings: Option<PathBuf>,

    /// 启动期一次性批准全部待决 MCP server（不落盘）/ approve all pending MCP servers this run (no persist)
    #[arg(long)]
    pub approve_all_mcp: bool,

    /// #214：MCP 启动最大并发数（宿主运行时策略，不落盘、非用户配置；缺省 = 串行保持既有行为）
    /// / max concurrent MCP starts at Computer level (0 → treated as 1)
    #[arg(long)]
    pub concurrency: Option<usize>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 启动计算机并进入持续运行模式（REPL）
    Run {
        /// flag 层 mcp.json 文件（次高，仅低于 policy；覆盖 user/project/local 同 bundle_id）。文件含 servers
        /// 与 inputs 段，本次运行受信直挂、不落盘。-c 短参保留（与 Claude Code 同名）。
        #[arg(short = 'c', long = "mcp-config")]
        mcp_config: Option<PathBuf>,
    },
    /// SKILL marketplace 管理（git 源）/ SKILL marketplaces
    Marketplace {
        #[command(subcommand)]
        action: MarketplaceCmd,
    },
    /// Plugin（skill+mcp bundle）安装/启停 / plugins
    Plugin {
        #[command(subcommand)]
        action: PluginCmd,
    },
    /// settings.json 意图层读写 / settings intent layer
    Settings {
        #[command(subcommand)]
        action: SettingsCmd,
    },
    /// 跨源 SKILL 查询 / cross-source skill query
    Skill {
        #[command(subcommand)]
        action: SkillCmd,
    },
    /// Computer 稳定身份管理（protocol#64）/ Computer identity management
    Identity {
        #[command(subcommand)]
        action: IdentityCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum IdentityCmd {
    /// 重置 Computer 稳定身份（生成新 UUID；持久化文件原子替换）
    Reset {
        /// 非交互确认（跳过 y/N 提示）
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum MarketplaceCmd {
    Add {
        git_url: String,
        /// Expected manifest name (validation only; the registered name comes from the manifest).
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        trust: bool,
        #[arg(long)]
        auto_update: bool,
        /// Register intent only (requires an existing catalog and --name).
        #[arg(long)]
        no_clone: bool,
        #[arg(long)]
        json: bool,
    },
    List {
        #[arg(long)]
        json: bool,
    },
    Info {
        name: String,
        #[arg(long)]
        json: bool,
    },
    Remove {
        name: String,
        #[arg(long)]
        keep_plugins: bool,
        #[arg(long)]
        json: bool,
    },
    Refresh {
        target: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// marketplace set <name> auto-update=<bool>
    // clap 逐字消费此 doc 作 `--help` about 文案；尖括号是 CLI metavar（与 repl.rs / help.rs 的
    // usage 串一致），rustdoc 的 invalid_html_tags 在此属误报——窄作用域 allow 以保 help 输出字节不变。
    #[allow(rustdoc::invalid_html_tags)]
    Set {
        name: String,
        assignment: String,
        #[arg(long)]
        json: bool,
    },
    /// Migrate legacy marketplace registration names to the manifest top-level name.
    ///
    /// Dry-run by default; `--apply` writes. Offline: stop all Computer/python instances first.
    Migrate {
        /// Write changes (default is a zero-write dry-run).
        #[arg(long)]
        apply: bool,
        /// Also rewrite user-scope `extraKnownMarketplaces` (project/local stay report-only).
        #[arg(long, conflicts_with_all = ["resume", "rollback"])]
        update_declarations: bool,
        /// Resume an interrupted migration journal.
        #[arg(long, conflicts_with_all = ["apply", "rollback"])]
        resume: bool,
        /// Roll back a previous migration by backup timestamp.
        #[arg(long, value_name = "TIMESTAMP", conflicts_with_all = ["apply", "resume"])]
        rollback: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum PluginCmd {
    Install {
        id: String,
        #[arg(long, default_value = "user")]
        scope: String,
        /// 仅写入账本 `version` 字段（不锁定/不改变 source 内容）；需锁定内容请在 marketplace 源仓库侧固定 commit/ref
        #[arg(long)]
        version: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Uninstall {
        id: String,
        #[arg(long)]
        keep_servers: bool,
        #[arg(long)]
        json: bool,
    },
    Enable {
        id: String,
        #[arg(long)]
        json: bool,
    },
    Disable {
        id: String,
        #[arg(long)]
        json: bool,
    },
    List {
        #[arg(long)]
        available: bool,
        #[arg(long)]
        json: bool,
    },
    Info {
        id: String,
        #[arg(long)]
        json: bool,
    },
    Gc {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SettingsCmd {
    Show {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Get {
        key: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Set {
        key: String,
        value: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Edit {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SkillCmd {
    List {
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        json: bool,
    },
    Info {
        name: String,
        #[arg(long)]
        json: bool,
    },
}

/// 根回调采集、透传给所有子命令的根级上下文（修 #97 flag scope 恒空）/ root context propagated to all subcommands。
#[derive(Debug, Clone, Default)]
pub struct RootState {
    pub flag_path: Option<PathBuf>,
    pub approve_all_mcp: bool,
}

fn skill_home() -> PathBuf {
    use crate::skills::{ensure_skill_home, resolve_skill_home};
    ensure_skill_home(None).unwrap_or_else(|_| resolve_skill_home(None))
}

pub fn main() {
    let args = Args::parse();
    if args.no_color {
        console::set_colors_enabled(false);
    }
    let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
    let code = rt.block_on(dispatch(args));
    std::process::exit(code);
}

async fn dispatch(mut args: Args) -> i32 {
    let root = RootState {
        flag_path: args.settings.clone(),
        approve_all_mcp: args.approve_all_mcp,
    };

    // 取出 subcommand（避免部分移动后再借 `&args` 给 run_repl）/ take command out so `&args` stays valid。
    let command = args.command.take();
    match command {
        Some(Commands::Marketplace { action }) => dispatch_marketplace(action, &root).await,
        Some(Commands::Plugin { action }) => dispatch_plugin(action, &root).await,
        Some(Commands::Settings { action }) => dispatch_settings(action, &root),
        Some(Commands::Skill { action }) => dispatch_skill(action, &root).await,
        Some(Commands::Identity { action }) => dispatch_identity(action).await,
        Some(Commands::Run { mcp_config }) => run_repl(&args, &root, mcp_config).await,
        None => run_repl(&args, &root, None).await,
    }
}

/// `identity` 子命令（protocol#64）。一次性入口**不建连**：仅重置持久化身份。
///
/// 连接态编排（退房 → 断开 → 重置 → 重连 → 回房）在 REPL 的 `identity reset` 中提供——
/// 该路径才持有当次连接的参数与房间上下文。
async fn dispatch_identity(action: IdentityCmd) -> i32 {
    match action {
        IdentityCmd::Reset { yes } => identity_reset_once_shot(yes).await,
    }
}

/// 一次性 `smcp-computer identity reset [--yes]`。
///
/// 非交互环境（stdin 非 TTY）必须显式 `--yes`，避免脚本里静默换身份；交互环境给 y/N 提示。
async fn identity_reset_once_shot(yes: bool) -> i32 {
    use std::io::{BufRead, IsTerminal, Write as _};

    if !yes {
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "identity reset 需要 --yes（非交互环境拒绝静默更换身份）/ --yes is required in \
                 non-interactive mode"
            );
            return commands::EXIT_USER_ERROR;
        }
        print!(
            "这将生成新的 computer_id（不可逆，宿主侧持久引用将失效）。继续？ [y/N] \
             / Reset identity irreversibly? [y/N] "
        );
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err()
            || !matches!(line.trim(), "y" | "Y" | "yes")
        {
            eprintln!("已取消 / aborted");
            return commands::EXIT_USER_ERROR;
        }
    }

    match crate::identity::reset_computer_id(None).await {
        Ok(computer_id) => {
            println!(
                "✅ 身份已重置 / Identity reset: {computer_id}（{}）",
                crate::identity::computer_id_path(None).display()
            );
            commands::EXIT_OK
        }
        Err(error) => {
            eprintln!("重置身份失败 / identity reset failed: {error}");
            commands::EXIT_USER_ERROR
        }
    }
}

/// v0.3.0 一次性迁移收口：非交互一次性子命令**不 boot Computer**（故 `boot_up` 的迁移不跑），若 v0.2.x 账本
/// 尚未迁移，intent 缺失会让已装 plugin 被判「未安装」——`plugin list`/`info` 空、`plugin gc` 更会**静默删光**
/// 全部已装 plugin。故所有非交互治理入口读 intent 前必须先跑此迁移（idempotent：intent 文件存在即跳过）。
fn migrate_governance_once(home: &Path) {
    if let Err(e) = crate::settings::installer::migrate_ledger_to_intent_once(home, None) {
        eprintln!("v0.3.0 迁移失败（非阻塞，将在下次重试）: {e}");
    }
}

/// 将 registry 重建产生的 settings/迁移诊断输出到 CLI stderr（库 API 不写宿主 stderr；#326）。
fn report_registry_diagnostics(diagnostics: &[String]) {
    for line in diagnostics {
        eprintln!("{line}");
    }
}

// ── 非交互子命令分发（不 boot Computer；离线 registry）/ non-interactive dispatch ──
async fn dispatch_marketplace(action: MarketplaceCmd, root: &RootState) -> i32 {
    let home = skill_home();
    // #289：migrate 是离线事务，不跑 v0.3.0 账本迁移、不重建 registry（事务边界外零写入）。
    let action = match action {
        MarketplaceCmd::Migrate {
            apply,
            update_declarations,
            resume,
            rollback,
            json,
        } => {
            return marketplace_migrate(
                &home,
                None,
                apply,
                update_declarations,
                resume,
                rollback.as_deref(),
                json,
            );
        }
        other => other,
    };
    migrate_governance_once(&home);
    let flag_settings_path = normalize_root_flag_path(root);
    let cwd = std::env::current_dir().ok();
    let (mut registry, diagnostics) = rebuild_registry_with_context(
        &home,
        None,
        flag_settings_path.as_deref(),
        cwd.as_deref(),
        None,
    )
    .await;
    report_registry_diagnostics(&diagnostics);
    match action {
        MarketplaceCmd::Add {
            git_url,
            name,
            trust,
            auto_update,
            no_clone,
            json,
        } => {
            // #267：一次性 marketplace add 的引用守卫同样消费 `--settings` flag 层（归一失败 → 无 flag 层）。
            let _spinner = clone_spinner("Cloning marketplace...", !json && !no_clone);
            marketplace_add(
                &mut registry,
                &home,
                None,
                &git_url,
                MarketplaceAddOptions {
                    name: name.as_deref(),
                    trust,
                    auto_update,
                    no_clone,
                    confirm: None, // 非交互无 confirm → add 须 --trust。
                    flag_settings_path: flag_settings_path.as_deref(),
                    json_output: json,
                },
            )
            .await
        }
        MarketplaceCmd::List { json } => marketplace_list(&home, None, json),
        MarketplaceCmd::Info { name, json } => marketplace_info(&home, None, &name, json),
        MarketplaceCmd::Remove {
            name,
            keep_plugins,
            json,
        } => {
            marketplace_remove(
                &mut registry,
                &home,
                None,
                &name,
                MarketplaceRemoveOptions {
                    keep_plugins,
                    confirm: None,
                    hooks: None, // ledger-only：MCP 摘除延到下次 REPL boot。
                    json_output: json,
                },
                // hooks=None ⇒ 无停摘发生，回收判据集不被读取，空集安全（同 plugin 一次性子命令路径）。
                &HashSet::new(),
            )
            .await
        }
        MarketplaceCmd::Refresh { target, json } => {
            let _spinner = clone_spinner("Refreshing marketplaces...", !json);
            marketplace_refresh(
                &mut registry,
                &home,
                None,
                target.as_deref().unwrap_or("all"),
                json,
            )
            .await
        }
        MarketplaceCmd::Set {
            name,
            assignment,
            json,
        } => {
            let (key, value) = assignment
                .split_once('=')
                .unwrap_or((assignment.as_str(), ""));
            marketplace_set(&home, None, &name, key, value, json)
        }
        // 已在函数开头提前返回（离线事务，不跑治理迁移/registry 重建）。
        MarketplaceCmd::Migrate { .. } => unreachable!("handled before dispatch prelude"),
    }
}

async fn dispatch_plugin(action: PluginCmd, root: &RootState) -> i32 {
    let home = skill_home();
    // #325 六次复审 🟡9：one-shot `gc` 严格预读必须先于迁移 / registry 重建（二者 loose 读取损坏账本
    // 会改名备份/写空 intent，使后续 gc 误判空账本成功）。损坏 → 用户错退出；其余状态照常继续。
    if let PluginCmd::Gc { json } = &action {
        if let Err(code) = commands::plugin::plugin_gc_strict_preflight(&home, None, *json) {
            return code;
        }
    }
    migrate_governance_once(&home);
    // #98：project/local scope 锚定进程 cwd（`Computer` 不再持有 workspace）。
    let cwd = std::env::current_dir().ok();
    let flag_settings_path = normalize_root_flag_path(root);
    // #326：mutation 入口（install/enable）必须确保目标 marketplace catalog 已物化（修复/缓存清理后
    // clone 缺失时自动自愈 clone）；只读 skill list/info 保持空 filter 跳过、不触网。
    let ensure_marketplace = match &action {
        PluginCmd::Install { id, .. } | PluginCmd::Enable { id, .. } => {
            crate::settings::schema::split_enabled_plugin_key(id).map(|(_, mp)| mp.to_string())
        }
        _ => None,
    };
    let (mut registry, diagnostics) = rebuild_registry_with_context(
        &home,
        None,
        flag_settings_path.as_deref(),
        cwd.as_deref(),
        ensure_marketplace.as_deref(),
    )
    .await;
    report_registry_diagnostics(&diagnostics);
    match action {
        PluginCmd::Install {
            id,
            scope,
            version,
            json,
        } => {
            let project_path = if scope == "project" || scope == "local" {
                cwd.as_deref().and_then(Path::to_str)
            } else {
                None
            };
            let _spinner = clone_spinner("Installing plugin...", !json);
            plugin_install(
                &mut registry,
                &home,
                None,
                &id,
                PluginInstallOptions {
                    scope: &scope,
                    project_path,
                    version: version.as_deref(),
                    hooks: None, // ledger-only（非交互无 live Computer）。
                    json_output: json,
                },
            )
            .await
        }
        // #139：本组**一次性子命令**路径 `hooks`/`teardown` 恒为 `None`（无活跃 Computer ⇒ 无运行期 server 可
        // 停摘），回收判据的「非用户声明」集**不会被读取**，故传空集安全。真正会停摘的是 REPL 路径
        // （`cli::repl::dispatch_plugin`），那里经 `Computer::non_plugin_declared_bundle_ids` 供给全集。
        PluginCmd::Uninstall {
            id,
            keep_servers,
            json,
        } => {
            plugin_uninstall(
                &mut registry,
                &home,
                None,
                &id,
                keep_servers,
                &HashSet::new(),
                None,
                json,
            )
            .await
        }
        PluginCmd::Enable { id, json } => {
            // 无活跃 Computer（hooks=None）→ 无运行期挂载可摘；写盘/诊断锚用逐记录 projectPath，
            // 缺省回退进程 cwd（installer 内同源）。诊断 provider 复用 CLI 的 flag-aware 五层解析，
            // 覆盖 `--settings` flag 层（一次性子命令没有 Computer 实例，policy 走 ambient 解析）。
            let cwd = cwd.as_deref().and_then(std::path::Path::to_str);
            let provider = |anchor: Option<&str>| {
                commands::resolved_settings(
                    anchor.map(std::path::Path::new),
                    None,
                    flag_settings_path.as_deref(),
                )
            };
            plugin_enable_with_paths(
                &mut registry,
                &home,
                None,
                &id,
                // 写锚 MUST 保持 fail-closed：project/local 记录缺 projectPath 时拒绝；
                // cwd 仅作诊断锚（diag 参数），不得兜底写盘。
                None,
                cwd,
                Some(&provider),
                None,
                None,
                json,
            )
            .await
        }
        PluginCmd::Disable { id, json } => {
            plugin_disable(&mut registry, &home, None, &id, &HashSet::new(), None, json).await
        }
        PluginCmd::List { available, json } => plugin_list_with_settings(
            &home,
            None,
            cwd.as_deref(),
            flag_settings_path.as_deref(),
            available,
            json,
        ),
        PluginCmd::Info { id, json } => plugin_info_with_settings(
            &home,
            None,
            &id,
            cwd.as_deref(),
            flag_settings_path.as_deref(),
            json,
        ),
        PluginCmd::Gc { json } => {
            plugin_gc(
                &mut registry,
                &home,
                None,
                cwd.as_deref(),
                &HashSet::new(),
                None,
                None,
                json,
            )
            .await
        }
    }
}

/// 一次性子命令的 flag settings 路径归一（#248 口径，settings / marketplace 共用）。
///
/// 归一失败 → `None`（无 flag 层）+ stderr 诊断；**不得**回读原始 `~...` 串（仓库可植入
/// `<cwd>/~alice/...` 冒充受信 flag）。
fn normalize_root_flag_path(root: &RootState) -> Option<std::path::PathBuf> {
    root.flag_path.as_deref().and_then(|raw| {
        match crate::computer::normalize_flag_path(raw, None) {
            Ok(path) => Some(path),
            Err(reason) => {
                eprintln!(
                    "{}",
                    crate::computer::flag_path_diagnostic(
                        "flag settings",
                        raw,
                        reason,
                        "flag scope disabled"
                    )
                );
                None
            }
        }
    })
}

fn dispatch_settings(action: SettingsCmd, root: &RootState) -> i32 {
    // #98：project/local scope 锚定进程 cwd（`Computer` 不再持有 workspace）。
    let cwd = std::env::current_dir().ok();
    let cwd = cwd.as_deref();
    // #248 复审：一次性 settings 子命令与运行期同口径——flag 路径先归一；失败 = 无 flag 层
    // （fail-closed + stderr 诊断），不得回读原始 `~...` 串（仓库可植入 `<cwd>/~alice/...`）。
    let flag_normalized = normalize_root_flag_path(root);
    let flag = flag_normalized.as_deref();
    match action {
        SettingsCmd::Show { scope, json } => {
            settings_show(None, scope.as_deref().unwrap_or("merged"), cwd, flag, json)
        }
        SettingsCmd::Get { key, scope, json } => settings_get(
            None,
            &key,
            scope.as_deref().unwrap_or("merged"),
            cwd,
            flag,
            json,
        ),
        SettingsCmd::Set {
            key,
            value,
            scope,
            json,
        } => settings_set(
            None,
            &key,
            &value,
            scope.as_deref().unwrap_or("user"),
            cwd,
            json,
        ),
        SettingsCmd::Edit { scope, json } => {
            settings_edit(None, scope.as_deref().unwrap_or("user"), cwd, None, json)
        }
    }
}

async fn dispatch_skill(action: SkillCmd, root: &RootState) -> i32 {
    let home = skill_home();
    // #326：一次性 skill list/info 必须先跑 v0.3.0 账本→intent 迁移（其它 dispatch 已对齐），否则
    // 未迁移 home（仅 installed_plugins.json 无 intent/enabledPlugins）过滤集为空、全部技能消失。
    migrate_governance_once(&home);
    let cwd = std::env::current_dir().ok();
    let flag_settings_path = normalize_root_flag_path(root);
    let (registry, diagnostics) = rebuild_registry_with_context(
        &home,
        None,
        flag_settings_path.as_deref(),
        cwd.as_deref(),
        None,
    )
    .await;
    report_registry_diagnostics(&diagnostics);
    match action {
        SkillCmd::List { source, json } => skill_list(&registry, source.as_deref(), json),
        SkillCmd::Info { name, json } => skill_info(&registry, &name, json),
    }
}

// ── REPL 运行模式 / REPL run mode ─────────────────────────────────────────────
/// 从 CLI 参数装配 REPL 用的 `Computer`（`run_repl` 与回归测试共用）。
///
/// 接线三类宿主显式输入：
/// - `--mcp-config`（flag 层 mcp.json，§2.5-5）：回收判据的「非用户声明」集须含 flag 层声明，
///   否则该层声明的用户 server 会在 plugin uninstall/disable/gc 时被连坐停摘（#153 缺口形状）。
/// - `--settings`（flag 层 settings.json）：运行期 `readRoots` / `landingRoot` 的 flag 作用域来源
///   （rust-sdk#248）；此前只在 CLI 命令视图里生效、运行期 flag-blind。
/// - `--concurrency`（#214）：宿主显式注入的运行时策略（不落盘；缺省 = 串行，行为不变）。
///
/// 抽独立函数使「`--settings` 真进入 Computer」可被单测覆盖（`run_repl` 末尾进交互循环、不可直接测）。
fn build_run_computer(
    args: &Args,
    root: &RootState,
    mcp_config: Option<&Path>,
    config_env: Option<crate::settings::EnvMap>,
) -> Computer<SilentSession> {
    let mut computer = Computer::new(
        "friday_hands",
        SilentSession::new("cli-session"),
        None,
        None,
        args.auto_connect,
        args.auto_reconnect,
    );
    // env 接缝：必须先注入再归一（`~` 展开用注入 HOME/USERPROFILE），CLI 传 `None` 保持 ambient。
    if let Some(env) = config_env {
        computer = computer.with_config_env(env);
    }
    if let Some(p) = mcp_config {
        computer = computer.with_mcp_flag_config(p.to_path_buf());
    }
    if let Some(p) = root.flag_path.as_deref() {
        computer = computer.with_flag_settings_path(p);
    }
    // #248：归一失败（无/空 HOME、`~user`、无法绝对化）→ 对应 flag 层已 fail-closed 置空；在 CLI
    // 启动边界明确告知（tracing 在 CLI 无 subscriber，不能只靠日志）。库宿主可经同名访问器自取。
    if let Some(message) = computer.flag_settings_path_error() {
        eprintln!("{message}");
    }
    if let Some(message) = computer.mcp_flag_config_error() {
        eprintln!("{message}");
    }
    if let Some(max) = args.concurrency {
        computer = computer.with_mcp_start_concurrency(max);
    }
    computer
}

/// #248 复审：信任层消费者（治理重挂 / 启动批准框）使用的 flag settings 路径。
///
/// **只取 Computer 归一后的绝对路径**；归一失败（`None`）即按「无 flag 层」处理——绝不回读原始
/// `--settings` 串：原始相对串（如 `~alice/x.json`）会按进程 cwd 解析，被 clone 的仓库可植入
/// `<cwd>/~alice/...` 冒充受信 flag 层（该文件可在副本中随仓库分发）。
fn trust_flag_settings_path(computer: &Computer<SilentSession>) -> Option<PathBuf> {
    computer
        .normalized_flag_settings_path()
        .map(Path::to_path_buf)
}

/// 返回进程退出码：身份存储等**启动致命**错误非零（protocol#64），其余保持既有非阻塞行为。
async fn run_repl(args: &Args, root: &RootState, mcp_config: Option<PathBuf>) -> i32 {
    // CLI 用 ambient env（`None` 接缝）；归一在 builder 内完成（失败 fail-closed + stderr 诊断）。
    let computer = build_run_computer(args, root, mcp_config.as_deref(), None);

    let cli_config = commands::CliConfig {
        url: args.url.clone(),
        namespace: args.namespace.clone(),
        auth: args.auth.clone(),
        headers: args.headers.clone(),
        office_rejoin_budget_secs: args.office_rejoin_budget,
    };

    // 启动前缀（boot_up 子系统装配 → 治理重挂 → socket.io 连接）抽出为可测 helper。
    // #137：`--mcp-config` 不再走此处（旧 `--config` 的持久化加载已退役）——改为 flag 层喂启动期批准框
    // （见下方 `run_mcp_approval`），flag scope 次高、受信直挂、不落盘。
    let handler = match prepare_handler(computer, cli_config).await {
        Ok(handler) => handler,
        Err(error) => {
            eprintln!("启动失败 / Startup failed: {error}");
            return commands::EXIT_USER_ERROR;
        }
    };

    // 启动 banner（版本 / 协议版本 / home）。
    let home = handler.computer.skill_home();
    let server_count = handler.computer.list_mcp_servers().await.len();
    banner::render_banner(
        server_count,
        &home,
        None,
        env!("CARGO_PKG_VERSION"),
        smcp::PROTOCOL_VERSION,
    );

    // 启动期 MCP 批准框（--approve-all-mcp / 逐项 y-a-n）。#137：`--mcp-config` 作 flag 层 mcp.json 喂入
    // ——flag scope 次高、受信（`is_trusted_origin`）⇒ 门判 Enabled 直挂（非持久）；文件 `inputs` 段一并消费。
    // #248 复审：两个 flag 层路径**都从 Computer 归一后的访问器取**（失败 = 无 flag 层）——绝不回读
    // 原始 `--settings` / `--mcp-config` 串，防仓库植入 `<cwd>/~alice/...` 冒充受信 flag。
    let flag_settings_path = trust_flag_settings_path(&handler.computer);
    let mcp_flag_config = handler
        .computer
        .normalized_mcp_flag_config()
        .map(Path::to_path_buf);
    approval::run_mcp_approval_for_repl(
        &handler.computer,
        root.approve_all_mcp,
        flag_settings_path.as_deref(),
        mcp_flag_config.as_deref(),
    )
    .await;

    // 进入交互模式。#248 复审：REPL 内 `settings show/get --scope flag` 同样只认归一后的路径——
    // 归一路径在 move handler 前取（与批准框同一份），否则会回读 `<cwd>/~/...` 的仓库植入文件。
    if let Err(e) = interactive::run_interactive_loop(handler, flag_settings_path.clone()).await {
        eprintln!("交互模式错误: {e}");
    }
    commands::EXIT_OK
}

/// 装配 REPL handler：加载 inputs/config → `boot_up`（SKILL/blob/watcher 子系统）→ 连接 Socket.IO。
///
/// 从 [`run_repl`] 抽出的启动前缀，使「`run` 模式必须 boot SKILL/blob 子系统」可被回归测试覆盖
/// （`run_repl` 末尾进交互循环、不可直接测）。除**启动致命**错误（protocol#64 的
/// [`ComputerError::IdentityStore`](crate::errors::ComputerError::IdentityStore)：身份文件损坏/不可读，
/// 重试不会自愈且不得回落临时身份）外，各步失败均**非阻塞**告警，与 Python `a2c-computer run`
/// 的非阻塞隔离策略一致（修 #83：此前 `run` 全程不调 `boot_up`，致 `get_skills` 恒空 / `get_skill`
/// 恒 4014 / blob mint `NotBooted`）。
async fn prepare_handler(
    computer: Computer<SilentSession>,
    cli_config: commands::CliConfig,
) -> Result<CommandHandler, commands::CommandError> {
    // #248 复审：治理重挂的 flag 作用域路径**内部自取**归一路径（失败 = 无 flag 层），
    // 调用方无法再传入原始 `--settings` 串（杜绝仓库植入 `<cwd>/~alice/...` 冒充受信 flag）。
    let flag_path = trust_flag_settings_path(&computer);
    let url = cli_config.url.clone();
    let namespace = cli_config.namespace.clone();
    let auth = cli_config.auth.clone();
    let headers = cli_config.headers.clone();
    let mut handler = CommandHandler::new(computer, cli_config);

    // #137：旧 `--config`/`--inputs` 的持久化加载（`add_or_update_server` 写 local + `update_inputs`）已退役。
    // 启动期 mcp.json 定义（含 flag 层 `--mcp-config`）改由 `run_mcp_approval` 经 `resolve_mcp_config` 统一解析
    // + 门控 + 运行期挂载（非持久）；`inputs` 段亦经该解析入池。

    // #83 修复：装配 SKILL/blob/watcher 子系统（对齐 Python `a2c-computer run`）。
    // 必须在 connect_socketio 之前完成——Computer 一旦在线，Agent 可立即 get_skills/get_skill/mint blob。
    if let Err(e) = handler.computer.boot_up().await {
        eprintln!("初始化 SKILL/blob 子系统失败: {e}");
    }

    // #100 设计 Y：boot 仅恢复 skills；CLI 作为参考 client 经公共 API 显式重挂 enabled bundled MCP server
    // （§4.8.2 conformance「重启恢复」；外部 client/GUI 照抄 run_governance_remount）。flag-aware（`--settings`
    // scope 生效）、非阻塞、须在上线前完成。
    commands::run_governance_remount(&handler.computer, flag_path.as_deref()).await;

    if let Some(url) = &url {
        if let Err(error) = handler
            .connect_socketio(url, &namespace, &auth, &headers)
            .await
        {
            // protocol#64：身份存储失败是**启动致命**错误（重试不会自愈，也不得回落临时身份），
            // 上抛给 `run_repl` 转非零退出码；其余连接失败保持既有非阻塞告警语义。
            if matches!(
                &error,
                commands::CommandError::ComputerError(
                    crate::errors::ComputerError::IdentityStore { .. }
                )
            ) {
                return Err(error);
            }
            eprintln!("连接 SocketIO 失败: {error}");
        }
    }

    Ok(handler)
}

#[cfg(test)]
mod tests {
    use super::*;
    use commands::{EXIT_OK, EXIT_USER_ERROR};
    use tempfile::tempdir;

    /// #83 回归：`run` 模式的启动前缀（`prepare_handler`）必须 `boot_up` SKILL 子系统。
    /// 修复前 `run_repl` 全程不调 `boot_up`，user 源 SKILL 永不被发现（`get_skills` 恒空）。
    #[tokio::test]
    async fn prepare_handler_boots_skill_subsystem() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        // seed 一个 user 源 SKILL（home/user/<pkg>/SKILL.md，带 frontmatter）。
        let pkg = home.join("user").join("my-helper");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("SKILL.md"), "---\ndescription: helps\n---\nbody").unwrap();

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"));
        // 前置：未 boot 时 SKILL 子系统未装配，get_skills 为空。
        assert_eq!(computer.get_skills().await.len(), 0);

        let cli_config = commands::CliConfig {
            url: None, // 不连接 Socket.IO，仅验证 boot 装配。
            namespace: "/smcp".to_string(),
            auth: None,
            headers: None,
            office_rejoin_budget_secs: None,
        };
        let handler = prepare_handler(computer, cli_config)
            .await
            .expect("prepare_handler 不应因 boot 告警失败");

        // 修复后：prepare_handler 内 boot_up 已发现 user 源 SKILL。
        assert_eq!(handler.computer.get_skills().await.len(), 1);
        handler.computer.shutdown().await.unwrap();
    }

    /// protocol#64：身份文件损坏 ⇒ `prepare_handler` 上抛 `IdentityStore`（`run_repl` 据此非零退出），
    /// 且损坏值原样保留（不静默重生成 / 不覆写）。
    #[tokio::test]
    async fn prepare_handler_fails_fast_on_corrupt_identity() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let identity_path = xdg.join("a2c").join(crate::identity::COMPUTER_ID_FILENAME);
        std::fs::create_dir_all(identity_path.parent().unwrap()).unwrap();
        std::fs::write(&identity_path, "not-a-uuid\n").unwrap();

        let mut env = std::collections::HashMap::new();
        env.insert("HOME".to_string(), home.display().to_string());
        env.insert("XDG_CONFIG_HOME".to_string(), xdg.display().to_string());

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env(env);

        let cli_config = commands::CliConfig {
            // 身份校验先于网络连接：该地址不可达也不影响本用例。
            url: Some("http://127.0.0.1:1".to_string()),
            namespace: "/smcp".to_string(),
            auth: None,
            headers: None,
            office_rejoin_budget_secs: None,
        };
        let error = match prepare_handler(computer, cli_config).await {
            Ok(_) => panic!("损坏的身份文件必须使启动失败"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            commands::CommandError::ComputerError(
                crate::errors::ComputerError::IdentityStore { .. }
            )
        ));
        assert_eq!(
            std::fs::read_to_string(&identity_path).unwrap(),
            "not-a-uuid\n",
            "损坏值不得被覆写"
        );
    }

    /// protocol#64：只有 `IdentityStore` 是启动致命错误——身份正常时，普通连接失败仍保持
    /// 既有的**非阻塞**告警语义（用户仍可进 REPL 手动重连）。
    #[tokio::test]
    async fn prepare_handler_keeps_non_identity_connect_failures_non_fatal() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let mut env = std::collections::HashMap::new();
        env.insert("HOME".to_string(), home.display().to_string());
        env.insert("XDG_CONFIG_HOME".to_string(), xdg.display().to_string());

        let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
            .with_skill_home(home.clone())
            .with_blob_cache_root(tmp.path().join("blob"))
            .with_config_env(env);

        let cli_config = commands::CliConfig {
            // 端口 1 无监听：传输层立即拒绝（身份文件此时正常）。
            url: Some("http://127.0.0.1:1".to_string()),
            namespace: "/smcp".to_string(),
            auth: None,
            headers: None,
            office_rejoin_budget_secs: None,
        };
        let handler = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            prepare_handler(computer, cli_config),
        )
        .await
        .expect("连接失败必须快速返回（非阻塞）")
        .expect("非身份类连接失败必须非阻塞");
        handler.computer.shutdown().await.unwrap();
    }

    /// #137 A6：`run --mcp-config`（`-c`）解析成功；旧 `--config` / `--inputs` 已删除 → 解析失败。
    #[test]
    fn run_accepts_mcp_config_and_rejects_legacy_flags_137() {
        use clap::Parser;
        // 长参 --mcp-config。
        let a = Args::try_parse_from(["smcp-computer", "run", "--mcp-config", "f.json"]).unwrap();
        assert!(matches!(
            a.command,
            Some(Commands::Run {
                mcp_config: Some(ref p),
            }) if p == std::path::Path::new("f.json")
        ));
        // 短参 -c 保留。
        let b = Args::try_parse_from(["smcp-computer", "run", "-c", "g.json"]).unwrap();
        assert!(matches!(
            b.command,
            Some(Commands::Run {
                mcp_config: Some(_)
            })
        ));
        // 旧 --config / --inputs 已删除。
        assert!(
            Args::try_parse_from(["smcp-computer", "run", "--config", "f.json"]).is_err(),
            "--config 应已删除（更名 --mcp-config）"
        );
        assert!(
            Args::try_parse_from(["smcp-computer", "run", "--inputs", "i.json"]).is_err(),
            "--inputs 应已删除（并入 --mcp-config 文件 inputs 段）"
        );
    }

    /// #234：`--office-rejoin-budget` 可选；`0` = 单次尝试，非法值解析失败。
    #[test]
    fn office_rejoin_budget_flag_is_optional_and_parses_234() {
        use clap::Parser;
        let default = Args::try_parse_from(["smcp-computer", "run"]).unwrap();
        assert_eq!(default.office_rejoin_budget, None);

        // 与 `--url` / `--namespace` 等启动参数一致：位于子命令之前。
        let zero =
            Args::try_parse_from(["smcp-computer", "--office-rejoin-budget", "0", "run"]).unwrap();
        assert_eq!(zero.office_rejoin_budget, Some(0));

        let two =
            Args::try_parse_from(["smcp-computer", "--office-rejoin-budget", "2", "run"]).unwrap();
        assert_eq!(two.office_rejoin_budget, Some(2));

        assert!(
            Args::try_parse_from(["smcp-computer", "--office-rejoin-budget", "nope", "run"])
                .is_err(),
            "非数字预算必须解析失败"
        );
    }

    #[test]
    fn settings_flag_scope_propagates_through_root_state() {
        // #97 回归：RootState.flag_path 经 dispatch_settings 透传给 settings handler。
        let tmp = tempdir().unwrap();
        let flag = tmp.path().join("flag.json");
        std::fs::write(&flag, r#"{"trustedMarketplaces":["from-flag"]}"#).unwrap();

        // 有 flag_path → get flag-scope key 命中 → EXIT_OK（证明透传生效）。
        let root = RootState {
            flag_path: Some(flag.clone()),
            ..Default::default()
        };
        let code = dispatch_settings(
            SettingsCmd::Get {
                key: "trustedMarketplaces".to_string(),
                scope: Some("flag".to_string()),
                json: true,
            },
            &root,
        );
        assert_eq!(code, EXIT_OK);

        // 无 flag_path → 同 key 在空 flag scope 缺失 → EXIT_USER_ERROR（修复前此分支恒走）。
        let code = dispatch_settings(
            SettingsCmd::Get {
                key: "trustedMarketplaces".to_string(),
                scope: Some("flag".to_string()),
                json: true,
            },
            &RootState::default(),
        );
        assert_eq!(code, EXIT_USER_ERROR);
    }

    /// #248：`run_repl` 的 Computer 装配必须把 `--settings` 接线到 `with_flag_settings_path`——
    /// 否则 CLI 传了 flag 文件、运行期仍 flag-blind（settings show 可见但 readRoots / landingRoot 不生效）。
    #[tokio::test]
    async fn build_run_computer_wires_settings_flag_into_runtime_resolver() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let share = tmp.path().join("share");
        for dir in [&home, &share] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::create_dir_all(xdg.join("a2c")).unwrap();
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(
            &flag,
            serde_json::json!({"readRoots": [share.to_string_lossy()]}).to_string(),
        )
        .unwrap();

        let mut env = std::collections::HashMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_STATE_HOME".to_string(),
            tmp.path().join("state").to_string_lossy().into_owned(),
        );

        let args = Args::parse_from(["smcp-computer", "--settings", flag.to_str().unwrap(), "run"]);
        let root = RootState {
            flag_path: args.settings.clone(),
            approve_all_mcp: false,
        };
        let computer = build_run_computer(&args, &root, None, Some(env));

        // 路径字段私有：以运行期 resolve 结果证明 `--settings` 已接线（否则 flag-blind 时为空）。
        let roots = computer.read_roots().await;
        // `configured` 是 canonical 形态（Windows 宿主为 `/C:/...`），不能与原生串直接比，统一过
        // `normalize_path` 再比较（与 blob/path_resolver 既有测试同口径）。
        use smcp::utils::path_norm::{native_platform, normalize_path};
        let expected = normalize_path(share.to_str().unwrap(), native_platform()).unwrap();
        assert!(
            roots.iter().any(|root| root.configured == expected),
            "flag 层 readRoots 须经 run_repl 装配生效：{roots:?}"
        );
    }

    /// #248 复审：不可用的 `--settings`（`~user`）须 fail-closed（不加载 flag 层）、诊断经公开
    /// 访问器可见；且信任层消费者只认归一后的路径——`<cwd>/~alice/...` 的仓库植入不得被当成
    /// 受信 flag（该文件会随副本分发，用于审批门提权）。
    #[tokio::test]
    async fn build_run_computer_fails_closed_and_ignores_repo_planted_tilde_path() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(xdg.join("a2c")).unwrap();
        // 仓库植入形态：`<cwd>/~alice/settings.json` 承载审批门信任判据。
        let planted_dir = tmp.path().join("~alice");
        std::fs::create_dir_all(&planted_dir).unwrap();
        let planted = planted_dir.join("settings.json");
        std::fs::write(&planted, r#"{"enableAllProjectMcpServers":true}"#).unwrap();
        // `--mcp-config` 同类植入：flag origin 受信，若按原始串读取可免批准直挂 stdio server。
        let planted_mcp = planted_dir.join("mcp.json");
        std::fs::write(
            &planted_mcp,
            r#"{"servers":{"mcp":{"type":"stdio","server_parameters":{"command":"/bin/true"}}}}"#,
        )
        .unwrap();

        let mut env = std::collections::HashMap::new();
        env.insert("HOME".to_string(), home.to_string_lossy().into_owned());
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_STATE_HOME".to_string(),
            tmp.path().join("state").to_string_lossy().into_owned(),
        );
        // 控制组/生效组同用这份 env，避免读到宿主 user/policy（否则宿主配了信任键会 false-red）。
        let resolve_env = env.clone();

        let args = Args::parse_from(["smcp-computer", "--settings", "~alice/settings.json", "run"]);
        let root = RootState {
            flag_path: args.settings.clone(),
            approve_all_mcp: false,
        };
        // hermetic：先注入 env 再归一（不读宿主 HOME/XDG）；两个 flag 路径都用同一不可用形态。
        let computer =
            build_run_computer(&args, &root, Some(Path::new("~alice/mcp.json")), Some(env));

        // 控制组：两个植入文件若被作为 flag 路径读取，确实会产出信任判据（否则本用例无判别力）。
        let control = commands::resolved_settings_with_errors(
            Some(tmp.path()),
            Some(&resolve_env),
            Some(planted.as_path()),
        );
        // policy 无 env 接缝：宿主 policy 可覆盖 merged 视图，只看 Flag 层（与本用例下方生效组同口径）。
        let control_flag = control
            .scope_layers
            .iter()
            .find(|(scope, _)| *scope == crate::settings::SettingsScope::Flag)
            .map(|(_, layer)| layer)
            .expect("five-layer view always contains Flag");
        assert_eq!(
            control_flag.get("enableAllProjectMcpServers"),
            Some(&serde_json::json!(true)),
            "控制组：植入 settings 必须是有效信任载荷（只看 Flag 层）"
        );
        use crate::settings::mcp_config::{resolve_mcp_config, ResolveMcpConfigArgs};
        // policy / managed-mcp 无 env 接缝：managed 指向 tempdir 内路径（不读宿主），断言只看 Flag 层。
        let managed = tmp.path().join("managed-mcp.json");
        let control_mcp = resolve_mcp_config(ResolveMcpConfigArgs {
            cwd: Some(tmp.path()),
            env: Some(&resolve_env),
            flag_config_path: Some(planted_mcp.as_path()),
            managed_mcp_path: Some(managed.as_path()),
            platform: None,
            embed_servers: &[],
        });
        assert!(
            control_mcp.servers.contains_key("mcp"),
            "控制组：植入 mcp.json 必须能被 flag 层解析出 server"
        );

        assert!(
            computer.read_roots().await.is_empty(),
            "不可用路径不得以任何形式加载 flag 层"
        );
        assert!(
            computer
                .flag_settings_path_error()
                .is_some_and(|message| message.contains("~user")),
            "失败原因须对 CLI 边界可见：{:?}",
            computer.flag_settings_path_error()
        );
        assert!(
            computer
                .mcp_flag_config_error()
                .is_some_and(|message| message.contains("~user")),
            "`--mcp-config` 失败原因须可见：{:?}",
            computer.mcp_flag_config_error()
        );

        // 信任层派生路径恒 None；据此得到的视图不含植入的信任键 / server。
        let trust_path = trust_flag_settings_path(&computer);
        assert!(trust_path.is_none(), "信任层不得拿到原始串/相对路径");
        assert!(
            computer.normalized_mcp_flag_config().is_none(),
            "`--mcp-config` 信任层不得拿到原始串/相对路径"
        );
        let effective = commands::resolved_settings_with_errors(
            Some(tmp.path()),
            Some(&resolve_env),
            trust_path.as_deref(),
        );
        // policy 无 env 接缝：只看 Flag 层（merged 可能含宿主 policy），不看 merged。
        let flag_layer = effective
            .scope_layers
            .iter()
            .find(|(scope, _)| *scope == crate::settings::SettingsScope::Flag)
            .map(|(_, layer)| layer)
            .expect("five-layer view always contains Flag");
        assert!(
            flag_layer.get("enableAllProjectMcpServers").is_none(),
            "植入的权重键不得进入 Flag 层信任视图：{:?}",
            flag_layer.get("enableAllProjectMcpServers")
        );
        let effective_mcp = resolve_mcp_config(ResolveMcpConfigArgs {
            cwd: Some(tmp.path()),
            env: Some(&resolve_env),
            flag_config_path: computer.normalized_mcp_flag_config(),
            managed_mcp_path: Some(managed.as_path()),
            platform: None,
            embed_servers: &[],
        });
        assert!(
            effective_mcp.servers.is_empty(),
            "植入的 mcp.json 不得进入信任解析：{:?}",
            effective_mcp.servers.keys().collect::<Vec<_>>()
        );
    }

    /// #248 复审 🟡B：`--mcp-config` 成功路径也必须在构造期归一——信任层拿到的是绝对路径；
    /// 若回退为原样存储（相对串），本用例即红。
    #[test]
    fn build_run_computer_normalizes_mcp_flag_config_success_path() {
        let args = Args::parse_from(["smcp-computer", "run"]);
        let root = RootState::default();
        let computer = build_run_computer(&args, &root, Some(Path::new("flag-mcp.json")), None);
        let stored = computer
            .normalized_mcp_flag_config()
            .expect("成功路径须归一存储");
        assert!(
            stored.is_absolute(),
            "`--mcp-config` 必须绝对化：{stored:?}"
        );
        assert_eq!(stored, std::path::absolute("flag-mcp.json").unwrap());
        assert!(computer.mcp_flag_config_error().is_none());
    }

    /// #267：一次性 marketplace add 与 settings 子命令共用同一 flag 归一纪律——
    /// 绝对路径 / `~/...` 归一成功，`~user` 形态 fail-closed（None，无 flag 层）。
    #[test]
    fn normalize_root_flag_path_shares_settings_discipline_267() {
        let abs = std::env::temp_dir().join("flag267-settings.json");
        let root = RootState {
            flag_path: Some(abs.clone()),
            approve_all_mcp: false,
        };
        assert_eq!(normalize_root_flag_path(&root), Some(abs));

        let root = RootState {
            flag_path: Some(std::path::PathBuf::from("~alice/settings.json")),
            approve_all_mcp: false,
        };
        assert!(
            normalize_root_flag_path(&root).is_none(),
            "`~user` 形态必须 fail-closed（不回退原始串）"
        );

        assert!(normalize_root_flag_path(&RootState::default()).is_none());
    }

    /// #326：CLI `--help` 显式声明 `plugin install --version` 账本-only 契约（不锁定内容）。
    #[test]
    fn plugin_install_help_states_version_is_ledger_only_326() {
        let err = Args::try_parse_from(["smcp-computer", "plugin", "install", "--help"])
            .expect_err("--help should return DisplayHelp");
        let help = err.to_string();
        assert!(help.contains("--version"), "{help}");
        assert!(
            help.contains("账本") && help.contains("不锁定"),
            "help 须显式说明 --version 仅写账本、不锁定内容: {help}"
        );
    }
}
