//! rust-sdk#308 验收：**真实 stdio** MCP provider（静态 `resources/list`、不发 `list_changed`）。
//!
//! 构造：`tests/static-skill-mcp-server`（仓库根）只声明 `resources.listChanged=false` 并返回固定
//! `skill://static/greeter`。验证协议 `conformance-tests.md` §4.4：
//! - eager 首装可见性（连接即发现，provider 无需发 `list_changed`）；
//! - 确认断开 → 文档化窗口后孤儿（`get_skills` 不可见）；
//! - stop→start 重连且仍声明 → 恢复。
//!
//! 需要 Node.js；沿用仓库既有约定 `#[ignore]`：
//! `cargo test -p smcp-computer --test mcp_skill_discovery_stdio --features cli -- --ignored`

use std::collections::HashMap;
use std::time::Duration;

use tempfile::TempDir;

use smcp_computer::computer::{Computer, SilentSession};
use smcp_computer::mcp_clients::model::{
    BundleId, MCPServerConfig, StdioServerConfig, StdioServerParameters,
};
async fn wait_until<F, Fut>(mut cond: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        if cond().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn static_server_path() -> String {
    format!(
        "{}/../../tests/static-skill-mcp-server/index.js",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn stdio(name: &str) -> MCPServerConfig {
    MCPServerConfig::Stdio(StdioServerConfig::new(
        name,
        StdioServerParameters {
            command: "node".to_string(),
            args: vec![static_server_path()],
            env: HashMap::new(),
            cwd: None,
        },
    ))
}

fn has_skill(skills: &[smcp::A2CSkillRef], name: &str) -> bool {
    skills.iter().any(|skill| skill.name == name)
}

#[tokio::test]
#[ignore] // 需要 Node.js 运行时
async fn static_stdio_skill_discovered_orphaned_and_restored() {
    let td = TempDir::new().unwrap();
    let computer = Computer::new("c", SilentSession::new("s"), None, None, false, false)
        .with_skill_home(td.path().join("skills"))
        .with_blob_cache_root(td.path().join("blob"))
        .with_config_dir(td.path().join("config"));
    computer.boot_up().await.unwrap();
    computer
        .add_or_update_server(stdio("static"))
        .await
        .unwrap();
    let bundle_id = BundleId::try_from("static").unwrap();
    let skill_name = "mcp:static:greeter";

    // §4.4 eager 首装可见性：provider 从不发 list_changed。
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(
        has_skill(&computer.get_skills().await, skill_name),
        "start 后必须自动发现真实 stdio provider 的 skill:// 技能"
    );

    // 确认断开 → 文档化窗口后不可见（文件保留）。
    computer.stop_mcp_client(&bundle_id).await.unwrap();
    assert!(
        wait_until(|| async { !has_skill(&computer.get_skills().await, skill_name) }).await,
        "stop 后技能必须从 get_skills 消失（孤儿）"
    );
    assert!(
        td.path()
            .join("skills/mcp/static/greeter/SKILL.md")
            .is_file(),
        "孤儿不做物理删除"
    );

    // §4.4 重连恢复孤儿。
    computer.start_mcp_client(&bundle_id).await.unwrap();
    assert!(
        has_skill(&computer.get_skills().await, skill_name),
        "stop→start 后必须恢复孤儿技能"
    );

    computer.shutdown().await.unwrap();
}
