//! #326 十二轮 🟡4/🟡3：真实 CLI `marketplace add --trust --json` 在 add 失败后撤销新增 trust 时若
//! revoke_trust 失败，告警必须写 stderr，stdout 仍是纯 JSON；且已有 trust 不被误撤。
#![cfg(feature = "cli")]

use std::fs::{self, OpenOptions};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::tempdir;

#[path = "common/cli_binary.rs"]
mod cli_binary;
use cli_binary::build_relative_source_repo;

#[test]
fn marketplace_add_json_stdout_pure_when_revoke_trust_fails_326() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let skill_home = dir.path().join("skill-home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&skill_home).unwrap();
    let repo = dir.path().join("repo");
    let url = build_relative_source_repo(&repo, "team-tools", "from test");

    // 预置同名不同源的 known 条目：add 通过 trust 钩子后会在 claim 处失败（触发 trust 撤销路径）。
    smcp_computer::settings::update_known_marketplaces(
        move |file| {
            file.account.marketplaces.insert(
                "team-tools".to_string(),
                smcp_computer::settings::KnownMarketplaceEntry {
                    source: json!({"type": "git", "url": "https://example.com/other.git"}),
                    manifest_name_baseline: Some("team-tools".to_string()),
                    extra: Default::default(),
                },
            );
        },
        Some(&skill_home),
        None,
    )
    .unwrap();

    // 持有 known_marketplaces 旁车锁：child 在 trust 写入后阻塞于 claim，测试得以在 revoke 前把
    // settings 改成损坏内容，确定性触发 revoke_trust 失败。
    let lock_path = skill_home.join("known_marketplaces.json.lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    let mut known_lock = fd_lock::RwLock::new(lock_file);
    let known_guard = known_lock.write().unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_smcp-computer"))
        .args(["marketplace", "add", &url, "--trust", "--json"])
        .current_dir(&home)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("xdg-config"))
        .env("A2C_SKILL_HOME", &skill_home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("smcp-computer binary runs");

    let settings_path = home.join("xdg-config/a2c/settings.json");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = fs::read_to_string(&settings_path) {
            if text.contains("team-tools") {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "trust hook did not write user settings before deadline; path={}",
            settings_path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // 损坏 settings → revoke_trust 将失败；然后释放 known 锁让 add 走到 claim 失败并触发 revive 告警。
    fs::write(&settings_path, b"{ not valid json").unwrap();
    drop(known_guard);

    let output = child.wait_with_output().expect("child output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "claim failure is user error; stdout={stdout} stderr={stderr}"
    );
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--json stdout must be pure JSON: {e}; stdout={stdout}"));
    assert!(parsed.get("error").is_some(), "stdout={stdout}");
    assert!(
        !stdout.contains("warning:"),
        "revoke warning must not pollute --json stdout: {stdout}"
    );
    assert!(
        stderr.contains("failed to revoke trust"),
        "revoke failure warning must go to stderr: {stderr}"
    );
}
