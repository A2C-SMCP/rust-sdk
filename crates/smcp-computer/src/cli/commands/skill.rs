/*!
* 文件名: skill.rs
* 作者: JQQ
* 创建日期: 2026/06/10
* 最后修改日期: 2026/06/10
* 版权: 2023 JQQ. All rights reserved.
* 依赖: serde_json
* 描述: `skill` 命令 handler（跨源扁平视图：list / info 两个查询动词）
*       Skill command handlers (query list/info).
*
* 对标 Python `a2c_smcp/computer/cli/commands/skill.py`：skill **没有** install/uninstall/enable/disable
* （经 plugin 层 / server add-rm / 文件操作完成）。CLI 只暴露 list / info（§4.4）。list 跨三源（marketplace/
* mcp/user）扁平展示 name / source / enabled / orphan，`--source mp|mcp|user` 过滤。REPL 直读 `Computer`
* 活跃 registry（#54）；Typer 非交互在新进程经 [`rebuild_registry`] 离线重建（marketplace clone + user DropIn；
* mcp 源需 live 服务器 → 非交互不列）。
*
* #326：list/info 是**查询**命令，但首次读取 legacy（pre-v0.3.0）home 会触发一次性幂等迁移（写
* `installed_plugins_intent.json` 与 `enabledPlugins=true`，空账本也落空 intent 标记）；迁移失败仅告警不崩溃。
*/

use std::path::Path;

use serde_json::{json, Map, Value};

use super::{
    enabled_plugins_with_diagnostics, err_flat as err, msg_dim, msg_warn, print_json, EXIT_OK,
    EXIT_USER_ERROR,
};
use crate::settings::scope::EnvMap;
use crate::settings::store::{
    governance_store_strict_read_errors, installed_marketplace_order_from_installed,
    load_installed_plugins_intent_strict, load_known_marketplaces_strict,
};
use crate::skills::staging::{
    format_manifest_advisory, stage_marketplace_offline_or_clone_guarded, DEFAULT_GIT_TIMEOUT,
};
use crate::skills::{
    stage_user_skills, SkillRegistry, SOURCE_MARKETPLACE, SOURCE_MCP, SOURCE_USER,
};

/// 取 `A2CSkillRef.source` 的来源段（`marketplace:<mp>` → `marketplace`）/ source-kind segment。
fn source_segment(src: &str) -> &str {
    src.split(':').next().unwrap_or(src)
}

/// CLI `--source` 短名 → `A2CSkillRef.source` 前缀段 / CLI short name → source prefix segment。
fn source_alias(short: &str) -> Option<&'static str> {
    match short {
        "mp" => Some(SOURCE_MARKETPLACE),
        "mcp" => Some(SOURCE_MCP),
        "user" => Some(SOURCE_USER),
        _ => None,
    }
}

/// 跨源列出当前可见 SKILL（name / source / enabled / orphan），`source` ∈ {mp,mcp,user} 过滤 / list skills。
pub fn skill_list(registry: &SkillRegistry, source: Option<&str>, json_output: bool) -> i32 {
    let want: Option<&str> = match source {
        None => None,
        Some(short) => match source_alias(short) {
            Some(seg) => Some(seg),
            None => {
                msg_warn(&format!(
                    "unknown --source {short:?} (expected mp|mcp|user)"
                ));
                return EXIT_USER_ERROR;
            }
        },
    };

    let mut rows: Vec<Value> = Vec::new();
    for (skill_ref, orphaned) in registry.all_refs() {
        if let Some(want) = want {
            if source_segment(&skill_ref.source) != want {
                continue;
            }
        }
        rows.push(json!({
            "name": skill_ref.name,
            "source": skill_ref.source,
            "enabled": !orphaned,
            "orphan": orphaned,
        }));
    }
    rows.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });

    if json_output {
        print_json(&json!(rows));
        return EXIT_OK;
    }
    if rows.is_empty() {
        msg_dim("No skills visible.");
        return EXIT_OK;
    }
    println!("Skills:");
    for r in &rows {
        println!(
            "  {}  ·  {}  ·  enabled={}  ·  orphan={}",
            r["name"].as_str().unwrap_or(""),
            r["source"].as_str().unwrap_or(""),
            if r["enabled"].as_bool().unwrap_or(false) {
                "✓"
            } else {
                "—"
            },
            if r["orphan"].as_bool().unwrap_or(false) {
                "⚠"
            } else {
                "—"
            },
        );
    }
    EXIT_OK
}

/// SKILL 详情：source / version / description / path / license / compatibility / enabled / orphan（含孤儿）。
pub fn skill_info(registry: &SkillRegistry, name: &str, json_output: bool) -> i32 {
    // all_refs 含孤儿（resolve 排除孤儿）——info 须能展示孤儿状态，故用 all_refs 查找。
    let Some((skill_ref, orphaned)) = registry
        .all_refs()
        .into_iter()
        .find(|(r, _)| r.name == name)
    else {
        return err(
            &format!("unknown skill: {name:?}"),
            json_output,
            EXIT_USER_ERROR,
        );
    };

    let mut obj = match serde_json::to_value(&skill_ref) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    obj.insert("orphan".to_string(), json!(orphaned));
    obj.insert("enabled".to_string(), json!(!orphaned));

    if json_output {
        print_json(&Value::Object(obj));
        return EXIT_OK;
    }
    println!("Skill · {name}");
    for key in [
        "source",
        "version",
        "description",
        "path",
        "license",
        "compatibility",
        "enabled",
        "orphan",
    ] {
        if let Some(v) = obj.get(key) {
            println!("  {key}: {v}");
        }
    }
    EXIT_OK
}

/// 非交互重建 registry：从 `known_marketplaces.json` 离线重扫 marketplace clone + user DropIn / offline rebuild。
///
/// 新进程 registry 为空；仅对 `installedPlugins` 意图 ∧ 合并设置 `enabledPlugins[id] == true` 的 plugin
/// 所属 marketplace 做 stage（`plugin_filter` 非空）；空 filter 的 marketplace（纯 add-only / 全禁用）
/// 直接跳过——不读清单、不校验、不 clone（缺 clone 也不会触网/超时）。已物化 clone 走 `refresh=false`
/// 复用本地树（不触网）；仅当已装∧启用 plugin 的 catalog clone 缺失时，stage 才按既有语义 clone 源。
/// mutation 入口（install/enable/recovery）的缺失 catalog 自愈在共享 installer 入口，不在此处。
/// **mcp 源不在此**（需运行中 MCP 服务器，仅 REPL 可见）。
///
/// #326：按 plugin 粒度过滤避免 mixed marketplace 同名 plugin 抢注后 `skill list/info` 展示错误
/// source/path；与 boot 活跃集及 REPL 过滤口径一致。**首次读取 legacy home 会触发一次性幂等
/// `migrate_ledger_to_intent_once` 迁移**（写 intent/enabledPlugins；空账本也落空 intent 标记；
/// 损坏账本严格只读失败 → 诊断告警、不写 intent 标记，可写/修复后下次重试）。
///
/// 公开入口**不向宿主 stderr 写诊断**（静默 + `tracing::warn!`）；CLI dispatch 使用
/// `rebuild_registry_with_context` 取诊断并输出 stderr。
pub async fn rebuild_registry(home: &Path, env: Option<&EnvMap>) -> SkillRegistry {
    let rebuilt = rebuild_registry_with_context(home, env, None, None).await;
    for line in &rebuilt.diagnostics {
        tracing::warn!(diagnostic = %line, "rebuild_registry diagnostic");
    }
    rebuilt.registry
}

/// 带 CLI 上下文（flag settings 路径 + cwd 锚点）的重建结果（#326；公开 `rebuild_registry` 签名保持兼容）。
///
/// `diagnostics` 含迁移失败 + settings 校验错误；`enabled_plugins` 为同一次 settings 解析的启用视图，
/// 供 `plugin list/info` handler 复用（避免二次解析/重复打印）。
pub(crate) struct RebuiltRegistryContext {
    pub registry: SkillRegistry,
    pub diagnostics: Vec<String>,
    pub enabled_plugins: Map<String, Value>,
}

/// 带 CLI 上下文（flag settings 路径 + cwd 锚点）的重建变体（#326）。库层不写宿主 stderr，由调用方呈现。
pub(crate) async fn rebuild_registry_with_context(
    home: &Path,
    env: Option<&EnvMap>,
    flag_settings_path: Option<&Path>,
    cwd: Option<&Path>,
) -> RebuiltRegistryContext {
    let mut registry = SkillRegistry::new();
    let mut diagnostics: Vec<String> = Vec::new();
    // #326 九/十/十一轮 🔴1/🟡4/🟡11：迁移前先 strict preflight 三治理文件——收集全部文件错误
    // 合并为一条诊断列出所有损坏文件，跳过迁移避免先写空 intent / enabledPlugins；失败零写入。
    // 只有实际执行迁移失败才用迁移失败文案；下游 loader 仅抑制同文件重复告警。
    let preflight_errors = governance_store_strict_read_errors(Some(home), env);
    let known_preflight_failed = preflight_errors
        .iter()
        .any(|f| f.file == "known_marketplaces.json");
    let intent_preflight_failed = preflight_errors
        .iter()
        .any(|f| f.file == "installed_plugins_intent.json");
    let preflight_failed = !preflight_errors.is_empty();
    if preflight_failed {
        let details: Vec<String> = preflight_errors
            .iter()
            .map(|f| format!("{}: {}", f.file, f.error))
            .collect();
        diagnostics.push(format!(
            "governance state strict read failed (non-blocking; marketplace staging skipped): {}",
            details.join("; ")
        ));
    } else if let Err(e) = crate::settings::installer::migrate_ledger_to_intent_once(home, env) {
        // 迁移失败只返回诊断（caller 呈现一次；此处不重复 tracing）。
        diagnostics.push(format!(
            "v0.3.0 ledger-to-intent migration failed (non-blocking): {e}"
        ));
    }
    // #326 六轮：known/intent strict 只读（损坏不改名 `.corrupt-`；降级空 + 诊断）。
    let known = match load_known_marketplaces_strict(Some(home), env) {
        Ok(file) => file.account,
        Err(e) => {
            if !known_preflight_failed {
                diagnostics.push(format!(
                    "known_marketplaces.json strict read failed (degraded): {e}"
                ));
            }
            Default::default()
        }
    };
    let installed = match load_installed_plugins_intent_strict(Some(home), env) {
        Ok(file) => file.account.installed_plugins,
        Err(e) => {
            if !intent_preflight_failed {
                diagnostics.push(format!(
                    "installed_plugins_intent.json strict read failed (degraded): {e}"
                ));
            }
            Default::default()
        }
    };
    let (enabled, settings_diagnostics) =
        enabled_plugins_with_diagnostics(cwd, env, flag_settings_path);
    diagnostics.extend(settings_diagnostics);
    // #275：已装 plugin 的 marketplace 优先 stage（同一份 installed 快照推导 intent 顺序，避免二次读文件
    // 导致 priority/filter 不同快照），避免 add-only 源凭 known 载入序抢占同名 SKILL 所有权。
    let priority = installed_marketplace_order_from_installed(&installed);
    let mut ordered = Vec::new();
    for mp in &priority {
        if let Some(rec) = known.marketplaces.get(mp) {
            ordered.push((mp, rec));
        }
    }
    for (name, rec) in &known.marketplaces {
        if !priority.contains(name) {
            ordered.push((name, rec));
        }
    }
    // #326 十二轮 🟡2：preflight strict 失败时治理状态不可信——只读 rebuild 不得 stage marketplace
    // （否则损坏账本场景下缺失 catalog clone 仍会触网 clone/写盘）；用户 skills drop-in 仍可加载。
    if !preflight_failed {
        for (name, rec) in ordered {
            let filter = crate::settings::schema::installed_enabled_plugin_names_for_marketplace(
                name,
                &installed,
                Some(&enabled),
            );
            if filter.is_empty() {
                // #326：未安装/未启用 plugin 的 marketplace 不 stage（无需校验/不触发缺失 clone 的网络拉取）。
                continue;
            }
            let auto_update = rec
                .extra
                .get("autoUpdate")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // #326 五/六轮：已存在 clone 统一离线校验（清单/baseline/git 根）合法则复用、不合法 fail-closed；
            // 仅缺失 clone 走 guarded refresh_marketplace_clone（baseline/清单名校验 + staged swap），
            // 绝不走 unguarded 直 clone。失败回滚/诊断可见。
            let snapshot = registry.clone();
            let outcome = stage_marketplace_offline_or_clone_guarded(
                name,
                &rec.source,
                rec.manifest_name_baseline.as_deref(),
                auto_update,
                &mut registry,
                home,
                &filter,
                DEFAULT_GIT_TIMEOUT,
                env,
                None,
            )
            .await;
            if let Some(failure) = &outcome.failure {
                registry = snapshot;
                diagnostics.push(format!("marketplace {name:?}: {failure}"));
                continue;
            }
            if let Some(line) = format_manifest_advisory(
                "rebuild_registry",
                name,
                &outcome.advisory,
                outcome.applied_baseline.as_deref(),
            ) {
                diagnostics.push(line);
            }
        }
    }
    stage_user_skills(&mut registry, home);
    RebuiltRegistryContext {
        registry,
        diagnostics,
        enabled_plugins: enabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::store::{update_installed_plugins_intent, update_known_marketplaces};
    use crate::skills::{stage_marketplace_skills, MarketplaceStageOptions};
    use smcp::A2CSkillRef;

    fn skill_ref(name: &str, source: &str) -> A2CSkillRef {
        A2CSkillRef {
            name: name.to_string(),
            source: source.to_string(),
            uri: None,
            path: format!("/tmp/skills/{name}"),
            description: "a test skill".to_string(),
            license: Some("MIT".to_string()),
            compatibility: None,
            allowed_tools: None,
            tags: None,
            version: Some("1.0.0".to_string()),
            skill_metadata: None,
        }
    }

    #[test]
    fn source_segment_extracts_kind() {
        assert_eq!(source_segment("marketplace:acme"), "marketplace");
        assert_eq!(source_segment("mcp:tfrobot"), "mcp");
        assert_eq!(source_segment("user"), "user");
    }

    #[test]
    fn list_empty_registry_is_ok() {
        let registry = SkillRegistry::new();
        assert_eq!(skill_list(&registry, None, true), EXIT_OK);
    }

    #[test]
    fn list_unknown_source_is_user_error() {
        let registry = SkillRegistry::new();
        assert_eq!(skill_list(&registry, Some("bogus"), true), EXIT_USER_ERROR);
    }

    #[test]
    fn list_filters_by_source_and_flags_orphan() {
        let mut registry = SkillRegistry::new();
        registry.register(skill_ref("alpha", "marketplace:acme"));
        registry.register(skill_ref("beta", "user"));
        registry.register(skill_ref("gamma", "mcp:tfrobot"));
        // 标记 beta 为孤儿 → enabled=false。
        registry.mark_orphan("beta");

        // 全量列出 3 条 → 0。
        assert_eq!(skill_list(&registry, None, true), EXIT_OK);
        // --source mp 过滤命中 marketplace 段 → 0。
        assert_eq!(skill_list(&registry, Some("mp"), true), EXIT_OK);
        assert_eq!(skill_list(&registry, Some("user"), true), EXIT_OK);

        // all_refs 含孤儿，且孤儿 enabled=false。
        let refs = registry.all_refs();
        let beta = refs.iter().find(|(r, _)| r.name == "beta").unwrap();
        assert!(beta.1, "beta should be orphaned");
    }

    #[test]
    fn info_unknown_skill_is_user_error() {
        let registry = SkillRegistry::new();
        assert_eq!(skill_info(&registry, "ghost", true), EXIT_USER_ERROR);
    }

    #[test]
    fn info_existing_skill_ok_including_orphan() {
        let mut registry = SkillRegistry::new();
        registry.register(skill_ref("alpha", "marketplace:acme"));
        assert_eq!(skill_info(&registry, "alpha", true), EXIT_OK);
        // 孤儿仍可 info（all_refs 查找）。
        registry.mark_orphan("alpha");
        assert_eq!(skill_info(&registry, "alpha", true), EXIT_OK);
    }

    fn isolated_env(dir: &std::path::Path) -> EnvMap {
        let xdg = dir.join("xdg");
        let user_home = dir.join("home");
        std::fs::create_dir_all(&xdg).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();
        let mut env = EnvMap::new();
        env.insert(
            "XDG_CONFIG_HOME".to_string(),
            xdg.to_string_lossy().into_owned(),
        );
        env.insert("HOME".to_string(), user_home.to_string_lossy().into_owned());
        env
    }

    fn write_enabled_plugins(env: &EnvMap, plugins: &[(&str, bool)]) {
        let path = crate::settings::scope::user_settings_path(Some(env));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut enabled = Map::new();
        for (id, value) in plugins {
            enabled.insert((*id).to_string(), json!(value));
        }
        std::fs::write(
            path,
            serde_json::to_string(&json!({ "enabledPlugins": enabled })).unwrap(),
        )
        .unwrap();
    }

    fn build_marketplace_repo_with_plugins(
        repo: &std::path::Path,
        marketplace: &str,
        plugins: &[(&str, &str)],
    ) -> String {
        std::fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        let entries: Vec<Value> = plugins
            .iter()
            .map(|(name, _)| json!({"name": name, "source": format!("./plugins/{name}")}))
            .collect();
        std::fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            serde_json::to_string(&json!({"name": marketplace, "plugins": entries})).unwrap(),
        )
        .unwrap();
        for (name, description) in plugins {
            let skill = repo.join("plugins").join(name).join("skills/code-review");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: code-review\ndescription: {description}\n---\nbody"),
            )
            .unwrap();
        }
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    #[tokio::test]
    async fn rebuild_registry_empty_home_is_offline_empty() {
        // 空 home：无 known_marketplaces（不触网）+ 无 user DropIn → 空 registry，不 panic。
        let dir = tempfile::tempdir().unwrap();
        let env = isolated_env(dir.path());
        let registry = rebuild_registry(dir.path(), Some(&env)).await;
        assert!(registry.is_empty());
    }

    #[tokio::test]
    async fn rebuild_registry_picks_up_user_dropin() {
        // user DropIn（home/user/<skill>/SKILL.md）离线重建被注册；mcp 源不在离线重建内。
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let skill_dir = home.join("user").join("mytool");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: mytool\ndescription: a tool\n---\nbody",
        )
        .unwrap();
        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(registry
            .all_refs()
            .iter()
            .any(|(r, _)| source_segment(&r.source) == "user"));
    }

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

    /// #275 / #326：installed∧enabled 同裸名 legacy 双装 pid 时，按 intent 顺序（而非 known 载入顺序）
    /// 优先 stage，胜出 source 正确；add-only marketplace（即使 first）不进入 registry。
    #[tokio::test]
    async fn rebuild_registry_prioritizes_installed_intent_order_over_known_order_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let url_c = build_marketplace_repo_with_plugins(
            &home.join("repo-c"),
            "mp-c",
            &[("alpha", "from c")],
        );
        let url_a = build_marketplace_repo_with_plugins(
            &home.join("repo-a"),
            "mp-a",
            &[("alpha", "from mp-a")],
        );
        let url_b = build_marketplace_repo_with_plugins(
            &home.join("repo-b"),
            "mp-b",
            &[("alpha", "from mp-b")],
        );
        let mut throwaway = SkillRegistry::new();
        for (name, url) in [("mp-c", &url_c), ("mp-a", &url_a), ("mp-b", &url_b)] {
            stage_marketplace_skills(
                name,
                &json!({"type": "git", "url": url}),
                &mut throwaway,
                home,
                MarketplaceStageOptions {
                    refresh: true,
                    env: Some(&env),
                    ..Default::default()
                },
            )
            .await;
        }
        // known 重载字典序：mp-a → mp-b → mp-c（serde_json Map 排序；与 intent 优先序 mp-b→mp-a 相反）。
        update_known_marketplaces(
            |f| {
                for (name, url) in [("mp-c", &url_c), ("mp-a", &url_a), ("mp-b", &url_b)] {
                    f.account.marketplaces.insert(
                        name.to_string(),
                        crate::settings::reconciler::KnownMarketplaceEntry {
                            manifest_name_baseline: None,
                            source: json!({"type": "git", "url": url}),
                            extra: Map::new(),
                        },
                    );
                }
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        // intent 顺序：mp-b 先于 mp-a（两者均 installed ∧ enabled；legacy 双装 pid）。
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("alpha@mp-b".to_string());
                f.account.installed_plugins.insert("alpha@mp-a".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("alpha@mp-b", true), ("alpha@mp-a", true)]);

        let registry = rebuild_registry(home, Some(&env)).await;
        let alpha = registry
            .resolve("alpha:code-review")
            .expect("alpha:code-review visible");
        assert_eq!(
            alpha.source, "marketplace:mp-b",
            "intent 顺序优先（与 known 载入序相反）"
        );
        assert!(
            alpha.path.contains("mp-b/plugins/alpha"),
            "path 应指向胜出 source: {}",
            alpha.path
        );
        assert_eq!(
            registry.all_refs().len(),
            1,
            "add-only marketplace 不得进入 registry（且同裸名只能有一个胜出）: {:?}",
            registry.all_refs()
        );
        assert!(
            !registry
                .all_refs()
                .iter()
                .any(|(r, _)| r.source == "marketplace:mp-c"),
            "add-only mp-c 不得进入 registry"
        );
    }

    /// #326：空 filter（add-only / 未启用）marketplace 不 stage——即使 catalog clone 缺失也不触发 clone。
    #[tokio::test]
    async fn rebuild_registry_skips_empty_filter_marketplace_without_clone_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let url = build_marketplace_repo_with_plugins(
            &home.join("repo-addonly"),
            "mp-addonly",
            &[("alpha", "from add-only")],
        );
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "mp-addonly".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();

        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(registry.is_empty(), "未安装 plugin 不应展示任何 skill");
        assert!(
            !home.join("marketplace/mp-addonly").exists(),
            "空 filter marketplace 不应 clone/创建 catalog（避免 add-only 触网/超时）"
        );
    }

    /// #325 七次复审 🟡13：rebuild_registry 读混合正常 + 恶意 plugin 的 catalog，公开 stage wrapper
    /// 失败恢复快照 → registry 不残留正常插件的部分注册。
    #[cfg(unix)]
    #[tokio::test]
    async fn rebuild_registry_restores_snapshot_on_mixed_plugin_failure_325() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let catalog = home.join("marketplace/acme");
        std::fs::create_dir_all(catalog.join(".tfrobot-plugin")).unwrap();
        std::fs::write(
            catalog.join(".tfrobot-plugin/marketplace.json"),
            serde_json::json!({
                "name": "acme",
                "plugins": [
                    {"name":"good","source":"./plugins/good"},
                    {"name":"bad","source":"./plugins/bad"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let good = catalog.join("plugins/good/skills/code-review");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(
            good.join("SKILL.md"),
            "---\nname: code-review\ndescription: good\n---\nbody",
        )
        .unwrap();
        let bad = catalog.join("plugins/bad");
        std::fs::create_dir_all(&bad).unwrap();
        let outside = dir.path().join("outside-servers");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("evil.json"),
            r#"{"type":"stdio","name":"evil","server_parameters":{"command":"x"}}"#,
        )
        .unwrap();
        symlink(&outside, bad.join("mcp-servers")).unwrap();
        let env = isolated_env(home);
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: serde_json::json!({"type":"git","url":"https://example.com/acme.git"}),
                        extra: serde_json::Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("good@acme".to_string());
                f.account.installed_plugins.insert("bad@acme".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("good@acme", true), ("bad@acme", true)]);
        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(
            registry.resolve("good:code-review").is_none(),
            "guard 失败必须回滚整次 stage，不得残留 good: {:?}",
            registry.all_refs()
        );
        assert!(registry.all_refs().is_empty());
    }

    /// #326：mixed marketplace（mp-b 同时含已装 beta 与未装 alpha；mp-a 含已装 alpha）下，按
    /// installed ∧ enabled 过滤 plugin，未装 alpha@mp-b 不得抢注同名 SKILL，展示 source/path 与已装一致。
    #[tokio::test]
    async fn rebuild_registry_mixed_marketplace_uses_installed_enabled_source_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let url_a = build_marketplace_repo_with_plugins(
            &home.join("repo-a"),
            "mp-a",
            &[("alpha", "from alpha-a")],
        );
        let url_b = build_marketplace_repo_with_plugins(
            &home.join("repo-b"),
            "mp-b",
            &[
                ("alpha", "from uninstalled alpha-b"),
                ("beta", "from beta-b"),
            ],
        );
        let mut throwaway = SkillRegistry::new();
        for (name, url) in [("mp-a", &url_a), ("mp-b", &url_b)] {
            stage_marketplace_skills(
                name,
                &json!({"type": "git", "url": url}),
                &mut throwaway,
                home,
                MarketplaceStageOptions {
                    refresh: true,
                    env: Some(&env),
                    ..Default::default()
                },
            )
            .await;
        }
        update_known_marketplaces(
            |f| {
                for (name, url) in [("mp-a", &url_a), ("mp-b", &url_b)] {
                    f.account.marketplaces.insert(
                        name.to_string(),
                        crate::settings::reconciler::KnownMarketplaceEntry {
                            manifest_name_baseline: None,
                            source: json!({"type": "git", "url": url}),
                            extra: Map::new(),
                        },
                    );
                }
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        // intent 顺序 mp-b 在前（beta@mp-b），验证按 marketplace 优先级不够、必须按 plugin 过滤。
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("beta@mp-b".to_string());
                f.account.installed_plugins.insert("alpha@mp-a".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("beta@mp-b", true), ("alpha@mp-a", true)]);

        let registry = rebuild_registry(home, Some(&env)).await;
        let alpha = registry
            .resolve("alpha:code-review")
            .expect("已安装且启用的 alpha@mp-a 应可见");
        assert_eq!(alpha.source, "marketplace:mp-a");
        assert!(
            alpha.path.contains("mp-a/plugins/alpha"),
            "path 必须指向已安装 alpha@mp-a，不得指向未装 alpha@mp-b: {}",
            alpha.path
        );
        assert_eq!(alpha.description, "from alpha-a");

        let beta = registry
            .resolve("beta:code-review")
            .expect("已安装且启用的 beta@mp-b 应可见");
        assert_eq!(beta.source, "marketplace:mp-b");
        assert!(beta.path.contains("mp-b/plugins/beta"));
        assert_eq!(beta.description, "from beta-b");
        assert_eq!(
            registry.all_refs().len(),
            2,
            "未安装 alpha@mp-b 不得进入 registry: {:?}",
            registry.all_refs()
        );
    }

    /// #326：只有 installed ∧ enabledPlugins[id] == true 才展示；禁用或未安装均不进入 registry
    /// （干净负对照）；重新启用后恢复可见。
    #[tokio::test]
    async fn rebuild_registry_requires_installed_and_enabled_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let url = build_marketplace_repo_with_plugins(
            &home.join("repo-a"),
            "mp-a",
            &[("alpha", "from alpha-a")],
        );
        let mut throwaway = SkillRegistry::new();
        stage_marketplace_skills(
            "mp-a",
            &json!({"type": "git", "url": url}),
            &mut throwaway,
            home,
            MarketplaceStageOptions {
                refresh: true,
                env: Some(&env),
                ..Default::default()
            },
        )
        .await;
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "mp-a".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();

        // 未安装 + enabled=true → 不展示。
        write_enabled_plugins(&env, &[("alpha@mp-a", true)]);
        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(
            registry.resolve("alpha:code-review").is_none(),
            "未安装 plugin 即使 enabledPlugins=true 也不得进入 registry"
        );

        // 已安装 + enabled=false → 不展示。
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("alpha@mp-a".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("alpha@mp-a", false)]);
        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(
            registry.resolve("alpha:code-review").is_none(),
            "显式禁用 plugin 不得进入 registry"
        );

        // 已安装 + enabled=true → 展示正确来源/path。
        write_enabled_plugins(&env, &[("alpha@mp-a", true)]);
        let registry = rebuild_registry(home, Some(&env)).await;
        let alpha = registry
            .resolve("alpha:code-review")
            .expect("已安装且启用应可见");
        assert_eq!(alpha.source, "marketplace:mp-a");
        assert!(alpha.path.contains("mp-a/plugins/alpha"));

        // 已安装但 enabledPlugins 键缺席（absent = 未启用）→ 不展示。
        let settings_path = crate::settings::scope::user_settings_path(Some(&env));
        std::fs::write(&settings_path, "{}").unwrap();
        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(
            registry.resolve("alpha:code-review").is_none(),
            "enabledPlugins 缺席（未启用）不得进入 registry"
        );
    }

    /// #326：公开库 API `rebuild_registry(home, env)` 也处理 legacy home（仅账本无 intent）：
    /// 内部幂等迁移写 intent + enabledPlugins，并展示 legacy 技能（不再只在 CLI dispatch 迁移）。
    #[tokio::test]
    async fn rebuild_registry_public_migrates_legacy_ledger_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let repo = home.join("repo-a");
        let url =
            build_marketplace_repo_with_plugins(&repo, "mp-a", &[("alpha", "legacy content")]);
        let catalog = home.join("marketplace/mp-a");
        std::fs::create_dir_all(catalog.parent().unwrap()).unwrap();
        git(
            &["clone", "-q", url.as_str(), catalog.to_str().unwrap()],
            home,
        );
        update_known_marketplaces(
            |f| {
                f.account.marketplaces.insert(
                    "mp-a".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": format!("file://{}", repo.display())}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        // 仅账本（无 intent、无 enabledPlugins）——v0.2.x legacy home。
        crate::settings::store::update_installed_plugins(
            |f| {
                f.account.plugins.insert(
                    "alpha@mp-a".to_string(),
                    vec![crate::settings::InstalledPluginRecord {
                        install_path: Some(catalog.join("plugins/alpha").display().to_string()),
                        mcp_servers: Vec::new(),
                        extra: Map::from_iter([("scope".to_string(), json!("user"))]),
                    }],
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        assert!(!crate::settings::store::installed_plugins_intent_path(Some(home), None).exists());

        let registry = rebuild_registry(home, Some(&env)).await;
        let alpha = registry
            .resolve("alpha:code-review")
            .expect("legacy 账本迁移后应展示 alpha");
        assert_eq!(alpha.source, "marketplace:mp-a");
        assert_eq!(alpha.description, "legacy content");

        let intent = crate::settings::store::load_installed_plugins_intent(Some(home), Some(&env))
            .account
            .installed_plugins;
        assert!(
            intent.contains("alpha@mp-a"),
            "迁移须回填 intent: {intent:?}"
        );
        let (enabled, _) =
            crate::cli::commands::enabled_plugins_with_diagnostics(None, Some(&env), None);
        assert_eq!(
            enabled.get("alpha@mp-a"),
            Some(&Value::Bool(true)),
            "迁移须补 enabledPlugins=true"
        );
    }

    /// #326：上下文变体返回 settings 诊断（不直接向宿主 stderr 写入）；公开入口不崩溃。
    #[tokio::test]
    async fn rebuild_registry_with_context_returns_diagnostics_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let settings = crate::settings::scope::user_settings_path(Some(&env));
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, r#"{"enabledPlugins":[]}"#).unwrap();

        let rebuilt = rebuild_registry_with_context(home, Some(&env), None, None).await;
        assert!(rebuilt.registry.is_empty());
        assert!(
            rebuilt
                .diagnostics
                .iter()
                .any(|line| line.contains("settings.json") && line.contains("enabledPlugins")),
            "诊断须返回给调用方呈现: {:?}",
            rebuilt.diagnostics
        );
        // 公开入口同样不崩溃（诊断经 tracing.warn!，库层不写宿主 stderr）。
        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(registry.is_empty());
    }

    /// #326：公开 `rebuild_registry` 遇损坏 legacy `installed_plugins.json`（无 intent）：
    /// 严格只读失败 → 诊断（tracing）且**不**改名 `.corrupt-*.bak`、**不**落空 intent 标记
    /// （避免永久跳过迁移）；registry 降级为空，修复后下次重试可迁移。
    #[tokio::test]
    async fn rebuild_registry_public_corrupt_legacy_ledger_does_not_mark_migrated_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let ledger_path = crate::settings::store::installed_plugins_path(Some(home), Some(&env));
        let intent_path =
            crate::settings::store::installed_plugins_intent_path(Some(home), Some(&env));
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger_path, corrupt).unwrap();

        let rebuilt = rebuild_registry_with_context(home, Some(&env), None, None).await;
        assert!(rebuilt.registry.is_empty());
        assert_eq!(
            rebuilt
                .diagnostics
                .iter()
                .filter(|line| line.contains("governance state strict read failed"))
                .count(),
            1,
            "损坏 legacy 账本 preflight 须返回恰好一条治理状态 strict read 诊断: {:?}",
            rebuilt.diagnostics
        );
        assert!(
            rebuilt
                .diagnostics
                .iter()
                .all(|line| !line.contains("migration failed")),
            "preflight 失败不得误报迁移失败: {:?}",
            rebuilt.diagnostics
        );
        assert_eq!(
            std::fs::read(&ledger_path).unwrap(),
            corrupt,
            "损坏账本必须逐字节不变（不得 loose 读取改名备份）"
        );
        let files: Vec<String> = std::fs::read_dir(home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            files
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "不得产生 .corrupt-*.bak 备份: {files:?}"
        );
        assert!(
            !intent_path.exists(),
            "损坏账本迁移失败不得写入空 intent 标记（否则永久跳过迁移）"
        );

        // 公开入口同样不 panic；库层不写宿主 stderr。
        let registry = rebuild_registry(home, Some(&env)).await;
        assert!(registry.is_empty());
        assert_eq!(std::fs::read(&ledger_path).unwrap(), corrupt);
        assert!(!intent_path.exists());
    }

    /// #326 五轮：rebuild 缺失 catalog 分支必须走 guarded refresh（baseline 改名拒绝、零写/零注册），
    /// 不得先 unguarded clone 绕过 ensure。
    #[tokio::test]
    async fn rebuild_registry_missing_catalog_guarded_rejects_manifest_rename_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let repo = home.join("repo");
        let url = build_marketplace_repo_with_plugins(&repo, "acme", &[("beta", "b")]);
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        let renamed = std::fs::read_to_string(&manifest)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        std::fs::write(&manifest, renamed).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "rename"], &repo);
        update_known_marketplaces(
            move |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("beta@acme".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("beta@acme", true)]);
        let known_path = crate::settings::store::known_marketplaces_path(Some(home), Some(&env));
        let intent_path =
            crate::settings::store::installed_plugins_intent_path(Some(home), Some(&env));
        let settings_path = crate::settings::scope::user_settings_path(Some(&env));
        let known_before = std::fs::read(&known_path).unwrap();
        let intent_before = std::fs::read(&intent_path).unwrap();
        let settings_before = std::fs::read(&settings_path).unwrap();

        let rebuilt = rebuild_registry_with_context(home, Some(&env), None, Some(home)).await;
        assert!(rebuilt.registry.is_empty(), "改名拒绝不得注册任何技能");
        assert!(
            !home.join("marketplace/acme").exists(),
            "改名拒绝不得留下 clone"
        );
        assert!(
            rebuilt
                .diagnostics
                .iter()
                .any(|line| line.contains("manifest name changed")),
            "须返回可见诊断: {:?}",
            rebuilt.diagnostics
        );
        assert_eq!(std::fs::read(&known_path).unwrap(), known_before);
        assert_eq!(std::fs::read(&intent_path).unwrap(), intent_before);
        assert_eq!(std::fs::read(&settings_path).unwrap(), settings_before);
    }

    /// #326 六轮：rebuild legacy baseline=None 改名 advisory 经统一 helper 进入 diagnostics（含
    /// applied_baseline），known 字节不变、baseline 仍 None。
    #[tokio::test]
    async fn rebuild_registry_legacy_rename_advisory_carries_applied_baseline_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let repo = home.join("repo");
        let url = build_marketplace_repo_with_plugins(&repo, "acme", &[("beta", "b")]);
        let manifest = repo.join(".tfrobot-plugin/marketplace.json");
        let renamed = std::fs::read_to_string(&manifest)
            .unwrap()
            .replace("\"acme\"", "\"acme-v2\"");
        std::fs::write(&manifest, renamed).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "rename"], &repo);
        update_known_marketplaces(
            move |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("beta@acme".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("beta@acme", true)]);
        let known_path = crate::settings::store::known_marketplaces_path(Some(home), Some(&env));
        let known_before = std::fs::read(&known_path).unwrap();

        let rebuilt = rebuild_registry_with_context(home, Some(&env), None, Some(home)).await;
        assert!(
            rebuilt.registry.contains("beta:code-review"),
            "legacy 改名被接受为 advisory，正常技能仍可重建"
        );
        assert!(
            rebuilt.diagnostics.iter().any(|line| {
                line.contains("legacy manifest-name advisory")
                    && line.contains("applied_baseline")
                    && line.contains("acme-v2")
            }),
            "diagnostics 须携带 advisory+applied_baseline: {:?}",
            rebuilt.diagnostics
        );
        assert_eq!(
            std::fs::read(&known_path).unwrap(),
            known_before,
            "rebuild 不写 known/baseline"
        );
        let known =
            crate::settings::store::load_known_marketplaces_strict(Some(home), Some(&env)).unwrap();
        assert!(known.account.marketplaces["acme"]
            .manifest_name_baseline
            .is_none());
    }
    /// #326 七轮 🟡8：rebuild 离线复用既有 clone 时缺失外部 Git plugin 树不得 clone（逐 plugin 降级）。
    #[tokio::test]
    async fn rebuild_registry_offline_does_not_clone_missing_external_git_plugin_326() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let env = isolated_env(home);
        let plugin_repo = home.join("plugin-repo");
        let skill = plugin_repo.join("skills/code-review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: from git plugin\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "init"], &plugin_repo);

        let repo = home.join("repo");
        let url = build_marketplace_repo_with_plugins(&repo, "acme", &[("audit", "local")]);
        let manifest_path = repo.join(".tfrobot-plugin/marketplace.json");
        let mut manifest: Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest["plugins"].as_array_mut().unwrap().push(json!({
            "name": "gitplug",
            "source": {
                "source": "url",
                "url": format!("file://{}", plugin_repo.display())
            }
        }));
        std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "add git plugin"], &repo);

        std::fs::create_dir_all(home.join("marketplace")).unwrap();
        git(
            &[
                "clone",
                "-q",
                url.as_str(),
                home.join("marketplace/acme").to_str().unwrap(),
            ],
            home,
        );

        update_known_marketplaces(
            move |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("audit@acme".to_string());
                f.account
                    .installed_plugins
                    .insert("gitplug@acme".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("audit@acme", true), ("gitplug@acme", true)]);

        let rebuilt = rebuild_registry_with_context(home, Some(&env), None, Some(home)).await;
        assert!(
            rebuilt.registry.resolve("audit:code-review").is_some(),
            "本地源 plugin 应注册: {:?}",
            rebuilt.registry.all_refs()
        );
        assert!(
            rebuilt.registry.resolve("gitplug:code-review").is_none(),
            "缺失外部 Git 树离线不得 clone 注册: {:?}",
            rebuilt.registry.all_refs()
        );
        assert!(
            !home.join("marketplace/.plugins/acme/gitplug").exists(),
            "offline rebuild must not create/clone external plugin tree"
        );
    }

    /// #326 十二轮 🟡2：仅 ledger 损坏 + 合法 known/intent + enabled plugin + 缺失 catalog clone：
    /// preflight 失败后只读 rebuild 必须跳过 marketplace staging——零 git/clone、零写盘，诊断仍单条。
    #[cfg(unix)]
    #[tokio::test]
    async fn rebuild_registry_preflight_failed_skips_staging_zero_write_no_network_326() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut env = isolated_env(home);
        let repo = home.join("repo");
        let url = build_marketplace_repo_with_plugins(&repo, "acme", &[("audit", "a")]);
        update_known_marketplaces(
            move |f| {
                f.account.marketplaces.insert(
                    "acme".to_string(),
                    crate::settings::reconciler::KnownMarketplaceEntry {
                        manifest_name_baseline: Some("acme".to_string()),
                        source: json!({"type": "git", "url": url}),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("audit@acme".to_string());
            },
            Some(home),
            Some(&env),
        )
        .unwrap();
        write_enabled_plugins(&env, &[("audit@acme", true)]);
        let ledger_path = crate::settings::store::installed_plugins_path(Some(home), Some(&env));
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger_path, corrupt).unwrap();

        // 所有可观察文件的前像（housekeeping 不得新增/改写）。
        let fakebin = dir.path().join("fakebin");
        std::fs::create_dir_all(&fakebin).unwrap();
        let shim = fakebin.join("git");
        std::fs::write(
            &shim,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GIT_CALL_LOG\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.path().join("git.log");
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

        let known_before = std::fs::read(crate::settings::store::known_marketplaces_path(
            Some(home),
            Some(&env),
        ))
        .unwrap();
        let intent_before = std::fs::read(crate::settings::store::installed_plugins_intent_path(
            Some(home),
            Some(&env),
        ))
        .unwrap();
        let settings_before =
            std::fs::read(crate::settings::scope::user_settings_path(Some(&env))).unwrap();

        let rebuilt = rebuild_registry_with_context(home, Some(&env), None, None).await;
        assert!(
            rebuilt.registry.is_empty(),
            "no staging on preflight failure"
        );
        assert_eq!(
            std::fs::read(&ledger_path).unwrap(),
            corrupt,
            "ledger untouched"
        );
        assert_eq!(
            std::fs::read(crate::settings::store::known_marketplaces_path(
                Some(home),
                Some(&env)
            ))
            .unwrap(),
            known_before
        );
        assert_eq!(
            std::fs::read(crate::settings::store::installed_plugins_intent_path(
                Some(home),
                Some(&env)
            ))
            .unwrap(),
            intent_before
        );
        assert_eq!(
            std::fs::read(crate::settings::scope::user_settings_path(Some(&env))).unwrap(),
            settings_before
        );
        assert!(
            !home.join("marketplace").exists(),
            "preflight failed rebuild must not clone/create marketplace tree"
        );
        assert!(
            !log.exists(),
            "preflight failed rebuild must not invoke git/no network clone: {:?}",
            log.exists().then(|| std::fs::read_to_string(&log).unwrap())
        );
        assert_eq!(
            rebuilt
                .diagnostics
                .iter()
                .filter(|line| line.contains("governance state strict read failed"))
                .count(),
            1,
            "{:?}",
            rebuilt.diagnostics
        );
        assert!(
            rebuilt
                .diagnostics
                .iter()
                .any(|line| line.contains("installed_plugins.json")),
            "{:?}",
            rebuilt.diagnostics
        );
    }
}
