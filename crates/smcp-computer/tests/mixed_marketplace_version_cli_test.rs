//! #326：mixed marketplace 下 `skill list/info` 仅展示 installed ∧ enabled plugin 且 source/path 正确；
//! `plugin install --version` 账本-only 契约（CLI help + 真实二进制安装内容不被版本切换）；
//! flag / project / local 层 settings、legacy 迁移与 malformed settings 诊断。
#![cfg(feature = "cli")]

use std::fs;
use std::process::Output;

use serde_json::{json, Value};
use tempfile::tempdir;

#[path = "common/cli_binary.rs"]
mod cli_binary;
use cli_binary::{
    build_relative_source_repo_with_plugins, git, json_stdout, run_binary, run_binary_in_dir,
};
use smcp_computer::settings::store::{
    installed_plugins_intent_path, known_marketplaces_path, update_installed_plugins_intent,
    update_known_marketplaces,
};
use smcp_computer::settings::KnownMarketplaceEntry;

fn assert_ok(output: &Output, what: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{what} 应成功; stdout={stdout} stderr={stderr}"
    );
}

fn add_marketplace(home: &std::path::Path, skill_home: &std::path::Path, url: &str, mp: &str) {
    let out = run_binary(
        home,
        skill_home,
        &["marketplace", "add", url, "--name", mp, "--trust", "--json"],
    );
    assert_ok(&out, "marketplace add");
}

fn set_enabled_plugins(home: &std::path::Path, entries: &[(&str, bool)]) {
    let settings = home.join("xdg-config/a2c/settings.json");
    let mut value: Value = fs::read_to_string(&settings)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    let obj = value.as_object_mut().expect("settings object");
    let enabled = obj
        .entry("enabledPlugins".to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("enabledPlugins object");
    for (id, on) in entries {
        enabled.insert((*id).to_string(), json!(on));
    }
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, serde_json::to_string_pretty(&value).unwrap()).unwrap();
}

fn skill_rows(output: &Output) -> Vec<Value> {
    json_stdout(output)
        .as_array()
        .expect("skill list JSON array")
        .clone()
}

fn ledger_value(skill_home: &std::path::Path) -> Value {
    let text = fs::read_to_string(skill_home.join("installed_plugins.json")).unwrap();
    let body = text
        .lines()
        .skip_while(|line| line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&body).unwrap()
}

/// settings 诊断在 stderr 中必须恰好出现一次（不得 dispatch+handler 双写；#326 复审）。
fn settings_diagnostic_line_count(stderr: &str) -> usize {
    stderr
        .lines()
        .filter(|line| line.contains("settings.json"))
        .count()
}

fn assert_diag_once(stderr: &str, needle: &str, what: &str) {
    let count = stderr
        .lines()
        .filter(|line| line.contains(needle) && line.contains("settings.json"))
        .count();
    assert_eq!(
        count, 1,
        "{what}: `{needle}` 诊断必须恰好出现一次; stderr={stderr}"
    );
}

#[test]
fn cli_skill_list_info_mixed_marketplace_filters_installed_and_enabled_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();

    let url_a = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "from alpha-a")],
    );
    // mp-b 先物化/优先级在前：含未安装 alpha 与已安装 beta；不得让未安装 alpha 抢注 alpha:code-review。
    let url_b = build_relative_source_repo_with_plugins(
        &home.join("mp-b-src"),
        "mp-b",
        &[
            ("alpha", "from uninstalled alpha-b"),
            ("beta", "from beta-b"),
        ],
    );
    add_marketplace(home, &skill_home, &url_a, "mp-a");
    add_marketplace(home, &skill_home, &url_b, "mp-b");
    // intent 顺序先 beta@mp-b（优先 mp-b），再 alpha@mp-a。
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "beta@mp-b", "--json"],
    );
    assert_ok(&out, "install beta@mp-b");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@mp-a", "--json"],
    );
    assert_ok(&out, "install alpha@mp-a");
    set_enabled_plugins(home, &[("beta@mp-b", true), ("alpha@mp-a", true)]);

    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list");
    let rows = skill_rows(&out);
    assert_eq!(
        rows.len(),
        2,
        "只应展示 2 个 installed ∧ enabled skill: {rows:?}"
    );
    let alpha = rows
        .iter()
        .find(|r| r["name"] == "alpha:code-review")
        .expect("alpha:code-review row");
    assert_eq!(alpha["source"], "marketplace:mp-a", "{alpha}");
    let beta = rows
        .iter()
        .find(|r| r["name"] == "beta:code-review")
        .expect("beta:code-review row");
    assert_eq!(beta["source"], "marketplace:mp-b", "{beta}");

    let out = run_binary(
        home,
        &skill_home,
        &["skill", "info", "alpha:code-review", "--json"],
    );
    assert_ok(&out, "skill info alpha");
    let info = json_stdout(&out);
    assert_eq!(info["source"], "marketplace:mp-a", "{info}");
    assert_eq!(info["description"], "from alpha-a", "{info}");
    let path = info["path"].as_str().unwrap_or_default();
    assert!(
        path.contains("mp-a/plugins/alpha"),
        "path 必须指向已安装 alpha@mp-a，不得指向未安装 alpha@mp-b: {info}"
    );

    // 启用状态变化：禁用 alpha 后 `skill list` 仅剩 beta，`skill info` unknown exit 1。
    set_enabled_plugins(home, &[("alpha@mp-a", false)]);
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list after disable");
    let rows = skill_rows(&out);
    assert_eq!(rows.len(), 1, "禁用后 alpha 不应可见: {rows:?}");
    assert_eq!(rows[0]["name"], "beta:code-review", "{rows:?}");

    let out = run_binary(
        home,
        &skill_home,
        &["skill", "info", "alpha:code-review", "--json"],
    );
    assert_eq!(out.status.code(), Some(1), "禁用后 info 应 unknown exit 1");
    let err = json_stdout(&out);
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown skill"),
        "{err}"
    );
}

#[test]
fn cli_plugin_install_version_is_ledger_only_help_and_behavior_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();

    let out = run_binary(home, &skill_home, &["plugin", "install", "--help"]);
    assert_ok(&out, "plugin install --help");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--version"), "{help}");
    assert!(
        help.contains("账本") && help.contains("不锁定"),
        "CLI help 必须显式说明 --version 仅写账本、不锁定内容: {help}"
    );

    let repo = home.join("mp-src");
    let url =
        build_relative_source_repo_with_plugins(&repo, "acme", &[("alpha", "v1-tag-content")]);
    git(&["tag", "v1"], &repo);
    fs::write(
        repo.join("plugins/alpha/skills/code-review/SKILL.md"),
        "---\nname: code-review\ndescription: v2-current-content\n---\nbody",
    )
    .unwrap();
    git(&["add", "-A"], &repo);
    git(&["commit", "-qm", "v2"], &repo);

    add_marketplace(home, &skill_home, &url, "acme");
    let out = run_binary(
        home,
        &skill_home,
        &[
            "plugin",
            "install",
            "alpha@acme",
            "--version",
            "v1",
            "--json",
        ],
    );
    assert_ok(&out, "plugin install --version v1");
    let install_json = json_stdout(&out);
    assert_eq!(install_json["installed"], "alpha@acme", "{install_json}");
    assert_eq!(install_json["scope"], "user", "{install_json}");
    assert!(
        install_json.get("version").is_none(),
        "plugin install --json 保持既有形状（version 仅在账本 / plugin info records）: {install_json}"
    );

    let ledger = ledger_value(&skill_home);
    let rec = &ledger["plugins"]["alpha@acme"][0];
    assert_eq!(rec["version"], "v1", "账本 version 应记录 --version: {rec}");
    let install_path = rec["installPath"].as_str().expect("installPath");
    let content =
        fs::read_to_string(std::path::Path::new(install_path).join("skills/code-review/SKILL.md"))
            .unwrap();
    assert!(
        content.contains("description: v2-current-content"),
        "--version 不得切换 tag/内容，materialize 应保持当前源内容: {content}"
    );
    assert!(
        !content.contains("v1-tag-content"),
        "--version 不得把安装内容锁定到 v1: {content}"
    );

    // `plugin info --json` 的 records 经 extra flatten 暴露 version 字段。
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "info", "alpha@acme", "--json"],
    );
    assert_ok(&out, "plugin info --json");
    let info = json_stdout(&out);
    assert_eq!(info["records"][0]["version"], "v1", "{info}");
}

#[test]
fn cli_skill_list_flag_settings_enable_disable_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "from alpha-a")],
    );
    add_marketplace(home, &skill_home, &url, "mp-a");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@mp-a", "--json"],
    );
    assert_ok(&out, "install alpha@mp-a");

    // user=false + flag=true → 可见（flag 高于 user），且 skill/plugin 视图一致。
    set_enabled_plugins(home, &[("alpha@mp-a", false)]);
    let flag = home.join("flag-settings.json");
    let flag_s = flag.to_string_lossy().into_owned();
    fs::write(&flag, r#"{"enabledPlugins":{"alpha@mp-a":true}}"#).unwrap();

    let out = run_binary(
        home,
        &skill_home,
        &["--settings", &flag_s, "skill", "list", "--json"],
    );
    assert_ok(&out, "skill list with flag enable");
    let rows = skill_rows(&out);
    assert_eq!(rows.len(), 1, "user=false + flag=true 应可见: {rows:?}");
    assert_eq!(rows[0]["name"], "alpha:code-review", "{rows:?}");

    let out = run_binary(
        home,
        &skill_home,
        &["--settings", &flag_s, "plugin", "list", "--json"],
    );
    assert_ok(&out, "plugin list with flag enable");
    let rows = skill_rows(&out);
    assert_eq!(
        rows.len(),
        1,
        "plugin list 应与 skill list 一致可见: {rows:?}"
    );
    assert_eq!(rows[0]["id"], "alpha@mp-a", "{rows:?}");
    assert_eq!(rows[0]["enabled"], true, "{rows:?}");
    let out = run_binary(
        home,
        &skill_home,
        &[
            "--settings",
            &flag_s,
            "plugin",
            "info",
            "alpha@mp-a",
            "--json",
        ],
    );
    assert_ok(&out, "plugin info with flag enable");
    assert_eq!(json_stdout(&out)["enabled"], true);

    let out = run_binary(
        home,
        &skill_home,
        &[
            "--settings",
            &flag_s,
            "skill",
            "info",
            "alpha:code-review",
            "--json",
        ],
    );
    assert_ok(&out, "skill info with flag enable");
    assert_eq!(json_stdout(&out)["source"], "marketplace:mp-a");

    // local=true + flag=false → 隐藏（flag 最高）；skill/plugin 视图一致。
    let proj = home.join("proj");
    let tfrobot = proj.join(".tfrobot");
    fs::create_dir_all(&tfrobot).unwrap();
    fs::write(
        tfrobot.join("settings.local.json"),
        r#"{"enabledPlugins":{"alpha@mp-a":true}}"#,
    )
    .unwrap();
    fs::write(&flag, r#"{"enabledPlugins":{"alpha@mp-a":false}}"#).unwrap();
    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &["--settings", &flag_s, "skill", "list", "--json"],
    );
    assert_ok(&out, "skill list flag disable");
    assert!(
        skill_rows(&out).is_empty(),
        "local=true + flag=false 应隐藏"
    );

    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &["--settings", &flag_s, "plugin", "list", "--json"],
    );
    assert_ok(&out, "plugin list flag disable");
    assert!(
        skill_rows(&out).is_empty(),
        "flag=false 时 plugin list 默认也应过滤掉 disabled"
    );
    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &[
            "--settings",
            &flag_s,
            "plugin",
            "list",
            "--available",
            "--json",
        ],
    );
    assert_ok(&out, "plugin list --available flag disable");
    let rows = skill_rows(&out);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["enabled"], false, "{rows:?}");

    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &[
            "--settings",
            &flag_s,
            "plugin",
            "info",
            "alpha@mp-a",
            "--json",
        ],
    );
    assert_ok(&out, "plugin info flag disable");
    assert_eq!(json_stdout(&out)["enabled"], false);

    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &[
            "--settings",
            &flag_s,
            "skill",
            "info",
            "alpha:code-review",
            "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "flag 禁用后 info unknown exit 1"
    );
    assert!(
        json_stdout(&out)["error"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown skill"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn cli_skill_list_project_and_local_override_user_cwd_anchor_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "from alpha-a")],
    );
    add_marketplace(home, &skill_home, &url, "mp-a");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@mp-a", "--json"],
    );
    assert_ok(&out, "install alpha@mp-a");
    // user=true。
    set_enabled_plugins(home, &[("alpha@mp-a", true)]);

    let proj = home.join("proj");
    let tfrobot = proj.join(".tfrobot");
    fs::create_dir_all(&tfrobot).unwrap();
    // project=false 覆盖 user=true（cwd 锚定 proj，不是 HOME）。
    fs::write(
        tfrobot.join("settings.json"),
        r#"{"enabledPlugins":{"alpha@mp-a":false}}"#,
    )
    .unwrap();
    let out = run_binary_in_dir(home, &skill_home, &proj, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list project override");
    assert!(
        skill_rows(&out).is_empty(),
        "project=false 应覆盖 user=true（cwd 锚定）"
    );

    // local=true 覆盖 project=false。
    fs::write(
        tfrobot.join("settings.local.json"),
        r#"{"enabledPlugins":{"alpha@mp-a":true}}"#,
    )
    .unwrap();
    let out = run_binary_in_dir(home, &skill_home, &proj, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list local override");
    let rows = skill_rows(&out);
    assert_eq!(rows.len(), 1, "local=true 应覆盖 project=false: {rows:?}");
    assert_eq!(rows[0]["source"], "marketplace:mp-a", "{rows:?}");
}

#[test]
fn cli_skill_list_legacy_ledger_without_intent_migrates_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "legacy content")],
    );
    add_marketplace(home, &skill_home, &url, "mp-a");

    // 复现 v0.2.x 未迁移 home：只有 installed_plugins.json 账本，无 intent、无 enabledPlugins。
    let intent_path = skill_home.join("installed_plugins_intent.json");
    fs::remove_file(&intent_path).unwrap();
    let legacy = json!({
        "version": 1,
        "plugins": {
            "alpha@mp-a": [{
                "installPath": skill_home.join("marketplace/mp-a/plugins/alpha").display().to_string(),
                "mcpServers": [],
                "scope": "user"
            }]
        }
    });
    fs::write(
        skill_home.join("installed_plugins.json"),
        serde_json::to_string_pretty(&legacy).unwrap(),
    )
    .unwrap();

    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list legacy home");
    let rows = skill_rows(&out);
    assert_eq!(rows.len(), 1, "legacy 账本应在迁移后展示: {rows:?}");
    assert_eq!(rows[0]["name"], "alpha:code-review", "{rows:?}");
    assert_eq!(rows[0]["source"], "marketplace:mp-a", "{rows:?}");

    let out = run_binary(
        home,
        &skill_home,
        &["skill", "info", "alpha:code-review", "--json"],
    );
    assert_ok(&out, "skill info legacy home");
    assert_eq!(json_stdout(&out)["description"], "legacy content");
    assert!(
        intent_path.exists(),
        "skill list 必须先迁移账本→installedPlugins intent"
    );
}

#[test]
fn cli_skill_list_malformed_settings_diagnostics_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "from alpha-a")],
    );
    add_marketplace(home, &skill_home, &url, "mp-a");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@mp-a", "--json"],
    );
    assert_ok(&out, "install alpha@mp-a");

    let settings = home.join("xdg-config/a2c/settings.json");
    // enabledPlugins 非对象 → 可见诊断（不静默吞错），skill list 空且 exit 0；诊断恰好一次。
    fs::write(&settings, r#"{"enabledPlugins":[]}"#).unwrap();
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "malformed settings 不应崩溃");
    assert!(
        skill_rows(&out).is_empty(),
        "非法 enabledPlugins 视为空 map"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_diag_once(&stderr, "enabledPlugins", "skill list malformed");

    // plugin list/info 同样可见诊断，且各自恰好一次（dispatch 单一呈现，不重复 stderr）。
    let out = run_binary(home, &skill_home, &["plugin", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "plugin list 不应崩溃");
    assert!(
        skill_rows(&out).is_empty(),
        "enabledPlugins 非对象 → 视为未启用"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_diag_once(&stderr, "enabledPlugins", "plugin list malformed");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "info", "alpha@mp-a", "--json"],
    );
    assert_eq!(out.status.code(), Some(0), "plugin info 不应崩溃");
    assert_eq!(json_stdout(&out)["enabled"], false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_diag_once(&stderr, "enabledPlugins", "plugin info malformed");

    // 整文件损坏 JSON → 同样有可见诊断且恰好一次（覆盖 skill list/plugin list/plugin info）。
    fs::write(&settings, "{not-json").unwrap();
    for args in [
        vec!["skill", "list", "--json"],
        vec!["plugin", "list", "--json"],
        vec!["plugin", "info", "alpha@mp-a", "--json"],
    ] {
        let out = run_binary(home, &skill_home, &args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?}: corrupt settings 不应崩溃"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            settings_diagnostic_line_count(&stderr),
            1,
            "{args:?}: corrupt JSON 诊断必须恰好出现一次; stderr={stderr}"
        );
        if args[0] == "skill" {
            assert!(skill_rows(&out).is_empty());
        }
        if args[0] == "plugin" && args[1] == "list" {
            assert!(
                skill_rows(&out).is_empty(),
                "{args:?}: corrupt settings 下 plugin list 输出空数组"
            );
        }
        if args[0] == "plugin" && args[1] == "info" {
            assert_eq!(json_stdout(&out)["enabled"], false);
        }
    }
    // corrupt settings 下 skill info（可见技能为空）也须有且仅有一次诊断。
    let out = run_binary(
        home,
        &skill_home,
        &["skill", "info", "alpha:code-review", "--json"],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "corrupt settings 下 skill 不可见应 unknown exit 1"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        settings_diagnostic_line_count(&stderr),
        1,
        "skill info corrupt JSON 诊断必须恰好出现一次; stderr={stderr}"
    );
}

#[test]
fn cli_skill_list_legacy_dual_install_migration_and_visibility_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url_c = build_relative_source_repo_with_plugins(
        &home.join("mp-c-src"),
        "mp-c",
        &[("alpha", "from c")],
    );
    let url_a = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "from mp-a")],
    );
    let url_b = build_relative_source_repo_with_plugins(
        &home.join("mp-b-src"),
        "mp-b",
        &[("alpha", "from mp-b")],
    );
    add_marketplace(home, &skill_home, &url_b, "mp-b");
    add_marketplace(home, &skill_home, &url_a, "mp-a");
    add_marketplace(home, &skill_home, &url_c, "mp-c");
    // 真实 legacy 双装：仅写 installed_plugins.json 双记录（mp-a/mp-b），无 intent、无 enabledPlugins；
    // 首次 skill list 触发迁移。注：serde_json 未启 preserve_order，账本/known 对象重载均按键字典序
    // （a→b→c），本 CLI 夹具无法构造与 known 顺序相反的 legacy 文件顺序——判别「intent 优先于 known」
    // 由单元测试 `rebuild_registry_prioritizes_installed_intent_order_over_known_order_326`
    // （有序 intent [mp-b, mp-a] vs known 重载字典序）承担；本用例只断言迁移回填与可见性。
    let intent_path = skill_home.join("installed_plugins_intent.json");
    fs::remove_file(&intent_path).unwrap();
    let legacy = json!({
        "version": 1,
        "plugins": {
            "alpha@mp-a": [{
                "installPath": skill_home.join("marketplace/mp-a/plugins/alpha").display().to_string(),
                "mcpServers": [],
                "scope": "user"
            }],
            "alpha@mp-b": [{
                "installPath": skill_home.join("marketplace/mp-b/plugins/alpha").display().to_string(),
                "mcpServers": [],
                "scope": "user"
            }]
        }
    });
    fs::write(
        skill_home.join("installed_plugins.json"),
        serde_json::to_string_pretty(&legacy).unwrap(),
    )
    .unwrap();

    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list legacy dual install");
    let rows = skill_rows(&out);
    assert_eq!(
        rows.len(),
        1,
        "同裸名只展示胜出项且 add-only 不可见: {rows:?}"
    );
    assert_eq!(
        rows[0]["source"], "marketplace:mp-a",
        "迁移后字典序先到的 mp-a 可见: {rows:?}"
    );
    let out = run_binary(
        home,
        &skill_home,
        &["skill", "info", "alpha:code-review", "--json"],
    );
    assert_ok(&out, "skill info");
    let info = json_stdout(&out);
    assert_eq!(info["source"], "marketplace:mp-a", "{info}");
    assert_eq!(info["description"], "from mp-a", "{info}");
    assert!(
        info["path"]
            .as_str()
            .unwrap_or_default()
            .contains("mp-a/plugins/alpha"),
        "{info}"
    );
    assert!(
        !info["path"].as_str().unwrap_or_default().contains("mp-c"),
        "add-only mp-c 不得进入 registry: {info}"
    );
    // 迁移断言：intent 内容/顺序来自 legacy 账本记录（对象键重载字典序 a,b），enabled 双方均为 true。
    let intent_text = fs::read_to_string(&intent_path).unwrap();
    let intent_body = intent_text
        .lines()
        .skip_while(|line| line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let intent: Value = serde_json::from_str(&intent_body).unwrap();
    assert_eq!(
        intent["installedPlugins"],
        json!(["alpha@mp-a", "alpha@mp-b"]),
        "legacy 迁移须回填 intent 内容与记录顺序"
    );
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(home.join("xdg-config/a2c/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings["enabledPlugins"]["alpha@mp-a"], true, "{settings}");
    assert_eq!(settings["enabledPlugins"]["alpha@mp-b"], true, "{settings}");
}

#[test]
fn cli_bad_flag_settings_path_fails_closed_with_stderr_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "from alpha-a")],
    );
    add_marketplace(home, &skill_home, &url, "mp-a");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@mp-a", "--json"],
    );
    assert_ok(&out, "install alpha@mp-a");
    // 合法 user 层：enabled=true。
    set_enabled_plugins(home, &[("alpha@mp-a", true)]);

    // 安全性质：cwd 下植入与坏 flag 原始串同形的 `~bad-user/settings.json`，内容为相反状态
    // （disabled）。坏 flag 必须 fail-closed（不读该相对文件、不应用 false），且 warn 可见。
    let proj = home.join("proj");
    let spoof_dir = proj.join("~bad-user");
    fs::create_dir_all(&spoof_dir).unwrap();
    fs::write(
        spoof_dir.join("settings.json"),
        r#"{"enabledPlugins":{"alpha@mp-a":false}}"#,
    )
    .unwrap();

    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &[
            "--settings",
            "~bad-user/settings.json",
            "skill",
            "list",
            "--json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "flag 路径归一失败应 fail-closed 不崩溃"
    );
    let rows = skill_rows(&out);
    assert_eq!(
        rows.len(),
        1,
        "cwd 植入的 ~bad-user/settings.json 不得被读取（flag=false 不得生效）: {rows:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("flag settings") && stderr.contains("fail-closed"),
        "须输出 flag 路径不可用诊断: {stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|l| l.contains("flag settings"))
            .count(),
        1,
        "flag 路径诊断恰好一次: {stderr}"
    );

    // plugin list/info 同样 fail-closed：cwd 文件未读、enabled 仍为 user 层 true。
    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &[
            "--settings",
            "~bad-user/settings.json",
            "plugin",
            "list",
            "--json",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let rows = skill_rows(&out);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], "alpha@mp-a", "{rows:?}");
    assert_eq!(rows[0]["enabled"], true, "{rows:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("flag settings") && stderr.contains("fail-closed"),
        "plugin list 须输出 flag 路径诊断: {stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|l| l.contains("flag settings"))
            .count(),
        1,
        "plugin list flag 路径诊断恰好一次: {stderr}"
    );

    let out = run_binary_in_dir(
        home,
        &skill_home,
        &proj,
        &[
            "--settings",
            "~bad-user/settings.json",
            "plugin",
            "info",
            "alpha@mp-a",
            "--json",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    let info = json_stdout(&out);
    assert_eq!(info["enabled"], true, "cwd 伪造 flag 文件不得生效: {info}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("flag settings") && stderr.contains("fail-closed"),
        "plugin info 须输出 flag 路径诊断: {stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|l| l.contains("flag settings"))
            .count(),
        1,
        "plugin info flag 路径诊断恰好一次: {stderr}"
    );
}

#[test]
fn cli_skill_list_unwritable_home_migration_failure_warns_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "legacy content")],
    );
    add_marketplace(home, &skill_home, &url, "mp-a");
    // 构造 legacy home（仅账本无 intent）+ 有效 clone；intent 锁路径为目录模拟不可写。
    let intent_path = skill_home.join("installed_plugins_intent.json");
    fs::remove_file(&intent_path).unwrap();
    let legacy = json!({
        "version": 1,
        "plugins": {
            "alpha@mp-a": [{
                "installPath": skill_home.join("marketplace/mp-a/plugins/alpha").display().to_string(),
                "mcpServers": [],
                "scope": "user"
            }]
        }
    });
    fs::write(
        skill_home.join("installed_plugins.json"),
        serde_json::to_string_pretty(&legacy).unwrap(),
    )
    .unwrap();
    let lock_dir = skill_home.join("installed_plugins_intent.json.lock");
    // 追加阶段可能已留下常规锁文件；先清掉再以目录模拟锁不可得。
    if lock_dir.is_file() {
        fs::remove_file(&lock_dir).unwrap();
    }
    fs::create_dir_all(&lock_dir).unwrap();

    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "迁移失败仅告警不得崩溃: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // 降级语义：迁移失败无 intent → 已装集合为空（legacy 技能暂不展示）。
    assert!(
        skill_rows(&out).is_empty(),
        "迁移失败降级为无 intent（空）: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let warnings = stderr
        .lines()
        .filter(|line| line.contains("migration failed") || line.contains("迁移失败"))
        .count();
    assert_eq!(
        warnings, 1,
        "迁移失败告警必须恰好出现一次（单一迁移入口）: {stderr}"
    );
    assert!(
        !intent_path.exists(),
        "失败不得写空 intent 标记（可写后重试）"
    );
    // plugin list 同样经过单一迁移入口：失败告警恰好一次、降级空列表。
    let out = run_binary(home, &skill_home, &["plugin", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(skill_rows(&out).is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let warnings = stderr
        .lines()
        .filter(|line| line.contains("migration failed") || line.contains("迁移失败"))
        .count();
    assert_eq!(
        warnings, 1,
        "plugin list 迁移失败告警必须恰好出现一次: {stderr}"
    );

    // 恢复可写后重试：迁移成功、回填 intent/enabledPlugins 并展示 legacy 技能。
    fs::remove_dir_all(&lock_dir).unwrap();
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list retry after writable");
    let rows = skill_rows(&out);
    assert_eq!(
        rows.len(),
        1,
        "可写后重试迁移应恢复展示 legacy 技能: {rows:?}"
    );
    assert_eq!(rows[0]["name"], "alpha:code-review", "{rows:?}");
    assert_eq!(rows[0]["source"], "marketplace:mp-a", "{rows:?}");
    assert!(intent_path.exists(), "重试迁移须落 intent");
    let settings: Value = serde_json::from_str(
        &fs::read_to_string(home.join("xdg-config/a2c/settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        settings["enabledPlugins"]["alpha@mp-a"], true,
        "重试迁移须回填 enabledPlugins=true: {settings}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("migration failed") && !stderr.contains("迁移失败"),
        "重试成功不应再告警: {stderr}"
    );
}

#[test]
fn cli_skill_info_uninstalled_plugin_is_unknown_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo_with_plugins(
        &home.join("mp-a-src"),
        "mp-a",
        &[("alpha", "from alpha-a"), ("ghost", "from ghost")],
    );
    add_marketplace(home, &skill_home, &url, "mp-a");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@mp-a", "--json"],
    );
    assert_ok(&out, "install alpha@mp-a");
    // ghost 虽在 enabledPlugins=true，但未安装 → 不进 registry、skill info unknown exit 1。
    set_enabled_plugins(home, &[("alpha@mp-a", true), ("ghost@mp-a", true)]);
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list");
    let rows = skill_rows(&out);
    assert_eq!(rows.len(), 1, "未安装 ghost 不应可见: {rows:?}");
    assert_eq!(rows[0]["name"], "alpha:code-review", "{rows:?}");

    let out = run_binary(
        home,
        &skill_home,
        &["skill", "info", "ghost:code-review", "--json"],
    );
    assert_eq!(out.status.code(), Some(1), "未安装 plugin skill 应 exit 1");
    let err = json_stdout(&out);
    assert!(
        err["error"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown skill"),
        "{err}"
    );
}

#[test]
fn cli_plugin_invalid_id_error_text_and_length_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let long_plugin = format!("{}@acme", "a".repeat(65));
    let long_mp = format!("alpha@{}", "m".repeat(65));
    for id in [
        "Bad_Name@acme",
        "alpha@Bad_Name",
        long_plugin.as_str(),
        long_mp.as_str(),
    ] {
        let out = run_binary(home, &skill_home, &["plugin", "install", id, "--json"]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "非法 id {id:?} 应 exit 1: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let err = json_stdout(&out);
        let msg = err["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("strict kebab, each ≤64"),
            "非法 id 错误文案须统一含 strict kebab, each ≤64: {err}"
        );
        assert!(
            err["message"]
                .as_str()
                .unwrap_or_default()
                .contains("invalid plugin id"),
            "{err}"
        );
    }
    assert!(!skill_home.join("marketplace").exists());
    assert!(!skill_home.join("installed_plugins.json").exists());
    let intent_path = skill_home.join("installed_plugins_intent.json");
    if intent_path.exists() {
        // CLI dispatch 的首次读取迁移可能落空 intent 标记；不得含任何已装 plugin。
        let text = fs::read_to_string(&intent_path).unwrap();
        let body = text
            .lines()
            .skip_while(|line| line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let intent: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(intent["installedPlugins"], json!([]), "{intent}");
    }
}

#[test]
fn cli_skill_list_corrupt_legacy_ledger_strict_reads_without_backup_or_marker_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let ledger_path = skill_home.join("installed_plugins.json");
    let corrupt = b"{ definitely not valid json";
    fs::write(&ledger_path, corrupt).unwrap();
    let intent_path = skill_home.join("installed_plugins_intent.json");

    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "损坏 legacy 账本不应崩溃");
    assert!(skill_rows(&out).is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let read_failures = stderr
        .lines()
        .filter(|line| line.contains("governance state strict read failed"))
        .count();
    assert_eq!(read_failures, 1, "preflight 损坏诊断必须恰好一次: {stderr}");
    assert!(
        !stderr.contains("migration failed") && !stderr.contains("迁移失败"),
        "preflight 失败不得误报迁移失败: {stderr}"
    );
    assert_eq!(
        fs::read(&ledger_path).unwrap(),
        corrupt,
        "损坏 legacy 账本必须逐字节不变（strict read，不改名）"
    );
    assert!(
        !intent_path.exists(),
        "损坏账本不得落空 intent 标记（修复后可重试迁移）"
    );
    let files: Vec<String> = fs::read_dir(&skill_home)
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
}

/// #326 十轮 🟡11：skill list 遇 corrupt known / intent——preflight 失败输出单条治理状态 strict read
/// 诊断，不误报 migration failed、不与 known/intent strict loader 告警重复；损坏文件逐字节不变。
#[test]
fn cli_skill_list_corrupt_known_and_intent_single_preflight_diagnostic_326() {
    for (case, filename, needle) in [
        (
            "known",
            "known_marketplaces.json",
            "known_marketplaces.json",
        ),
        (
            "intent",
            "installed_plugins_intent.json",
            "installed_plugins_intent.json",
        ),
    ] {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let skill_home = home.join("skill-home");
        fs::create_dir_all(&skill_home).unwrap();
        let path = skill_home.join(filename);
        let corrupt = b"{ definitely not valid json";
        fs::write(&path, corrupt).unwrap();

        let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{case}: corrupt governance state must degrade not crash: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let read_lines: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("strict read failed"))
            .collect();
        assert_eq!(
            read_lines.len(),
            1,
            "{case}: exactly one strict read diagnostic, no duplicate known/intent warning: {stderr}"
        );
        assert!(
            read_lines[0].contains(needle),
            "{case}: diagnostic must identify corrupt file {needle}: {stderr}"
        );
        assert!(
            !stderr.contains("migration failed") && !stderr.contains("迁移失败"),
            "{case}: preflight failure must not be worded as migration failure: {stderr}"
        );
        assert_eq!(fs::read(&path).unwrap(), corrupt, "{case}");
        let names: Vec<String> = fs::read_dir(&skill_home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![filename.to_string()],
            "{case}: zero writes/no backups/locks: {names:?}"
        );
    }
}

/// #326 十一轮 🟡4：三治理文件同时损坏时 preflight 不首错短路——输出一条聚合诊断列出全部文件名，
/// 不重复 loader 告警，损坏文件字节不变、无备份/锁。
#[test]
fn cli_skill_list_multi_corrupt_preflight_single_aggregated_diagnostic_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let files = [
        "known_marketplaces.json",
        "installed_plugins_intent.json",
        "installed_plugins.json",
    ];
    let corrupt = b"{ definitely not valid json";
    for name in files {
        fs::write(skill_home.join(name), corrupt).unwrap();
    }
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("strict read failed"))
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "multi-file corrupt must aggregate into exactly one strict read diagnostic: {stderr}"
    );
    for name in files {
        assert!(
            lines[0].contains(name),
            "aggregated diagnostic must list {name}: {stderr}"
        );
        assert_eq!(fs::read(skill_home.join(name)).unwrap(), corrupt);
    }
    assert!(
        !stderr.contains("migration failed") && !stderr.contains("迁移失败"),
        "preflight failure must not be worded as migration failure: {stderr}"
    );
    let names: Vec<String> = fs::read_dir(&skill_home)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 3, "zero writes/no backups/locks: {names:?}");
    assert!(
        names.iter().all(|n| files.contains(&n.as_str())),
        "{names:?}"
    );
}

#[test]
fn cli_plugin_install_missing_catalog_baseline_rename_rejects_zero_write_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let repo = home.join("acme-src");
    let url = build_relative_source_repo_with_plugins(
        &repo,
        "acme",
        &[("alpha", "from alpha"), ("beta", "from beta")],
    );
    add_marketplace(home, &skill_home, &url, "acme");
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "beta@acme", "--json"],
    );
    assert_ok(&out, "install beta@acme");
    set_enabled_plugins(home, &[("beta@acme", true)]);

    let known = known_marketplaces_path(Some(&skill_home), None);
    let ledger = skill_home.join("installed_plugins.json");
    let intent = installed_plugins_intent_path(Some(&skill_home), None);
    let settings = home.join("xdg-config/a2c/settings.json");
    let before: Vec<(std::path::PathBuf, Vec<u8>)> = [&known, &ledger, &intent, &settings]
        .iter()
        .map(|p| ((*p).clone(), fs::read(p).unwrap()))
        .collect();

    // 上游清单改名（baseline=acme 应拒绝）+ 本地 catalog 被删 + 已启用 sibling beta@acme。
    let manifest = repo.join(".tfrobot-plugin/marketplace.json");
    let renamed = fs::read_to_string(&manifest)
        .unwrap()
        .replace("\"acme\"", "\"acme-v2\"");
    fs::write(&manifest, renamed).unwrap();
    git(&["add", "-A"], &repo);
    git(&["commit", "-qm", "rename"], &repo);
    let catalog = skill_home.join("marketplace/acme");
    fs::remove_dir_all(&catalog).unwrap();

    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@acme", "--json"],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "baseline 改名必须拒绝: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let err = json_stdout(&out);
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("manifest name changed"),
        "错误须暴露清单改名拒绝: {err}"
    );
    assert!(
        !catalog.exists(),
        "guarded clone 拒绝不得留下 unguarded clone/catalog"
    );
    for (p, b) in &before {
        assert_eq!(&fs::read(p).unwrap(), b, "拒绝必须零写（{}）", p.display());
    }
    let staging = skill_home.join("marketplace/.staging");
    assert!(
        !staging.exists() || fs::read_dir(&staging).unwrap().next().is_none(),
        "不得遗留 .staging"
    );
}

#[cfg(unix)]
#[test]
fn cli_plugin_install_catalog_symlink_guard_rejects_zero_write_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let repo = home.join("acme-src");
    let url = build_relative_source_repo_with_plugins(&repo, "acme", &[("alpha", "from alpha")]);
    add_marketplace(home, &skill_home, &url, "acme");
    let catalog = skill_home.join("marketplace/acme");
    let outside = home.join("outside-acme");
    fs::rename(&catalog, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &catalog).unwrap();
    let outside_manifest = outside.join(".tfrobot-plugin/marketplace.json");
    let outside_before = fs::read(&outside_manifest).unwrap();
    let known = known_marketplaces_path(Some(&skill_home), None);
    let intent = installed_plugins_intent_path(Some(&skill_home), None);
    let known_before = fs::read(&known).unwrap();
    let intent_before = fs::read(&intent).ok();

    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@acme", "--json"],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "symlink catalog 必须拒绝: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let err = json_stdout(&out);
    assert!(
        err["message"]
            .as_str()
            .unwrap_or_default()
            .contains("escapes SKILL Home or is symlink"),
        "{err}"
    );
    assert_eq!(fs::read(&outside_manifest).unwrap(), outside_before);
    assert_eq!(fs::read(&known).unwrap(), known_before);
    assert_eq!(fs::read(&intent).ok(), intent_before);
    assert!(
        !skill_home.join("installed_plugins.json").exists(),
        "拒绝不得写账本"
    );
}

#[test]
fn cli_plugin_install_missing_catalog_offline_failure_visible_zero_write_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    update_known_marketplaces(
        |f| {
            f.account.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    manifest_name_baseline: Some("acme".to_string()),
                    source: json!({"type": "git", "url": "file:///definitely/missing/t326-offline"}),
                    extra: serde_json::Map::new(),
                },
            );
        },
        Some(&skill_home),
        None,
    )
    .unwrap();
    update_installed_plugins_intent(|_| {}, Some(&skill_home), None).unwrap();
    let known = known_marketplaces_path(Some(&skill_home), None);
    let intent = installed_plugins_intent_path(Some(&skill_home), None);
    let known_before = fs::read(&known).unwrap();
    let intent_before = fs::read(&intent).unwrap();

    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "install", "alpha@acme", "--json"],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "离线 clone 失败必须可见: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let err = json_stdout(&out);
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("catalog ensure failed") && msg.contains("clone/refresh failed"),
        "离线失败错误须可见: {err}"
    );
    assert!(!skill_home.join("marketplace/acme").exists());
    assert_eq!(fs::read(&known).unwrap(), known_before);
    assert_eq!(fs::read(&intent).unwrap(), intent_before);
    assert!(!skill_home.join("installed_plugins.json").exists());
}

#[test]
fn cli_plugin_commands_corrupt_state_matrix_strict_then_retry_326() {
    for (case, filename, msg_needle) in [
        (
            "ledger",
            "installed_plugins.json",
            "installed_plugins.json strictly",
        ),
        (
            "intent",
            "installed_plugins_intent.json",
            "installed_plugins_intent.json strictly",
        ),
        (
            "known",
            "known_marketplaces.json",
            "known_marketplaces.json strictly",
        ),
    ] {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let skill_home = home.join("skill-home");
        fs::create_dir_all(&skill_home).unwrap();
        let url = build_relative_source_repo_with_plugins(
            &home.join("mp-a-src"),
            "mp-a",
            &[("alpha", "legacy content")],
        );
        add_marketplace(home, &skill_home, &url, "mp-a");
        let ledger = skill_home.join("installed_plugins.json");
        let intent = installed_plugins_intent_path(Some(&skill_home), None);
        let known = known_marketplaces_path(Some(&skill_home), None);
        let _ = fs::remove_file(&intent);
        let _ = fs::remove_file(&ledger);
        let known_valid = fs::read(&known).unwrap();
        let corrupt = b"{ definitely not valid json";
        let target = skill_home.join(filename);
        fs::write(&target, corrupt).unwrap();

        for args in [
            vec!["plugin", "list", "--json"],
            vec!["plugin", "info", "alpha@mp-a", "--json"],
            vec!["plugin", "install", "alpha@mp-a", "--json"],
            vec!["plugin", "enable", "alpha@mp-a", "--json"],
            vec!["plugin", "disable", "alpha@mp-a", "--json"],
            vec!["plugin", "uninstall", "alpha@mp-a", "--json"],
            vec!["plugin", "gc", "--json"],
        ] {
            let out = run_binary(home, &skill_home, &args);
            assert_eq!(
                out.status.code(),
                Some(1),
                "{case}/{args:?} 损坏状态应统一用户错退出: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let err = json_stdout(&out);
            assert!(
                err["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(msg_needle),
                "{case}/{args:?}: {err}"
            );
            assert_eq!(
                fs::read(&target).unwrap(),
                corrupt,
                "{case}/{args:?}: 损坏文件必须逐字节不变"
            );
            match case {
                "ledger" => {
                    assert!(!intent.exists(), "{case}/{args:?}: 不得写空 intent 标记");
                    assert_eq!(fs::read(&known).unwrap(), known_valid, "{case}/{args:?}");
                }
                "intent" => {
                    assert!(!ledger.exists(), "{case}/{args:?}: 不得写 ledger");
                    assert_eq!(fs::read(&known).unwrap(), known_valid, "{case}/{args:?}");
                }
                _ => {
                    assert!(!intent.exists(), "{case}/{args:?}: 不得写空 intent 标记");
                    assert!(!ledger.exists(), "{case}/{args:?}: 不得写 ledger");
                }
            }
            let names: Vec<String> = fs::read_dir(&skill_home)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
                "{case}/{args:?}: 不得产生 .corrupt-*.bak 备份: {names:?}"
            );
        }

        // 修复对应损坏文件后重试：命令恢复正常迁移/读取。
        match case {
            "ledger" => {
                let legacy = json!({
                    "version": 1,
                    "plugins": {
                        "alpha@mp-a": [{
                            "installPath": skill_home.join("marketplace/mp-a/plugins/alpha").display().to_string(),
                            "mcpServers": [],
                            "scope": "user"
                        }]
                    }
                });
                fs::write(&ledger, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();
                let out = run_binary(home, &skill_home, &["plugin", "list", "--json"]);
                assert_ok(&out, "ledger fixed: plugin list retry");
                let rows = skill_rows(&out);
                assert_eq!(rows.len(), 1, "{rows:?}");
                assert_eq!(rows[0]["id"], "alpha@mp-a", "{rows:?}");
                assert_eq!(rows[0]["enabled"], true, "{rows:?}");
                assert!(intent.exists(), "修复后重试迁移须落 intent");
                let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
                assert_ok(&out, "ledger fixed: skill list retry");
                assert_eq!(skill_rows(&out).len(), 1);
            }
            "intent" => {
                fs::write(&intent, r#"{"version":1,"installedPlugins":[]}"#).unwrap();
                let out = run_binary(home, &skill_home, &["plugin", "list", "--json"]);
                assert_ok(&out, "intent fixed: plugin list retry");
                assert!(skill_rows(&out).is_empty());
            }
            _ => {
                fs::write(&known, known_valid).unwrap();
                let out = run_binary(home, &skill_home, &["plugin", "list", "--json"]);
                assert_ok(&out, "known fixed: plugin list retry");
                assert!(skill_rows(&out).is_empty());
            }
        }
    }
}

fn snapshot_files(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
        if !dir.exists() {
            return;
        }
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// #326 九轮 🔴2：真实 `run` 启动遇 corrupt ledger：boot strict 保留损坏文件后，banner/completer
/// 不得再 loose 读取触发 `.corrupt-*` 改名/备份；skill home 文件集合与字节不变。
#[test]
fn cli_run_corrupt_ledger_banner_no_rename_no_backup_326() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let ledger = skill_home.join("installed_plugins.json");
    let corrupt = b"{ definitely not valid json";
    fs::write(&ledger, corrupt).unwrap();
    let before = snapshot_files(&skill_home);

    let out = run_binary(
        home,
        &skill_home,
        &["--no-color", "--url", "http://127.0.0.1:9", "run"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "corrupt ledger 不得使 run 致命退出; stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("A2C Computer"),
        "banner 应正常渲染（0 plugins 降级）: stdout={stdout}"
    );
    assert_eq!(
        snapshot_files(&skill_home),
        before,
        "run 启动后 skill home 文件集合/字节必须不变（无 .corrupt-* 备份）"
    );
    assert_eq!(fs::read(&ledger).unwrap(), corrupt);
}

/// #326 九轮 🔴1/🟡4：CLI marketplace dispatch 在 corrupt known + legacy ledger（无 intent）下，
/// 任何迁移/写盘之前 strict preflight 拦截：skill home 与 XDG config 文件集合/字节不变。
#[test]
fn cli_marketplace_dispatch_corrupt_known_legacy_home_file_set_unchanged_326() {
    use serde_json::json;
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let skill_home = home.join("skill-home");
    let xdg = home.join("xdg-config");
    fs::create_dir_all(&skill_home).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    let legacy_ledger = serde_json::to_string_pretty(&json!({
        "version": 1,
        "plugins": {
            "alpha@mp-a": [{
                "installPath": skill_home.join("marketplace/mp-a/plugins/alpha").display().to_string(),
                "mcpServers": [],
                "scope": "user"
            }]
        }
    }))
    .unwrap();
    fs::write(skill_home.join("installed_plugins.json"), &legacy_ledger).unwrap();
    let corrupt_known = b"{ definitely not valid json";
    fs::write(skill_home.join("known_marketplaces.json"), corrupt_known).unwrap();
    let skill_before = snapshot_files(&skill_home);
    let xdg_before = snapshot_files(&xdg);

    let out = run_binary(
        home,
        &skill_home,
        &["marketplace", "set", "mp-a", "auto-update=true", "--json"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "corrupt known must fail strict preflight/set: stdout={stdout} stderr={stderr}"
    );
    assert_eq!(snapshot_files(&skill_home), skill_before);
    assert_eq!(snapshot_files(&xdg), xdg_before);
    assert!(
        !skill_home.join("installed_plugins_intent.json").exists(),
        "preflight 失败不得落空 intent 标记"
    );
    assert_eq!(
        fs::read(skill_home.join("known_marketplaces.json")).unwrap(),
        corrupt_known
    );
    assert_eq!(
        fs::read(skill_home.join("installed_plugins.json")).unwrap(),
        legacy_ledger.as_bytes()
    );
    let names: Vec<String> = fs::read_dir(&skill_home)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| { !n.contains(".corrupt-") && !n.ends_with(".bak") && !n.ends_with(".lock") }),
        "{names:?}"
    );
}

/// #326 十轮 🟡12：corrupt known 下 marketplace set/remove/info 必须返回 strict/corrupt 用户错
/// （不是 unknown/not added），list 严格降级为空且仍退出 0；全程无 `.lock` 旁车/备份，文件字节不变。
#[test]
fn cli_marketplace_corrupt_known_commands_strict_errors_no_lock_326() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let known = skill_home.join("known_marketplaces.json");
    let corrupt = b"{ definitely not valid json";
    fs::write(&known, corrupt).unwrap();
    let before = snapshot_files(&skill_home);

    for (args, needle) in [
        (
            vec!["marketplace", "set", "acme", "auto-update=true", "--json"],
            "failed to update marketplace",
        ),
        (
            vec!["marketplace", "remove", "acme", "--json"],
            "failed to read known_marketplaces.json strictly",
        ),
        (
            vec!["marketplace", "info", "acme", "--json"],
            "failed to read known_marketplaces.json strictly",
        ),
    ] {
        let out = run_binary(home, &skill_home, &args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?}: corrupt known must fail strict: stdout={stdout} stderr={stderr}"
        );
        let err = json_stdout(&out);
        let message = err["error"].as_str().unwrap_or_default();
        assert!(
            message.contains(needle)
                && (message.contains("corrupt") || message.contains("known_marketplaces.json")),
            "{args:?}: error must identify strict/corrupt known state: {err}"
        );
        assert!(
            !message.contains("unknown marketplace") && !message.contains("not added"),
            "{args:?}: must not misreport corrupt state as unknown/not added: {err}"
        );
        assert_eq!(
            snapshot_files(&skill_home),
            before,
            "{args:?}: failed command must not write files/locks/backups"
        );
    }

    let out = run_binary(home, &skill_home, &["marketplace", "list", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "marketplace list must degrade to empty on corrupt known: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        json_stdout(&out),
        json!([]),
        "marketplace list corrupt known displays empty array (no rows)"
    );
    assert_eq!(snapshot_files(&skill_home), before);
    assert_eq!(fs::read(&known).unwrap(), corrupt);
    let names: Vec<String> = fs::read_dir(&skill_home)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["known_marketplaces.json".to_string()],
        "no .lock/.corrupt/.bak sidecars may be created"
    );
}
