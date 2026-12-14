//! #326：mixed marketplace 下 `skill list/info` 仅展示 installed ∧ enabled plugin 且 source/path 正确；
//! `plugin install --version` 账本-only 契约（CLI help + 真实二进制安装内容不被版本切换）。
#![cfg(feature = "cli")]

use std::fs;
use std::process::Output;

use serde_json::{json, Value};
use tempfile::tempdir;

#[path = "common/cli_binary.rs"]
mod cli_binary;
use cli_binary::{build_relative_source_repo_with_plugins, git, json_stdout, run_binary};

fn assert_ok(output: &Output, what: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{what} 应成功; stdout={stdout} stderr={stderr}"
    );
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
    for (mp, url) in [("mp-a", &url_a), ("mp-b", &url_b)] {
        let out = run_binary(
            home,
            &skill_home,
            &[
                "marketplace",
                "add",
                url.as_str(),
                "--name",
                mp,
                "--trust",
                "--json",
            ],
        );
        assert_ok(&out, "marketplace add");
    }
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
    let rows = json_stdout(&out);
    let rows = rows.as_array().expect("skill list JSON array");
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

    // 启用状态变化：禁用 alpha 后 `skill list` 仅剩 beta。
    set_enabled_plugins(home, &[("alpha@mp-a", false)]);
    let out = run_binary(home, &skill_home, &["skill", "list", "--json"]);
    assert_ok(&out, "skill list after disable");
    let rows = json_stdout(&out);
    let rows = rows.as_array().expect("skill list JSON array");
    assert_eq!(rows.len(), 1, "禁用后 alpha 不应可见: {rows:?}");
    assert_eq!(rows[0]["name"], "beta:code-review", "{rows:?}");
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

    let out = run_binary(
        home,
        &skill_home,
        &[
            "marketplace",
            "add",
            url.as_str(),
            "--name",
            "acme",
            "--trust",
            "--json",
        ],
    );
    assert_ok(&out, "marketplace add");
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

    let ledger_text = fs::read_to_string(skill_home.join("installed_plugins.json")).unwrap();
    let ledger_body = ledger_text
        .lines()
        .skip_while(|line| line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let ledger: Value = serde_json::from_str(&ledger_body).unwrap();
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
}
