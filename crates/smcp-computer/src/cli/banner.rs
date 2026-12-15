/*!
* 文件名: banner.rs
* 作者: JQQ
* 创建日期: 2026/06/10
* 最后修改日期: 2026/06/10
* 版权: 2023 JQQ. All rights reserved.
* 依赖: console
* 描述: REPL 启动 banner（zero-state 引导 + 版本/协议/home）/ REPL startup banner.
*
* 对标 Python `a2c_smcp/computer/cli/banner.py`：触发条件 `installed plugins == 0 AND servers == 0`（marketplace
* 数量不计入）→ 引导框；否则一行摘要。Rust 版按 issue #54 在摘要/引导中并展示版本、协议版本、SKILL home 路径。
*/

use std::path::Path;

use console::style;

use crate::settings::scope::EnvMap;
use crate::settings::store::load_installed_plugins_strict_gc;

/// installed plugin 数（strict 只读；损坏不打断启动 → 0 且不触发 loose recovery 改名）/
/// installed-plugin count (strict read; corrupt → 0 without recovery rename)。
fn installed_plugin_count(home: &Path, env: Option<&EnvMap>) -> usize {
    match load_installed_plugins_strict_gc(Some(home), env) {
        Ok(file) => file.account.plugins.len(),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "banner: installed_plugins.json strict read failed; displaying 0 plugins"
            );
            0
        }
    }
}

/// zero-state（0 plugins AND 0 servers）→ 引导框；否则一行摘要 / zero-state box or one-line summary。
pub fn render_banner(
    server_count: usize,
    home: &Path,
    env: Option<&EnvMap>,
    version: &str,
    protocol_version: &str,
) {
    let plugins = installed_plugin_count(home, env);
    let coords = format!(
        "v{version} · proto {protocol_version} · home {}",
        home.display()
    );

    if plugins == 0 && server_count == 0 {
        println!(
            "{}",
            style("A2C Computer — ready (0 plugins, 0 servers)").bold()
        );
        println!("{}", style(&coords).dim());
        println!();
        println!("{}", style("Next steps:").bold());
        println!(
            "  • {}   add a SKILL marketplace",
            style("marketplace add <git-url>").cyan()
        );
        println!(
            "  • {}          add an MCP server",
            style("server add @<file>").cyan()
        );
        println!(
            "  • {}                        full command list",
            style("help").cyan()
        );
        return;
    }
    println!(
        "{}  ·  {plugins} plugins  ·  {server_count} servers  ·  {}",
        style("A2C Computer").bold(),
        style(&coords).dim()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// #326 九轮 🔴2：banner 读损坏 ledger 时 strict 降级 0、字节不变、不产生 `.corrupt-*` 备份。
    #[test]
    fn banner_corrupt_ledger_does_not_rename_or_backup_326() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let ledger = crate::settings::store::installed_plugins_path(Some(home), None);
        let corrupt = b"{ definitely not valid json";
        std::fs::write(&ledger, corrupt).unwrap();
        assert_eq!(installed_plugin_count(home, None), 0);
        assert_eq!(std::fs::read(&ledger).unwrap(), corrupt);
        let names: Vec<String> = std::fs::read_dir(home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "{names:?}"
        );
    }
}
