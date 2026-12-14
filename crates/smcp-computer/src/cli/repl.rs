/*!
* 文件名: repl.rs
* 作者: JQQ
* 创建日期: 2026/06/10
* 最后修改日期: 2026/06/10
* 版权: 2023 JQQ. All rights reserved.
* 依赖: async-trait, console
* 描述: REPL governance 命令分发（marketplace/plugin/settings/skill）/ REPL governance dispatch.
*
* 对标 Python 各命令模块的 `repl_dispatch`：把 REPL 行解析为 flags → 调 handler（绑定活跃 `Computer` 的
* registry/home/session）；变更后触发去抖 emit（`mark_skills_dirty`）。Rust 经 `Computer::skill_registry_arc`
* 取写锁拿 `&mut SkillRegistry`，`CliMcpHooks` 装配 MCP 注入回调，`ReplConfirm`/`ReplTeardown` 走 stdin 交互。
*
 * **锁序（#106 后）**：本路径取 `skill_registry.write` → 经 hooks 调 `add_or_update_server`/`remove_server`
 * 取 `mcp_manager` 锁。运行期 MCP 变化消费者（McpChangeReactor）已并发接线、取 `mcp_manager.read` →
 * `skill_registry.write`（相反序）；为消除 ABBA，`add_or_update_server` 惰性初始化改为「先 read 探测、仅 None 才
 * write」，使 post-boot 本路径退化为 `skill_registry.write` → `mcp_manager.read`，与消费者读锁读读相容（详见
 * computer.rs `add_or_update_server` / `restage_mcp_skills` 注释）；写锁在 `mark_skills_dirty` 前均显式 `drop`。
*/

use std::path::Path;

use async_trait::async_trait;

use super::commands::marketplace::{
    marketplace_add, marketplace_info, marketplace_list, marketplace_migrate, marketplace_refresh,
    marketplace_remove_with_changes, marketplace_set, MarketplaceAddOptions,
    MarketplaceRemoveOptions,
};
use super::commands::plugin::{
    plugin_disable, plugin_enable_with_paths, plugin_gc, plugin_info_with_settings, plugin_install,
    plugin_list_with_settings, plugin_uninstall_with_changes, PluginInstallOptions,
};
use super::commands::settings::{
    is_emit_key, settings_edit, settings_get, settings_set, settings_show,
};
use super::commands::skill::{skill_info, skill_list};
use super::commands::{flag_value, msg_warn, CliMcpHooks, Confirm, EXIT_OK, EXIT_PARTIAL};
use super::progress::clone_spinner;
use crate::computer::{Computer, Session};
use crate::settings::reconciler::McpTeardown;

// ── 交互回调（stdin）/ interactive callbacks via stdin ────────────────────────
async fn read_line_async(prompt: String) -> String {
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        line.trim().to_lowercase()
    })
    .await
    .unwrap_or_default()
}

/// REPL y/N 确认（信任 / 移除 / gc）/ REPL y/N confirm。
struct ReplConfirm;

#[async_trait]
impl Confirm for ReplConfirm {
    async fn confirm(&self, target: &str) -> bool {
        let ans = read_line_async(format!("⚠ confirm: {target}\n  Continue? [y/N]: ")).await;
        matches!(ans.as_str(), "y" | "yes")
    }
}

/// gc 批量停摘 bundled server / batch teardown for gc。
struct ReplTeardown<'a, S: Session> {
    comp: &'a Computer<S>,
}

#[async_trait]
impl<S: Session> McpTeardown for ReplTeardown<'_, S> {
    async fn teardown(&self, servers: Vec<crate::mcp_clients::model::BundleId>) {
        for id in servers {
            // #113 S6：gc 停摘 bundled server 走**运行期卸载**（不删 config 声明）——bundled 归属 ledger、非用户 config。
            // #139/#141：按 **bundle_id** 精确停摘——经合并后的 `unmount_server(&BundleId)`（R4）。
            if let Err(e) = self.comp.unmount_server(&id).await {
                tracing::warn!(bundle_id = %id.as_str(), error = %e, "gc teardown: unmount failed");
            }
        }
    }
}

// ── 行解析辅助 / line-parse helpers ──────────────────────────────────────────
fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn positionals(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .collect()
}

fn split_plugin_id(plugin_id: &str) -> Option<(String, String)> {
    crate::settings::schema::split_enabled_plugin_key(plugin_id)
        .map(|(plugin, marketplace)| (plugin.to_string(), marketplace.to_string()))
}

// ── marketplace ──────────────────────────────────────────────────────────────
pub async fn dispatch_marketplace<S: Session>(comp: &Computer<S>, parts: &[&str]) {
    let sub = parts[1].to_lowercase();
    let args: Vec<String> = parts[2..].iter().map(|s| s.to_string()).collect();
    let json = has_flag(&args, "--json");
    let pos = positionals(&args);
    let home = comp.skill_home();
    let reg_arc = comp.skill_registry_arc();
    // #326 六轮：所有 REPL marketplace 子命令统一消费注入实例的 config_env（与 plugin 分支一致），
    // 避免 non_plugin / trust / remove 等读宿主配置或写宿主 ~/.config/a2c/settings.json。
    let env = comp.config_env();
    let confirm = ReplConfirm;

    match sub.as_str() {
        "add" => {
            let Some(url) = pos.first() else {
                msg_warn("usage: marketplace add <git-url> [--name N (expected manifest name)] [--trust] [--auto-update] [--no-clone]");
                return;
            };
            let no_clone = has_flag(&args, "--no-clone");
            let name = flag_value(&args, "--name");
            let mut registry = reg_arc.write().await;
            let _spinner = clone_spinner("Cloning marketplace...", !json && !no_clone);
            let code = marketplace_add(
                &mut registry,
                &home,
                env,
                url,
                MarketplaceAddOptions {
                    name: name.as_deref(),
                    trust: has_flag(&args, "--trust"),
                    auto_update: has_flag(&args, "--auto-update"),
                    no_clone,
                    confirm: Some(&confirm),
                    // #267：REPL 的 `--settings`（构造期已归一）参与引用守卫 flag 层。
                    flag_settings_path: comp.normalized_flag_settings_path(),
                    json_output: json,
                },
            )
            .await;
            drop(_spinner);
            drop(registry);
            if code == EXIT_OK {
                comp.mark_skills_dirty();
            }
        }
        "list" => {
            marketplace_list(&home, env, json);
        }
        "info" => {
            let Some(name) = pos.first() else {
                msg_warn("usage: marketplace info <name>");
                return;
            };
            marketplace_info(&home, env, name, json);
        }
        "remove" | "rm" => {
            let Some(name) = pos.first() else {
                msg_warn("usage: marketplace remove <name> [--keep-plugins]");
                return;
            };
            let hooks = CliMcpHooks::new(comp, None, None).await;
            // #139：marketplace 级联卸载的回收判据数据源（全集）——传空集会连坐用户/宿主自有 server。
            let non_plugin = comp.non_plugin_declared_bundle_ids(&home, env);
            let mut registry = reg_arc.write().await;
            let (_code, changed) = marketplace_remove_with_changes(
                &mut registry,
                &home,
                env,
                name,
                MarketplaceRemoveOptions {
                    keep_plugins: has_flag(&args, "--keep-plugins"),
                    confirm: Some(&confirm),
                    hooks: Some(&hooks),
                    json_output: json,
                },
                &non_plugin,
            )
            .await;
            drop(registry);
            // 四次复审：级联卸载「部分成功 + Err」/ 部分 prune 也已改变本地状态（registry/账本），
            // 不只 EXIT_OK 才标脏；无变化错误（如首个 victim 即失败）不标脏。
            if changed {
                comp.mark_skills_dirty();
            }
        }
        "refresh" => {
            let target = pos.first().map(String::as_str).unwrap_or("all").to_string();
            let mut registry = reg_arc.write().await;
            let _spinner = clone_spinner("Refreshing marketplaces...", !json);
            let code = marketplace_refresh(&mut registry, &home, env, &target, json).await;
            drop(_spinner);
            drop(registry);
            if code == EXIT_OK {
                comp.mark_skills_dirty();
            }
        }
        "set" => {
            if pos.len() < 2 || !pos[1].contains('=') {
                msg_warn("usage: marketplace set <name> auto-update=<bool>");
                return;
            }
            let (key, value) = pos[1].split_once('=').unwrap_or((pos[1].as_str(), ""));
            marketplace_set(&home, env, &pos[0], key, value, json);
        }
        "migrate" => {
            // 写入路径只在非交互 CLI 提供；REPL 仅 dry-run（或明确报 usage），避免与 clap 约束分叉。
            if has_flag(&args, "--apply") {
                msg_warn(
                    "marketplace migrate --apply is only supported in the non-interactive CLI \
                     (run: smcp-computer marketplace migrate --apply)",
                );
                return;
            }
            let has_rollback_flag = args.iter().any(|a| a == "--rollback");
            let rollback = flag_value(&args, "--rollback");
            if has_rollback_flag && rollback.is_none() {
                msg_warn("usage: marketplace migrate --rollback <timestamp>");
                return;
            }
            if rollback.is_some() || has_flag(&args, "--resume") {
                msg_warn(
                    "marketplace migrate --resume/--rollback are only supported in the \
                     non-interactive CLI",
                );
                return;
            }
            let code = marketplace_migrate(
                &home,
                env,
                false,
                has_flag(&args, "--update-declarations"),
                false,
                None,
                json,
            );
            if code == EXIT_OK || code == EXIT_PARTIAL {
                comp.mark_skills_dirty();
            }
        }
        other => msg_warn(&format!("unknown marketplace subcommand: {other}")),
    }
}

// ── plugin ───────────────────────────────────────────────────────────────────
pub async fn dispatch_plugin<S: Session>(comp: &Computer<S>, parts: &[&str]) {
    let sub = parts[1].to_lowercase();
    let args: Vec<String> = parts[2..].iter().map(|s| s.to_string()).collect();
    let json = has_flag(&args, "--json");
    let pos = positionals(&args);
    let home = comp.skill_home();
    let reg_arc = comp.skill_registry_arc();
    // #326 五轮：所有 REPL plugin 子命令统一消费注入实例的 config_env（list/info/gc 已用；install/
    // uninstall/enable/disable 与 non_plugin 同源，避免 user-scope 写入落到 ambient HOME/XDG）。
    let env = comp.config_env();
    // #326 五轮：与 CLI 同款 strict 预读——损坏 legacy 账本不得经 handler loose 读取改名。
    if super::commands::plugin::plugin_gc_strict_preflight(&home, env, json).is_err() {
        return;
    }
    // #98：project/local scope 锚定进程 cwd（`Computer` 不再持有 workspace）。
    let cwd = std::env::current_dir().ok();
    // #326：REPL plugin list/info 与 skill/plugin CLI 一致消费 `--settings` flag 层（构造期已归一）。
    let flag_settings_path = comp.normalized_flag_settings_path();

    match sub.as_str() {
        "install" => {
            let Some(id) = pos.first() else {
                msg_warn("usage: plugin install <plugin>@<marketplace> [--version V] [--scope S]");
                return;
            };
            let Some((plugin, marketplace)) = split_plugin_id(id) else {
                msg_warn(&crate::settings::schema::invalid_plugin_id_message(id));
                return;
            };
            let scope = flag_value(&args, "--scope").unwrap_or_else(|| "user".to_string());
            let version = flag_value(&args, "--version");
            let project_path = if scope == "project" || scope == "local" {
                cwd.as_deref().and_then(Path::to_str)
            } else {
                None
            };
            let hooks = CliMcpHooks::new(comp, Some(plugin), Some(marketplace)).await;
            let mut registry = reg_arc.write().await;
            let _spinner = clone_spinner("Installing plugin...", !json);
            let code = plugin_install(
                &mut registry,
                &home,
                env,
                id,
                PluginInstallOptions {
                    scope: &scope,
                    project_path,
                    version: version.as_deref(),
                    hooks: Some(&hooks),
                    json_output: json,
                },
            )
            .await;
            drop(_spinner);
            drop(registry);
            if code == EXIT_OK {
                comp.mark_skills_dirty();
            }
        }
        "uninstall" => {
            let Some(id) = pos.first() else {
                msg_warn("usage: plugin uninstall <plugin>@<marketplace> [--keep-servers]");
                return;
            };
            let hooks = CliMcpHooks::new(comp, None, None).await;
            // #139：回收判据数据源（durable + flag + embed 的 `origin != plugin` 全集）——传空集会连坐
            // 用户/宿主自有 server。
            let non_plugin = comp.non_plugin_declared_bundle_ids(&home, env);
            let mut registry = reg_arc.write().await;
            let (_code, changed) = plugin_uninstall_with_changes(
                &mut registry,
                &home,
                env,
                id,
                has_flag(&args, "--keep-servers"),
                &non_plugin,
                Some(&hooks),
                json,
            )
            .await;
            drop(registry);
            // 五次复审：Err 但已发生部分变更（mutated=true）也须标脏/广播；零变更 Err/ no-op 不标脏。
            if changed {
                comp.mark_skills_dirty();
            }
        }
        "enable" => {
            let Some(id) = pos.first() else {
                msg_warn("usage: plugin enable <plugin>@<marketplace>");
                return;
            };
            let Some((plugin, marketplace)) = split_plugin_id(id) else {
                msg_warn(&crate::settings::schema::invalid_plugin_id_message(id));
                return;
            };
            let hooks = CliMcpHooks::new(comp, Some(plugin), Some(marketplace)).await;
            // #286：写后失败对本次新挂做 §4.9.1-2 三档判定的「非用户声明」集（同 disable）——
            // MUST 在取 registry 写锁前由 Computer 供给。
            let non_plugin = comp.non_plugin_declared_bundle_ids(&home, env);
            // #286 🟡4：运行期五层 settings（含 flag/policy）provider 供失败诊断（pre∧post 合并视图），
            // 并以**操作锚点**（cwd / 记录 projectPath）解析 project/local 层；env 与实例同源。
            let resolved_settings =
                |anchor: Option<&str>| comp.resolved_runtime_settings_at(env, anchor);
            let project_path_hint = cwd.as_deref().and_then(Path::to_str);
            let mut registry = reg_arc.write().await;
            let code = plugin_enable_with_paths(
                &mut registry,
                &home,
                env,
                id,
                project_path_hint,
                project_path_hint,
                Some(&resolved_settings),
                Some(&non_plugin),
                Some(&hooks),
                json,
            )
            .await;
            drop(registry);
            if code == EXIT_OK {
                comp.mark_skills_dirty();
            }
        }
        "disable" => {
            let Some(id) = pos.first() else {
                msg_warn("usage: plugin disable <plugin>@<marketplace>");
                return;
            };
            let hooks = CliMcpHooks::new(comp, None, None).await;
            // #139：回收判据数据源（同 uninstall）——传空集会连坐用户/宿主自有 server。
            let non_plugin = comp.non_plugin_declared_bundle_ids(&home, env);
            let mut registry = reg_arc.write().await;
            let code = plugin_disable(
                &mut registry,
                &home,
                env,
                id,
                &non_plugin,
                Some(&hooks),
                json,
            )
            .await;
            drop(registry);
            if code == EXIT_OK {
                comp.mark_skills_dirty();
            }
        }
        "list" => {
            // #326 复审：与 gc 同源——注入实例的 config_env（否则 flag 路径与用户层/环境层混用 ambient HOME）。
            plugin_list_with_settings(
                &home,
                env,
                cwd.as_deref(),
                flag_settings_path,
                has_flag(&args, "--available"),
                json,
            );
        }
        "info" => {
            let Some(id) = pos.first() else {
                msg_warn("usage: plugin info <plugin>@<marketplace>");
                return;
            };
            plugin_info_with_settings(&home, env, id, cwd.as_deref(), flag_settings_path, json);
        }
        "gc" => {
            let confirm = ReplConfirm;
            let teardown = ReplTeardown { comp };
            // #325 七次复审 🔴4 / #326 五轮：严格预读已在 dispatch 入口统一执行（Err 零改写零清理）。
            // #139：回收判据数据源（同 uninstall）——传空集会连坐用户/宿主自有 server；实现直接走
            // resolve_mcp_config，不触达 home 账本/snapshot。
            let non_plugin = comp.non_plugin_declared_bundle_ids(&home, env);
            let mut registry = reg_arc.write().await;
            let code = plugin_gc(
                &mut registry,
                &home,
                env,
                cwd.as_deref(),
                &non_plugin,
                Some(&teardown),
                Some(&confirm),
                json,
            )
            .await;
            drop(registry);
            if code == EXIT_OK {
                comp.mark_skills_dirty();
            }
        }
        other => msg_warn(&format!("unknown plugin subcommand: {other}")),
    }
}

// ── settings ─────────────────────────────────────────────────────────────────
pub fn dispatch_settings<S: Session>(comp: &Computer<S>, parts: &[&str], flag_path: Option<&Path>) {
    let sub = parts[1].to_lowercase();
    let args: Vec<String> = parts[2..].iter().map(|s| s.to_string()).collect();
    let json = has_flag(&args, "--json");
    let pos = positionals(&args);
    let scope = flag_value(&args, "--scope");
    // #98：project/local scope 锚定进程 cwd（`Computer` 不再持有 workspace）。
    let cwd = std::env::current_dir().ok();
    // #326 七轮 🟡4：REPL settings 与 marketplace/plugin 同源使用本实例 config_env。
    let env = comp.config_env();

    match sub.as_str() {
        "show" => {
            settings_show(
                env,
                scope.as_deref().unwrap_or("merged"),
                cwd.as_deref(),
                flag_path,
                json,
            );
        }
        "get" => {
            let Some(key) = pos.first() else {
                msg_warn(
                    "usage: settings get <key> [--scope user|project|local|flag|policy|merged]",
                );
                return;
            };
            settings_get(
                env,
                key,
                scope.as_deref().unwrap_or("merged"),
                cwd.as_deref(),
                flag_path,
                json,
            );
        }
        "set" => {
            // key = 首个 positional，value = 其余 positional 重建（含空格 JSON）。基于**剥过 flag 的
            // positional**（非 parts 原序）→ 不论 `--scope` 在 key 前后均正确分离（修 review #5 错位）。
            if pos.len() < 2 {
                msg_warn("usage: settings set <key> <value> [--scope user|project|local]");
                return;
            }
            let key = &pos[0];
            let value = pos[1..].join(" ");
            let code = settings_set(
                env,
                key,
                &value,
                scope.as_deref().unwrap_or("user"),
                cwd.as_deref(),
                json,
            );
            if code == EXIT_OK && is_emit_key(key) {
                comp.mark_skills_dirty();
            }
        }
        "edit" => {
            let code = settings_edit(
                env,
                scope.as_deref().unwrap_or("user"),
                cwd.as_deref(),
                None,
                json,
            );
            // 编辑可能改 enabledPlugins/MCP 字段 → 触发去抖 emit。
            if code == EXIT_OK {
                comp.mark_skills_dirty();
            }
        }
        other => msg_warn(&format!("unknown settings subcommand: {other}")),
    }
}

// ── skill ────────────────────────────────────────────────────────────────────
pub async fn dispatch_skill<S: Session>(comp: &Computer<S>, parts: &[&str]) {
    let sub = parts[1].to_lowercase();
    let args: Vec<String> = parts[2..].iter().map(|s| s.to_string()).collect();
    let json = has_flag(&args, "--json");
    let pos = positionals(&args);
    let registry = comp.skill_registry_arc();
    let registry = registry.read().await;

    match sub.as_str() {
        "list" => {
            let source = flag_value(&args, "--source");
            skill_list(&registry, source.as_deref(), json);
        }
        "info" => {
            let Some(name) = pos.first() else {
                msg_warn("usage: skill info <name>");
                return;
            };
            skill_info(&registry, name, json);
        }
        other => msg_warn(&format!("unknown skill subcommand: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::SilentSession;
    use crate::settings::store::load_known_marketplaces;
    use std::path::Path;
    use std::process::Command;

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

    fn build_repo(repo: &Path, name: &str) -> String {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            serde_json::json!({
                "name": name,
                "plugins": [{"name": "alpha", "source": "./plugins/alpha"}]
            })
            .to_string(),
        )
        .unwrap();
        let skill = repo.join("plugins/alpha/skills/code-review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: repl flag guard\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    /// #267 审查 🟡7：REPL `marketplace add` 的 `--settings`（flag 层）引用守卫接线。
    #[tokio::test]
    async fn repl_marketplace_add_rejects_flag_layer_reference_267() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mp = format!("repl-flag-guard-267-{}", std::process::id());
        let url = build_repo(&tmp.path().join("repo"), &mp);
        let flag = tmp.path().join("flag-settings.json");
        let mut enabled = serde_json::Map::new();
        enabled.insert(format!("alpha@{mp}"), serde_json::Value::Bool(true));
        let mut flag_settings = serde_json::Map::new();
        flag_settings.insert(
            "enabledPlugins".to_string(),
            serde_json::Value::Object(enabled),
        );
        std::fs::write(&flag, serde_json::Value::Object(flag_settings).to_string()).unwrap();
        let comp = Computer::new(
            "c267repl",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_flag_settings_path(&flag)
        .with_blob_cache_root(tmp.path().join("blob"));

        dispatch_marketplace(&comp, &["marketplace", "add", &url, "--trust"]).await;

        assert!(
            load_known_marketplaces(Some(&home), None)
                .account
                .marketplaces
                .is_empty(),
            "REPL add 必须消费 --settings 的引用（flag 层）"
        );
        assert!(
            !home.join("marketplace").join(&mp).exists(),
            "拒绝不得留下 clone"
        );
    }

    /// #325 五次复审 🔴1：REPL `plugin uninstall` 遇 Err 但 mutated=true（账本写失败前已有变更）→ 必须
    /// 标脏；零变更 Precondition Err 不标脏。
    #[tokio::test]
    async fn repl_plugin_uninstall_mutated_failure_marks_dirty_and_precondition_does_not_325() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let xdg: crate::settings::scope::EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let ext = home.join("marketplace/.plugins/acme/audit");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("keep"), b"x").unwrap();
        let ext_s = ext.to_string_lossy().into_owned();
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@acme".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: Some(ext_s.clone()),
                        mcp_servers: Vec::new(),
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
        let lock = home.join("installed_plugins.json.lock");
        let _ = std::fs::remove_file(&lock);
        std::fs::create_dir_all(&lock).unwrap();
        let comp = Computer::new(
            "c325repl",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_env(xdg.clone())
        .with_blob_cache_root(tmp.path().join("blob"));
        assert!(!comp.skill_settlement_pending());
        dispatch_plugin(&comp, &["plugin", "uninstall", "audit@acme"]).await;
        assert!(
            comp.skill_settlement_pending(),
            "Err 但 mutated=true 必须标脏"
        );

        let tmp2 = tempfile::TempDir::new().unwrap();
        let home2 = tmp2.path().join("home");
        std::fs::create_dir_all(&home2).unwrap();
        let xdg2: crate::settings::scope::EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp2.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let comp2 = Computer::new(
            "c325repl2",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home2)
        .with_config_env(xdg2)
        .with_blob_cache_root(tmp2.path().join("blob"));
        assert!(!comp2.skill_settlement_pending());
        dispatch_plugin(&comp2, &["plugin", "uninstall", "bad-id"]).await;
        assert!(
            !comp2.skill_settlement_pending(),
            "零变更 Precondition Err 不得标脏"
        );

        // 零副作用账本锁失败（无 clone / 无 hooks）→ mutated=false，不得标脏。
        let tmp3 = tempfile::TempDir::new().unwrap();
        let home3 = tmp3.path().join("home");
        std::fs::create_dir_all(&home3).unwrap();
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
        let xdg3: crate::settings::scope::EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp3.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let comp3 = Computer::new(
            "c325repl3",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home3)
        .with_config_env(xdg3)
        .with_blob_cache_root(tmp3.path().join("blob"));
        assert!(!comp3.skill_settlement_pending());
        dispatch_plugin(&comp3, &["plugin", "uninstall", "audit@acme"]).await;
        assert!(
            !comp3.skill_settlement_pending(),
            "零副作用账本锁失败不得标脏"
        );
    }

    /// #325 六次复审 🟡9：REPL `plugin gc` 对损坏账本严格 fail-closed——字节不变、无备份、不标脏。
    #[tokio::test]
    async fn repl_plugin_gc_corrupt_ledger_fails_closed_325() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let ledger_path = crate::settings::store::installed_plugins_path(Some(&home), None);
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger_path, corrupt).unwrap();
        let xdg: crate::settings::scope::EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        ))
        .collect();
        let comp = Computer::new(
            "c325replgc",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_env(xdg)
        .with_blob_cache_root(tmp.path().join("blob"));
        dispatch_plugin(&comp, &["plugin", "gc"]).await;
        assert_eq!(
            std::fs::read(&ledger_path).unwrap(),
            corrupt,
            "损坏账本不得被改写/备份"
        );
        let names: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains("corrupt") && !n.ends_with(".bak")),
            "{names:?}"
        );
        assert!(!comp.skill_settlement_pending(), "失败不得标脏");
    }

    /// #325 七次复审 🔴4：REPL `plugin gc` 在 env-home（A2C_SKILL_HOME 注入）下损坏 intent / known
    /// 均严格预读 fail-closed——预读先于 non_plugin/snapshot，字节不变、无备份、不标脏。
    #[tokio::test]
    async fn repl_plugin_gc_env_home_corrupt_intent_and_known_fail_closed_325() {
        for (case, filename) in [
            ("intent", "installed_plugins_intent.json"),
            ("known", "known_marketplaces.json"),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let corrupt = b"{ definitely not valid json";
            let path = home.join(filename);
            std::fs::write(&path, corrupt).unwrap();
            let xdg = tmp.path().join("xdg");
            let env: crate::settings::scope::EnvMap = [
                (
                    "A2C_SKILL_HOME".to_string(),
                    home.to_string_lossy().into_owned(),
                ),
                (
                    "XDG_CONFIG_HOME".to_string(),
                    xdg.to_string_lossy().into_owned(),
                ),
            ]
            .into_iter()
            .collect();
            let comp = Computer::new(
                "c325replgcenv",
                SilentSession::new("s"),
                None,
                None,
                false,
                false,
            )
            .with_skill_home(home.clone())
            .with_config_env(env)
            .with_blob_cache_root(tmp.path().join("blob"));
            dispatch_plugin(&comp, &["plugin", "gc"]).await;
            assert_eq!(
                std::fs::read(&path).unwrap(),
                corrupt,
                "{case}: 损坏文件不得被改写/备份"
            );
            let names: Vec<String> = std::fs::read_dir(&home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains("corrupt") && !n.ends_with(".bak")),
                "{case}: {names:?}"
            );
            assert!(!comp.skill_settlement_pending(), "{case}: 失败不得标脏");
        }
    }

    /// #326 复审：REPL plugin id 解析使用严格治理 key 解析（非法/超长拒绝）。
    #[test]
    fn repl_split_plugin_id_strict_rejects_invalid_and_too_long_326() {
        assert_eq!(
            split_plugin_id("alpha@acme"),
            Some(("alpha".to_string(), "acme".to_string()))
        );
        assert_eq!(split_plugin_id("Bad_Name@acme"), None);
        assert_eq!(split_plugin_id("alpha@Bad_Name"), None);
        assert_eq!(split_plugin_id("alpha@@acme"), None);
        let long_plugin = format!("{}@acme", "a".repeat(65));
        let long_mp = format!("alpha@{}", "m".repeat(65));
        assert_eq!(split_plugin_id(&long_plugin), None, "plugin >64 必须拒绝");
        assert_eq!(split_plugin_id(&long_mp), None, "marketplace >64 必须拒绝");
    }

    /// #326 复审：REPL install/enable 非法 id 早拒（零写、零标脏）。
    #[tokio::test]
    async fn repl_plugin_invalid_id_rejected_zero_write_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(&xdg).unwrap();
        let env: crate::settings::scope::EnvMap = [
            (
                "HOME".to_string(),
                tmp.path().join("envhome").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".to_string(),
                xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let comp = Computer::new(
            "c326invalid",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        let long_id = format!("{}@acme", "a".repeat(65));
        for (verb, id) in [("install", "Bad_Name@acme"), ("enable", long_id.as_str())] {
            dispatch_plugin(&comp, &["plugin", verb, id]).await;
        }
        assert!(!comp.skill_settlement_pending(), "早拒不得标脏");
        assert!(
            !crate::settings::store::installed_plugins_path(Some(&home), None).exists()
                && !crate::settings::store::installed_plugins_intent_path(Some(&home), None)
                    .exists(),
            "非法 id 不得写 ledger/intent"
        );
        assert!(!home.join("marketplace").exists());
    }

    /// #326 复审：REPL `plugin enable` 对已装（disabled）但 catalog clone 缺失的 plugin 经共享 installer
    /// guarded ensure 自愈 clone 并成功启用（不再依赖 CLI 私有 ensure）。
    #[tokio::test]
    async fn repl_plugin_enable_missing_catalog_ensures_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let env_home = tmp.path().join("envhome");
        std::fs::create_dir_all(&env_home).unwrap();
        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(&xdg).unwrap();
        let env: crate::settings::scope::EnvMap = [
            ("HOME".to_string(), env_home.to_string_lossy().into_owned()),
            (
                "XDG_CONFIG_HOME".to_string(),
                xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let repo = tmp.path().join("repo");
        let _url = build_repo(&repo, "acme");
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        crate::settings::store::update_known_marketplaces(
            move |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source,
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        let root = home.join("marketplace/acme/plugins/alpha");
        let root_s = root.to_string_lossy().into_owned();
        let proj_s = proj.to_string_lossy().into_owned();
        crate::settings::store::update_installed_plugins(
            move |f| {
                f.account.plugins.insert(
                    "alpha@acme".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: Some(root_s.clone()),
                        mcp_servers: Vec::new(),
                        extra: serde_json::Map::from_iter([
                            ("scope".to_string(), serde_json::json!("local")),
                            ("projectPath".to_string(), serde_json::json!(proj_s.clone())),
                        ]),
                    }],
                );
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        let known_before = std::fs::read(crate::settings::store::known_marketplaces_path(
            Some(&home),
            Some(&env),
        ))
        .unwrap();
        assert!(!root.exists(), "前置：catalog clone 缺失");

        let comp = Computer::new(
            "c326replenable",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        dispatch_plugin(&comp, &["plugin", "enable", "alpha@acme"]).await;
        assert!(root.is_dir(), "REPL enable 必须经共享 ensure 物化 catalog");
        assert!(comp.skill_settlement_pending(), "成功 enable 应标脏");
        let settings_path = proj.join(".tfrobot/settings.local.json");
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            settings["enabledPlugins"]["alpha@acme"],
            serde_json::json!(true),
            "{settings}"
        );
        assert_eq!(
            std::fs::read(crate::settings::store::known_marketplaces_path(
                Some(&home),
                None
            ))
            .unwrap(),
            known_before,
            "共享 ensure 不得写 known"
        );
    }

    /// #326 复审：REPL `plugin install` 缺失 catalog clone 经共享 installer guarded ensure 自愈。
    #[tokio::test]
    async fn repl_plugin_install_missing_catalog_ensures_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(&xdg).unwrap();
        let env: crate::settings::scope::EnvMap = [
            (
                "HOME".to_string(),
                tmp.path().join("envhome").to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".to_string(),
                xdg.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let repo = tmp.path().join("repo");
        let _url = build_repo(&repo, "acme");
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        crate::settings::store::update_known_marketplaces(
            move |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source,
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(&home),
            Some(&env),
        )
        .unwrap();
        let known_before = std::fs::read(crate::settings::store::known_marketplaces_path(
            Some(&home),
            Some(&env),
        ))
        .unwrap();
        assert!(!home.join("marketplace/acme").exists());

        let comp = Computer::new(
            "c326replinstall",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        dispatch_plugin(&comp, &["plugin", "install", "alpha@acme"]).await;
        assert!(
            home.join("marketplace/acme/plugins/alpha/skills/code-review/SKILL.md")
                .is_file(),
            "REPL install 必须经共享 ensure 物化 catalog"
        );
        assert!(comp.skill_settlement_pending(), "成功 install 应标脏");
        assert!(
            crate::settings::store::load_installed_plugins_intent(Some(&home), None)
                .account
                .installed_plugins
                .contains("alpha@acme")
        );
        assert_eq!(
            std::fs::read(crate::settings::store::known_marketplaces_path(
                Some(&home),
                None
            ))
            .unwrap(),
            known_before
        );
    }

    /// #326 五轮：REPL plugin 子命令在 handler loose 读取前严格预读损坏 legacy 账本——字节不变、
    /// 无 `.corrupt`/空 intent、不标脏。
    #[tokio::test]
    async fn repl_plugin_corrupt_legacy_ledger_preflight_no_loose_read_326() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let ledger = crate::settings::store::installed_plugins_path(Some(&home), None);
        let intent = crate::settings::store::installed_plugins_intent_path(Some(&home), None);
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger, corrupt).unwrap();
        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(&xdg).unwrap();
        let env: crate::settings::scope::EnvMap = std::iter::once((
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        ))
        .collect();
        let comp = Computer::new(
            "c326replcorrupt",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home.clone())
        .with_config_env(env)
        .with_blob_cache_root(tmp.path().join("blob"));
        for args in [
            vec!["plugin", "list", "--json"],
            vec!["plugin", "info", "alpha@acme", "--json"],
            vec!["plugin", "install", "alpha@acme", "--json"],
            vec!["plugin", "enable", "alpha@acme", "--json"],
            vec!["plugin", "disable", "alpha@acme", "--json"],
            vec!["plugin", "uninstall", "alpha@acme", "--json"],
            vec!["plugin", "gc", "--json"],
        ] {
            dispatch_plugin(&comp, &args).await;
        }
        assert_eq!(
            std::fs::read(&ledger).unwrap(),
            corrupt,
            "损坏 legacy 账本不得被 loose 改名/改写"
        );
        assert!(!intent.exists(), "预读失败不得写空 intent 标记");
        let names: Vec<String> = std::fs::read_dir(&home)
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
        assert!(!comp.skill_settlement_pending());
    }
}
