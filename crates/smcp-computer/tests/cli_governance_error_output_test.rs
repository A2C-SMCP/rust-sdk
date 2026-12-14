//! #325 四次复审 🟡6：真实 CLI 二进制输出接线断言——handler 实际 stdout JSON/文本（非仅纯 helper）。
//!
//! ① `marketplace remove --keep-plugins --json` 部分 prune 失败：退出码 1，JSON `error` 文案含 partial 信息；
//! ② `plugin uninstall` 独占外部 clone 删除失败：JSON `error == "plugin_install_path_removal_failed"`、
//!    消息脱敏（不回显凭据形态 installPath），文本模式同样脱敏；相邻 no-op（未安装）JSON `error == "error"`。
#![cfg(all(feature = "cli", unix))]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;

use serde_json::Map;
use tempfile::tempdir;

use smcp_computer::settings::store::{
    installed_plugins_path, known_marketplaces_path, load_known_marketplaces,
    update_installed_plugins, update_installed_plugins_intent,
};
use smcp_computer::settings::InstalledPluginRecord;

#[path = "common/cli_binary.rs"]
mod cli_binary;
use cli_binary::{build_relative_source_repo, json_stdout, run_binary};

/// 当前进程是否为 root（root 会绕过 0555 目录权限，使 chmod 注入的 IO 失败失效）。
fn running_as_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|s| s.trim() == "0")
}

fn seed_installed(skill_home: &Path, pid: &str, install_path: &Path) {
    let pid = pid.to_string();
    let install_path = install_path.to_string_lossy().into_owned();
    update_installed_plugins(
        |file| {
            file.account.plugins.insert(
                pid.clone(),
                vec![InstalledPluginRecord {
                    install_path: Some(install_path),
                    mcp_servers: Vec::new(),
                    extra: Map::new(),
                }],
            );
        },
        Some(skill_home),
        None,
    )
    .unwrap();
    let pid = pid.to_string();
    update_installed_plugins_intent(
        |file| {
            file.account.installed_plugins.insert(pid);
        },
        Some(skill_home),
        None,
    )
    .unwrap();
}

#[test]
fn marketplace_remove_partial_prune_keep_plugins_json_reports_partial_325() {
    if running_as_root() {
        eprintln!(
            "skipping marketplace_remove_partial_prune_keep_plugins_json_reports_partial_325: \
             root bypasses chmod 0555 IO-failure injection"
        );
        return;
    }
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let url = build_relative_source_repo(&home.join("repo"), "team-tools", "d");
    let add = run_binary(
        home,
        &skill_home,
        &["marketplace", "add", &url, "--trust", "--json"],
    );
    let add_stdout = String::from_utf8_lossy(&add.stdout);
    assert_eq!(
        add.status.code(),
        Some(0),
        "add failed: stdout={add_stdout} stderr={}",
        String::from_utf8_lossy(&add.stderr)
    );
    let clone = skill_home.join("marketplace/team-tools");
    assert!(clone.exists(), "add 应创建 clone");

    // 外部树内含不可写子目录 → clone 删除成功、外部树 remove_dir_all IO 失败（partial）。
    let locked = skill_home.join("marketplace/.plugins/team-tools/alpha");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("keep"), b"y").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

    let out = run_binary(
        home,
        &skill_home,
        &[
            "marketplace",
            "remove",
            "team-tools",
            "--keep-plugins",
            "--json",
        ],
    );
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "部分 prune 失败必须退出码 1; stdout={stdout} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_stdout(&out);
    let msg = v["error"].as_str().unwrap_or_default();
    assert!(
        msg.contains("partial removal"),
        "JSON 文案必须含 partial: {stdout}"
    );
    assert!(
        msg.contains("clone deleted and skills unregistered"),
        "JSON 文案须说明部分删除状态: {stdout}"
    );
    assert!(
        msg.contains("external plugin tree could not be deleted"),
        "JSON 文案须说明外部树失败: {stdout}"
    );
    assert!(
        msg.contains("marketplace ledger kept for retry"),
        "JSON 文案须说明账本保留: {stdout}"
    );
    assert!(
        !msg.contains("ledger and skills kept"),
        "部分失败不得声称 skills kept: {stdout}"
    );
    assert!(!clone.exists(), "clone 已删除");
    assert!(
        load_known_marketplaces(Some(&skill_home), None)
            .account
            .marketplaces
            .contains_key("team-tools"),
        "marketplace 账本保留"
    );
}

#[test]
fn plugin_uninstall_removal_failure_json_error_code_and_redaction_325() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    let ext_root = skill_home.join("marketplace/.plugins/acme/audit");
    fs::create_dir_all(ext_root.parent().unwrap()).unwrap();
    let outside = home.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep"), b"x").unwrap();
    symlink(&outside, &ext_root).unwrap();
    let install_path = ext_root.join("alice:pw@host/sub?token=SECRET");
    seed_installed(&skill_home, "audit@acme", &install_path);

    // JSON 模式：error_code + 消息脱敏 + exit 1。
    let out = run_binary(
        home,
        &skill_home,
        &["plugin", "uninstall", "audit@acme", "--json"],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "uninstall 失败必须退出码 1; stdout={stdout}"
    );
    let v = json_stdout(&out);
    assert_eq!(
        v["error"], "plugin_install_path_removal_failed",
        "JSON error_code 契约: {stdout}"
    );
    let msg = v["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("failed to remove exclusive plugin clone"),
        "消息须说明删除失败: {stdout}"
    );
    assert!(
        !msg.contains("SECRET") && !msg.contains("pw@host"),
        "JSON 消息不得回显凭据形态 installPath: {stdout}"
    );
    assert!(!stdout.contains("SECRET") && !stdout.contains("pw@host"));

    // 文本模式：同样脱敏、exit 1。
    let out_text = run_binary(home, &skill_home, &["plugin", "uninstall", "audit@acme"]);
    let text_out = String::from_utf8_lossy(&out_text.stdout);
    assert_eq!(out_text.status.code(), Some(1), "stdout={text_out}");
    assert!(
        text_out.contains("failed to remove exclusive plugin clone"),
        "文本模式错误文案: {text_out}"
    );
    assert!(
        !text_out.contains("SECRET") && !text_out.contains("pw@host"),
        "文本模式不得回显凭据形态 installPath: {text_out}"
    );

    // 相邻 no-op（未安装）→ error 回落 "error"（无专属 error_code），exit 1。
    let out_noop = run_binary(
        home,
        &skill_home,
        &["plugin", "uninstall", "ghost@acme", "--json"],
    );
    let noop_stdout = String::from_utf8_lossy(&out_noop.stdout);
    assert_eq!(out_noop.status.code(), Some(1), "stdout={noop_stdout}");
    let noop = json_stdout(&out_noop);
    assert_eq!(
        noop["error"], "error",
        "no-op 无专属 error_code: {noop_stdout}"
    );
    assert!(
        noop["message"]
            .as_str()
            .unwrap_or_default()
            .contains("not installed (no-op)"),
        "{noop_stdout}"
    );
}

/// #325 六次复审 🟡9：真实 CLI 二进制 `plugin gc` 遇损坏 `installed_plugins.json` 严格 fail-closed：
/// 非零退出、账本字节不变、无 `.corrupt`/`.bak` 备份、外部树与 SKILL 零清理。
#[test]
fn plugin_gc_corrupt_ledger_fails_closed_binary_325() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let ledger_path = installed_plugins_path(Some(&skill_home), None);
    let corrupt = b"{ definitely not valid json";
    fs::write(&ledger_path, corrupt).unwrap();
    let ext = skill_home.join("marketplace/.plugins/acme/audit");
    fs::create_dir_all(&ext).unwrap();
    fs::write(ext.join("keep"), b"x").unwrap();

    let out = run_binary(home, &skill_home, &["plugin", "gc", "--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "损坏账本必须非零退出; stdout={stdout} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(&ledger_path).unwrap(),
        corrupt,
        "损坏账本字节必须保持不变"
    );
    let names: Vec<String> = fs::read_dir(&skill_home)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| !n.contains("corrupt") && !n.ends_with(".bak")),
        "strict 读取不得生成损坏备份: {names:?}"
    );
    assert!(ext.join("keep").exists(), "不得清理外部树");
    assert!(
        !stdout.contains("\"removed\""),
        "失败不得输出清理结果: {stdout}"
    );
}

/// #325 七次复审 🔴4：真实 CLI 二进制 `plugin gc` 遇损坏 `known_marketplaces.json` 严格预读 fail-closed：
/// 非零退出、字节不变、无 `.corrupt` 备份、不触发迁移/registry loose 读/清理。
#[test]
fn plugin_gc_corrupt_known_marketplaces_fails_closed_binary_325() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let skill_home = home.join("skill-home");
    fs::create_dir_all(&skill_home).unwrap();
    let known_path = known_marketplaces_path(Some(&skill_home), None);
    let corrupt = b"{ definitely not valid known json";
    fs::write(&known_path, corrupt).unwrap();
    let ext = skill_home.join("marketplace/.plugins/acme/audit");
    fs::create_dir_all(&ext).unwrap();
    fs::write(ext.join("keep"), b"x").unwrap();

    let out = run_binary(home, &skill_home, &["plugin", "gc", "--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "损坏 known_marketplaces 必须非零退出; stdout={stdout} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(&known_path).unwrap(),
        corrupt,
        "损坏 known_marketplaces 字节必须保持不变"
    );
    let names: Vec<String> = fs::read_dir(&skill_home)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| !n.contains("corrupt") && !n.ends_with(".bak")),
        "strict 读取不得生成损坏备份: {names:?}"
    );
    assert!(
        !skill_home.join("installed_plugins_intent.json").exists(),
        "预读失败必须先于迁移，不得新建空 intent"
    );
    assert!(ext.join("keep").exists(), "不得清理外部树");
    assert!(
        !stdout.contains("\"removed\""),
        "失败不得输出清理结果: {stdout}"
    );
}
