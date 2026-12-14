//! #326 复审：REPL `plugin list/info` 消费 `Computer::config_env()` + `--settings` flag；公开库
//! `plugin_list`/`plugin_info` 不写宿主 stderr（诊断仅 tracing / CLI/REPL 呈现）。
#![cfg(feature = "cli")]

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use tempfile::tempdir;

#[path = "common/cli_binary.rs"]
mod cli_binary;

fn parse_jsonc(text: &str) -> Value {
    let body = text
        .lines()
        .skip_while(|line| line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("invalid JSONC: {e}: {text}"))
}

fn write_installed(skill_home: &Path, ids: &[&str]) {
    fs::create_dir_all(skill_home).unwrap();
    fs::write(
        skill_home.join("installed_plugins_intent.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "installedPlugins": ids,
        }))
        .unwrap(),
    )
    .unwrap();
    let mut plugins = serde_json::Map::new();
    for id in ids {
        let (plugin, mp) = id.split_once('@').unwrap();
        plugins.insert(
            (*id).to_string(),
            json!([{
                "installPath": skill_home.join("marketplace").join(mp).join("plugins").join(plugin).display().to_string(),
                "mcpServers": [],
                "scope": "user"
            }]),
        );
    }
    fs::write(
        skill_home.join("installed_plugins.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "plugins": plugins,
        }))
        .unwrap(),
    )
    .unwrap();
}

fn run_child_with_input(helper: &str, cwd: &Path, envs: &[(&str, String)], input: &str) -> Output {
    let exe = std::env::current_exe().expect("current test binary");
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        helper,
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .current_dir(cwd)
    // #326 五轮：子进程显式隔离——不继承宿主 HOME/XDG/A2C_SKILL_HOME；测试再用 envs 覆盖。
    .env_clear()
    .env("PATH", std::env::var("PATH").unwrap_or_default())
    .env("HOME", cwd.join(".isolated-home"))
    .env("XDG_CONFIG_HOME", cwd.join(".isolated-xdg"))
    .env("A2C_SKILL_HOME", cwd.join(".isolated-skill-home"))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn child test helper");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
        let _ = stdin.flush();
    }
    child.wait_with_output().expect("wait child test helper")
}

fn run_child(helper: &str, cwd: &Path, envs: &[(&str, String)]) -> Output {
    run_child_with_input(helper, cwd, envs, "")
}

fn extract_case(stdout: &str, case: &str) -> Value {
    let begin = format!("@@BEGIN:{case}@@");
    let end = format!("@@END:{case}@@");
    let after = stdout
        .split(&begin)
        .nth(1)
        .unwrap_or_else(|| panic!("missing {begin} in stdout:\n{stdout}"));
    let body = after
        .split(&end)
        .next()
        .unwrap_or_else(|| panic!("missing {end} in stdout:\n{stdout}"));
    serde_json::from_str(body.trim())
        .unwrap_or_else(|e| panic!("invalid JSON for {case}: {e}\nbody={body}\nstdout={stdout}"))
}

fn path_env_map(
    skill_home: &Path,
    injected_home: &Path,
    injected_xdg: &Path,
) -> smcp_computer::settings::scope::EnvMap {
    [
        (
            "HOME".to_string(),
            injected_home.to_string_lossy().into_owned(),
        ),
        (
            "XDG_CONFIG_HOME".to_string(),
            injected_xdg.to_string_lossy().into_owned(),
        ),
        (
            "A2C_SKILL_HOME".to_string(),
            skill_home.to_string_lossy().into_owned(),
        ),
        (
            "PATH".to_string(),
            std::env::var("PATH").unwrap_or_default(),
        ),
    ]
    .into_iter()
    .collect()
}

/// 子进程 helper：真实 REPL `dispatch_plugin` 路径（stdout 由父测试解析）。
#[tokio::test]
#[ignore]
async fn helper_repl_plugin_views_326() {
    use smcp_computer::cli::repl::dispatch_plugin;
    use smcp_computer::computer::{Computer, SilentSession};

    let skill_home = PathBuf::from(std::env::var("T326_SKILL_HOME").unwrap());
    let injected_home = PathBuf::from(std::env::var("T326_INJECTED_HOME").unwrap());
    let injected_xdg = PathBuf::from(std::env::var("T326_INJECTED_XDG").unwrap());
    let env = path_env_map(&skill_home, &injected_home, &injected_xdg);
    let comp = Computer::new(
        "c326replview",
        SilentSession::new("s"),
        None,
        None,
        false,
        false,
    )
    .with_skill_home(skill_home.clone())
    .with_config_env(env)
    .with_flag_settings_path("~/flag-settings.json")
    .with_blob_cache_root(skill_home.join("blob"));

    for (case, args) in [
        ("list", vec!["plugin", "list", "--available", "--json"]),
        ("info_alpha", vec!["plugin", "info", "alpha@mp-a", "--json"]),
        ("info_beta", vec!["plugin", "info", "beta@mp-a", "--json"]),
        ("info_gamma", vec!["plugin", "info", "gamma@mp-a", "--json"]),
    ] {
        println!("@@BEGIN:{case}@@");
        dispatch_plugin(&comp, &args).await;
        println!("@@END:{case}@@");
    }
}

/// 子进程 helper：公开库 `plugin_list`/`plugin_info` 的 stderr 契约。
#[tokio::test]
#[ignore]
async fn helper_plugin_library_stderr_326() {
    use smcp_computer::cli::commands::plugin::{plugin_info, plugin_list};

    let skill_home = PathBuf::from(std::env::var("T326_SKILL_HOME").unwrap());
    let injected_home = PathBuf::from(std::env::var("T326_INJECTED_HOME").unwrap());
    let injected_xdg = PathBuf::from(std::env::var("T326_INJECTED_XDG").unwrap());
    let proj = PathBuf::from(std::env::var("T326_PROJ").unwrap());
    let env = path_env_map(&skill_home, &injected_home, &injected_xdg);
    let c1 = plugin_list(&skill_home, Some(&env), Some(&proj), true, true);
    let c2 = plugin_info(&skill_home, Some(&env), "alpha@mp-a", Some(&proj), true);
    println!("@@LIB_CODES:{c1}:{c2}@@");
}

/// 子进程 helper：真实 REPL install/enable/disable/uninstall 的 user-scope env 同源。
#[tokio::test]
#[ignore]
async fn helper_repl_plugin_env_326() {
    use smcp_computer::cli::repl::dispatch_plugin;
    use smcp_computer::computer::{Computer, SilentSession};

    let skill_home = PathBuf::from(std::env::var("T326_SKILL_HOME").unwrap());
    let injected_home = PathBuf::from(std::env::var("T326_INJECTED_HOME").unwrap());
    let injected_xdg = PathBuf::from(std::env::var("T326_INJECTED_XDG").unwrap());
    let env = path_env_map(&skill_home, &injected_home, &injected_xdg);
    let comp = Computer::new(
        "c326replenv",
        SilentSession::new("s"),
        None,
        None,
        false,
        false,
    )
    .with_skill_home(skill_home.clone())
    .with_config_env(env)
    .with_blob_cache_root(skill_home.join("blob"));

    dispatch_plugin(&comp, &["plugin", "install", "alpha@acme", "--json"]).await;
    dispatch_plugin(&comp, &["plugin", "enable", "alpha@acme", "--json"]).await;
    // #326 六轮：正向断言 enable 写入 true（disable 之前快照到父测试可读路径）。
    if let Ok(snapshot) = std::env::var("T326_ENABLE_SNAPSHOT") {
        let settings = injected_xdg.join("a2c/settings.json");
        fs::copy(&settings, snapshot).expect("snapshot enabled settings");
    }
    dispatch_plugin(&comp, &["plugin", "disable", "alpha@acme", "--json"]).await;
    dispatch_plugin(&comp, &["plugin", "install", "beta@acme", "--json"]).await;
    dispatch_plugin(&comp, &["plugin", "enable", "beta@acme", "--json"]).await;
    dispatch_plugin(&comp, &["plugin", "uninstall", "beta@acme", "--json"]).await;
    println!("@@REPL_ENV_DONE@@");
}

#[test]
fn repl_plugin_list_info_uses_config_env_and_flag_326() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let skill_home = root.join("skill-home");
    let injected_home = root.join("injected-home");
    let injected_xdg = root.join("injected-xdg");
    let ambient_home = root.join("ambient-home");
    let ambient_xdg = root.join("ambient-xdg");
    let proj = root.join("proj");
    for d in [
        &skill_home,
        &injected_home,
        &injected_xdg,
        &ambient_home,
        &ambient_xdg,
        &proj,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    let ids = ["alpha@mp-a", "beta@mp-a", "gamma@mp-a"];
    write_installed(&skill_home, &ids);

    // 注入 user 层：alpha=false, beta=true, gamma=true。
    let injected_settings = injected_xdg.join("a2c/settings.json");
    fs::create_dir_all(injected_settings.parent().unwrap()).unwrap();
    fs::write(
        &injected_settings,
        serde_json::to_string(&json!({
            "enabledPlugins": {
                "alpha@mp-a": false,
                "beta@mp-a": true,
                "gamma@mp-a": true
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // flag 层（`~/flag-settings.json` 经 with_config_env 的 HOME 归一）：alpha=true, beta=false；
    // gamma 缺席 → 必须来自注入 user 层（证明 config_env 真传入 list/info）。
    fs::write(
        injected_home.join("flag-settings.json"),
        serde_json::to_string(&json!({
            "enabledPlugins": {
                "alpha@mp-a": true,
                "beta@mp-a": false
            }
        }))
        .unwrap(),
    )
    .unwrap();
    // 环境层（ambient）空：若 REPL 回归传 env=None，gamma 会变 false。
    let ambient_settings = ambient_xdg.join("a2c/settings.json");
    fs::create_dir_all(ambient_settings.parent().unwrap()).unwrap();
    fs::write(&ambient_settings, "{}").unwrap();

    let envs = [
        ("T326_SKILL_HOME", skill_home.to_string_lossy().into_owned()),
        (
            "T326_INJECTED_HOME",
            injected_home.to_string_lossy().into_owned(),
        ),
        (
            "T326_INJECTED_XDG",
            injected_xdg.to_string_lossy().into_owned(),
        ),
        ("HOME", ambient_home.to_string_lossy().into_owned()),
        (
            "XDG_CONFIG_HOME",
            ambient_xdg.to_string_lossy().into_owned(),
        ),
        (
            "A2C_SKILL_HOME",
            root.join("ambient-skill-home")
                .to_string_lossy()
                .into_owned(),
        ),
    ];
    let out = run_child("helper_repl_plugin_views_326", &proj, &envs);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child failed: stdout={stdout}\nstderr={stderr}"
    );

    let list = extract_case(&stdout, "list");
    let rows = list.as_array().expect("list JSON array");
    assert_eq!(rows.len(), 3, "{rows:?}");
    let enabled_of = |id: &str| -> bool {
        rows.iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("missing row {id}: {rows:?}"))["enabled"]
            .as_bool()
            .unwrap()
    };
    assert!(
        enabled_of("alpha@mp-a"),
        "flag=true 覆盖 user=false: {rows:?}"
    );
    assert!(
        !enabled_of("beta@mp-a"),
        "flag=false 覆盖 user=true: {rows:?}"
    );
    assert!(
        enabled_of("gamma@mp-a"),
        "注入 config_env user=true 必须生效（ambient 不应被读）: {rows:?}"
    );

    for (case, expected) in [
        ("info_alpha", true),
        ("info_beta", false),
        ("info_gamma", true),
    ] {
        let info = extract_case(&stdout, case);
        assert_eq!(
            info["enabled"],
            json!(expected),
            "{case} 必须与 list 一致（config_env + flag）: {info}"
        );
    }
}

#[test]
fn plugin_library_display_wrappers_do_not_write_stderr_326() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let skill_home = root.join("skill-home");
    let injected_home = root.join("injected-home");
    let injected_xdg = root.join("injected-xdg");
    let proj = root.join("proj");
    let ambient_home = root.join("ambient-home");
    let ambient_xdg = root.join("ambient-xdg");
    for d in [
        &skill_home,
        &injected_home,
        &injected_xdg,
        &proj,
        &ambient_home,
        &ambient_xdg,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    write_installed(&skill_home, &["alpha@mp-a"]);
    // 注入 env 的畸形 settings（校验错误）——旧实现公开 wrapper 直接 eprintln 诊断；enabled 视为空。
    let settings = injected_xdg.join("a2c/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(&settings, r#"{"enabledPlugins":[]}"#).unwrap();
    // 子进程 ambient HOME/XDG 放相反状态（enabled=true）：断言注入 env 的 malformed settings 生效
    // （输出 enabled=false），而非误读 ambient。
    let ambient_settings = ambient_xdg.join("a2c/settings.json");
    fs::create_dir_all(ambient_settings.parent().unwrap()).unwrap();
    fs::write(
        &ambient_settings,
        r#"{"enabledPlugins":{"alpha@mp-a":true}}"#,
    )
    .unwrap();

    let envs = [
        ("T326_SKILL_HOME", skill_home.to_string_lossy().into_owned()),
        (
            "T326_INJECTED_HOME",
            injected_home.to_string_lossy().into_owned(),
        ),
        (
            "T326_INJECTED_XDG",
            injected_xdg.to_string_lossy().into_owned(),
        ),
        ("T326_PROJ", proj.to_string_lossy().into_owned()),
        ("HOME", ambient_home.to_string_lossy().into_owned()),
        (
            "XDG_CONFIG_HOME",
            ambient_xdg.to_string_lossy().into_owned(),
        ),
        (
            "A2C_SKILL_HOME",
            root.join("ambient-skill-home")
                .to_string_lossy()
                .into_owned(),
        ),
    ];
    let out = run_child("helper_plugin_library_stderr_326", &proj, &envs);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child failed: stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("@@LIB_CODES:0:0@@"),
        "public wrappers 应返回 EXIT_OK: stdout={stdout}"
    );
    assert!(
        stdout.contains("\"enabled\": false") && !stdout.contains("\"enabled\": true"),
        "注入 env 的 malformed settings 必须生效（enabled=false，不读 ambient true）: {stdout}"
    );
    assert!(
        !stderr.contains("settings.json"),
        "公开库 wrapper 不得向宿主 stderr 输出 settings 诊断: {stderr}"
    );
    assert!(
        stderr.trim().is_empty(),
        "公开库 wrapper 的 stderr 契约必须为空: {stderr}"
    );
}

#[test]
fn repl_plugin_user_scope_writes_use_injected_config_env_326() {
    use smcp_computer::settings::store::update_known_marketplaces;
    use smcp_computer::settings::KnownMarketplaceEntry;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let skill_home = root.join("skill-home");
    let injected_home = root.join("injected-home");
    let injected_xdg = root.join("injected-xdg");
    let ambient_home = root.join("ambient-home");
    let ambient_xdg = root.join("ambient-xdg");
    let proj = root.join("proj");
    for d in [
        &skill_home,
        &injected_home,
        &injected_xdg,
        &ambient_home,
        &ambient_xdg,
        &proj,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    let url = cli_binary::build_relative_source_repo_with_plugins(
        &root.join("repo"),
        "acme",
        &[("alpha", "from alpha"), ("beta", "from beta")],
    );
    update_known_marketplaces(
        move |f| {
            f.account.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    manifest_name_baseline: Some("acme".to_string()),
                    source: json!({"type": "git", "url": url}),
                    extra: serde_json::Map::new(),
                },
            );
        },
        Some(&skill_home),
        None,
    )
    .unwrap();

    let enable_snapshot = root.join("enabled-before-disable.json");
    let envs = [
        ("T326_SKILL_HOME", skill_home.to_string_lossy().into_owned()),
        (
            "T326_INJECTED_HOME",
            injected_home.to_string_lossy().into_owned(),
        ),
        (
            "T326_INJECTED_XDG",
            injected_xdg.to_string_lossy().into_owned(),
        ),
        (
            "T326_ENABLE_SNAPSHOT",
            enable_snapshot.to_string_lossy().into_owned(),
        ),
        ("HOME", ambient_home.to_string_lossy().into_owned()),
        (
            "XDG_CONFIG_HOME",
            ambient_xdg.to_string_lossy().into_owned(),
        ),
        (
            "A2C_SKILL_HOME",
            root.join("ambient-skill-home")
                .to_string_lossy()
                .into_owned(),
        ),
    ];
    let out = run_child("helper_repl_plugin_env_326", &proj, &envs);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child failed: stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("@@REPL_ENV_DONE@@"), "{stdout}");
    // enable 正向写入 true（注入 env）。
    let enabled_snapshot: Value =
        serde_json::from_str(&fs::read_to_string(&enable_snapshot).unwrap()).unwrap();
    assert_eq!(
        enabled_snapshot["enabledPlugins"]["alpha@acme"],
        json!(true),
        "enable 须向注入 env user settings 写 true: {enabled_snapshot}"
    );

    // 注入 user settings：alpha 经 disable 写为 false；beta 经 uninstall 清键。
    let injected_settings = injected_xdg.join("a2c/settings.json");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(&injected_settings).unwrap_or_else(|e| {
            panic!("注入 env user settings 未写入: {e}; stdout={stdout} stderr={stderr}")
        }))
        .unwrap();
    assert_eq!(
        settings["enabledPlugins"]["alpha@acme"],
        json!(false),
        "disable 须写注入 XDG user settings: {settings}"
    );
    assert!(
        settings["enabledPlugins"].get("beta@acme").is_none(),
        "uninstall 须清注入 XDG user settings 的 enabled 键: {settings}"
    );
    // ambient 不得被写（HOME/XDG 均无文件）。
    assert!(
        !ambient_xdg.join("a2c/settings.json").exists(),
        "ambient XDG 不得被写入（env 同源）"
    );
    assert!(
        !ambient_home.join(".config/a2c/settings.json").exists(),
        "ambient HOME 不得被写入（env 同源）"
    );
    assert!(
        fs::read_dir(&ambient_xdg).unwrap().next().is_none()
            && fs::read_dir(&ambient_home).unwrap().next().is_none(),
        "ambient HOME/XDG 目录应保持空（无宿主写入）"
    );
    // 安装/卸载落 skill_home：alpha 仍在 intent/ledger；beta 已卸载。
    let ledger =
        parse_jsonc(&fs::read_to_string(skill_home.join("installed_plugins.json")).unwrap());
    assert!(ledger["plugins"].get("alpha@acme").is_some(), "{ledger}");
    assert!(ledger["plugins"].get("beta@acme").is_none(), "{ledger}");
    let intent =
        parse_jsonc(&fs::read_to_string(skill_home.join("installed_plugins_intent.json")).unwrap());
    assert!(
        intent["installedPlugins"]
            .as_array()
            .unwrap()
            .contains(&json!("alpha@acme")),
        "{intent}"
    );
    assert!(
        !intent["installedPlugins"]
            .as_array()
            .unwrap()
            .contains(&json!("beta@acme")),
        "{intent}"
    );
}

/// 子进程 helper：REPL marketplace remove 在注入 env 下 revoke trust + 保护注入环境 server。
#[tokio::test]
#[ignore]
async fn helper_repl_marketplace_remove_env_326() {
    use smcp_computer::cli::repl::{dispatch_marketplace, dispatch_plugin};
    use smcp_computer::computer::{Computer, SilentSession};
    use smcp_computer::mcp_clients::model::MCPServerConfig;

    let skill_home = PathBuf::from(std::env::var("T326_SKILL_HOME").unwrap());
    let injected_home = PathBuf::from(std::env::var("T326_INJECTED_HOME").unwrap());
    let injected_xdg = PathBuf::from(std::env::var("T326_INJECTED_XDG").unwrap());
    let config_dir = PathBuf::from(std::env::var("T326_CONFIG_DIR").unwrap());
    let state_out = PathBuf::from(std::env::var("T326_STATE_OUT").unwrap());
    let env = path_env_map(&skill_home, &injected_home, &injected_xdg);
    let comp = Computer::new(
        "c326replmpenv",
        SilentSession::new("s"),
        None,
        None,
        false,
        false,
    )
    .with_skill_home(skill_home.clone())
    .with_config_dir(config_dir)
    .with_config_env(env)
    .with_blob_cache_root(skill_home.join("blob"));

    // 用户 server（注入 env user mcp.json 声明同名 shared）与 plugin bundled server 同 bundle_id；
    // marketplace remove 级联卸载时不得把它当可回收依赖停摘。
    let cfg: MCPServerConfig = serde_json::from_value(json!({
        "type": "stdio",
        "name": "shared",
        "server_parameters": {"command": "node"}
    }))
    .unwrap();
    comp.mount_server(cfg).await.unwrap();

    dispatch_plugin(&comp, &["plugin", "install", "alpha@acme", "--json"]).await;
    dispatch_marketplace(&comp, &["marketplace", "remove", "acme", "--json"]).await;
    let servers: Vec<String> = comp
        .list_mcp_servers()
        .await
        .iter()
        .map(|c| c.name().to_string())
        .collect();
    fs::write(
        &state_out,
        serde_json::to_string(&json!({"servers": servers})).unwrap(),
    )
    .unwrap();
    println!("@@REPL_MP_ENV_DONE@@");
}

#[test]
fn repl_marketplace_remove_uses_config_env_and_protects_injected_server_326() {
    use smcp_computer::settings::store::update_known_marketplaces;
    use smcp_computer::settings::KnownMarketplaceEntry;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let skill_home = root.join("skill-home");
    let injected_home = root.join("injected-home");
    let injected_xdg = root.join("injected-xdg");
    let ambient_home = root.join("ambient-home");
    let ambient_xdg = root.join("ambient-xdg");
    let proj = root.join("proj");
    let config_dir = root.join("config");
    for d in [
        &skill_home,
        &injected_home,
        &injected_xdg,
        &ambient_home,
        &ambient_xdg,
        &proj,
        &config_dir,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    let repo = root.join("repo");
    let url = cli_binary::build_relative_source_repo_with_plugins(
        &repo,
        "acme",
        &[("alpha", "from alpha")],
    );
    let server_dir = repo.join("plugins/alpha/mcp-servers");
    fs::create_dir_all(&server_dir).unwrap();
    fs::write(
        server_dir.join("shared.json"),
        r#"{"type":"stdio","name":"shared","server_parameters":{"command":"node"}}"#,
    )
    .unwrap();
    cli_binary::git(&["add", "-A"], &repo);
    cli_binary::git(&["commit", "-qm", "add bundled server"], &repo);

    update_known_marketplaces(
        move |f| {
            f.account.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    manifest_name_baseline: Some("acme".to_string()),
                    source: json!({"type": "git", "url": url}),
                    extra: serde_json::Map::new(),
                },
            );
        },
        Some(&skill_home),
        None,
    )
    .unwrap();
    // 注入 env 声明同 bundle_id 用户 server + trustedMarketplaces（供 remove revoke 写）。
    let injected_mcp = injected_xdg.join("a2c/mcp.json");
    fs::create_dir_all(injected_mcp.parent().unwrap()).unwrap();
    fs::write(
        &injected_mcp,
        serde_json::to_string_pretty(&json!({
            "servers": {
                "shared": {
                    "type": "stdio",
                    "server_parameters": {"command": "node"}
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let injected_settings = injected_xdg.join("a2c/settings.json");
    fs::write(
        &injected_settings,
        serde_json::to_string_pretty(&json!({
            "trustedMarketplaces": ["acme"]
        }))
        .unwrap(),
    )
    .unwrap();
    let state_out = root.join("repl-mp-state.json");
    let envs = [
        ("T326_SKILL_HOME", skill_home.to_string_lossy().into_owned()),
        (
            "T326_INJECTED_HOME",
            injected_home.to_string_lossy().into_owned(),
        ),
        (
            "T326_INJECTED_XDG",
            injected_xdg.to_string_lossy().into_owned(),
        ),
        ("T326_CONFIG_DIR", config_dir.to_string_lossy().into_owned()),
        ("T326_STATE_OUT", state_out.to_string_lossy().into_owned()),
        ("HOME", ambient_home.to_string_lossy().into_owned()),
        (
            "XDG_CONFIG_HOME",
            ambient_xdg.to_string_lossy().into_owned(),
        ),
        (
            "A2C_SKILL_HOME",
            root.join("ambient-skill-home")
                .to_string_lossy()
                .into_owned(),
        ),
    ];
    let out = run_child_with_input(
        "helper_repl_marketplace_remove_env_326",
        &proj,
        &envs,
        "y\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child failed: stdout={stdout}\nstderr={stderr}"
    );
    assert!(stdout.contains("@@REPL_MP_ENV_DONE@@"), "{stdout}");
    let state: Value = serde_json::from_str(&fs::read_to_string(&state_out).unwrap()).unwrap();
    assert!(
        state["servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "shared"),
        "注入 env 声明的用户 server 不得被误停摘: {state}"
    );
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(&injected_settings).unwrap()).unwrap();
    assert_eq!(
        settings["trustedMarketplaces"],
        json!([]),
        "remove 须写注入 XDG settings 撤销 trust: {settings}"
    );
    assert!(
        !ambient_xdg.join("a2c/settings.json").exists()
            && !ambient_home.join(".config/a2c/settings.json").exists(),
        "ambient HOME/XDG 不得被写"
    );
}

/// 子进程 helper：真实 REPL `dispatch_settings` 使用注入 config_env（set/show/get）。
#[tokio::test]
#[ignore]
async fn helper_repl_settings_env_326() {
    use smcp_computer::cli::repl::dispatch_settings;
    use smcp_computer::computer::{Computer, SilentSession};

    let skill_home = PathBuf::from(std::env::var("T326_SKILL_HOME").unwrap());
    let injected_home = PathBuf::from(std::env::var("T326_INJECTED_HOME").unwrap());
    let injected_xdg = PathBuf::from(std::env::var("T326_INJECTED_XDG").unwrap());
    let env = path_env_map(&skill_home, &injected_home, &injected_xdg);
    let comp = Computer::new(
        "c326replsettings",
        SilentSession::new("s"),
        None,
        None,
        false,
        false,
    )
    .with_skill_home(skill_home.clone())
    .with_config_env(env)
    .with_blob_cache_root(skill_home.join("blob"));

    println!("@@BEGIN:set@@");
    dispatch_settings(
        &comp,
        &[
            "settings",
            "set",
            "enabledPlugins.alpha@mp",
            "true",
            "--json",
        ],
        None,
    );
    println!("@@END:set@@");
    println!("@@BEGIN:show@@");
    dispatch_settings(
        &comp,
        &["settings", "show", "--scope", "user", "--json"],
        None,
    );
    println!("@@END:show@@");
    println!("@@BEGIN:get@@");
    dispatch_settings(
        &comp,
        &[
            "settings",
            "get",
            "enabledPlugins.alpha@mp",
            "--scope",
            "user",
            "--json",
        ],
        None,
    );
    println!("@@END:get@@");
}

#[test]
fn repl_settings_uses_injected_config_env_326() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let skill_home = root.join("skill-home");
    let injected_home = root.join("injected-home");
    let injected_xdg = root.join("injected-xdg");
    let ambient_home = root.join("ambient-home");
    let ambient_xdg = root.join("ambient-xdg");
    let proj = root.join("proj");
    for d in [
        &skill_home,
        &injected_home,
        &injected_xdg,
        &ambient_home,
        &ambient_xdg,
        &proj,
    ] {
        fs::create_dir_all(d).unwrap();
    }
    // ambient 放相反值：若 REPL settings 回归传 env=None，show/get 会读到 false。
    let ambient_settings = ambient_xdg.join("a2c/settings.json");
    fs::create_dir_all(ambient_settings.parent().unwrap()).unwrap();
    let ambient_raw = r#"{"enabledPlugins":{"alpha@mp":false}}"#;
    fs::write(&ambient_settings, ambient_raw).unwrap();

    let envs = [
        ("T326_SKILL_HOME", skill_home.to_string_lossy().into_owned()),
        (
            "T326_INJECTED_HOME",
            injected_home.to_string_lossy().into_owned(),
        ),
        (
            "T326_INJECTED_XDG",
            injected_xdg.to_string_lossy().into_owned(),
        ),
        ("HOME", ambient_home.to_string_lossy().into_owned()),
        (
            "XDG_CONFIG_HOME",
            ambient_xdg.to_string_lossy().into_owned(),
        ),
        (
            "A2C_SKILL_HOME",
            root.join("ambient-skill-home")
                .to_string_lossy()
                .into_owned(),
        ),
    ];
    let out = run_child("helper_repl_settings_env_326", &proj, &envs);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child failed: stdout={stdout}\nstderr={stderr}"
    );
    let case_window = |case: &str| -> &str {
        let begin = format!("@@BEGIN:{case}@@");
        let end = format!("@@END:{case}@@");
        let after = stdout
            .split(&begin)
            .nth(1)
            .unwrap_or_else(|| panic!("missing {begin}: {stdout}"));
        after
            .split(&end)
            .next()
            .unwrap_or_else(|| panic!("missing {end}: {stdout}"))
    };
    for case in ["show", "get"] {
        let body = case_window(case);
        assert!(
            body.contains("alpha@mp") && body.contains("true") && !body.contains("false"),
            "{case} 必须读取注入 config_env 的 true（非 ambient false）: {body}"
        );
    }
    let injected_settings = injected_xdg.join("a2c/settings.json");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(&injected_settings).unwrap_or_else(|e| {
            panic!("set 须写注入 XDG settings: {e}; stdout={stdout} stderr={stderr}")
        }))
        .unwrap();
    // `settings set <key>` 将点路径作为写入键（与既有 raw RMW 语义一致）。
    assert_eq!(
        settings["enabledPlugins.alpha@mp"],
        json!(true),
        "{settings}"
    );
    assert_eq!(
        fs::read_to_string(&ambient_settings).unwrap(),
        ambient_raw,
        "ambient settings 不得被写"
    );
    assert!(
        !ambient_home.join(".config/a2c/settings.json").exists(),
        "ambient HOME 不得被写"
    );
}
