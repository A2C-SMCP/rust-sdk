//! #314 settings 展示面脱敏集成测试（真实二进制）。
//!
//! 诊断行（stderr 警告 / boot 批准警告）中编码凭据形态的名字与路径必须 fail-closed；
//! `settings show` 的 stdout JSON 是文件内容查看器，保持原有形态（诊断不混入 JSON）。
//! 语义参照 python-sdk#313（PR #328）。
#![cfg(feature = "cli")]

#[path = "common/cli_binary.rs"]
mod cli_binary;

use std::fs;

use cli_binary::{json_stdout, run_binary};

fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout_of(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `settings show`：enabledPlugins / readRoots / extraKnownMarketplaces 三类编码凭据诊断均脱敏，
/// stdout 查看器保持 JSON、不混入占位符。
#[test]
fn settings_show_redacts_encoded_credentials_in_diagnostics_but_not_viewer_json() {
    let home = tempfile::tempdir().unwrap();
    let skill_home = tempfile::tempdir().unwrap();
    // run_binary 把 XDG_CONFIG_HOME 指向 `<home>/xdg-config`；user settings 落在 `<xdg>/a2c/`。
    let settings_dir = home.path().join("xdg-config").join("a2c");
    fs::create_dir_all(&settings_dir).unwrap();
    let settings = serde_json::json!({
        "enabledPlugins": {"alice%3Apw%40mp": true},
        "readRoots": ["team/alice%3Apw%40host/x"],
        "extraKnownMarketplaces": {
            "alice%3Apw%40mp": {"source": {"type": "git", "url": "git@github.com:team/skills.git"}}
        }
    });
    fs::write(settings_dir.join("settings.json"), settings.to_string()).unwrap();

    let output = run_binary(
        home.path(),
        skill_home.path(),
        &["settings", "show", "--scope", "user"],
    );
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout}; stderr={stderr}"
    );

    // 诊断行：三类 field 前缀保留，凭据形态整 token 占位，编码残留一律不得回显。
    for expected in ["enabledPlugins.", "readRoots[0]", "extraKnownMarketplaces."] {
        assert!(
            stderr.contains(expected),
            "诊断行缺 {expected:?}: stderr={stderr}"
        );
    }
    for needle in ["alice", "pw", "%"] {
        assert!(
            !stderr.contains(needle),
            "诊断行不得回显 {needle:?}: stderr={stderr}"
        );
    }

    // 查看器语义：stdout 仍是干净 JSON（诊断占位符不得混入），非法项已被校验过滤。
    let viewer = json_stdout(&output);
    assert!(
        viewer.get("enabledPlugins").is_some(),
        "viewer 应为 settings 对象: {viewer}"
    );
    assert!(
        !stdout.contains("<redacted-git-source>"),
        "查看器 JSON 不混入诊断占位符: {stdout}"
    );
}

/// `plugin gc`：手编 ledger 的孤儿 pid（无字面 `@` 的 query 尾 / 编码凭据）在真实二进制输出与
/// JSON 中脱敏（账本/意图均在隔离 SKILL home，keeper 保留）。
#[test]
fn plugin_gc_redacts_encoded_orphan_pids() {
    let home = tempfile::tempdir().unwrap();
    let skill_home = tempfile::tempdir().unwrap();
    let ledger = serde_json::json!({
        "version": 1,
        "plugins": {
            "keeper@acme": [{}],
            "host/repo?token=SECRET": [{}],
            "alice%3Apw%40host@acme": [{}]
        }
    });
    let intent = serde_json::json!({
        "version": 1,
        "installedPlugins": ["keeper@acme"]
    });
    let write_fixture = || {
        fs::write(
            skill_home.path().join("installed_plugins.json"),
            ledger.to_string(),
        )
        .unwrap();
        fs::write(
            skill_home.path().join("installed_plugins_intent.json"),
            intent.to_string(),
        )
        .unwrap();
    };

    write_fixture();
    let output = run_binary(home.path(), skill_home.path(), &["plugin", "gc"]);
    let combined = format!("{}{}", stdout_of(&output), stderr_of(&output));
    assert_eq!(output.status.code(), Some(0), "combined={combined}");
    assert!(
        combined.contains("<redacted-git-source>"),
        "combined={combined}"
    );
    for needle in ["SECRET", "%", "alice"] {
        assert!(
            !combined.contains(needle),
            "不得回显 {needle:?}: combined={combined}"
        );
    }

    write_fixture();
    let output = run_binary(home.path(), skill_home.path(), &["plugin", "gc", "--json"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout}; stderr={stderr}"
    );
    let json = json_stdout(&output);
    let removed = json["removed"].as_array().expect("removed array");
    assert!(
        removed.iter().any(|value| value == "<redacted-git-source>"),
        "{json}"
    );
    for needle in ["SECRET", "%", "alice"] {
        assert!(
            !stdout.contains(needle),
            "json 不得回显 {needle:?}: {stdout}"
        );
    }
}

/// `run --mcp-config`：mcp.json 非法 server / input 的编码凭据名字在 boot 警告中脱敏；
/// 干净声明名保持可读。
#[test]
fn run_reports_redacted_mcp_json_server_and_input_names() {
    let home = tempfile::tempdir().unwrap();
    let skill_home = tempfile::tempdir().unwrap();
    let mcp_path = home.path().join("mcp.json");
    let mcp = serde_json::json!({
        "servers": {
            "alice%3Apw%40host": {"type": "bogus"},
            "clean-server": {"type": "stdio", "server_parameters": {"command": "/bin/true"}}
        },
        "inputs": [{"id": "x%3Apw%40host"}]
    });
    fs::write(&mcp_path, mcp.to_string()).unwrap();

    let output = run_binary(
        home.path(),
        skill_home.path(),
        &["run", "--mcp-config", mcp_path.to_str().expect("utf8 path")],
    );
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    let combined = format!("{stdout}{stderr}");
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout}; stderr={stderr}"
    );

    // servers.<name> / inputs.<id> 的编码形态在错误行中脱敏。
    assert!(combined.contains("servers."), "combined={combined}");
    assert!(combined.contains("inputs."), "combined={combined}");
    for needle in ["alice", "x%3A", "%"] {
        assert!(
            !combined.contains(needle),
            "不得回显 {needle:?}: combined={combined}"
        );
    }
    // 干净声明名保持可读（防过度脱敏）。
    assert!(
        combined.contains("clean-server"),
        "干净 server 名应可读: combined={combined}"
    );
}
