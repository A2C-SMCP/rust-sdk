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
            // #319：编码 query 尾（仅查字面会漏）在真实 CLI sink 同样 fail-closed。
            "host/repo%3Ftoken%3DSECRET": [{}],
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
    for needle in ["SECRET", "%", "token", "alice"] {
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
    for needle in ["SECRET", "%", "token", "alice"] {
        assert!(
            !stdout.contains(needle),
            "json 不得回显 {needle:?}: {stdout}"
        );
    }
}

/// #319：boot 批准非 TTY skip 行（workspace mcp.json）的 server 名走名字漏斗：
/// 编码凭据 / `?`/`#` 尾整值占位，干净 kebab 逐字不变。
#[test]
fn boot_approval_skip_redacts_workspace_server_names() {
    let home = tempfile::tempdir().unwrap();
    let skill_home = tempfile::tempdir().unwrap();
    let tfrobot = home.path().join(".tfrobot");
    fs::create_dir_all(&tfrobot).unwrap();
    let mcp = serde_json::json!({
        "servers": {
            "alice%3Apw%40host": {"type": "stdio", "server_parameters": {"command": "/bin/true"}},
            "serve?token=SECRET": {"type": "stdio", "server_parameters": {"command": "/bin/true"}},
            "serve#frag=SECRET": {"type": "stdio", "server_parameters": {"command": "/bin/true"}},
            "clean-server": {"type": "stdio", "server_parameters": {"command": "/bin/true"}},
            // 非法定义：走 `⚠ mcp.json: {err:?}` 行（field 携 server 名），同属审批流程展示面。
            "invalid%3Ftoken%3DSECRET": {"type": "bogus"}
        },
        // 同一 `mcp.json:` 警告行也展示 inputs.<id>；query-tail 必须同漏斗。
        "inputs": [{"id": "input%3Ftoken%3DSECRET"}]
    });
    fs::write(tfrobot.join("mcp.json"), mcp.to_string()).unwrap();

    let output = run_binary(home.path(), skill_home.path(), &["run"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout}; stderr={stderr}"
    );

    // 非 TTY：四个合法 project server 全部 Pending → skip 行（进入对应 sink）。
    // 不断言全局行数（宿主 managed policy 可增减其它行）；只锁夹具对应行。
    // 注意：CLI 无 managed policy 注入接缝；本测试假设宿主 policy 不会把 fixture server 判为
    // Enabled/Disabled（否则 skip 行不出现）。
    let skip_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("skipped pending MCP server"))
        .collect();
    assert!(
        skip_lines
            .iter()
            .filter(|line| line.contains("\"<redacted-git-source>\""))
            .count()
            >= 3,
        "编码凭据 / query / fragment 尾应整值占位: stdout={stdout}"
    );
    assert!(
        skip_lines
            .iter()
            .any(|line| line.contains("\"clean-server\"")),
        "干净 kebab 名应逐字可读: stdout={stdout}"
    );
    // 非法 server / input 的 `mcp.json: {err:?}` 行：field/reason 同样不得回显原始名字。
    assert!(stdout.contains("mcp.json:"), "stdout={stdout}");
    assert!(
        stdout.contains("inputs.<redacted-git-source>"),
        "inputs.<id> 的 query 尾应走同一名字漏斗: stdout={stdout}"
    );
    for needle in ["alice", "%3A", "%40", "%3F", "token", "SECRET", "frag"] {
        assert!(
            !stdout.contains(needle),
            "stdout 不得回显 {needle:?}: {stdout}"
        );
    }
}

/// #319：bundled pending 非 TTY skip 行的来源名（plugin 提供的 display name）走名字漏斗；
/// `plugin_id` 保持可读。
#[test]
fn boot_approval_skip_redacts_bundled_server_names() {
    let home = tempfile::tempdir().unwrap();
    let skill_home = tempfile::tempdir().unwrap();
    let tfrobot = home.path().join(".tfrobot");
    fs::create_dir_all(&tfrobot).unwrap();
    fs::write(
        tfrobot.join("settings.json"),
        serde_json::json!({"enabledPlugins": {"audit@acme": true}}).to_string(),
    )
    .unwrap();
    // bundled 批准循环在 `resolved.servers.is_empty()` 时 early-return；`probe` 兼作正对照。
    fs::write(
        tfrobot.join("mcp.json"),
        serde_json::json!({
            "servers": {
                "probe": {"type": "stdio", "server_parameters": {"command": "/bin/true"}}
            }
        })
        .to_string(),
    )
    .unwrap();

    // #325：账本 installPath 契约要求落回 SKILL Home（路径守卫拒绝 Home 外/逃逸路径）。
    let install = skill_home.path().join("plugin-install");
    let servers_dir = install.join("mcp-servers");
    fs::create_dir_all(&servers_dir).unwrap();
    fs::write(
        servers_dir.join("alice%3Apw%40host.json"),
        serde_json::json!({
            "type": "stdio",
            "name": "alice%3Apw%40host",
            "server_parameters": {"command": "/bin/true"}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        skill_home.path().join("installed_plugins.json"),
        serde_json::json!({
            "version": 1,
            "plugins": {"audit@acme": [{"installPath": install.to_str().unwrap()}]}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        skill_home.path().join("installed_plugins_intent.json"),
        serde_json::json!({"version": 1, "installedPlugins": ["audit@acme"]}).to_string(),
    )
    .unwrap();

    let output = run_binary(home.path(), skill_home.path(), &["run"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout}; stderr={stderr}"
    );
    // 注意：CLI 无 managed policy 注入接缝；与既有 boot 审批测试一样，本测试假设宿主
    // 未配置企业 policy（否则 `enableAllProjectMcpServers` 可把 project server 判为 Enabled）。
    assert!(
        stdout.contains("skipped pending MCP server \"probe\""),
        "审批门必须执行（正对照）: stdout={stdout}"
    );
    assert!(
        stdout.contains(
            "skipped pending bundled MCP server \"<redacted-git-source>\" \
             (plugin audit@acme, project-origin, no TTY)"
        ),
        "bundled skip 行应脱敏: stdout={stdout}"
    );
    for needle in ["alice", "%3A", "%40"] {
        assert!(
            !stdout.contains(needle),
            "stdout 不得回显 {needle:?}: {stdout}"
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
