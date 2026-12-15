/*!
* 文件名: approval.rs
* 作者: JQQ
* 创建日期: 2026/06/10
* 最后修改日期: 2026/06/10
* 版权: 2023 JQQ. All rights reserved.
* 依赖: serde_json, console
* 描述: 启动期 MCP 批准框 / boot-time MCP approval box.
*
* 对标 Python `a2c_smcp/computer/cli/commands/plugin.py::run_mcp_approval`：启动期解析 `.tfrobot/mcp.json`
* 定义层 + 套门控 + 挂载 ENABLED server。
* - user-flag-policy origin → 门控判 ENABLED → 直挂（免批准框）；
* - DISABLED（企业拒绝/不在白名单/显式 disabled）→ 跳过；
* - PENDING（工作区共享未决）→ TTY 弹 y/a/n 写 local scope；非 TTY → skip+WARN，`--approve-all-mcp` 全批（仅本次不落盘）。
*
* #131（P0 授权门绕过）：本路径**不再**读 bundled 名集。此前 `bundled_mcp_server_names` 的账本名集喂门控档④，
* 令任何 project/local 声明只要**显示名**撞上账本里任一插件的 bundled 名即免批准框直挂——而真 bundled server
* 走 enable→mount、**从不进** `resolve_mcp_config` ⇒ 该档唯一可达路径 100% 是借名绕过。plugin 声明依赖的
* server MUST 不进入本门迭代（协议 `runtime-contract.md` §5 item 10 + `guides/mcp-approval-gate-alignment.md` §2）。
*
* flag 层两文件（#137 起两者都接线）：`flag_settings`=`--settings`（**settings.json** flag 层，喂 `resolved_settings`
* 的 `flag_path`）；`flag_mcp_config`=`--mcp-config`（**mcp.json** flag 层，**次高**，喂 `resolve_mcp_config` 的
* `flag_config_path`）。二者是 flag scope 的 settings.json + mcp.json 文件对（协议 §2.5，与其他 scope 双文件对称）。
*/

use std::io::Write;
use std::path::Path;

use serde_json::Value;

use super::commands::{format_settings_errors, msg_dim, msg_err, msg_ok, msg_warn, CliMcpHooks};
use crate::computer::{Computer, Session};
use crate::mcp_clients::model::MCPServerConfig;
use crate::settings::mcp_config::{
    approve_all_project_mcp, approve_bundled_plugin, approve_mcp_server, deny_mcp_server,
    gate_mcp_servers, reject_bundled_plugin, resolve_mcp_config, McpApprovalStatus, McpConfigError,
    ResolveMcpConfigArgs, ResolvedMcpServer,
};
use crate::settings::policy::resolve_settings_with_policy;
use crate::settings::redaction::{server_name_for_display, REDACTED_GIT_SOURCE};
use crate::settings::SettingsScope;

/// #253：把审批写入结果转成用户可见告警（Ok → `None`；Err → 可操作文案）。
///
/// 独立纯函数便于单测锁定「写失败必须提示而非 `let _ =`」的判定逻辑；`run_mcp_approval` 的
/// 实例上下文（`config_dir`/`config_env`/flag/effective policy/managed-mcp 路径）另由 CLI 门控测试覆盖。
fn persist_warning_text(action: &str, consequence: &str, error: &McpConfigError) -> String {
    format!("failed to persist {action} (local scope): {error}; {consequence}")
}

fn approval_persist_warning(
    result: Result<(), McpConfigError>,
    action: &str,
    consequence: &str,
) -> Option<String> {
    result
        .err()
        .map(|e| persist_warning_text(action, consequence, &e))
}

/// deny 分支的失败后果文案（实现与测试共用，避免自造字符串漂移）。
const DENY_CONSEQUENCE: &str = "skipped for this session only";

/// deny 持久化失败的告警（锚定 deny 分支实际使用的 action/consequence）。
fn deny_persist_warning(name: &str, error: McpConfigError) -> String {
    persist_warning_text(
        &format!("denial for MCP server {:?}", display_server_name(name)),
        DENY_CONSEQUENCE,
        &error,
    )
}

/// #319：批准流程所有 server 名展示行统一走名字漏斗（编码凭据 / `?`/`#` 尾整值占位）。
///
/// 只用于展示；`approve_*` / `deny_*` / 查表等身份路径仍用 raw name。
fn display_server_name(name: &str) -> String {
    server_name_for_display(name)
}

/// 单引号包裹的展示值转义：先转义 `\` 再转义 `'`，防止名字用 `\'` 或裸引号闭合引号伪造
/// origin/选项（C 风格转义，保证引号前的反斜杠本身也被转义）。
fn escape_quoted_name(shown: &str) -> String {
    shown.replace('\\', "\\\\").replace('\'', "\\'")
}

/// 单引号包裹的 server 名：展示漏斗 + 引号转义。
fn quoted_server_name(name: &str) -> String {
    escape_quoted_name(&display_server_name(name))
}

fn pending_mcp_prompt(name: &str, origin: SettingsScope) -> String {
    format!(
        "⚠ Unapproved workspace MCP server '{}' (origin={origin:?})\n  [y]es this server · [a]ll project servers · [n]o (deny): ",
        quoted_server_name(name)
    )
}

fn pending_mcp_skip_warning(name: &str) -> String {
    format!(
        "⚠ skipped pending MCP server {:?} (no TTY); approve in REPL or pass --approve-all-mcp",
        display_server_name(name)
    )
}

fn disabled_mcp_line(name: &str) -> String {
    format!(
        "· MCP server {:?} disabled (policy/denied), skipped",
        display_server_name(name)
    )
}

fn mounted_mcp_line(name: &str) -> String {
    format!("mounted MCP server {:?}", display_server_name(name))
}

fn mount_failed_mcp_line(name: &str, error: &dyn std::fmt::Display) -> String {
    format!(
        "failed to mount MCP server {:?}: {error}",
        display_server_name(name)
    )
}

fn approval_persist_action(name: &str) -> String {
    format!("approval for MCP server {:?}", display_server_name(name))
}

fn denied_mcp_line(name: &str) -> String {
    format!(
        "· denied MCP server {:?} (written to local scope)",
        display_server_name(name)
    )
}

fn pending_bundled_skip_warning(bname: &str, plugin_id: &str) -> String {
    format!(
        "⚠ skipped pending bundled MCP server {:?} (plugin {plugin_id}, project-origin, no TTY); approve via settings.local.json enabledPlugins",
        display_server_name(bname)
    )
}

fn pending_bundled_prompt(bname: &str, plugin_id: &str, bundle_id: &str) -> String {
    let shown = display_server_name(bname);
    // bundle_id 由 normalize_name 从名字派生（非字母数字→`_`），名字被整值占位时派生 id 仍可能
    // 保留凭据字母数字段（如 `alice_ghp_TOKEN_host_x`）→ 同值占位（#319 F2，用户拍板）。
    let shown_bundle_id = if shown == REDACTED_GIT_SOURCE {
        REDACTED_GIT_SOURCE
    } else {
        bundle_id
    };
    format!(
        "⚠ Unapproved bundled MCP server '{}' (plugin={plugin_id})\n  bundle_id: {shown_bundle_id}\n  [y]es approve & mount  ·  [n]o deny (disable plugin): ",
        escape_quoted_name(&shown)
    )
}

fn remounted_bundled_line(name: &str) -> String {
    format!(
        "mounted approved bundled MCP server {:?}",
        display_server_name(name)
    )
}

fn still_pending_bundled_line(bname: &str, plugin_id: &str) -> String {
    format!(
        "· bundled MCP server {:?} (plugin {plugin_id}) still pending",
        display_server_name(bname)
    )
}

/// 合并 resolved server 的 `config`（含占位符）+ `ext`（剥离的 envFile 等）为挂载用 config。
///
/// ★ 必须合回 `ext`，否则 spawn 时看不到 `envFile` → 静默丢失（对标 Python `_mount_dict`，#69 Group B 风险 2）。
fn merge_mount_config(srv: &ResolvedMcpServer) -> MCPServerConfig {
    let mut value = serde_json::to_value(&srv.config).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        for (key, val) in &srv.ext {
            map.insert(key.clone(), val.clone());
        }
    }
    match serde_json::from_value(value) {
        Ok(config) => config,
        // 回退到剥离了 ext 的 config——若有 ext（envFile 等）告警，别让其无声丢失（对标 _mount_dict 永不丢 ext）。
        Err(e) => {
            if !srv.ext.is_empty() {
                msg_warn(&format!(
                    "⚠ MCP server {:?}: ext merge failed ({e}); envFile/ext fields not applied",
                    display_server_name(&srv.name)
                ));
            }
            srv.config.clone()
        }
    }
}

/// 同步读一行（启动期批准框；REPL 主循环尚未起）/ blocking single-line prompt at boot。
fn prompt_line(prompt: &str) -> String {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_lowercase()
}

async fn mount<S: Session>(comp: &Computer<S>, srv: &ResolvedMcpServer) {
    // #113 S6：boot 批准挂载读的是**已在盘**的 `.tfrobot/mcp.json` 定义 → 走**运行期挂载**（不回写落盘，
    // 否则重复写用户已声明的 server、可能 scope 漂移）。用户新增走 `Computer::add_or_update_server`。
    match comp.mount_server(merge_mount_config(srv)).await {
        Ok(()) => msg_ok(&mounted_mcp_line(&srv.name)),
        // 单个 server 挂载失败不阻断其余。
        Err(e) => msg_err(&mount_failed_mcp_line(&srv.name, &e)),
    }
}

/// 启动期解析 `.tfrobot/mcp.json` 定义层 + 批准门控 + 挂载 ENABLED server / boot-time MCP approval + mount。
///
/// 两个 flag 文件（分属不同 scope 家族的两文件形态，见模块头）：`flag_settings` = `--settings`（settings.json
/// flag 层，喂 `resolve_settings_with_policy`）；`flag_mcp_config` = `--mcp-config`（mcp.json flag 层，**次高**，
/// 喂 [`resolve_mcp_config`]）。#137：后者接线到位——flag 层受信（`is_trusted_origin`）⇒ 门判 Enabled 直挂、
/// 覆盖 user/project/local 同 `bundle_id`，本次运行**不落盘**；文件 `inputs` 段亦经该解析入池（替代旧 `--inputs`）。
/// #248 复审：两个 flag 路径 **MUST** 取 `Computer` 的归一访问器（`normalized_flag_settings_path` /
/// `normalized_mcp_flag_config`；失败传 `None`），不得传原始 `--settings` / `--mcp-config` 串——相对串按
/// cwd 解析，仓库可植入 `<cwd>/~alice/...` 冒充受信 flag（受信 ⇒ 免批准直挂）。
/// #324 三审：显式参数为 `None` 时回退实例归一 flag 路径；project/local 锚点、env、effective policy
/// 与 policy-scope managed-mcp 路径均取 `Computer` 实例上下文（`config_dir`/`config_env`/
/// `effective_policy_settings`/fail-closed managed-mcp 解析路径），与 config 快照/governance 同源。
pub async fn run_mcp_approval<S: Session>(
    comp: &Computer<S>,
    approve_all: bool,
    flag_settings: Option<&Path>,
    flag_mcp_config: Option<&Path>,
) {
    run_mcp_approval_inner(comp, approve_all, flag_settings, flag_mcp_config, true).await;
}

/// REPL 启动流内部入口：`run_governance_remount` 已打印 marketplace 声明错误，这里抑制同类，
/// 避免同一非法声明在 stdout 出现两次。公共 [`run_mcp_approval`] 保持「全部呈现」语义，供独立调用方
/// （不经治理重挂）使用。
pub(crate) async fn run_mcp_approval_for_repl<S: Session>(
    comp: &Computer<S>,
    approve_all: bool,
    flag_settings: Option<&Path>,
    flag_mcp_config: Option<&Path>,
) {
    run_mcp_approval_inner(comp, approve_all, flag_settings, flag_mcp_config, false).await;
}

async fn run_mcp_approval_inner<S: Session>(
    comp: &Computer<S>,
    approve_all: bool,
    flag_settings: Option<&Path>,
    flag_mcp_config: Option<&Path>,
    include_marketplace_declaration_errors: bool,
) {
    // #98/#324 三审：project/local、env、flag、effective policy 与 policy-scope managed-mcp 路径全部
    // 取**本实例**上下文（与 config 快照/governance/ownership 同源），不再回退进程 cwd/env 或写死
    // `managed_mcp_path: None`——嵌入宿主 `with_config_dir/with_config_env/with_policy_settings/
    // with_managed_mcp_path` 在启动批准框同样生效；未显式传 flag 路径时回退实例归一 flag 路径。
    let cwd_buf = comp.config_dir();
    let cwd = Some(cwd_buf.as_path());
    let env = comp.config_env();
    let flag_settings = flag_settings.or_else(|| comp.normalized_flag_settings_path());
    let flag_mcp_config = flag_mcp_config.or_else(|| comp.normalized_mcp_flag_config());
    let resolved = resolve_mcp_config(ResolveMcpConfigArgs {
        cwd,
        env,
        flag_config_path: flag_mcp_config,
        managed_mcp_path: comp.managed_mcp_path_for_resolution(),
        platform: None,
        // #147：宿主构造入参 embed 层（CLI 空集构造下恒空；嵌入宿主非空 ⇒ embed server 亦入审批门声明面）。
        embed_servers: comp.embed_servers(),
    });

    // 被 drop 的畸形 server/input 必须呈现（mcp_config 容错不静默）。
    for err in &resolved.errors {
        msg_warn(&format!("⚠ mcp.json: {err:?}"));
    }
    if resolved.servers.is_empty() {
        return;
    }

    // #143：settings 的校验错误必须**呈现**——scope 越权（policy-only / 审批门 enable 方向判据）会**静默
    // 丢弃字段**，若连错误也吞掉，用户只会看到「我的 settings 莫名不生效」。协议指南 §2.1/§3：响亮失败。
    let policy = comp.effective_policy_settings();
    let resolved_st = resolve_settings_with_policy(cwd, env, flag_settings, Some(policy.as_ref()));
    // #267：marketplace 声明错误的 field/reason 由 `format_settings_errors` 统一脱敏。REPL 路径由
    // `run_governance_remount` 负责打印同类（`include=false` 时抑制），独立调用方保持全部呈现。
    let settings_errors: Vec<_> = if include_marketplace_declaration_errors {
        resolved_st.errors.clone()
    } else {
        resolved_st
            .errors
            .iter()
            .filter(|e| !crate::settings::schema::is_marketplace_declaration_field(&e.field))
            .cloned()
            .collect()
    };
    for line in format_settings_errors(&settings_errors) {
        msg_warn(&line);
    }
    let settings = resolved_st.settings;
    let statuses = gate_mcp_servers(&resolved, &settings);

    // mcp.json 定义的 input 入池（无前缀），供 server config 的裸 `${input:}` 解析。
    for inp in resolved.inputs.iter().cloned() {
        let _ = comp.add_or_update_input(inp).await;
    }

    let interactive = console::user_attended();
    let mut approved_all_session = approve_all;

    for (name, status) in &statuses {
        let Some(srv) = resolved.servers.get(name) else {
            continue;
        };
        match status {
            McpApprovalStatus::Enabled => mount(comp, srv).await,
            McpApprovalStatus::Disabled => {
                msg_dim(&disabled_mcp_line(name));
            }
            McpApprovalStatus::Pending => {
                if approved_all_session {
                    mount(comp, srv).await;
                    continue;
                }
                if !interactive {
                    msg_warn(&pending_mcp_skip_warning(name));
                    continue;
                }
                let ans = prompt_line(&pending_mcp_prompt(name, srv.origin));
                match ans.as_str() {
                    "a" | "all" => {
                        // #253：写失败（corrupt/锁/IO）必须显式告知——fail-closed 不改原文件，
                        // 本次会话仍挂载，但持久化未生效。
                        if let Some(warning) = approval_persist_warning(
                            approve_all_project_mcp(cwd),
                            "approval of enableAllProjectMcpServers",
                            "mounting for this session only",
                        ) {
                            msg_err(&warning);
                        }
                        approved_all_session = true;
                        mount(comp, srv).await;
                    }
                    "y" | "yes" => {
                        if let Some(warning) = approval_persist_warning(
                            approve_mcp_server(name, cwd),
                            &approval_persist_action(name),
                            "mounting for this session only",
                        ) {
                            msg_err(&warning);
                        }
                        mount(comp, srv).await;
                    }
                    _ => match deny_mcp_server(name, cwd) {
                        Ok(()) => msg_dim(&denied_mcp_line(name)),
                        Err(e) => msg_err(&deny_persist_warning(name, e)),
                    },
                }
            }
        }
    }

    // #165 Option B：project-origin bundled server 回落审批门 PENDING → 弹 y/n（镜像 mcp.json PENDING 形态）。
    // 仅 project scope 激活的 plugin bundled server 落此（受信 scope 免批准直挂、不弹）。批准写 local scope
    // `enabledPlugins[pid]=true`（origin 变 local 受信）；拒绝写 `false`（整 plugin 禁用，半态禁令）。`--approve-all-mcp`
    // 仅作用于 mcp.json（bulk-approve bundled 会一次性启用多 plugin，过重）——bundled 仍逐个提示。
    let pending_bundled = comp.list_pending_bundled_approvals();
    let mut bundled_changed = false;
    for rec in &pending_bundled {
        let bname = rec.config.name().to_string();
        let bid = crate::mcp_clients::bundle_id::resolve_bundle_id(&rec.config);
        if !interactive {
            msg_warn(&pending_bundled_skip_warning(&bname, &rec.plugin_id));
            continue;
        }
        let ans = prompt_line(&pending_bundled_prompt(
            &bname,
            &rec.plugin_id,
            bid.as_str(),
        ));
        match ans.as_str() {
            "y" | "yes" => match approve_bundled_plugin(&rec.plugin_id, cwd) {
                Ok(()) => {
                    bundled_changed = true;
                    msg_ok(&format!(
                        "approved bundled plugin {} (written to local scope; mounting next)",
                        rec.plugin_id
                    ));
                }
                Err(e) => msg_err(&format!(
                    "failed to approve bundled plugin {}: {e}",
                    rec.plugin_id
                )),
            },
            _ => match reject_bundled_plugin(&rec.plugin_id, cwd) {
                Ok(()) => {
                    bundled_changed = true;
                    msg_dim(&format!(
                        "· denied bundled plugin {} (disabled in local scope)",
                        rec.plugin_id
                    ));
                }
                Err(e) => msg_err(&format!(
                    "failed to reject bundled plugin {}: {e}",
                    rec.plugin_id
                )),
            },
        }
    }

    // 即时挂载本次新批准 / 拒绝的 bundled server：re-resolve（含刚写的 local）→ reconcile（canonical 路径，
    // 含 inputs 注入）。approved server 的 origin 现为 local（受信）→ 免批准直挂；denied（local=false）→ 不采集。
    if bundled_changed {
        let fresh = resolve_settings_with_policy(cwd, env, flag_settings, Some(policy.as_ref()));
        let hooks = CliMcpHooks::new_remount(comp, &fresh.settings).await;
        let report = comp
            .reconcile_governance(Some(&hooks), Some(&fresh.settings))
            .await;
        for rec in &report.remounted_servers {
            msg_ok(&remounted_bundled_line(rec));
        }
        for rec in &report.pending_bundled_servers {
            msg_dim(&still_pending_bundled_line(
                rec.config.name(),
                &rec.plugin_id,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::SilentSession;
    use crate::settings::scope::EnvMap;
    use crate::settings::SettingsScope;
    use serde_json::json;

    #[test]
    fn merge_mount_config_reattaches_envfile() {
        // resolver 把 envFile 剥进 ext；挂载前须经 merge 回挂到 typed config（对标 Python _mount_dict）。
        let config: MCPServerConfig = serde_json::from_value(json!({
            "type": "stdio",
            "name": "demo",
            "server_parameters": {"command": "echo"}
        }))
        .unwrap();
        assert_eq!(config.env_file(), None);

        let srv = ResolvedMcpServer {
            name: "demo".to_string(),
            config,
            ext: serde_json::Map::from_iter([("envFile".to_string(), json!(".env"))]),
            origin: SettingsScope::User,
            trusted_origin: true,
        };
        // merge 后 config.env_file() 回挂为 ".env"（否则 spawn 静默丢失）。
        assert_eq!(merge_mount_config(&srv).env_file(), Some(".env"));
    }

    #[test]
    fn approval_persist_warning_reports_err_and_ignores_ok_253() {
        assert!(
            approval_persist_warning(Ok(()), "approval", "mounting for this session only")
                .is_none()
        );
        let err = McpConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corrupt settings",
        ));
        let msg = approval_persist_warning(
            Err(err),
            "approval for MCP server \"x\"",
            "mounting for this session only",
        )
        .expect("Err must produce a warning");
        assert!(msg.contains("failed to persist approval for MCP server \"x\""));
        assert!(msg.contains("corrupt settings"));
        assert!(msg.contains("this session only"));

        // deny 分支：锚定实际使用的 deny_persist_warning（实现与测试共用 action/consequence）。
        let deny_err = McpConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corrupt settings",
        ));
        let deny_msg = deny_persist_warning("y", deny_err);
        assert!(deny_msg.contains(&format!("denial for MCP server {:?}", "y")));
        assert!(deny_msg.contains(DENY_CONSEQUENCE));
        assert!(deny_msg.contains("corrupt settings"));
    }

    /// #319：交互提示 formatter——干净名逐字可读、编码凭据名整值占位。
    #[test]
    fn pending_mcp_prompt_pins_clean_and_redacts_dirty() {
        let clean = pending_mcp_prompt("clean-server", SettingsScope::Project);
        assert!(
            clean.contains("Unapproved workspace MCP server 'clean-server'"),
            "{clean}"
        );
        assert!(clean.contains("origin=Project"), "{clean}");

        let dirty = pending_mcp_prompt("alice%3Apw%40host", SettingsScope::Project);
        assert!(dirty.contains("'<redacted-git-source>'"), "{dirty}");
        for needle in ["alice", "%3A", "%40"] {
            assert!(!dirty.contains(needle), "{dirty}");
        }
    }

    /// #319：非 TTY skip 行——干净名精确、尾类/编码类占位。
    #[test]
    fn pending_mcp_skip_warning_pins_clean_and_redacts_dirty() {
        assert!(pending_mcp_skip_warning("clean-server")
            .contains("skipped pending MCP server \"clean-server\""));
        for raw in [
            "alice%3Apw%40host",
            "serve?token=SECRET",
            "serve#frag=SECRET",
        ] {
            let line = pending_mcp_skip_warning(raw);
            assert!(line.contains("\"<redacted-git-source>\""), "{line}");
            for needle in ["alice", "%3A", "%40", "token=", "SECRET", "frag"] {
                assert!(!line.contains(needle), "{line}");
            }
        }
    }

    /// #319：批准结果行（mount/disabled/denied/persist/remount）同样走漏斗。
    #[test]
    fn result_lines_redact_server_names() {
        assert_eq!(
            mounted_mcp_line("clean-server"),
            "mounted MCP server \"clean-server\""
        );
        assert!(mount_failed_mcp_line("alice%3Apw%40host", &"boom")
            .contains("failed to mount MCP server \"<redacted-git-source>\": boom"));
        assert!(disabled_mcp_line("serve?token=SECRET").contains("\"<redacted-git-source>\""));
        assert!(denied_mcp_line("ａｌｉｃｅ：ｐｗ＠ｍｐ").contains("\"<redacted-git-source>\""));
        assert_eq!(
            remounted_bundled_line("clean-server"),
            "mounted approved bundled MCP server \"clean-server\""
        );
        assert!(
            still_pending_bundled_line("serve#frag=SECRET", "audit@acme")
                .contains("\"<redacted-git-source>\"")
        );

        let err = McpConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "corrupt",
        ));
        assert!(deny_persist_warning("alice%3Apw%40host", err)
            .contains("denial for MCP server \"<redacted-git-source>\""));
    }

    /// #319：单引号包裹的名字转义 `\` 与 `'`（C 风格），引号无法用 `\'` 或裸引号逃逸。
    #[test]
    fn quoted_server_name_escapes_backslashes_and_quotes() {
        assert_eq!(quoted_server_name("x'"), "x\\'");
        // 输入 `x\'`（反斜杠 + 引号）→ 反斜杠先转义，避免「转义反斜杠 + 裸引号」组合逃逸。
        assert_eq!(quoted_server_name("x\\'"), "x\\\\\\'");
    }

    /// #319：提交的名字用单引号包裹，内嵌 `'` 必须转义，不能被用来闭合引号伪造 origin/选项。
    #[test]
    fn prompts_escape_single_quotes_in_server_names() {
        let name = "x' (origin=User)";
        let prompt = pending_mcp_prompt(name, SettingsScope::Project);
        assert!(
            prompt.contains("'x\\' (origin=User)' (origin=Project)"),
            "{prompt}"
        );

        let bundled = pending_bundled_prompt(name, "audit@acme", "audit_mcp");
        assert!(bundled.contains("'x\\' (origin=User)'"), "{bundled}");
        assert!(bundled.contains("(plugin=audit@acme)"), "{bundled}");
    }

    /// #319：bundled prompt/skip 的来源名脱敏；名字被整值占位时派生 bundle_id 同值占位，
    /// 干净名的 bundle_id 保持（协议指南 §4 的双显示在干净名下不受影响）。
    ///
    /// bundle_id 由 `normalize_name` 从名字派生（非字母数字→`_`），名字被脱敏后仍可能保留
    /// 凭据字母数字段（`alice_ghp_TOKEN_host_x`）——#319 F2 用户拍板同值占位。
    #[test]
    fn pending_bundled_prompt_and_skip_warning_redact_bname() {
        let prompt = pending_bundled_prompt("audit-mcp", "audit@acme", "audit_mcp");
        assert!(prompt.contains("'audit-mcp'"), "{prompt}");
        assert!(prompt.contains("(plugin=audit@acme)"), "{prompt}");
        assert!(prompt.contains("bundle_id: audit_mcp"), "{prompt}");

        let dirty = pending_bundled_prompt("alice%3Apw%40host", "audit@acme", "alice_3Apw_40host");
        assert!(dirty.contains("'<redacted-git-source>'"), "{dirty}");
        assert!(dirty.contains("(plugin=audit@acme)"), "{dirty}");
        assert!(
            dirty.contains("bundle_id: <redacted-git-source>"),
            "派生 bundle_id 不得保留名字片段: {dirty}"
        );
        for needle in ["alice_3Apw", "alice", "pw"] {
            assert!(!dirty.contains(needle), "{dirty}");
        }

        let url_dirty = pending_bundled_prompt(
            "https://alice:ghp_TOKEN@host/x",
            "audit@acme",
            "https_alice_ghp_TOKEN_host_x",
        );
        assert!(url_dirty.contains("'<redacted-git-source>'"), "{url_dirty}");
        for needle in ["ghp_TOKEN", "alice", "host_x"] {
            assert!(!url_dirty.contains(needle), "{url_dirty}");
        }

        let skip = pending_bundled_skip_warning("alice%3Apw%40host", "audit@acme");
        assert!(
            skip.contains(
                "skipped pending bundled MCP server \"<redacted-git-source>\" \
                 (plugin audit@acme, project-origin, no TTY)"
            ),
            "{skip}"
        );
    }
    fn approval_env_324(tmp: &tempfile::TempDir) -> EnvMap {
        let mut env = EnvMap::new();
        env.insert(
            "HOME".to_string(),
            tmp.path().join("home").to_string_lossy().into_owned(),
        );
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            tmp.path().join("xdg").to_string_lossy().into_owned(),
        );
        env
    }

    fn approval_computer_324(
        tmp: &tempfile::TempDir,
        wd: &Path,
        policy: serde_json::Map<String, serde_json::Value>,
        managed_mcp_path: &Path,
        flag_settings: Option<&Path>,
    ) -> Computer<SilentSession> {
        let home = tmp.path().join("skill-home");
        std::fs::create_dir_all(&home).unwrap();
        let mut comp = Computer::new(
            "c324-approval",
            SilentSession::new("s"),
            None,
            None,
            false,
            false,
        )
        .with_skill_home(home)
        .with_config_dir(wd)
        .with_config_env(approval_env_324(tmp))
        .with_policy_settings(policy)
        .with_managed_mcp_path(managed_mcp_path)
        .with_blob_cache_root(tmp.path().join("blob-c324-approval"));
        if let Some(flag) = flag_settings {
            comp = comp.with_flag_settings_path(flag);
        }
        comp
    }

    fn write_project_mcp_324(wd: &Path) {
        let path = crate::settings::mcp_config::workdir_mcp_config_path(wd);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            json!({
                "servers": {
                    "proj-srv": {
                        "type": "stdio",
                        "server_parameters": {"command": "echo"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    /// #324 三审：启动批准框使用实例 `config_dir` 与注入 policy（不再读进程 cwd/解析 ambient policy）；
    /// policy `enableAllProjectMcpServers` 让 project server 判 Enabled 直挂，policy deny 压过 enable。
    #[tokio::test]
    async fn run_mcp_approval_consumes_instance_config_dir_and_injected_policy_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        write_project_mcp_324(&wd);
        let no_managed = tmp.path().join("no-managed-mcp.json");

        let policy = json!({"enableAllProjectMcpServers": true})
            .as_object()
            .unwrap()
            .clone();
        let comp = approval_computer_324(&tmp, &wd, policy, &no_managed, None);
        run_mcp_approval(&comp, false, None, None).await;
        assert!(
            comp.list_mcp_servers()
                .await
                .iter()
                .any(|s| s.name() == "proj-srv"),
            "instance config_dir + injected policy enableAllProjectMcpServers must mount project server"
        );

        let deny_policy = json!({
            "enableAllProjectMcpServers": true,
            "deniedMcpServers": ["proj-srv"]
        })
        .as_object()
        .unwrap()
        .clone();
        let denied = approval_computer_324(&tmp, &wd, deny_policy, &no_managed, None);
        run_mcp_approval(&denied, false, None, None).await;
        assert!(
            denied
                .list_mcp_servers()
                .await
                .iter()
                .all(|s| s.name() != "proj-srv"),
            "injected policy deniedMcpServers must block mount without falling into Pending"
        );
    }

    /// #324 三审：启动批准框的 `resolve_mcp_config` 使用实例 managed-mcp 解析路径——policy-scope
    /// managed server 受信直挂；换成不存在的隔离路径则不挂载。
    #[tokio::test]
    async fn run_mcp_approval_consumes_instance_managed_mcp_path_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        let managed = tmp.path().join("managed-mcp.json");
        std::fs::write(
            &managed,
            json!({
                "servers": {
                    "policy-srv": {
                        "type": "stdio",
                        "server_parameters": {"command": "node"}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let no_managed = tmp.path().join("no-managed-mcp.json");

        let comp = approval_computer_324(&tmp, &wd, serde_json::Map::new(), &managed, None);
        run_mcp_approval(&comp, false, None, None).await;
        assert!(
            comp.list_mcp_servers()
                .await
                .iter()
                .any(|s| s.name() == "policy-srv"),
            "managed_mcp_path override must project policy server into approval flow"
        );

        let isolated = approval_computer_324(&tmp, &wd, serde_json::Map::new(), &no_managed, None);
        run_mcp_approval(&isolated, false, None, None).await;
        assert!(
            isolated
                .list_mcp_servers()
                .await
                .iter()
                .all(|s| s.name() != "policy-srv"),
            "isolated managed path must exclude policy server"
        );
    }

    /// #324 三审：调用方不显式传 `flag_settings` 时回退实例归一 flag 路径（启动批准框同源消费）。
    #[tokio::test]
    async fn run_mcp_approval_falls_back_to_instance_flag_settings_324() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wd = tmp.path().join("wd");
        std::fs::create_dir_all(&wd).unwrap();
        write_project_mcp_324(&wd);
        let flag = tmp.path().join("flag-settings.json");
        std::fs::write(&flag, r#"{"enableAllProjectMcpServers": true}"#).unwrap();
        let no_managed = tmp.path().join("no-managed-mcp.json");

        let comp =
            approval_computer_324(&tmp, &wd, serde_json::Map::new(), &no_managed, Some(&flag));
        run_mcp_approval(&comp, false, None, None).await;
        assert!(
            comp.list_mcp_servers()
                .await
                .iter()
                .any(|s| s.name() == "proj-srv"),
            "flag_settings=None must fall back to instance normalized flag settings"
        );
    }
}
