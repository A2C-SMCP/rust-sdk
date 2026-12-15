/*!
* 文件名: marketplace.rs
* 作者: JQQ
* 创建日期: 2026/06/10
* 最后修改日期: 2026/06/10
* 版权: 2023 JQQ. All rights reserved.
* 依赖: serde_json, console
* 描述: `marketplace` 命令 handler（add / list / info / remove / refresh / set）
*       Marketplace command handlers.
*
* 对标 Python `a2c_smcp/computer/cli/commands/marketplace.py`：handler 取显式资源（`registry` / `home`
* / `env`）+ flags，返回退出码（0 成功 / 1 用户错 / 2 网络错）。
*
* **#94 后**：add/refresh/remove 的 stage+prune 高层编排已抬到非 CLI 的 [`crate::settings::lifecycle`]，
* handler **薄化**为：信任门（user-scope）+ 结构化 [`GovernanceError`] / Outcome → 退出码映射；list/info/set
* 仍直接读写物化账本（`known_marketplaces.json` / `installed_plugins.json` 等）。Trust（§10.5）首见经 [`Confirm`] 回调（REPL=session
* y/N；Typer 非交互无 confirm 且无 `--trust` → 退出码 1），批准后持久化到 user scope `trustedMarketplaces`
* （CC 模型，§16：`known_marketplaces.json` **不**带 trusted 字段，故 trust **不**属 `skill_home` 治理边界）。
*/

use std::path::Path;

use serde_json::{json, Map, Value};

use super::{
    err_flat as err, msg_dim, ok_msg, print_json, Confirm, EXIT_NETWORK_ERROR, EXIT_OK,
    EXIT_USER_ERROR,
};
use crate::settings::installer::McpInstallHooks;
use crate::settings::lifecycle::{
    add_marketplace_with_guard, marketplace_name_taken_strict, refresh_marketplaces,
    remove_marketplace_detailed, resolve_marketplace_add_request, AddMarketplaceParams,
    GovernanceError, MarketplaceRefreshRow, MarketplaceRemoveOutcome, RefreshStatus,
    RemoveMarketplaceParams,
};
use crate::settings::raw_write;
use crate::settings::redaction::{
    git_url_for_display, known_git_source_for_display, redact_git_urls_in_text,
    untrusted_name_for_display,
};
use crate::settings::schema::{is_valid_marketplace_name, FIELD_TRUSTED_MARKETPLACES};
use crate::settings::scope::{load_settings_file, user_settings_path, EnvMap};
use crate::settings::store::{
    load_installed_plugins_strict_gc, load_known_marketplaces_strict,
    update_known_marketplaces_checked_strict,
};
use crate::settings::{KnownMarketplaceEntry, KnownMarketplaces, SettingsScope};
use crate::skills::SkillRegistry;

// `marketplace add/refresh/remove` 的 stage+prune 高层编排已抬到非 CLI 的 [`crate::settings::lifecycle`]（#94）；
// URL 归一 / 名派生纯函数随之迁移，此处再导出以保持既有引用路径 / re-export relocated pure helpers。
pub use crate::settings::lifecycle::{default_marketplace_name, normalize_marketplace_url};

// ── 输出辅助 / output helpers ────────────────────────────────────────────────
/// 身份解析错误的 CLI 文案。保持纯函数，使终端文本与 JSON `error` 字段共用同一安全边界。
fn identity_error_message(error: &GovernanceError) -> String {
    match error {
        GovernanceError::InvalidUrl(source) => {
            format!("not a well-formed git url or owner/repo shorthand: {source:?}")
        }
        GovernanceError::InvalidName(name) => format!(
            "invalid marketplace name {name:?}; expected 1-64 lowercase kebab-case characters"
        ),
        other => other.to_string(),
    }
}

fn unknown_marketplace_message(name: &str) -> String {
    format!(
        "unknown marketplace: {:?}",
        untrusted_name_for_display(name)
    )
}

fn unknown_key_message(key: &str) -> String {
    format!(
        "unknown key {:?} (only 'auto-update' supported)",
        untrusted_name_for_display(key)
    )
}

fn redact_public_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_git_urls_in_text(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_public_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (redact_git_urls_in_text(key), redact_public_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn display_plugin_ids(plugin_ids: impl IntoIterator<Item = String>) -> Vec<String> {
    plugin_ids
        .into_iter()
        .map(|plugin_id| untrusted_name_for_display(&plugin_id))
        .collect()
}

fn marketplace_list_row(name: &str, rec: &KnownMarketplaceEntry, trusted: bool) -> Value {
    json!({
        "name": untrusted_name_for_display(name),
        "url": display_source_url(rec),
        "trusted": trusted,
        "autoUpdate": rec.extra.get("autoUpdate").and_then(Value::as_bool).unwrap_or(false),
        "lastUpdated": rec.extra.get("lastUpdated").map_or(Value::Null, redact_public_value),
        "commitSha": rec.extra.get("commitSha").map_or(Value::Null, redact_public_value),
    })
}

/// `marketplace remove` 的 JSON 输出 / remove JSON output。
///
/// 抽成纯函数：键名（`removed`/`pruned`/`uninstalledPlugins`/`keptPlugins`）是**跨 SDK 兼容契约**，
/// 经独立单测锁定 camelCase 防漂移（handler 内联 `json!` 无法在不捕获 stdout 下断言）。
fn remove_outcome_json(outcome: &MarketplaceRemoveOutcome) -> Value {
    json!({
        "removed": untrusted_name_for_display(&outcome.name),
        "pruned": outcome.pruned.iter().map(|name| untrusted_name_for_display(name)).collect::<Vec<_>>(),
        "uninstalledPlugins": display_plugin_ids(outcome.uninstalled_plugins.clone()),
        "keptPlugins": outcome.kept_plugins,
    })
}

/// `marketplace refresh` 的逐行 JSON / refresh per-row JSON。
///
/// 同上键名契约（`name`/`status`/`skills`；`missing` 行省 `skills`）。
fn refresh_rows_json(rows: &[MarketplaceRefreshRow]) -> Vec<Value> {
    rows.iter()
        .map(|r| {
            let mut row = match r.status {
                RefreshStatus::Missing => {
                    json!({ "name": untrusted_name_for_display(&r.name), "status": "missing" })
                }
                _ => json!({
                    "name": untrusted_name_for_display(&r.name),
                    "status": r.status.as_str(),
                    "skills": r.skills
                }),
            };
            if let Some(diagnostic) = &r.diagnostic {
                row["diagnostic"] = json!({
                    "code": diagnostic.code.as_str(),
                    "message": redact_git_urls_in_text(&diagnostic.message),
                });
            }
            row
        })
        .collect()
}

// ── 读视图辅助 / read-view helpers ───────────────────────────────────────────
fn load_mps(home: &Path, env: Option<&EnvMap>) -> KnownMarketplaces {
    // #326 九轮 🔴1/🔴2：展示读必须 strict，损坏时降级空并告警，不触发 loose recovery 改名/备份。
    match load_known_marketplaces_strict(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "marketplace CLI: known_marketplaces.json strict read failed; displaying empty"
            );
            KnownMarketplaces::default()
        }
    }
}

fn source_url(rec: &KnownMarketplaceEntry) -> Option<&str> {
    rec.source.get("url").and_then(Value::as_str)
}

/// 账本 URL 的 CLI 展示值；JSON 与文本输出必须共用，避免某种输出模式绕过脱敏。
///
/// 账本读取可能含手编/外部写入（不可信），known 展示函数自身按形状 fail-closed：
/// 合法 scp-like 恢复 `host:path`，畸形形态回落严格占位符。
fn display_source_url(rec: &KnownMarketplaceEntry) -> Option<String> {
    source_url(rec).map(known_git_source_for_display)
}

/// 非交互 untrusted 错误文案；错误载荷必须使用严格展示值（#154 边界）。
///
/// #272：注册名在 clone/读清单后才确定，错误面只展示脱敏 URL。内部套一层 [`git_url_for_display`]，
/// 让「错误面走 strict」由本函数自身保证，不依赖调用方预先把值脱敏。
fn untrusted_source_message(raw_url: &str) -> String {
    let strict_url = git_url_for_display(raw_url);
    format!("untrusted marketplace ({strict_url}); pass --trust to confirm non-interactively")
}

/// `marketplace add` 成功 JSON 的 URL 展示值（展示归一，不含凭据）。
fn added_marketplace_display_url(raw_url: &str) -> String {
    known_git_source_for_display(raw_url)
}

/// `marketplace add --json` 成功载荷（键名契约；#272 新增 `noClone` / `alreadyRegistered` / `flagsUpdated`）。
fn add_outcome_json(outcome: &crate::settings::MarketplaceAddOutcome) -> Value {
    json!({
        "added": outcome.name,
        "url": added_marketplace_display_url(&outcome.url),
        "skills": outcome.skills.len(),
        "noClone": outcome.no_clone,
        // 以 `created` 派生：自愈路径（既有注册、clone 缺失后恢复）不是首次注册。
        "alreadyRegistered": !outcome.created,
        "flagsUpdated": outcome.flags_updated,
    })
}

fn read_string_array(map: &Map<String, Value>, key: &str) -> Vec<String> {
    map.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ── trust 持久化（user scope settings.json）/ trust persistence ────────────────
// 键空间 = marketplace **name**（设计 §5.3.1）；prompt 仍展示 url 供用户判断来源。
fn load_trusted(env: Option<&EnvMap>) -> Vec<String> {
    let (existing, _errors) = load_settings_file(&user_settings_path(env), SettingsScope::User);
    read_string_array(&existing, FIELD_TRUSTED_MARKETPLACES)
}

fn record_trust(name: &str, env: Option<&EnvMap>) -> std::io::Result<bool> {
    let path = user_settings_path(env);
    // #253：strict raw RMW——只改 trustedMarketplaces，保留其余字段（含非法兄弟条目）；
    // 非数组 / 畸形 JSON / 根非对象 → fail-closed（marketplace_add 据此返回用户错误）。
    // #326 十二轮 🟡3：返回值 = 是否在 settings 锁内实际插入（并发 add 只有独占插入者负责撤销）。
    let mut inserted = false;
    raw_write::update_raw_settings(&path, false, |map| {
        let arr = raw_write::array_field_mut(map, FIELD_TRUSTED_MARKETPLACES, &path)?;
        if !arr.iter().any(|v| v.as_str() == Some(name)) {
            arr.push(Value::String(name.to_string()));
            inserted = true;
        }
        Ok(())
    })
    .map_err(raw_write::RawWriteError::into_io_error)?;
    Ok(inserted)
}

fn revoke_trust(name: &str, env: Option<&EnvMap>) -> std::io::Result<()> {
    let path = user_settings_path(env);
    // #253：strict raw RMW；字段/成员缺失 → 无操作（不创建 key）；末次移除保留 `[]`（沿用现状）。
    raw_write::update_raw_settings(&path, false, |map| {
        let Some(arr) = raw_write::array_field_opt_mut(map, FIELD_TRUSTED_MARKETPLACES, &path)?
        else {
            return Ok(());
        };
        arr.retain(|v| v.as_str() != Some(name));
        Ok(())
    })
    .map_err(raw_write::RawWriteError::into_io_error)?;
    Ok(())
}

// ── handlers ─────────────────────────────────────────────────────────────────
/// [`marketplace_add`] 选项 / add options。
#[derive(Default)]
pub struct MarketplaceAddOptions<'a> {
    /// **期望清单名**（仅校验，不覆盖注册名；#272）/ expected manifest name (validation only)。
    pub name: Option<&'a str>,
    /// 非交互信任旗（无 confirm 时**强制**）/ trust flag。
    pub trust: bool,
    /// 物化记录的 autoUpdate / autoUpdate flag。
    pub auto_update: bool,
    /// 仅注册意图、不 clone（`--no-clone`，§4.2 debug 用）/ register intent only。
    pub no_clone: bool,
    /// 首见信任确认回调（REPL session y/N；Typer 非交互 `None`）/ first-trust confirm callback。
    pub confirm: Option<&'a dyn Confirm>,
    /// 引用守卫的 flag 层 settings 文件（`--settings`，已归一；`None` = 无 flag 层，#267）。
    pub flag_settings_path: Option<&'a Path>,
    /// 结构化输出 / JSON output。
    pub json_output: bool,
}

/// 添加新 marketplace（trust 门 → clone/读清单定名 → 注册 → 成功落 trust）/ add a marketplace。
///
/// **薄封装**：#272 起注册名由清单顶层 `name` 决定，信任确认只能展示脱敏 URL。#326 十一/十二轮 🔴1：
/// trust 在 add **提交前**经提交钩子持久化——trust 写失败则中止 add（known/registry/.plugins 三个治理面
/// 与外部树零净变更，临时 staging clone 由 Drop 清理；不承诺零网络 clone）；提交成功后 add 自身失败则
/// best-effort 撤销本次独占新增的 trust（预置/并发已存在 trust 保留）。
pub async fn marketplace_add(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    git_url: &str,
    opts: MarketplaceAddOptions<'_>,
) -> i32 {
    let json_output = opts.json_output;
    let request = match resolve_marketplace_add_request(git_url, opts.name) {
        Ok(request) => request,
        Err(e @ GovernanceError::InvalidUrl(_)) | Err(e @ GovernanceError::InvalidName(_)) => {
            return err(&identity_error_message(&e), json_output, EXIT_USER_ERROR);
        }
        Err(e) => return err(&e.to_string(), json_output, EXIT_USER_ERROR),
    };
    // 交互确认属展示面（known 归一）；错误载荷由 untrusted 文案助手内部走严格边界。
    let display_url = known_git_source_for_display(&request.url);

    // trust 门（§10.5/§11，#95 收紧）：非交互（confirm None）→ `--trust` 无条件强制（陈旧 user-scope trust
    // **不豁免**）；交互（confirm Some，REPL）→ 展示脱敏 URL 弹 confirm（注册名尚未知）。
    if !opts.trust {
        match opts.confirm {
            None => {
                return err(
                    &untrusted_source_message(&request.url),
                    json_output,
                    EXIT_USER_ERROR,
                );
            }
            Some(confirm) => {
                if !confirm.confirm(&display_url).await {
                    return err("aborted by user (untrusted)", json_output, EXIT_USER_ERROR);
                }
            }
        }
    }

    let mut trust_error: Option<(String, std::io::Error)> = None;
    let mut newly_trusted: Option<String> = None;
    let result = add_marketplace_with_guard(
        registry,
        home,
        env,
        git_url,
        AddMarketplaceParams {
            name: opts.name,
            auto_update: opts.auto_update,
            no_clone: opts.no_clone,
            config_cwd: None,
            flag_settings_path: opts.flag_settings_path,
            policy_settings: None,
        },
        |name| match record_trust(name, env) {
            Ok(inserted) => {
                if inserted {
                    newly_trusted = Some(name.to_string());
                }
                Ok(())
            }
            Err(e) => {
                trust_error = Some((name.to_string(), e));
                // 回调错误仅用于中止 add；CLI 此处按 trust_error 输出真实错误。
                Err(GovernanceError::Validation(
                    crate::skills::MarketplaceStageError::WorkDirIo {
                        marketplace: name.to_string(),
                    },
                ))
            }
        },
    )
    .await;
    match result {
        Ok(outcome) => {
            if json_output {
                print_json(&add_outcome_json(&outcome));
                return EXIT_OK;
            }
            if outcome.no_clone {
                return ok_msg(&format!(
                    "registered marketplace intent {:?} (no clone)",
                    outcome.name
                ));
            }
            if !outcome.created && outcome.changed {
                // 自愈：既有注册、clone 缺失后被重新物化。
                return ok_msg(&format!(
                    "marketplace {:?} already registered (clone restored)",
                    outcome.name
                ));
            }
            if !outcome.created {
                let suffix = if outcome.flags_updated {
                    " (flags updated)"
                } else {
                    ""
                };
                return ok_msg(&format!(
                    "marketplace {:?} already registered (same source){suffix}",
                    outcome.name
                ));
            }
            ok_msg(&format!(
                "added {:?} — cloned, {} skill(s) found",
                outcome.name,
                outcome.skills.len()
            ))
        }
        Err(e) => {
            if let Some((name, e)) = trust_error {
                return err(
                    &format!("failed to record trust for {:?}: {e}", name),
                    json_output,
                    EXIT_USER_ERROR,
                );
            }
            if let Some(name) = newly_trusted {
                if let Err(revoke_err) = revoke_trust(&name, env) {
                    // #326 十二轮 🟡4：告警写 stderr，绝不污染 `--json` 的 stdout 纯 JSON 输出。
                    eprintln!(
                        "warning: failed to revoke trust for {name:?} after add failure: {revoke_err}"
                    );
                }
            }
            match e {
                GovernanceError::CloneFailed(name) => {
                    // #272：add 在读完清单前 clone，失败时注册名尚未知（空串）。
                    let message = if name.is_empty() {
                        "clone/refresh failed for marketplace source (see logs)".to_string()
                    } else {
                        format!("clone/refresh failed for marketplace {name:?} (see logs)")
                    };
                    err(&message, json_output, EXIT_NETWORK_ERROR)
                }
                e => err(&e.to_string(), json_output, EXIT_USER_ERROR),
            }
        }
    }
}

/// 列出所有已知 marketplace（trusted / clone 状态 / 上次刷新 / auto_update）/ list known marketplaces。
pub fn marketplace_list(home: &Path, env: Option<&EnvMap>, json_output: bool) -> i32 {
    let mps = load_mps(home, env);
    let trusted = load_trusted(env);
    let is_trusted = |nm: &str| trusted.iter().any(|t| t == nm);

    if json_output {
        let rows: Vec<Value> = mps
            .marketplaces
            .iter()
            .map(|(nm, rec)| marketplace_list_row(nm, rec, is_trusted(nm)))
            .collect();
        print_json(&json!(rows));
        return EXIT_OK;
    }

    if mps.marketplaces.is_empty() {
        msg_dim("No marketplaces. Add one: marketplace add <git-url>");
        return EXIT_OK;
    }
    println!("Marketplaces:");
    for (nm, rec) in &mps.marketplaces {
        let display_name = untrusted_name_for_display(nm);
        let url = display_source_url(rec).unwrap_or_default();
        let sha = rec
            .extra
            .get("commitSha")
            .and_then(Value::as_str)
            .map(redact_git_urls_in_text)
            .unwrap_or_default();
        let sha_disp = if sha.is_empty() {
            "—".to_string()
        } else {
            sha.chars().take(10).collect()
        };
        let auto = if rec
            .extra
            .get("autoUpdate")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            "on"
        } else {
            "off"
        };
        println!(
            "  {display_name}  ·  {url}  ·  trusted={}  ·  auto-update={auto}  ·  commit={sha_disp}",
            if is_trusted(nm) { "✓" } else { "—" },
        );
    }
    EXIT_OK
}

/// marketplace 详情：URL / clone 路径 / commit / plugins[] / auto_update / trusted。
pub fn marketplace_info(home: &Path, env: Option<&EnvMap>, name: &str, json_output: bool) -> i32 {
    // #326 十轮 🟡12：按名单查详情遇 corrupt known 必须报 strict 读失败，不得误报 unknown marketplace。
    let mps = match load_known_marketplaces_strict(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            return err(
                &format!("failed to read known_marketplaces.json strictly: {e}"),
                json_output,
                EXIT_USER_ERROR,
            )
        }
    };
    let display_name = untrusted_name_for_display(name);
    let Some(rec) = mps.marketplaces.get(name) else {
        return err(
            &unknown_marketplace_message(name),
            json_output,
            EXIT_USER_ERROR,
        );
    };

    let installed = match load_installed_plugins_strict_gc(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "marketplace CLI: installed_plugins.json strict read failed; displaying empty"
            );
            Default::default()
        }
    };
    let suffix = format!("@{name}");
    let plugins = display_plugin_ids(
        installed
            .plugins
            .keys()
            .filter(|pid| pid.ends_with(&suffix))
            .cloned(),
    );
    let trusted = load_trusted(env).iter().any(|t| t == name);

    let info = json!({
        "name": display_name.clone(),
        "url": display_source_url(rec),
        "installLocation": rec.extra.get("installLocation").map_or(Value::Null, redact_public_value),
        "commitSha": rec.extra.get("commitSha").map_or(Value::Null, redact_public_value),
        "autoUpdate": rec.extra.get("autoUpdate").and_then(Value::as_bool).unwrap_or(false),
        "trusted": trusted,
        "lastUpdated": rec.extra.get("lastUpdated").map_or(Value::Null, redact_public_value),
        // #272：清单名基线（legacy 首次 refresh 记录；#289 迁移依据）。
        "manifestNameBaseline": rec
            .manifest_name_baseline
            .as_deref()
            .map(untrusted_name_for_display),
        "installedPlugins": plugins,
    });
    if json_output {
        print_json(&info);
        return EXIT_OK;
    }
    println!("Marketplace · {display_name}");
    for key in [
        "url",
        "installLocation",
        "commitSha",
        "autoUpdate",
        "trusted",
        "lastUpdated",
        "manifestNameBaseline",
    ] {
        println!("  {key}: {}", info[key]);
    }
    println!(
        "  installedPlugins: {}",
        if plugins.is_empty() {
            "—".to_string()
        } else {
            plugins.join(", ")
        }
    );
    EXIT_OK
}

/// [`marketplace_remove`] 选项 / remove options。
#[derive(Default)]
pub struct MarketplaceRemoveOptions<'a> {
    /// 仅 prune clone、保留 installed plugin 记录（=孤儿）/ keep installed plugin records as orphans。
    pub keep_plugins: bool,
    /// 移除确认回调（接收 name）/ removal confirm callback (receives name)。
    pub confirm: Option<&'a dyn Confirm>,
    /// 级联卸载所需 MCP 注入回调（提供 `remove_server`）/ MCP hooks for cascade uninstall。
    pub hooks: Option<&'a dyn McpInstallHooks>,
    /// 结构化输出 / JSON output。
    pub json_output: bool,
}

/// #325：prune 失败的用户错误文案——按部分失败 / 已级联卸载 plugin 数区分，避免文案与事实不符：
/// ① 部分删除（clone 已删、SKILL 已注销、外部树失败、账本保留）；② 全部保留但已级联卸载 N 个 plugin；
/// ③ 全部保留且无 plugin 被卸载。
fn prune_failure_message(
    display_name: &str,
    uninstalled_plugins: &[String],
    partial_clone_removed: bool,
) -> String {
    if partial_clone_removed {
        if uninstalled_plugins.is_empty() {
            format!(
                "failed to remove marketplace {display_name:?}: partial removal \
                 (clone deleted and skills unregistered; external plugin tree could not be deleted; \
                 marketplace ledger kept for retry; see logs)"
            )
        } else {
            format!(
                "failed to remove marketplace {display_name:?}: partial removal after uninstalling {} plugin(s) \
                 (clone deleted and skills unregistered; external plugin tree could not be deleted; \
                 marketplace ledger kept for retry; see logs)",
                uninstalled_plugins.len()
            )
        }
    } else if uninstalled_plugins.is_empty() {
        format!(
            "failed to remove marketplace {display_name:?}: files could not be deleted \
             (ledger and skills kept; see logs)"
        )
    } else {
        format!(
            "failed to remove marketplace {display_name:?}: files could not be deleted \
             (uninstalled {} plugin(s) first; marketplace ledger and remaining skills kept; see logs)",
            uninstalled_plugins.len()
        )
    }
}

/// 移除 marketplace。默认级联卸载其下 installed plugin（含 MCP server）；`keep_plugins` 仅 prune clone。
///
/// **薄封装**：未知校验 + confirm 闸门 + trust 撤销（user-scope）属 CLI 表现层，级联卸载 + prune 编排委托非
/// CLI 的 lifecycle `remove_marketplace_detailed`；本 handler 仅做结构化结果 → 退出码映射。
/// `non_plugin_bundle_ids`：#139 回收判据「非用户声明」数据源（`origin != plugin` 全集）——MUST 由持有
/// `Computer` 的调用方经 `Computer::non_plugin_declared_bundle_ids` 供给；空集会连坐用户/宿主自有 server。
/// `opts.hooks == None` 的路径不停摘，该集未被读取。
///
/// # Errors（退出码映射）
/// 级联卸载失败时退出码 `EXIT_USER_ERROR`；失败 victim 自身与此前 victim 均可能已部分变更——内部
/// `RemoveMarketplaceFailure::mutated_plugins` 非空时返回 `changed=true`（REPL/调用方据此标脏），零变更
/// Err 返回 `changed=false`。prune 失败按部分删除 / 已卸载数区分文案并保留账本可重试。
pub async fn marketplace_remove(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
    opts: MarketplaceRemoveOptions<'_>,
    non_plugin_bundle_ids: &std::collections::HashSet<crate::mcp_clients::model::BundleId>,
) -> i32 {
    marketplace_remove_with_changes(registry, home, env, name, opts, non_plugin_bundle_ids)
        .await
        .0
}

/// [`marketplace_remove`] 的内部细化入口（REPL 标脏用）：返回 `(退出码, 是否已发生本地状态变更)`。
///
/// 级联卸载失败但已有变更 + Err（`RemoveMarketplaceFailure.mutated_plugins` 非空——含失败 victim 自身
/// 部分变更）也视为已变更——调用方须标脏/广播；零变更 Err（Precondition / 首个 victim 无副作用）为
/// false。全部错误输出共用 `err_flat`（`{"error": message}` 形状不漂移）。
pub(crate) async fn marketplace_remove_with_changes(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
    opts: MarketplaceRemoveOptions<'_>,
    non_plugin_bundle_ids: &std::collections::HashSet<crate::mcp_clients::model::BundleId>,
) -> (i32, bool) {
    let json_output = opts.json_output;
    let display_name = untrusted_name_for_display(name);
    // 未知校验先于 confirm（保留既有时序：未知直接拒、不弹 confirm）；strict 读损坏传播结构化错误。
    match marketplace_name_taken_strict(home, env, name) {
        Ok(true) => {}
        Ok(false) => {
            return (
                err(
                    &unknown_marketplace_message(name),
                    json_output,
                    EXIT_USER_ERROR,
                ),
                false,
            )
        }
        Err(e) => {
            return (
                err(
                    &format!("failed to read known_marketplaces.json strictly: {e}"),
                    json_output,
                    EXIT_USER_ERROR,
                ),
                false,
            )
        }
    }
    if let Some(confirm) = opts.confirm {
        if !confirm.confirm(&display_name).await {
            return (err("aborted by user", json_output, EXIT_USER_ERROR), false);
        }
    }

    let (outcome, partial_clone_removed) = match remove_marketplace_detailed(
        registry,
        home,
        env,
        name,
        RemoveMarketplaceParams {
            keep_plugins: opts.keep_plugins,
            hooks: opts.hooks,
        },
        non_plugin_bundle_ids,
    )
    .await
    {
        Ok(o) => o,
        Err(failure) => {
            let changed = !failure.mutated_plugins.is_empty();
            let base = failure.error.to_string();
            let message = if changed {
                format!(
                    "{base} ({} plugin(s) already changed)",
                    failure.mutated_plugins.len()
                )
            } else {
                base
            };
            return (err(&message, json_output, EXIT_USER_ERROR), changed);
        }
    };

    // #325：合法名的 prune 失败（删除受阻 → 账本保留）必须报错并**跳过** trust 撤销；文案区分部分删除 /
    // 已级联卸载 N 个 plugin / 全部保留（默认 keep_plugins=false 在 prune 前已卸载其插件）。
    if is_valid_marketplace_name(name) && outcome.pruned.is_empty() {
        let partial = partial_clone_removed.iter().any(|n| n == name);
        let message = prune_failure_message(&display_name, &outcome.uninstalled_plugins, partial);
        let changed = partial || !outcome.uninstalled_plugins.is_empty();
        return (err(&message, json_output, EXIT_USER_ERROR), changed);
    }

    // 撤销信任，避免 trustedMarketplaces 只增不减（user scope）。best-effort：对标 Python（marketplace.py:309
    // 无错误处理）——写失败仅告警、**不**把已完成的卸载/prune 级联翻成用户错（destructive 工作已落地）。
    if let Err(e) = revoke_trust(name, env) {
        msg_dim(&format!(
            "warning: failed to revoke trust for {display_name:?}: {e}"
        ));
    }

    let changed = !outcome.pruned.is_empty() || !outcome.uninstalled_plugins.is_empty();
    if json_output {
        print_json(&remove_outcome_json(&outcome));
        return (EXIT_OK, changed);
    }
    let detail = if !outcome.uninstalled_plugins.is_empty() {
        format!(
            " (uninstalled {} plugin(s))",
            outcome.uninstalled_plugins.len()
        )
    } else if outcome.kept_plugins {
        " (plugins kept as orphans)".to_string()
    } else {
        String::new()
    };
    (
        ok_msg(&format!("removed marketplace {display_name:?}{detail}")),
        changed,
    )
}

/// `git pull` 失败则全量重 clone；与缓存 plugin 集合对账 + 失败汇总（§10.4）/ refresh marketplaces。
///
/// **薄封装**：逐 marketplace 对账编排委托非 CLI 的 [`refresh_marketplaces`]；本 handler 仅把结构化行
/// 渲染为 JSON / 文本（refresh 永远 `EXIT_OK`，失败逐行以 `missing` 汇报）。
pub async fn marketplace_refresh(
    registry: &mut SkillRegistry,
    home: &Path,
    env: Option<&EnvMap>,
    target: &str,
    json_output: bool,
) -> i32 {
    let rows = refresh_marketplaces(registry, home, env, target).await;

    if json_output {
        print_json(&json!(refresh_rows_json(&rows)));
        return EXIT_OK;
    }
    for r in &rows {
        let mark = match r.status {
            RefreshStatus::Updated => "✓",
            RefreshStatus::Unchanged => "·",
            RefreshStatus::Missing => "✗",
            RefreshStatus::Rejected => "!",
            RefreshStatus::Failed => "✗",
        };
        println!(
            "  {mark} {}  ({})",
            untrusted_name_for_display(&r.name),
            r.status.as_str()
        );
        if let Some(diagnostic) = &r.diagnostic {
            println!("      {}", redact_git_urls_in_text(&diagnostic.message));
        }
    }
    let updated = rows
        .iter()
        .filter(|r| r.status == RefreshStatus::Updated)
        .count();
    let failed = rows
        .iter()
        .filter(|r| matches!(r.status, RefreshStatus::Missing | RefreshStatus::Failed))
        .count();
    let rejected = rows
        .iter()
        .filter(|r| r.status == RefreshStatus::Rejected)
        .count();
    msg_dim(&format!(
        "{} marketplace(s) · {updated} updated · {rejected} rejected · {failed} failed",
        rows.len()
    ));
    EXIT_OK
}

/// 设置 per-source 旗，目前仅 `auto-update=<bool>` / set a per-source flag (auto-update only for v0.2.1)。
pub fn marketplace_set(
    home: &Path,
    env: Option<&EnvMap>,
    name: &str,
    key: &str,
    value: &str,
    json_output: bool,
) -> i32 {
    let display_name = untrusted_name_for_display(name);
    if key != "auto-update" {
        return err(&unknown_key_message(key), json_output, EXIT_USER_ERROR);
    }
    let val = matches!(
        value.trim().to_lowercase().as_str(),
        "true" | "1" | "yes" | "on"
    );
    // #326 九轮 🔴1：先 strict 预检（损坏或未知都在锁文件/任何写入前返回结构化错误，零字节变化/零
    // 文件副作用），再经 strict RMW 锁内复核并更新。
    match load_known_marketplaces_strict(Some(home), env) {
        Ok(file) if file.account.marketplaces.contains_key(name) => {}
        Ok(_) => {
            return err(
                &unknown_marketplace_message(name),
                json_output,
                EXIT_USER_ERROR,
            )
        }
        Err(e) => {
            return err(
                &format!("failed to update marketplace: {e}"),
                json_output,
                EXIT_USER_ERROR,
            )
        }
    }
    let name_for_write = name.to_string();
    let res: Result<bool, crate::settings::store::SettingsStoreError> =
        update_known_marketplaces_checked_strict(Some(home), env, move |file| {
            if let Some(entry) = file.account.marketplaces.get_mut(&name_for_write) {
                entry.extra.insert("autoUpdate".to_string(), json!(val));
                (true, true)
            } else {
                (false, false)
            }
        });
    match res {
        Ok(true) => {}
        Ok(false) => {
            return err(
                &unknown_marketplace_message(name),
                json_output,
                EXIT_USER_ERROR,
            )
        }
        Err(e) => {
            return err(
                &format!("failed to update marketplace: {e}"),
                json_output,
                EXIT_USER_ERROR,
            )
        }
    }
    if json_output {
        print_json(&json!({ "name": display_name, "autoUpdate": val }));
        return EXIT_OK;
    }
    ok_msg(&format!("{display_name:?} auto-update set to {val}"))
}

/// `marketplace migrate`：存量注册名迁移（#289）。
///
/// 默认 dry-run（零写入）；`--apply` 写入；`--resume` 续做未完成 journal；`--rollback <ts>` 还原。
/// **离线迁移**：不 clone、不触网；执行前请停止所有 Computer / python 实例。
pub fn marketplace_migrate(
    home: &Path,
    env: Option<&EnvMap>,
    apply: bool,
    update_declarations: bool,
    resume: bool,
    rollback: Option<&str>,
    json_output: bool,
) -> i32 {
    use crate::inputs::secret_store::SecretStore;
    use crate::settings::marketplace_migration::{
        apply_marketplace_name_migration, plan_marketplace_name_migration,
        resume_marketplace_name_migration, rollback_marketplace_name_migration,
        MarketplaceMigrationOptions,
    };

    let secrets = SecretStore::new();
    let cwd = std::env::current_dir().ok();
    let write_operation = apply || resume || rollback.is_some();
    if write_operation {
        eprintln!(
            "warning: marketplace migrate is offline; stop all Computer/python instances before applying"
        );
    }
    if let Some(timestamp) = rollback {
        return match rollback_marketplace_name_migration(home, env, timestamp, &secrets) {
            Ok(report) => {
                if json_output {
                    let mut value = serde_json::to_value(&report).unwrap_or(Value::Null);
                    print_json(redact_migration_json(&mut value));
                } else {
                    for name in &report.restored {
                        ok_msg(&format!(
                            "restored marketplace {:?}",
                            untrusted_name_for_display(name)
                        ));
                    }
                    // #314：note/warning 是散文（可能含处置指令与 `:`/`@`），走散文漏斗；
                    // 名字漏斗会把「冒号先于 @」的整条指令误判为凭据并整条占位。
                    for note in &report.notes {
                        eprintln!("note: {}", redact_git_urls_in_text(note));
                    }
                    for warning in &report.warnings {
                        eprintln!("warning: {}", redact_git_urls_in_text(warning));
                    }
                }
                if report.warnings.is_empty() {
                    EXIT_OK
                } else {
                    super::EXIT_PARTIAL
                }
            }
            Err(e) => err(
                &format!("marketplace migrate --rollback failed: {e}"),
                json_output,
                EXIT_USER_ERROR,
            ),
        };
    }
    if resume {
        return match resume_marketplace_name_migration(home, env, cwd.as_deref(), &secrets) {
            Ok(report) => emit_migration_report(&report, json_output),
            Err(e) => err(
                &format!("marketplace migrate --resume failed: {e}"),
                json_output,
                EXIT_USER_ERROR,
            ),
        };
    }
    let options = MarketplaceMigrationOptions {
        update_declarations,
    };
    if apply {
        return match apply_marketplace_name_migration(home, env, cwd.as_deref(), options, &secrets)
        {
            Ok(report) => emit_migration_report(&report, json_output),
            Err(e) => err(
                &format!("marketplace migrate --apply failed: {e}"),
                json_output,
                EXIT_USER_ERROR,
            ),
        };
    }
    match plan_marketplace_name_migration(home, env, cwd.as_deref(), options, &secrets) {
        Ok(plan) => emit_migration_plan(&plan, json_output),
        Err(e) => err(
            &format!("marketplace migrate failed: {e}"),
            json_output,
            EXIT_USER_ERROR,
        ),
    }
}

fn emit_migration_plan(
    plan: &crate::settings::marketplace_migration::MarketplaceMigrationPlan,
    json_output: bool,
) -> i32 {
    use crate::settings::marketplace_migration::{MigrationAction, MigrationStatus};
    let status = if !plan.conflicts.is_empty() {
        MigrationStatus::Conflicts
    } else if plan.corrupt.is_some()
        || plan.items.iter().any(|i| {
            !matches!(
                i.action,
                MigrationAction::Rename | MigrationAction::BaselineOnly | MigrationAction::NoOp
            )
        })
        || plan
            .manual
            .iter()
            .any(|m| matches!(m.effect.as_str(), "will-be-inactive" | "stale-trust"))
    {
        MigrationStatus::Partial
    } else {
        MigrationStatus::Ok
    };
    if json_output {
        let mut value = json!({
            "dryRun": true,
            "written": false,
            "status": status,
            "items": plan.items,
            "conflicts": plan.conflicts,
            "manualReferences": plan.manual,
            "backup": null,
            "corrupt": plan.corrupt,
        });
        print_json(redact_migration_json(&mut value));
    } else {
        println!("Marketplace registration migration (dry-run):");
        for item in &plan.items {
            let old = untrusted_name_for_display(&item.old_name);
            let new = item
                .new_name
                .as_deref()
                .map(untrusted_name_for_display)
                .unwrap_or_else(|| "—".to_string());
            println!(
                "  {:<9} {} -> {}  source={}  plugins={}  secrets={}",
                action_label(item.action),
                old,
                new,
                item.source,
                item.plugins.len(),
                item.secrets
            );
            if let Some(reason) = item.reason {
                println!("            reason: {}", reason_label(reason));
            }
        }
        for conflict in &plan.conflicts {
            msg_dim(&format!(
                "  conflict  {} ({} -> {})",
                conflict.kind,
                untrusted_name_for_display(&conflict.old_name),
                conflict
                    .new_name
                    .as_deref()
                    .map(untrusted_name_for_display)
                    .unwrap_or_else(|| "—".to_string())
            ));
        }
        for manual in &plan.manual {
            let line = format!(
                "  manual    {} {} ({}) -> {}",
                manual.file,
                untrusted_name_for_display(&manual.pointer),
                manual.effect,
                untrusted_name_for_display(&manual.suggested)
            );
            // 迁移后必须人工处理的引用（失活 / 失效 trust）走 stderr 告警，不能只藏在 dim 输出里。
            if matches!(manual.effect.as_str(), "will-be-inactive" | "stale-trust") {
                eprintln!("warning:{line}");
            } else {
                msg_dim(&line);
            }
        }
        if let Some(corrupt) = &plan.corrupt {
            eprintln!("error: {}", untrusted_name_for_display(corrupt));
        }
        if plan.items.is_empty() && plan.conflicts.is_empty() && plan.corrupt.is_none() {
            msg_dim("nothing to migrate");
        } else if plan.conflicts.is_empty()
            && plan.corrupt.is_none()
            && plan.items.iter().any(|i| {
                matches!(
                    i.action,
                    MigrationAction::Rename | MigrationAction::BaselineOnly
                )
            })
        {
            msg_dim("dry-run: no changes written; rerun with --apply to migrate");
        }
    }
    status_exit(status)
}

fn emit_migration_report(
    report: &crate::settings::marketplace_migration::MarketplaceMigrationReport,
    json_output: bool,
) -> i32 {
    if json_output {
        let mut value = serde_json::to_value(report).unwrap_or(Value::Null);
        print_json(redact_migration_json(&mut value));
    } else {
        println!("Marketplace registration migration:");
        if !report.conflicts.is_empty() {
            eprintln!("error: conflicts detected; no changes were written");
        }
        for item in &report.items {
            let old = untrusted_name_for_display(&item.old_name);
            let new = item
                .new_name
                .as_deref()
                .map(untrusted_name_for_display)
                .unwrap_or_else(|| "—".to_string());
            println!(
                "  {:<9} {} -> {}  source={}  plugins={}  secrets={}",
                action_label(item.action),
                old,
                new,
                item.source,
                item.plugins.len(),
                item.secrets
            );
            if let Some(reason) = item.reason {
                println!("            reason: {}", reason_label(reason));
            }
        }
        for conflict in &report.conflicts {
            msg_dim(&format!(
                "  conflict  {} ({} -> {})",
                conflict.kind,
                untrusted_name_for_display(&conflict.old_name),
                conflict
                    .new_name
                    .as_deref()
                    .map(untrusted_name_for_display)
                    .unwrap_or_else(|| "—".to_string())
            ));
        }
        for manual in &report.manual {
            eprintln!(
                "warning: {} {} ({}) -> {}",
                manual.file,
                untrusted_name_for_display(&manual.pointer),
                manual.effect,
                untrusted_name_for_display(&manual.suggested)
            );
        }
        for warning in &report.warnings {
            // #314：warning 是散文，走散文漏斗（名字漏斗会误伤含 `:`/`@` 的处置指令）。
            eprintln!("warning: {}", redact_git_urls_in_text(warning));
        }
        if let Some(backup) = &report.backup {
            msg_dim(&format!(
                "backup: {} (keep it for manual rollback: --rollback {})",
                backup.path, backup.timestamp
            ));
        }
        if let Some(corrupt) = &report.corrupt {
            eprintln!("error: {}", untrusted_name_for_display(corrupt));
        }
        if report.items.is_empty() && report.conflicts.is_empty() && report.corrupt.is_none() {
            msg_dim("nothing to migrate");
        }
    }
    status_exit(report.status())
}

fn status_exit(status: crate::settings::marketplace_migration::MigrationStatus) -> i32 {
    use crate::settings::marketplace_migration::MigrationStatus;
    match status {
        MigrationStatus::Ok => EXIT_OK,
        MigrationStatus::Conflicts => EXIT_USER_ERROR,
        MigrationStatus::Partial => super::EXIT_PARTIAL,
    }
}

fn action_label(action: crate::settings::marketplace_migration::MigrationAction) -> &'static str {
    use crate::settings::marketplace_migration::MigrationAction;
    match action {
        MigrationAction::Rename => "rename",
        MigrationAction::BaselineOnly => "baseline",
        MigrationAction::NoOp => "no-op",
        MigrationAction::Unresolved => "unresolved",
        MigrationAction::Blocked => "blocked",
    }
}

/// 迁移 JSON 展示脱敏：legacy 旧名可能内嵌凭据（#285），所有名称/指针/详情走公开脱敏边界。
fn redact_migration_json(value: &mut Value) -> &mut Value {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if matches!(
                    key.as_str(),
                    "oldName" | "newName" | "suggested" | "pointer" | "detail" | "corrupt"
                ) {
                    if let Some(text) = child.as_str() {
                        *child = Value::String(untrusted_name_for_display(text));
                    }
                } else if matches!(key.as_str(), "restored" | "warnings") {
                    if let Value::Array(items) = child {
                        for item in items {
                            if let Some(text) = item.as_str() {
                                *item = Value::String(untrusted_name_for_display(text));
                            }
                        }
                    } else if let Some(text) = child.as_str() {
                        *child = Value::String(untrusted_name_for_display(text));
                    }
                } else {
                    redact_migration_json(child);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                redact_migration_json(child);
            }
        }
        _ => {}
    }
    value
}

fn reason_label(reason: crate::settings::marketplace_migration::MigrationReason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_json_redacts_names_restored_and_warnings() {
        let mut value = json!({
            "items": [{"oldName": "user:pass@host", "newName": "team-tools", "detail": "x user:pass@host"}],
            "manualReferences": [{"pointer": "/enabledPlugins/alpha@user:pass@host",
                                  "suggested": "alpha@user:pass@host"}],
            "restored": ["user:pass@host"],
            "warnings": ["failed to restore user:pass@host/token"],
            "corrupt": "marketplaces entry \"https://user:pass@host/repo.git\" is invalid"
        });
        let redacted = redact_migration_json(&mut value).to_string();
        assert!(!redacted.contains("pass"), "credentials leaked: {redacted}");
    }

    use crate::cli::commands::test_env;
    use async_trait::async_trait;
    use tempfile::tempdir;

    /// 测试用确认回调：恒返回固定答案，记录是否被调用 / mock Confirm with a fixed answer。
    struct MockConfirm {
        answer: bool,
        called: std::sync::atomic::AtomicBool,
        target: std::sync::Mutex<Option<String>>,
    }

    impl MockConfirm {
        fn new(answer: bool) -> Self {
            Self {
                answer,
                called: std::sync::atomic::AtomicBool::new(false),
                target: std::sync::Mutex::new(None),
            }
        }
        fn was_called(&self) -> bool {
            self.called.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn target(&self) -> Option<String> {
            self.target.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Confirm for MockConfirm {
        async fn confirm(&self, target: &str) -> bool {
            self.called.store(true, std::sync::atomic::Ordering::SeqCst);
            *self.target.lock().unwrap() = Some(target.to_string());
            self.answer
        }
    }

    // URL 归一 / 名派生纯函数的单测随实现迁移到 settings::lifecycle（#94），不在此重复。

    // ── 真实 git 夹具（#272：注册名取清单 name，no_clone 需要现有 catalog）──────────
    fn git(args: &[&str], cwd: &std::path::Path) {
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

    /// 构造带顶层 `name` 的 marketplace 源仓库（空 plugin 列表，add 用例足够）。
    fn build_marketplace_repo(repo: &std::path::Path, name: &str) -> String {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            json!({"name": name, "plugins": []}).to_string(),
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    #[test]
    fn identity_error_cli_message_never_echoes_credentialed_url() {
        const SECRET_URL: &str = "https://cnb:FAKE_TOKEN@example.com/org/repo.git";
        let error = resolve_marketplace_add_request(SECRET_URL, Some("Turingfocus")).unwrap_err();
        let message = identity_error_message(&error);
        assert!(message.contains("Turingfocus"));
        assert!(!message.contains("cnb"));
        assert!(!message.contains("FAKE_TOKEN"));
        assert!(!message.contains(SECRET_URL));
    }

    #[test]
    fn identity_error_for_hostless_url_contains_no_slug_or_credentials() {
        let error =
            resolve_marketplace_add_request("ssh:///alice:PW_LEAK@example.com", None).unwrap_err();
        let message = identity_error_message(&error);
        assert!(message.contains("<redacted-git-source>"), "{message}");
        for secret in ["alice", "PW_LEAK", "alice-pw-leak-example-com", "ssh:///"] {
            assert!(!message.contains(secret), "{message}");
        }
    }

    #[test]
    fn identity_error_cli_message_redacts_url_embedded_in_explicit_name() {
        let error = resolve_marketplace_add_request(
            "acme/skills",
            Some("key=https://user:PW_SECRET@example.com/name"),
        )
        .unwrap_err();
        let message = identity_error_message(&error);
        assert!(message.contains("key="));
        for secret in ["user", "PW_SECRET"] {
            assert!(!message.contains(secret), "{message}");
        }
    }

    #[test]
    fn unknown_name_and_key_cli_messages_never_echo_credentials() {
        for message in [
            unknown_marketplace_message(
                "x=https://public.example/a=https://user2:PW_TWO@secret.example/repo.git",
            ),
            unknown_marketplace_message(
                "x=https://example.com/r.git?token=QUERY_QUOTE'LEAK_SECRET",
            ),
            unknown_marketplace_message("x=https://alice:PW_ONE'PW_TWO@example.com/repo.git"),
            unknown_marketplace_message("key=用户@example.com:org/repo.git"),
            unknown_key_message("https://user:PW_SECRET@example.com/repo.git"),
        ] {
            for secret in [
                "user",
                "PW_SECRET",
                "user2",
                "PW_TWO",
                "用户",
                "QUERY_QUOTE",
                "LEAK_SECRET",
                "PW_ONE",
            ] {
                assert!(!message.contains(secret), "{message}");
            }
        }
    }

    #[test]
    fn ledger_url_display_is_credential_free_for_text_and_json_paths() {
        let rec = KnownMarketplaceEntry {
            manifest_name_baseline: None,
            source: json!({
                "type": "git",
                "url": "https://cnb:FAKE_TOKEN@example.com/org/repo.git?token=QUERY#FRAGMENT"
            }),
            extra: Map::new(),
        };
        let displayed = display_source_url(&rec).unwrap();
        assert_eq!(displayed, "https://example.com/org/repo.git");
        for secret in ["cnb", "FAKE_TOKEN", "QUERY", "FRAGMENT"] {
            assert!(!displayed.contains(secret));
        }
    }

    #[test]
    fn ledger_scp_like_url_display_restores_host_and_path() {
        let rec = KnownMarketplaceEntry {
            manifest_name_baseline: None,
            source: json!({
                "type": "git",
                "url": "deploy-token@example.com:org/repo.git?token=QUERY#FRAGMENT"
            }),
            extra: Map::new(),
        };
        let displayed = display_source_url(&rec).unwrap();
        assert_eq!(displayed, "example.com:org/repo.git");
        let row = marketplace_list_row("mp", &rec, false);
        assert_eq!(row["url"], "example.com:org/repo.git");
        for secret in ["deploy-token", "QUERY", "FRAGMENT"] {
            assert!(!displayed.contains(secret), "{displayed}");
        }
    }

    #[test]
    fn untrusted_marketplace_error_keeps_strict_display_for_scp_like_source() {
        // 传原始 URL：助手内部必须走 strict，错误载荷不得出现 known 展示的 host:path。
        let message = untrusted_source_message("git@example.com:org/repo.git");
        assert!(message.contains("<redacted-git-source>"), "{message}");
        assert!(!message.contains("example.com"), "{message}");
    }

    #[test]
    fn add_display_targets_restore_scp_like_host_and_path() {
        let request =
            resolve_marketplace_add_request("git@example.com:org/repo.git", None).unwrap();

        // 交互 confirm target 与成功 JSON 都必须展示 host:path，且不含 user@。
        let confirm_target = known_git_source_for_display(&request.url);
        assert_eq!(confirm_target, "example.com:org/repo.git");
        assert!(!confirm_target.contains("git@"));

        let json_url = added_marketplace_display_url(&request.url);
        assert_eq!(json_url, "example.com:org/repo.git");
        assert!(!json_url.contains("git@"));
    }

    #[test]
    fn hand_edited_ledger_identifiers_are_safe_for_text_and_json() {
        let rec = KnownMarketplaceEntry {
            manifest_name_baseline: None,
            source: json!({"type": "git", "url": "https://example.com/repo.git"}),
            extra: Map::from_iter([
                (
                    "commitSha".to_string(),
                    json!("https://alice:PW_META@example.com/r.git?token=;META_SECRET"),
                ),
                (
                    "lastUpdated".to_string(),
                    json!({
                        "x=https://alice:PW_KEY@example.com/r.git": {
                            "source": "git@secret.example:org/repo.git"
                        }
                    }),
                ),
            ]),
        };
        let row = marketplace_list_row("x=https://alice:PW_NAME@example.com/repo.git", &rec, false);
        let plugin_ids =
            display_plugin_ids(["x=https://alice:PW_PLUGIN@example.com/repo.git@safe".to_string()]);
        let remove = remove_outcome_json(&MarketplaceRemoveOutcome {
            name: "x=https://alice:PW_REMOVE@example.com/repo.git".to_string(),
            pruned: vec!["git@secret.example:PW_PRUNED".to_string()],
            uninstalled_plugins: vec![
                "x=https://alice:PW_UNINSTALL@example.com/repo.git@safe".to_string()
            ],
            kept_plugins: false,
        });
        let refresh = refresh_rows_json(&[MarketplaceRefreshRow {
            name: "x=https://alice:PW_REFRESH@example.com/repo.git".to_string(),
            status: RefreshStatus::Missing,
            skills: 0,
            diagnostic: None,
        }]);
        let rendered = format!(
            "{}\n{}\n{}\n{}\n{}",
            serde_json::to_string(&row).unwrap(),
            row["name"],
            plugin_ids.join(", "),
            serde_json::to_string(&remove).unwrap(),
            serde_json::to_string(&refresh).unwrap(),
        );
        for secret in [
            "alice",
            "PW_META",
            "META_SECRET",
            "PW_KEY",
            "secret.example",
            "PW_NAME",
            "PW_PLUGIN",
            "PW_REMOVE",
            "PW_PRUNED",
            "PW_UNINSTALL",
            "PW_REFRESH",
        ] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }

    #[tokio::test]
    async fn add_non_interactive_requires_trust() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        // 非交互（confirm None）且无 --trust → 退出码 1，且不落 known_marketplaces。
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            "acme/skills",
            MarketplaceAddOptions {
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
        // 也未记录 trust。
        assert!(load_trusted(Some(&env)).is_empty());
    }

    #[tokio::test]
    async fn add_unsafe_source_rejected_without_trust_or_ledger_writes() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        for raw in [
            // hostless scheme
            "ssh:///alice:PW_LEAK@example.com",
            "ssh:/alice:PW_LEAK@example.com",
            "git:///alice:PW_LEAK@example.com",
            // 合法 URL / scp-like，但派生段含 userinfo 形态（含无 `@` 尾部与 percent-encoded）
            "file:///alice:PW_LEAK@example.com",
            "git@host:alice:PW_LEAK@example.com",
            "git@host:alice:PW_LEAK",
            "git@host:alice%3APW_LEAK%40example.com",
            "file:///alice:PW_LEAK",
            "file:///alice%3APW_LEAK%40example.com",
        ] {
            // --trust 不得绕过身份校验：hostless 必须在信任门与账本写入之前拒绝。
            let code = marketplace_add(
                &mut registry,
                home,
                Some(&env),
                raw,
                MarketplaceAddOptions {
                    trust: true,
                    no_clone: true,
                    json_output: true,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(code, EXIT_USER_ERROR, "{raw}");
            assert!(load_mps(home, Some(&env)).marketplaces.is_empty(), "{raw}");
            assert!(load_trusted(Some(&env)).is_empty(), "{raw}");
        }
    }

    #[tokio::test]
    async fn add_with_trust_records_trust_name() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        // #272：注册名来自清单 name（仓库目录名 repo ≠ 清单名 team-tools）；trust 在提交前经钩子落盘。
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_OK);
        // trust 以清单名（非 URL、非仓库名）落 user settings。
        assert_eq!(load_trusted(Some(&env)), vec!["team-tools".to_string()]);
        assert!(load_mps(home, Some(&env))
            .marketplaces
            .contains_key("team-tools"));
    }

    #[tokio::test]
    async fn add_failure_does_not_record_trust() {
        // #272/#326：clone 失败发生在提交钩子之前 → 网络错 + 零 trust / 零账本。
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let bad = format!("file://{}/nonexistent-repo.git", dir.path().display());
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &bad,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_NETWORK_ERROR);
        assert!(load_trusted(Some(&env)).is_empty());
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
    }

    #[tokio::test]
    async fn trust_write_failure_rolls_back_new_registration() {
        // #272/#326 十一/十二轮：trust 在提交前经钩子落盘；写失败 → 三治理面零净变更 + staging 无残留。
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        // 让 user settings 写入失败：把 settings.json 做成目录。
        let settings_path = user_settings_path(Some(&env));
        std::fs::create_dir_all(&settings_path).unwrap();
        let mut registry = SkillRegistry::new();
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
        assert!(!home.join("marketplace/team-tools").exists());
        assert!(
            !home.join("marketplace/.staging").exists(),
            "trust 失败后 staging 临时 clone 与空 .staging 父目录必须清理无残留"
        );
    }

    /// #326 十二轮 🟡11：fresh add 的 trust 钩子在 prepare clone 之后触发——文档只承诺三治理面
    /// 零净变更，临时 staging clone/空 `.staging` 父目录必须清理，无残留/无 known/无 trust。
    #[tokio::test]
    async fn trust_write_failure_fresh_add_cleans_staging_parent_residue_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        let settings_path = user_settings_path(Some(&env));
        std::fs::create_dir_all(&settings_path).unwrap();
        let mut registry = SkillRegistry::new();
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(
            !home.join("marketplace/.staging").exists(),
            "empty .staging parent dir must be removed"
        );
        assert!(
            !home.join("marketplace/.trash").exists(),
            "no trash residue expected"
        );
        assert!(!home.join("marketplace/team-tools").exists());
        assert!(load_known_marketplaces_strict(Some(home), Some(&env))
            .unwrap()
            .account
            .marketplaces
            .is_empty());
        assert!(registry.is_empty());
        assert!(load_trusted(Some(&env)).is_empty());
    }

    #[tokio::test]
    async fn trust_write_failure_after_no_clone_keeps_existing_catalog() {
        // #272/#326：no_clone 的 catalog 在调用前已存在；trust 写失败发生在提交前，add 不执行，绝不删目录。
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        let mut throwaway = SkillRegistry::new();
        crate::skills::stage_marketplace_skills(
            "team-tools",
            &json!({"type": "git", "url": url}),
            &mut throwaway,
            home,
            crate::skills::MarketplaceStageOptions::default(),
        )
        .await;
        let settings_path = user_settings_path(Some(&env));
        std::fs::create_dir_all(&settings_path).unwrap();
        let mut registry = SkillRegistry::new();
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                name: Some("team-tools"),
                no_clone: true,
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
        assert!(
            home.join("marketplace/team-tools").is_dir(),
            "既有 catalog 不得被回滚删除"
        );
    }

    /// #326 十轮 🔴1：add 复用既有同源 clone 后 trust 写入失败——补偿只撤本次 known 条目与本次注册
    /// SKILL，**绝不** prune/删除复用目录（含本地提交/未跟踪用户文件/外部插件树）。
    #[tokio::test]
    async fn trust_write_failure_reused_existing_clone_preserves_user_content_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            json!({"name": "team-tools", "plugins": [{"name": "audit", "source": "./plugins/audit"}]})
                .to_string(),
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        let final_dir = home.join("marketplace/team-tools");
        std::fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
        git(
            &["clone", "-q", &url, final_dir.to_string_lossy().as_ref()],
            home,
        );
        std::fs::write(final_dir.join("LOCAL-COMMIT.txt"), b"local commit").unwrap();
        git(&["add", "-A"], &final_dir);
        git(&["commit", "-qm", "local change"], &final_dir);
        std::fs::write(final_dir.join("USER-KEEP.txt"), b"important user content").unwrap();
        let head = |dir: &std::path::Path| -> Vec<u8> {
            let out = std::process::Command::new("git")
                .args(["-C", dir.to_str().unwrap(), "rev-parse", "HEAD"])
                .output()
                .unwrap();
            assert!(out.status.success());
            out.stdout
        };
        let head_before = head(&final_dir);
        // 外部插件树/盘外目录不应被补偿清扫。
        let ext_root = home.join("marketplace/.plugins/team-tools/audit");
        std::fs::create_dir_all(&ext_root).unwrap();
        std::fs::write(ext_root.join("EXT-KEEP.txt"), b"external keep").unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("KEEP.txt"), b"outside keep").unwrap();

        // 让 trust 写入失败：user settings 路径被目录占据。
        let settings_path = user_settings_path(Some(&env));
        std::fs::create_dir_all(&settings_path).unwrap();
        let mut registry = SkillRegistry::new();
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(
            !load_known_marketplaces_strict(Some(home), Some(&env))
                .unwrap()
                .account
                .marketplaces
                .contains_key("team-tools"),
            "trust 失败发生在提交前，known 不得有本次条目"
        );
        assert!(
            !registry.contains("audit:code-review"),
            "trust 失败不执行 add，不得新注册 SKILL"
        );
        assert!(registry.is_empty());
        assert!(final_dir.is_dir(), "复用目录不得被 prune/删除");
        assert_eq!(head(&final_dir), head_before, "本地提交 HEAD 必须保留");
        assert_eq!(
            std::fs::read(final_dir.join("USER-KEEP.txt")).unwrap(),
            b"important user content",
            "未跟踪用户文件必须保留"
        );
        assert_eq!(
            std::fs::read(final_dir.join("LOCAL-COMMIT.txt")).unwrap(),
            b"local commit",
            "本地提交内容必须保留"
        );
        assert_eq!(
            std::fs::read(ext_root.join("EXT-KEEP.txt")).unwrap(),
            b"external keep",
            "外部树不得被清理"
        );
        assert_eq!(
            std::fs::read(outside.join("KEEP.txt")).unwrap(),
            b"outside keep"
        );
    }

    /// #326 十一轮 🔴1：trust 写失败发生在任何 add 提交之前——复用 catalog 含 Git 源 plugin 时
    /// 既有外部树（修改/缺失）零变更、不新增树；预置同源与 orphan SKILL 的 registry 前后完全一致。
    #[tokio::test]
    async fn trust_write_failure_reused_external_git_plugin_and_registry_unchanged_326() {
        for existing_tree in [false, true] {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            let plugin_repo = dir.path().join("plugin-repo");
            let plugin_skill = plugin_repo.join("skills/code-review");
            std::fs::create_dir_all(&plugin_skill).unwrap();
            std::fs::write(
                plugin_skill.join("SKILL.md"),
                "---\nname: code-review\ndescription: upstream\n---\nbody",
            )
            .unwrap();
            git(&["init", "-q"], &plugin_repo);
            git(&["add", "-A"], &plugin_repo);
            git(&["commit", "-qm", "init"], &plugin_repo);
            let plugin_url = format!("file://{}", plugin_repo.display());
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
            std::fs::write(
                repo.join(".tfrobot-plugin/marketplace.json"),
                json!({
                    "name": "team-tools",
                    "plugins": [{
                        "name": "audit",
                        "source": {"source": "url", "url": plugin_url}
                    }]
                })
                .to_string(),
            )
            .unwrap();
            git(&["init", "-q"], &repo);
            git(&["add", "-A"], &repo);
            git(&["commit", "-qm", "init"], &repo);
            let url = format!("file://{}", repo.display());
            let final_dir = home.join("marketplace/team-tools");
            std::fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
            git(
                &["clone", "-q", &url, final_dir.to_string_lossy().as_ref()],
                home,
            );
            let ext = home.join("marketplace/.plugins/team-tools/audit");
            if existing_tree {
                std::fs::create_dir_all(ext.join("skills/code-review")).unwrap();
                std::fs::write(ext.join("USER-EXT.txt"), b"user ext").unwrap();
                std::fs::write(
                    ext.join("skills/code-review/SKILL.md"),
                    "---\nname: code-review\ndescription: user modified\n---\nbody",
                )
                .unwrap();
            }

            let make_ref = |name: &str| smcp::A2CSkillRef {
                name: name.to_string(),
                source: "marketplace:team-tools".to_string(),
                uri: None,
                path: final_dir.to_string_lossy().into_owned(),
                description: "preexisting".to_string(),
                license: None,
                compatibility: None,
                allowed_tools: None,
                tags: None,
                version: None,
                skill_metadata: None,
            };
            let mut registry = SkillRegistry::new();
            assert!(registry.register(make_ref("audit:preexisting")));
            assert!(registry.register(make_ref("audit:orphan")));
            assert!(registry.mark_orphan("audit:orphan"));
            let before_refs = registry.all_refs();

            // trust 写失败：user settings 路径被目录占据。
            let settings_path = user_settings_path(Some(&env));
            std::fs::create_dir_all(&settings_path).unwrap();
            let code = marketplace_add(
                &mut registry,
                home,
                Some(&env),
                &url,
                MarketplaceAddOptions {
                    trust: true,
                    json_output: true,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(code, EXIT_USER_ERROR, "existing_tree={existing_tree}");
            assert_eq!(
                registry.all_refs(),
                before_refs,
                "existing_tree={existing_tree}: registry must be unchanged (no source-wide unregister)"
            );
            assert!(
                registry.is_orphan("audit:orphan"),
                "existing_tree={existing_tree}: orphan state preserved"
            );
            assert!(
                load_known_marketplaces_strict(Some(home), Some(&env))
                    .unwrap()
                    .account
                    .marketplaces
                    .is_empty(),
                "existing_tree={existing_tree}: known must be empty"
            );
            if existing_tree {
                assert_eq!(
                    std::fs::read(ext.join("USER-EXT.txt")).unwrap(),
                    b"user ext",
                    "existing modified external tree bytes preserved"
                );
                let manifest_text =
                    std::fs::read_to_string(ext.join("skills/code-review/SKILL.md")).unwrap();
                assert!(manifest_text.contains("user modified"), "{manifest_text}");
            } else {
                assert!(
                    !ext.exists(),
                    "missing external tree must not be created on trust write failure"
                );
                assert!(
                    !home.join("marketplace/.plugins").exists(),
                    "no .plugins side-effect on trust write failure"
                );
            }
        }
    }

    /// #326 十一轮 🔴1：guard 写入 trust 后 add 自身失败（同名异源冲突）→ best-effort 撤销本次新增 trust，
    /// 既有 known 不变、无 clone/孤儿树残留。
    #[tokio::test]
    async fn trust_prewrite_revoked_when_add_fails_after_guard_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        crate::settings::store::update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "team-tools".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: Some("team-tools".to_string()),
                        source: json!({"type": "git", "url": "https://example.com/other.git"}),
                        extra: Default::default(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        let mut registry = SkillRegistry::new();
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(
            load_trusted(Some(&env)).is_empty(),
            "newly written trust must be revoked when add fails after guard"
        );
        let known = load_known_marketplaces_strict(Some(home), Some(&env)).unwrap();
        assert_eq!(
            known.account.marketplaces["team-tools"].source["url"],
            json!("https://example.com/other.git"),
            "existing known entry must remain unchanged"
        );
        assert!(
            !home.join("marketplace/team-tools").exists(),
            "failed add after guard must not leave clone"
        );
    }

    /// #326 十二轮 🟡3：已存在的 trust 在 add 后续失败时不得被撤销（只有独占插入者才负责 rollback）。
    #[tokio::test]
    async fn trust_prewrite_preserves_preexisting_trust_on_add_failure_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        // 预置 trust：重复 record_trust 返回 false，不属本次新增。
        assert!(record_trust("team-tools", Some(&env)).unwrap());
        crate::settings::store::update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "team-tools".to_string(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: Some("team-tools".to_string()),
                        source: json!({"type": "git", "url": "https://example.com/other.git"}),
                        extra: Default::default(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        let mut registry = SkillRegistry::new();
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert_eq!(
            load_trusted(Some(&env)),
            vec!["team-tools".to_string()],
            "preexisting trust must survive add failure (no erroneous revoke)"
        );
        let known = load_known_marketplaces_strict(Some(home), Some(&env)).unwrap();
        assert_eq!(
            known.account.marketplaces["team-tools"].source["url"],
            json!("https://example.com/other.git")
        );
        assert!(!home.join("marketplace/team-tools").exists());
        assert!(!home.join("marketplace/.staging").exists());
    }

    /// #326 十一轮 🟡5：`--name` 已知 + 本地终态错误（改名/非 git/ symlink）直接上抛为本地身份/路径
    /// 错误（退出码 1），不得回退 clone 报 CloneFailed(2) 或多余网络 clone。
    #[tokio::test]
    async fn add_probe_terminal_local_errors_exit_user_326() {
        // renamed same-source clone（source 已离线删除：若回退 clone 会 CloneFailed=2）。
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            let repo = dir.path().join("repo");
            let url = build_marketplace_repo(&repo, "team-tools");
            let final_dir = home.join("marketplace/team-tools");
            std::fs::create_dir_all(final_dir.parent().unwrap()).unwrap();
            git(
                &["clone", "-q", &url, final_dir.to_string_lossy().as_ref()],
                home,
            );
            let manifest_path = final_dir.join(".tfrobot-plugin/marketplace.json");
            let mut manifest: Value =
                serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
            manifest["name"] = json!("team-tools-renamed");
            std::fs::write(&manifest_path, manifest.to_string()).unwrap();
            std::fs::remove_dir_all(&repo).unwrap();
            let mut registry = SkillRegistry::new();
            let code = marketplace_add(
                &mut registry,
                home,
                Some(&env),
                &url,
                MarketplaceAddOptions {
                    name: Some("team-tools"),
                    trust: true,
                    json_output: true,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(
                code, EXIT_USER_ERROR,
                "renamed local clone must propagate validation error (exit 1), not CloneFailed (exit 2)"
            );
            assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
            assert!(final_dir.is_dir());
            assert_eq!(
                serde_json::from_str::<Value>(&std::fs::read_to_string(&manifest_path).unwrap())
                    .unwrap()["name"],
                json!("team-tools-renamed")
            );
        }
        // non-git non-empty directory（source 不可达：若回退 clone 会 CloneFailed=2）。
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            let existing = home.join("marketplace/team-tools");
            std::fs::create_dir_all(&existing).unwrap();
            std::fs::write(existing.join("USER-KEEP.txt"), b"keep").unwrap();
            let missing_url = format!("file://{}", dir.path().join("missing-source").display());
            let mut registry = SkillRegistry::new();
            let code = marketplace_add(
                &mut registry,
                home,
                Some(&env),
                &missing_url,
                MarketplaceAddOptions {
                    name: Some("team-tools"),
                    trust: true,
                    json_output: true,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(code, EXIT_USER_ERROR);
            assert_eq!(
                std::fs::read(existing.join("USER-KEEP.txt")).unwrap(),
                b"keep"
            );
            assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
        }
        // symlink final_dir。
        #[cfg(unix)]
        {
            let dir = tempdir().unwrap();
            let home = dir.path();
            let env = test_env(home);
            std::fs::create_dir_all(home.join("marketplace")).unwrap();
            let outside = dir.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("KEEP.txt"), b"outside").unwrap();
            let link = home.join("marketplace/team-tools");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let missing_url = format!("file://{}", dir.path().join("missing-source").display());
            let mut registry = SkillRegistry::new();
            let code = marketplace_add(
                &mut registry,
                home,
                Some(&env),
                &missing_url,
                MarketplaceAddOptions {
                    name: Some("team-tools"),
                    trust: true,
                    json_output: true,
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(code, EXIT_USER_ERROR);
            assert!(std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read(outside.join("KEEP.txt")).unwrap(), b"outside");
            assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
        }
    }

    #[tokio::test]
    async fn add_duplicate_name_conflicts() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let base = || MarketplaceAddOptions {
            trust: true,
            json_output: true,
            ..Default::default()
        };
        let url_a = build_marketplace_repo(&dir.path().join("repo-a"), "team-tools");
        let url_b = build_marketplace_repo(&dir.path().join("repo-b"), "team-tools");
        assert_eq!(
            marketplace_add(&mut registry, home, Some(&env), &url_a, base()).await,
            EXIT_OK
        );
        // 同名不同源 → 冲突退出码 1，trust 不新增（第二个名字相同，仍是 team-tools）。
        assert_eq!(
            marketplace_add(&mut registry, home, Some(&env), &url_b, base()).await,
            EXIT_USER_ERROR
        );
        assert_eq!(load_trusted(Some(&env)), vec!["team-tools".to_string()]);
    }

    #[test]
    fn set_unknown_key_and_unknown_marketplace() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        // 未知 key → 1。
        assert_eq!(
            marketplace_set(home, Some(&env), "x", "bad-key", "true", true),
            EXIT_USER_ERROR
        );
        // 未知 marketplace → 1。
        assert_eq!(
            marketplace_set(home, Some(&env), "nope", "auto-update", "true", true),
            EXIT_USER_ERROR
        );
    }

    #[test]
    fn list_empty_is_ok() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        assert_eq!(marketplace_list(home, Some(&env), true), EXIT_OK);
    }

    #[tokio::test]
    async fn remove_unknown_is_user_error() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let code = marketplace_remove(
            &mut registry,
            home,
            Some(&env),
            "ghost",
            MarketplaceRemoveOptions {
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
    }

    #[tokio::test]
    async fn remove_revokes_trust() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        // 先真实 add + trust。
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(load_trusted(Some(&env)), vec!["team-tools".to_string()]);
        // remove → 撤销 trust + prune。
        let code = marketplace_remove(
            &mut registry,
            home,
            Some(&env),
            "team-tools",
            MarketplaceRemoveOptions {
                keep_plugins: true,
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_OK);
        assert!(load_trusted(Some(&env)).is_empty());
    }

    /// #325 🔴：prune 删除失败（clone 为逃逸 symlink）→ CLI 报用户错、不撤销 trust、账本保留。
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_prune_failure_is_user_error_and_keeps_trust_325() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(load_trusted(Some(&env)), vec!["team-tools".to_string()]);

        // 把 clone 换成指向 Home 外的 symlink → safe_rmtree 拒删 → prune 失败。
        let clone = home.join("marketplace/team-tools");
        std::fs::remove_dir_all(&clone).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, &clone).unwrap();

        let code = marketplace_remove(
            &mut registry,
            home,
            Some(&env),
            "team-tools",
            MarketplaceRemoveOptions {
                keep_plugins: true,
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR, "prune 失败必须非零退出");
        assert_eq!(
            load_trusted(Some(&env)),
            vec!["team-tools".to_string()],
            "prune 失败不得撤销 trust"
        );
        let known = crate::settings::store::load_known_marketplaces(Some(home), Some(&env));
        assert!(
            known.account.marketplaces.contains_key("team-tools"),
            "prune 失败必须保留账本条目"
        );
    }

    #[test]
    fn prune_failure_message_distinguishes_uninstalled_plugins_325() {
        let no_plugins = prune_failure_message("team-tools", &[], false);
        assert!(
            no_plugins.contains("ledger and skills kept"),
            "{no_plugins}"
        );
        assert!(!no_plugins.contains("uninstalled"), "{no_plugins}");
        assert!(!no_plugins.contains("partial removal"), "{no_plugins}");
        let with_plugins =
            prune_failure_message("team-tools", &["audit@team-tools".to_string()], false);
        assert!(
            with_plugins.contains("uninstalled 1 plugin(s) first"),
            "{with_plugins}"
        );
        assert!(
            with_plugins.contains("marketplace ledger and remaining skills kept"),
            "{with_plugins}"
        );
        let partial_no_plugins = prune_failure_message("team-tools", &[], true);
        assert!(
            partial_no_plugins.contains("partial removal"),
            "{partial_no_plugins}"
        );
        assert!(
            partial_no_plugins.contains("clone deleted and skills unregistered"),
            "{partial_no_plugins}"
        );
        assert!(
            partial_no_plugins.contains("external plugin tree could not be deleted"),
            "{partial_no_plugins}"
        );
        assert!(
            partial_no_plugins.contains("marketplace ledger kept for retry"),
            "{partial_no_plugins}"
        );
        assert!(
            !partial_no_plugins.contains("ledger and skills kept"),
            "部分失败不得声称 skills kept: {partial_no_plugins}"
        );
        let partial_with_plugins =
            prune_failure_message("team-tools", &["audit@team-tools".to_string()], true);
        assert!(
            partial_with_plugins.contains("partial removal after uninstalling 1 plugin(s)"),
            "{partial_with_plugins}"
        );
    }

    /// #325 二次复审 🟡8：`--keep-plugins` 部分 prune 失败（clone 已删、外部树 IO 失败、SKILL 已注销、
    /// 账本保留）→ CLI 用户错、trust 未撤、JSON 路径文案为 partial，状态与文案一致。
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_partial_prune_keep_plugins_reports_partial_json_325() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(load_trusted(Some(&env)), vec!["team-tools".to_string()]);
        let clone = home.join("marketplace/team-tools");
        registry.register(smcp::A2CSkillRef {
            name: "audit:code-review".to_string(),
            source: "marketplace:team-tools".to_string(),
            uri: None,
            path: clone.to_string_lossy().into_owned(),
            description: "d".to_string(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: None,
            skill_metadata: None,
        });
        let locked = home.join("marketplace/.plugins/team-tools/audit");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("keep"), b"y").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        let code = marketplace_remove(
            &mut registry,
            home,
            Some(&env),
            "team-tools",
            MarketplaceRemoveOptions {
                keep_plugins: true,
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));

        assert_eq!(code, EXIT_USER_ERROR, "部分 prune 失败必须非零退出");
        assert_eq!(
            load_trusted(Some(&env)),
            vec!["team-tools".to_string()],
            "部分 prune 失败不得撤销 trust"
        );
        let known = crate::settings::store::load_known_marketplaces(Some(home), Some(&env));
        assert!(
            known.account.marketplaces.contains_key("team-tools"),
            "部分失败必须保留 marketplace 账本（可重试）"
        );
        assert!(!clone.exists(), "clone 已删除");
        assert!(
            !registry.contains("audit:code-review"),
            "clone 已删时 SKILL 必须注销（与磁盘一致）"
        );
        assert!(locked.join("keep").exists(), "外部树 IO 失败残留");
    }

    /// #325 二次复审 🔴1：级联卸载失败（独占外部 clone 为 symlink → InstallPathRemovalFailed）→
    /// CLI 返回用户错、**不进入 prune**、不撤销 trust，plugin 账本/intent/skills 与 marketplace 账本/clone 全不变。
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_cascade_uninstall_failure_keeps_trust_and_marketplace_325() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(load_trusted(Some(&env)), vec!["team-tools".to_string()]);
        let clone = home.join("marketplace/team-tools");
        let ext_root = home.join("marketplace/.plugins/team-tools/audit");
        std::fs::create_dir_all(ext_root.parent().unwrap()).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        symlink(&outside, &ext_root).unwrap();
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@team-tools".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: Some(ext_root.to_string_lossy().into_owned()),
                        mcp_servers: vec![crate::mcp_clients::model::BundleId::try_from(
                            "audit-mcp".to_string(),
                        )
                        .unwrap()],
                        extra: serde_json::Map::new(),
                    }],
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@team-tools".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        registry.register(smcp::A2CSkillRef {
            name: "audit:code-review".to_string(),
            source: "marketplace:team-tools".to_string(),
            uri: None,
            path: clone.to_string_lossy().into_owned(),
            description: "d".to_string(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: None,
            skill_metadata: None,
        });

        let code = marketplace_remove(
            &mut registry,
            home,
            Some(&env),
            "team-tools",
            MarketplaceRemoveOptions {
                keep_plugins: false,
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR, "级联卸载失败必须返回用户错");
        assert_eq!(
            load_trusted(Some(&env)),
            vec!["team-tools".to_string()],
            "级联卸载失败不得撤销 trust"
        );
        let known = crate::settings::store::load_known_marketplaces(Some(home), Some(&env));
        assert!(
            known.account.marketplaces.contains_key("team-tools"),
            "不得进入 prune：marketplace 账本保留"
        );
        let installed = crate::settings::store::load_installed_plugins(Some(home), Some(&env));
        assert!(
            installed.account.plugins.contains_key("audit@team-tools"),
            "plugin 账本保留"
        );
        let intent = crate::settings::store::load_installed_plugins_intent(Some(home), Some(&env));
        assert!(intent
            .account
            .installed_plugins
            .contains("audit@team-tools"));
        assert!(
            registry.contains("audit:code-review"),
            "plugin SKILL 保留（不得注销）"
        );
        assert!(clone.exists(), "marketplace clone 保留（未 prune）");
        assert!(
            std::fs::symlink_metadata(&ext_root)
                .unwrap()
                .file_type()
                .is_symlink(),
            "外部 clone symlink 保留"
        );
        assert!(outside.join("keep").exists(), "盘外目标不受影响");
    }

    /// #325 🟡11：keep_plugins=false + prune 失败——级联卸载已先移除 plugin（账本/intent/SKILL），
    /// 失败文案据此区分；CLI 非零退出且不撤销 trust，marketplace 账本保留。
    #[cfg(unix)]
    #[tokio::test]
    async fn remove_prune_failure_with_cascade_uninstall_reports_uninstalled_and_keeps_state_325() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(load_trusted(Some(&env)), vec!["team-tools".to_string()]);

        // 预置 installed plugin 账本 + 安装意图 + 该 plugin 的 registry SKILL。
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@team-tools".to_string(),
                    vec![crate::settings::InstalledPluginRecord::default()],
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@team-tools".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        registry.register(smcp::A2CSkillRef {
            name: "audit:code-review".to_string(),
            source: "marketplace:team-tools".to_string(),
            uri: None,
            path: home
                .join("marketplace/team-tools")
                .to_string_lossy()
                .into_owned(),
            description: "d".to_string(),
            license: None,
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: None,
            skill_metadata: None,
        });

        // 把 clone 换成指向 Home 外的 symlink → prune 失败（但级联卸载已先行完成）。
        let clone = home.join("marketplace/team-tools");
        std::fs::remove_dir_all(&clone).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, &clone).unwrap();

        let code = marketplace_remove(
            &mut registry,
            home,
            Some(&env),
            "team-tools",
            MarketplaceRemoveOptions {
                keep_plugins: false,
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR, "prune 失败必须非零退出");
        assert_eq!(
            load_trusted(Some(&env)),
            vec!["team-tools".to_string()],
            "prune 失败不得撤销 trust"
        );
        let known = crate::settings::store::load_known_marketplaces(Some(home), Some(&env));
        assert!(
            known.account.marketplaces.contains_key("team-tools"),
            "marketplace 账本保留"
        );
        let installed = crate::settings::store::load_installed_plugins(Some(home), Some(&env));
        assert!(
            !installed.account.plugins.contains_key("audit@team-tools"),
            "级联卸载已移除 plugin 账本"
        );
        let intent = crate::settings::store::load_installed_plugins_intent(Some(home), Some(&env));
        assert!(
            !intent
                .account
                .installed_plugins
                .contains("audit@team-tools"),
            "级联卸载已移除安装意图"
        );
        assert!(
            !registry.contains("audit:code-review"),
            "级联卸载已注销 plugin SKILL"
        );
        assert!(outside.exists(), "盘外目标不受影响");
    }

    #[tokio::test]
    async fn add_stale_trust_does_not_exempt_non_interactive() {
        // 核心治理不变量（§10.5/§11）：陈旧 user-scope trust **不**豁免一次全新非交互 add——
        // 即便 trustedMarketplaces 已含该 name，confirm=None 且无 --trust 仍须退出码 1。
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        record_trust("skills", Some(&env)).unwrap();
        assert_eq!(load_trusted(Some(&env)), vec!["skills".to_string()]);

        let mut registry = SkillRegistry::new();
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            "acme/skills",
            MarketplaceAddOptions {
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
    }

    #[tokio::test]
    async fn add_interactive_confirm_declined_aborts() {
        // 交互态：未 trusted 的新源，confirm 返回 false → 中止（退出码 1），且 confirm **被调用**。
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let confirm = MockConfirm::new(false);
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            "acme/skills",
            MarketplaceAddOptions {
                confirm: Some(&confirm),
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(confirm.was_called());
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
    }

    #[tokio::test]
    async fn add_interactive_confirm_receives_credential_free_url() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let confirm = MockConfirm::new(false);
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            "https://cnb:FAKE_TOKEN@example.com/org/repo.git?token=QUERY#FRAGMENT",
            MarketplaceAddOptions {
                name: Some("valid-name"),
                confirm: Some(&confirm),
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert_eq!(
            confirm.target().as_deref(),
            Some("https://example.com/org/repo.git")
        );
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
    }

    #[tokio::test]
    async fn add_interactive_always_confirms_before_add() {
        // #272：注册名在 clone/读清单后才确定，交互确认只能按脱敏 URL 进行——即便旧 trust 里已有
        // 某个名字，也无法在注册前跳过 prompt。
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        record_trust("skills", Some(&env)).unwrap();

        let mut registry = SkillRegistry::new();
        let confirm = MockConfirm::new(false);
        let code = marketplace_add(
            &mut registry,
            home,
            Some(&env),
            "acme/skills",
            MarketplaceAddOptions {
                confirm: Some(&confirm),
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(confirm.was_called());
        assert!(load_mps(home, Some(&env)).marketplaces.is_empty());
    }

    // ── 🟡10：refresh handler 退出码 + JSON 键名 parity（跨 SDK 兼容契约）───────────
    #[tokio::test]
    async fn refresh_handler_empty_home_is_exit_ok() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        // 无 marketplace → 空行 → refresh 永远 EXIT_OK。
        let code = marketplace_refresh(&mut registry, home, Some(&env), "all", true).await;
        assert_eq!(code, EXIT_OK);
    }

    #[test]
    fn remove_outcome_json_key_parity() {
        let outcome = MarketplaceRemoveOutcome {
            name: "skills".to_string(),
            pruned: vec!["skills".to_string()],
            uninstalled_plugins: vec!["audit@skills".to_string()],
            kept_plugins: false,
        };
        let v = remove_outcome_json(&outcome);
        // camelCase 键锁定（跨 SDK parity，防漂移）。
        assert_eq!(v["removed"], json!("skills"));
        assert_eq!(v["pruned"], json!(["skills"]));
        assert_eq!(v["uninstalledPlugins"], json!(["audit@skills"]));
        assert_eq!(v["keptPlugins"], json!(false));
        assert_eq!(v.as_object().unwrap().len(), 4, "仅这 4 个键");
    }

    // ---- #253：trust 写入 raw 保真 / corrupt fail-closed ----------------------
    fn trust_path(env: &EnvMap) -> std::path::PathBuf {
        user_settings_path(Some(env))
    }

    fn write_trust_file(path: &std::path::Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn trust_mtime(path: &std::path::Path) -> std::time::SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn record_trust_preserves_unknown_and_invalid_entries_253() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        write_trust_file(
            &path,
            r#"{"keepUnknown":{"k":1},"trustedMarketplaces":["ok",42],"permissions":"bad","allowedMcpServers":["policy-only"]}"#,
        );
        record_trust("new", Some(&env)).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["trustedMarketplaces"], json!(["ok", 42, "new"]));
        assert_eq!(saved["keepUnknown"], json!({"k": 1}));
        assert_eq!(saved["permissions"], json!("bad"));
        assert_eq!(saved["allowedMcpServers"], json!(["policy-only"]));
    }

    #[test]
    fn record_trust_refuses_corrupt_and_non_array_253() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        write_trust_file(&path, "{not json");
        let before = std::fs::read(&path).unwrap();
        assert!(record_trust("new", Some(&env)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        write_trust_file(&path, r#"{"trustedMarketplaces":"skills"}"#);
        let before = std::fs::read(&path).unwrap();
        assert!(record_trust("new", Some(&env)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn record_trust_duplicate_is_noop_253() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        write_trust_file(&path, r#"{"trustedMarketplaces":["skills"]}"#);
        let before_mtime = trust_mtime(&path);
        let before_bytes = std::fs::read(&path).unwrap();
        let inserted = record_trust("skills", Some(&env)).unwrap();
        assert!(!inserted, "既有 trust 不得报告为本次插入");
        assert_eq!(trust_mtime(&path), before_mtime);
        assert_eq!(std::fs::read(&path).unwrap(), before_bytes);
    }

    /// #326 十二轮 🟡3：`record_trust` 返回锁内是否实际插入——预置 trust 保留、重复返回 false；
    /// 并发同 name 写入仅一个调用者获得 true（独占插入者负责 rollback 撤销），settings 仅一条。
    #[test]
    fn record_trust_inserted_flag_preexisting_and_concurrent_single_winner_326() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        write_trust_file(&path, r#"{"keep":1,"trustedMarketplaces":["preexisting"]}"#);
        assert!(
            !record_trust("preexisting", Some(&env)).unwrap(),
            "预置 trust 必须返回 false（不得被调用方撤销）"
        );
        assert!(
            record_trust("new-one", Some(&env)).unwrap(),
            "首次插入必须返回 true"
        );
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["keep"], json!(1));
        assert_eq!(
            saved["trustedMarketplaces"],
            json!(["preexisting", "new-one"])
        );

        // 并发：多个线程同时 record_trust 同一 name，仅一个锁内插入成功。
        let race_dir = tempdir().unwrap();
        let race_env = test_env(race_dir.path());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let inserted: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..6)
                .map(|_| {
                    let env = race_env.clone();
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        record_trust("race", Some(&env)).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("thread join"))
                .collect()
        });
        assert_eq!(
            inserted.iter().filter(|b| **b).count(),
            1,
            "exactly one caller must perform the lock-scoped insert: {inserted:?}"
        );
        assert_eq!(
            load_trusted(Some(&race_env)),
            vec!["race".to_string()],
            "settings must contain a single race entry"
        );
    }

    #[test]
    fn revoke_trust_removes_only_matching_strings_253() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        write_trust_file(
            &path,
            r#"{"trustedMarketplaces":["a",42,"b","a"],"keep":1}"#,
        );
        revoke_trust("a", Some(&env)).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["trustedMarketplaces"], json!([42, "b"]));
        assert_eq!(saved["keep"], json!(1));
    }

    #[test]
    fn revoke_trust_refuses_corrupt_and_non_array_253() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        write_trust_file(&path, "{not json");
        let before = std::fs::read(&path).unwrap();
        assert!(revoke_trust("a", Some(&env)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        write_trust_file(&path, r#"{"trustedMarketplaces":"skills"}"#);
        let before = std::fs::read(&path).unwrap();
        assert!(revoke_trust("a", Some(&env)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn revoke_trust_repeat_is_noop_253() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        write_trust_file(&path, r#"{"trustedMarketplaces":["a","b"],"keep":1}"#);
        revoke_trust("a", Some(&env)).unwrap();
        // 紧凑 fixture：若重复 revoke 无条件重写，会被 pretty 格式化 → 字节变化。
        write_trust_file(&path, r#"{"trustedMarketplaces":["b"],"keep":1}"#);
        let before_mtime = trust_mtime(&path);
        let before_bytes = std::fs::read(&path).unwrap();
        revoke_trust("a", Some(&env)).unwrap();
        assert_eq!(trust_mtime(&path), before_mtime, "重复 revoke 不得写盘");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before_bytes,
            "重复 revoke 不得重写"
        );
    }

    #[test]
    fn revoke_trust_absent_is_noop_and_last_removal_keeps_empty_array_253() {
        let dir = tempdir().unwrap();
        let env = test_env(dir.path());
        let path = trust_path(&env);
        // 文件缺失 → 不创建 key、不报错。
        revoke_trust("a", Some(&env)).unwrap();
        assert!(!path.exists() || std::fs::read_to_string(&path).unwrap().trim().is_empty());
        write_trust_file(&path, r#"{"trustedMarketplaces":["a"]}"#);
        revoke_trust("a", Some(&env)).unwrap();
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["trustedMarketplaces"], json!([]));
    }

    #[test]
    fn refresh_rows_json_rejected_includes_diagnostic() {
        let rows = vec![MarketplaceRefreshRow {
            name: "team-tools".to_string(),
            status: RefreshStatus::Rejected,
            skills: 0,
            diagnostic: Some(crate::settings::MarketplaceRefreshDiagnostic {
                code: crate::settings::RefreshDiagnosticCode::ManifestNameChanged,
                message: "marketplace manifest name changed".to_string(),
            }),
        }];
        let rows = refresh_rows_json(&rows);
        assert_eq!(rows[0]["status"], "rejected");
        assert_eq!(rows[0]["diagnostic"]["code"], "manifest_name_changed");
        assert!(rows[0]["diagnostic"]["message"]
            .as_str()
            .unwrap()
            .contains("manifest name changed"));
    }

    #[test]
    fn add_outcome_json_keys_and_no_clone_flags() {
        let outcome = crate::settings::MarketplaceAddOutcome {
            name: "team-tools".to_string(),
            url: "https://example.com/team/tools.git".to_string(),
            skills: Vec::new(),
            no_clone: true,
            changed: true,
            created: true,
            reused_existing: false,
            flags_updated: false,
        };
        let payload = add_outcome_json(&outcome);
        assert_eq!(payload["added"], "team-tools");
        assert_eq!(payload["url"], "https://example.com/team/tools.git");
        assert_eq!(payload["skills"], 0);
        assert_eq!(payload["noClone"], true);
        assert_eq!(payload["alreadyRegistered"], false);
        assert_eq!(payload["flagsUpdated"], false);

        let idempotent = crate::settings::MarketplaceAddOutcome {
            changed: false,
            created: false,
            flags_updated: true,
            ..outcome.clone()
        };
        let payload = add_outcome_json(&idempotent);
        assert_eq!(payload["alreadyRegistered"], true);
        assert_eq!(payload["flagsUpdated"], true);

        // 自愈：既有注册、clone 缺失后恢复 → 不是首次注册。
        let self_healed = crate::settings::MarketplaceAddOutcome {
            changed: true,
            created: false,
            ..outcome.clone()
        };
        let payload = add_outcome_json(&self_healed);
        assert_eq!(payload["alreadyRegistered"], true);
    }

    #[test]
    fn refresh_rows_json_key_parity() {
        let rows = vec![
            MarketplaceRefreshRow {
                name: "a".to_string(),
                status: RefreshStatus::Updated,
                skills: 3,
                diagnostic: None,
            },
            MarketplaceRefreshRow {
                name: "b".to_string(),
                status: RefreshStatus::Missing,
                skills: 0,
                diagnostic: None,
            },
        ];
        let v = refresh_rows_json(&rows);
        // Updated 行：name/status/skills。
        assert_eq!(v[0]["name"], json!("a"));
        assert_eq!(v[0]["status"], json!("updated"));
        assert_eq!(v[0]["skills"], json!(3));
        // Missing 行：name/status（省 skills）。
        assert_eq!(v[1]["name"], json!("b"));
        assert_eq!(v[1]["status"], json!("missing"));
        assert!(v[1].get("skills").is_none(), "missing 行省 skills");
    }

    /// #325 五次复审 🔴1：CLI 细化入口 `marketplace_remove_with_changes` 在失败但已部分变更
    /// （独占 clone 已删后账本写失败 → mutated_plugins 非空）返回 changed=true；未知/零变更返回 false。
    #[tokio::test]
    async fn remove_with_changes_reports_mutated_failure_and_zero_change_325() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let mut registry = SkillRegistry::new();
        let url = build_marketplace_repo(&dir.path().join("repo"), "team-tools");
        marketplace_add(
            &mut registry,
            home,
            Some(&env),
            &url,
            MarketplaceAddOptions {
                trust: true,
                json_output: true,
                ..Default::default()
            },
        )
        .await;
        let ext = home.join("marketplace/.plugins/team-tools/audit");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("keep"), b"x").unwrap();
        crate::settings::store::update_installed_plugins(
            |file| {
                file.account.plugins.insert(
                    "audit@team-tools".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: Some(ext.to_string_lossy().into_owned()),
                        mcp_servers: Vec::new(),
                        extra: serde_json::Map::new(),
                    }],
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        crate::settings::store::update_installed_plugins_intent(
            |file| {
                file.account
                    .installed_plugins
                    .insert("audit@team-tools".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        // 账本锁替换为目录 → clone 已删后账本写失败（mutated=true）。
        let lock = home.join("installed_plugins.json.lock");
        let _ = std::fs::remove_file(&lock);
        std::fs::create_dir_all(&lock).unwrap();
        let (code, changed) = marketplace_remove_with_changes(
            &mut registry,
            home,
            Some(&env),
            "team-tools",
            MarketplaceRemoveOptions {
                keep_plugins: false,
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(
            changed,
            "Err 且 mutated_plugins 非空必须回报 changed=true（REPL 标脏）"
        );
        assert!(!ext.exists(), "部分变更真实发生（clone 已删）");

        // 未知 marketplace（零变更拒绝）→ changed=false。
        let (code, changed) = marketplace_remove_with_changes(
            &mut registry,
            home,
            Some(&env),
            "ghost",
            MarketplaceRemoveOptions {
                json_output: true,
                ..Default::default()
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(!changed, "零变更拒绝不得回报 changed");
    }
    /// #326 九轮 🔴1/🟡5：CLI set/remove 在 corrupt known 下 strict 失败、零写、字节不变、无备份，
    /// 不再 loose 预检改名或误报 unknown marketplace。
    #[tokio::test]
    async fn marketplace_set_and_remove_corrupt_known_strict_zero_write_326() {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let env = test_env(home);
        let known = crate::settings::store::known_marketplaces_path(Some(home), Some(&env));
        let corrupt = b"{ definitely not valid json";
        std::fs::create_dir_all(known.parent().unwrap()).unwrap();
        std::fs::write(&known, corrupt).unwrap();

        let code = marketplace_set(home, Some(&env), "acme", "auto-update", "true", true);
        assert_eq!(code, EXIT_USER_ERROR);
        assert_eq!(std::fs::read(&known).unwrap(), corrupt);

        let mut registry = SkillRegistry::new();
        let (code, changed) = marketplace_remove_with_changes(
            &mut registry,
            home,
            Some(&env),
            "acme",
            MarketplaceRemoveOptions {
                keep_plugins: false,
                confirm: None,
                hooks: None,
                json_output: true,
            },
            &std::collections::HashSet::new(),
        )
        .await;
        assert_eq!(code, EXIT_USER_ERROR);
        assert!(!changed);
        assert_eq!(
            marketplace_info(home, Some(&env), "acme", true),
            EXIT_USER_ERROR,
            "info 遇 corrupt known 必须报 strict 失败而非 unknown"
        );
        assert_eq!(std::fs::read(&known).unwrap(), corrupt);
        let file_names: Vec<String> = std::fs::read_dir(home)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            file_names,
            vec!["known_marketplaces.json".to_string()],
            "strict 预检失败不得产生 .lock 旁车或备份: {file_names:?}"
        );
    }
}
