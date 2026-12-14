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
    // enabledPlugins 非对象 → 可见诊断（不静默吞错），skill list 空且 exit 0。
    fs::write(&settings, r#"{"enabledPlugins":[]}"#).unwrap();
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "malformed settings 不应崩溃");
    assert!(
        skill_rows(&out).is_empty(),
        "非法 enabledPlugins 视为空 map"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("settings.json") && stderr.contains("enabledPlugins"),
        "stderr 须有可见 settings 诊断: {stderr}"
    );

    // plugin list/info 同样可见诊断（不静默吞错）。
    let out = run_binary(home, &skill_home, &["plugin", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "plugin list 不应崩溃");
    assert!(
        skill_rows(&out).is_empty(),
        "enabledPlugins 非对象 → 视为未启用"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("settings.json") && stderr.contains("enabledPlugins"),
        "plugin list stderr 须有可见 settings 诊断: {stderr}"
    );
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "info", "alpha@mp-a", "--json"],
    );
    assert_eq!(out.status.code(), Some(0), "plugin info 不应崩溃");
    assert_eq!(json_stdout(&out)["enabled"], false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("settings.json") && stderr.contains("enabledPlugins"),
        "plugin info stderr 须有可见 settings 诊断: {stderr}"
    );

    // 整文件损坏 JSON → 同样有可见诊断。
    fs::write(&settings, "{not-json").unwrap();
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "corrupt settings 不应崩溃");
    assert!(skill_rows(&out).is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("settings.json"),
        "corrupt JSON 诊断须可见: {stderr}"
    );
}

#[test]
fn cli_skill_list_legacy_dual_install_priority_326() {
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
    // known 载入顺序 b → a → c（与迁移后 intent 顺序 a → b 相反；c 为 add-only），用于判别
    // priority 是否真正按 intent 顺序而非 known map 顺序。
    add_marketplace(home, &skill_home, &url_b, "mp-b");
    add_marketplace(home, &skill_home, &url_a, "mp-a");
    add_marketplace(home, &skill_home, &url_c, "mp-c");
    // 真实 legacy 双装：仅写 installed_plugins.json 双记录（mp-a 在前、mp-b 在后；与字母序一致，
    // 不依赖 JSON/IndexMap 保序实现），无 intent、无 enabledPlugins；首次 skill list 触发迁移。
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
        "迁移后的 intent 顺序优先（mp-a 先于 mp-b，与 known 载入序相反）: {rows:?}"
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
    // 迁移断言：intent 内容与顺序来自 legacy 账本记录，enabled 双方均为 true。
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
        "legacy 迁移须回填 intent 并保持账本记录顺序"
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
    let out = run_binary(
        home,
        &skill_home,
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
    assert!(skill_rows(&out).is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("flag settings") && stderr.contains("fail-closed"),
        "须输出 flag 路径不可用诊断: {stderr}"
    );
}

#[test]
fn cli_skill_list_unwritable_home_migration_failure_warns_326() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    // 模拟只读/不可写 home 下首次读取触发 v0.3.0 迁移失败：intent 锁路径为目录 → 迁移写失败。
    fs::create_dir_all(skill_home.join("installed_plugins_intent.json.lock")).unwrap();
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "迁移失败仅告警不得崩溃: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(skill_rows(&out).is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("迁移失败") || stderr.contains("migration failed"),
        "迁移失败须有可见告警: {stderr}"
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
