//! #245 / #253：settings 原始 JSON 的宽容读（`settings edit` 写后 WARN 专用）。
//!
//! **写路径全局约定（#253 / #292 / #323）**：**strict raw RMW** 落点（只改目标键、保留其余字段含未知键 /
//! 被校验过滤字段 / 非法兄弟条目；corrupt 或目标容器畸形 **fail-closed**，原文件逐字节不变）为点写
//! `settings::raw_write::update_raw_settings` 与实体级 `config::executor`（#292 起）；`settings edit`
//! （外部编辑器直接写文件）是显式例外。**整文档** `crud::save_config` 为整体替换语义（incoming 覆盖其余键），
//! 仅保留/回填 project `readRoots` 旧键（#323）；`migrate_config` 仍是唯一有损剔除路径。
//!
//! **A+（2026-11-03 用户拍板；#323 补齐整文档面）**：project scope 的 `readRoots` 写入期**保留 + WARN**，读面
//! trusted-scope-only 拒绝保持不动；本模块不再提供任何主动删除 `readRoots` 的助手。
//!
//! `config/executor.rs` 自 #292 起同样 A+ 对齐：project `readRoots` 保留 + WARN、显式写被忽略；目标容器
//! 畸形经 `raw_write` 容器 guard 批前 fail-closed（映射 `CorruptTarget`），corrupt root 语义不变。
//! `crud::save_config`（含 import/duplicate）与 `portability::export_config` 自 #323 起同口径：
//! 目标旧树权威回填/保留 + WARN；仅 `migrate_config` 仍走有损规范化剔除（实际剔除时发 dropped WARN）。
//!
//! 本模块的 [`read_raw_map`] 是**宽容读**（畸形 / 非对象按缺失处理），仅供 `settings edit` 写后
//! WARN 判断；**不得**用于写路径——写路径请用 `raw_write::read_strict_map`。

use std::path::Path;

use serde_json::{Map, Value};

/// 读取 settings 原始 JSON object（宽容读；`settings edit` 写后 WARN 专用）。
///
/// 缺失 → `None`；空文件 → `Some(空 map)`；畸形 JSON / 非对象 → `None`（按缺失处理，错误由
/// 加载 / 校验路径呈现）。
#[cfg_attr(not(feature = "cli"), allow(dead_code))]
pub(crate) fn read_raw_map(path: &Path) -> std::io::Result<Option<Map<String, Value>>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if text.trim().is_empty() {
        return Ok(Some(Map::new()));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        // 畸形 / 非对象：按缺失处理（既有容错姿态，错误由加载/校验路径呈现）。
        _ => Ok(None),
    }
}
