/*!
* 文件名: store.rs
* 作者: JQQ
* 创建日期: 2026/06/04
* 最后修改日期: 2026/06/04
* 版权: 2023 JQQ. All rights reserved.
* 依赖: fd-lock, chrono, serde_json, smcp::utils::{atomic_io,path}, settings::reconciler, skills::{home,staging}
* 描述: 治理层物化文件 store —— 原子写 + 文件锁 + JSONC 损坏恢复 + .bak 备份。
*       Governance-layer materialized-file store (atomic write + file lock + JSONC corruption recovery).
*/

//! 物化层文件 store：原子写 + 文件锁 + 损坏恢复。
//!
//! 对标 Python 治理层资产 `a2c_smcp/computer/settings/store.py`（v0.2.1）。
//! SDK 设计 / Design: python-sdk `docs/design-0.2.1-cli-marketplace-ux.md` §6.1（known_marketplaces.json）/
//! §6.2（installed_plugins.json）/ §6.3（原子写 + 锁 + 恢复）。
//!
//! 本模块是物化层（CLI 自动维护、**不可手编**）的持久化 I/O 底座，供 [`reconcile`] / installer（#69）/
//! marketplace CLI（#48）调用。承载两个文件：`known_marketplaces.json` 与 `installed_plugins.json`；二者
//! **带 `version` 字段**（区别于无 version 的 settings.json 意图层，见 [`schema`]）。
//!
//! 三条「优于 Claude Code 现状」的可靠性保证 / Three reliability guarantees:
//! - **原子写**：唯一临时文件 + `fsync` + atomic rename（经 UTIL-03 [`atomic_write_text`]）——进程中途死不留
//!   半截 JSON。
//! - **文件锁**：旁车 `<path>.lock` 排他锁（[`fd_lock`]，unix `flock` / win32 `LockFileEx`）防同用户多实例
//!   撕裂；非阻塞 try + 指数退避，仍拿不到 → 抛 [`SettingsStoreError::Lock`]（fail-fast，**绝不无锁写**）。
//!   读-改-写须用 [`update_known_marketplaces`] / [`update_installed_plugins`]（单把锁内 RMW），**不可**在持锁
//!   上下文内再调 `save_*`（同进程二次 flock 会 WouldBlock → 退避耗尽报错）。
//! - **损坏恢复**：load 失败先把损坏文件 `os.rename` 备份为 `.corrupt-<ts>.bak` **再**降级空配置（不丢用户
//!   数据、不静默永久覆盖）。
//!
//! 写保护：物化文件顶端写一行 JSONC 注释 [`WRITE_PROTECTION_HEADER`]；读时容错剥离前导 `//` 行再解析。
//! 发现手编痕迹（version 不符 / 未知顶层键）→ WARN + 用 in-memory 解析、下次 save 重写覆盖。
//!
//! DRY：账本记录类型（[`KnownMarketplaceEntry`] / [`KnownMarketplaces`] / [`InstalledPluginRecord`](crate::settings::reconciler::InstalledPluginRecord) /
//! [`InstalledPlugins`]）复用 [`reconciler`] 已定义者（`#[serde(flatten)] extra` 已对全部字段保真 round-trip）；
//! 本模块仅新增带 `version` 的 `*File` 信封 + 持久化 I/O。
//!
//! 接缝实现 / Seam impl：[`FileSkillGovernanceStore`] 实现 [`SkillGovernanceStore`] 与 staging 的
//! [`KnownMarketplaceRecorder`]（同一对象经 [`as_recorder`](SkillGovernanceStore::as_recorder) 两用），闭合
//! #57 reconciler 留下的存储接缝；真实注入（含 #68 INT-01 接线）由集成层承担。
//!
//! 同步阻塞约定 / Sync-blocking note：文件锁退避用 [`std::thread::sleep`]（非 async），遵守 [`reconcile`] /
//! [`stage_marketplace_skills`] 文档化的同步 `file_lock` 阻塞约束；单用户场景争用罕见，退避窗口短。
//!
//! [`reconcile`]: crate::settings::reconciler::reconcile
//! [`stage_marketplace_skills`]: crate::skills::staging::stage_marketplace_skills
//! [`schema`]: crate::settings::schema
//! [`reconciler`]: crate::settings::reconciler
//! [`atomic_write_text`]: smcp::utils::atomic_io::atomic_write_text

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::IndexSet;
use serde::Serialize;
use serde_json::{Map, Value};

use smcp::utils::atomic_io::atomic_write_text;
use smcp::utils::path::normalize_lexical;

use crate::settings::reconciler::{
    InstalledPlugins, InstalledPluginsIntent, KnownMarketplaceEntry, KnownMarketplaces,
    SkillGovernanceStore,
};
use crate::settings::schema::{is_valid_enabled_plugin_key, split_enabled_plugin_key};
use crate::settings::scope::EnvMap;
use crate::skills::home::resolve_skill_home;
use crate::skills::staging::{KnownMarketplaceRecord, KnownMarketplaceRecorder};

// ===========================================================================
// 常量 / Constants
// ===========================================================================
/// 物化文件顶端写保护注释（JSONC 单行；读时被 `strip_jsonc_header` 剥离）/ Write-protection header line。
pub const WRITE_PROTECTION_HEADER: &str =
    "// Maintained automatically by a2c-computer. DO NOT EDIT.";

/// 物化文件 schema 版本（区别于无 version 的 settings.json 意图层）/ Materialized-file schema version。
pub const MATERIALIZED_VERSION: u32 = 1;

/// `known_marketplaces.json` 文件名 / filename。
pub const KNOWN_MARKETPLACES_FILENAME: &str = "known_marketplaces.json";
/// `installed_plugins.json` 文件名 / filename。
pub const INSTALLED_PLUGINS_FILENAME: &str = "installed_plugins.json";
/// `installed_plugins_intent.json` 文件名（v0.3.0 全局安装意图，权威）/ install-intent filename。
pub const INSTALLED_PLUGINS_INTENT_FILENAME: &str = "installed_plugins_intent.json";

/// 文件锁退避重试次数（指数退避）/ default lock backoff retry count。
pub const DEFAULT_LOCK_RETRIES: u32 = 10;
/// 文件锁退避起始延迟 / lock backoff base delay。
pub const DEFAULT_LOCK_BACKOFF_BASE: Duration = Duration::from_millis(50);
/// 文件锁退避封顶延迟 / lock backoff cap。
pub const DEFAULT_LOCK_BACKOFF_MAX: Duration = Duration::from_millis(1000);

// ===========================================================================
// 错误 / Error
// ===========================================================================
/// store 读写错误 / store read-write errors。
///
/// `load_*` **不**返回错误（缺失 / 损坏均降级空配置）；`save_*` / `update_*` 在锁不可得或 I/O 失败时返回。
#[derive(Debug, thiserror::Error)]
pub enum SettingsStoreError {
    /// 退避重试后仍无法获取文件锁（fail-fast，绝不无锁写）/ lock unavailable after backoff。
    #[error("could not acquire settings store lock {} after {retries} retries", .path.display())]
    Lock {
        /// 旁车锁文件路径 / sidecar lock path。
        path: PathBuf,
        /// 已重试次数 / retries attempted。
        retries: u32,
    },
    /// 物化文件 I/O 失败（原子写 / 目录创建）/ materialized-file I/O failure。
    #[error("settings store I/O error on {}: {source}", .path.display())]
    Io {
        /// 出错路径 / offending path。
        path: PathBuf,
        /// 底层 I/O 错误 / underlying error。
        #[source]
        source: io::Error,
    },
}

impl SettingsStoreError {
    fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

// ===========================================================================
// 物化文件信封（带 version；复用 reconciler 账本类型）/ Materialized-file envelopes
// ===========================================================================
fn default_materialized_version() -> u32 {
    MATERIALIZED_VERSION
}

/// `known_marketplaces.json` 整文件结构（§6.1）/ the full known_marketplaces.json shape。
///
/// `version` 信封 + 复用 [`KnownMarketplaces`]（`marketplaces` 经 `#[serde(flatten)]` 与 `version` 同层）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct KnownMarketplacesFile {
    /// 物化 schema 版本 / materialized schema version。
    #[serde(default = "default_materialized_version")]
    pub version: u32,
    /// `name → entry`（保物化顺序）/ the marketplace ledger（复用 reconciler 类型）。
    #[serde(flatten)]
    pub account: KnownMarketplaces,
}

/// `installed_plugins.json` 整文件结构（§6.2）/ the full installed_plugins.json shape。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InstalledPluginsFile {
    /// 物化 schema 版本 / materialized schema version。
    #[serde(default = "default_materialized_version")]
    pub version: u32,
    /// `pid → 安装记录列表`（保物化顺序）/ the install ledger（复用 reconciler 类型）。
    #[serde(flatten)]
    pub account: InstalledPlugins,
}

/// 空的 `known_marketplaces` 物化结构 / an empty known_marketplaces file。
pub fn empty_known_marketplaces() -> KnownMarketplacesFile {
    KnownMarketplacesFile {
        version: MATERIALIZED_VERSION,
        account: KnownMarketplaces::default(),
    }
}

/// 空的 `installed_plugins` 物化结构 / an empty installed_plugins file。
pub fn empty_installed_plugins() -> InstalledPluginsFile {
    InstalledPluginsFile {
        version: MATERIALIZED_VERSION,
        account: InstalledPlugins::default(),
    }
}

/// `installed_plugins_intent.json` 整文件结构（v0.3.0，§2.4 全局安装意图）/ the install-intent file shape。
///
/// `version` 信封 + [`InstalledPluginsIntent`]（`installedPlugins` 经 `#[serde(flatten)]` 与 `version` 同层）。
/// 与账本 `installed_plugins.json` **同为物化族**（SKILL Home、带写保护头 + version），但语义是**权威意图**、
/// 非派生缓存：删账本可从本文件重建，删本文件才真丢安装集。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InstalledPluginsIntentFile {
    /// 物化 schema 版本 / materialized schema version。
    #[serde(default = "default_materialized_version")]
    pub version: u32,
    /// 全局安装意图集合 / the global install intent（复用 reconciler 类型）。
    #[serde(flatten)]
    pub account: InstalledPluginsIntent,
}

/// 空的 `installed_plugins_intent` 物化结构 / an empty install-intent file。
pub fn empty_installed_plugins_intent() -> InstalledPluginsIntentFile {
    InstalledPluginsIntentFile {
        version: MATERIALIZED_VERSION,
        account: InstalledPluginsIntent::default(),
    }
}

// ===========================================================================
// 原子写 JSON / Atomic JSON write
// ===========================================================================
/// 原子写 JSON（可选 JSONC 顶部写保护注释）/ Atomic JSON write with an optional JSONC header line。
///
/// 2 空格缩进、保留非 ASCII、末尾补换行；`header`（形如 `// ...`）写在首行，与 [`read_jsonc_with_recovery`]
/// 的前导 `//` 剥离对称。落盘经 UTIL-03 [`atomic_write_text`]（唯一临时文件 + `fsync` + 原子 rename）。
fn atomic_write_json<T: Serialize>(path: &Path, value: &T, header: Option<&str>) -> io::Result<()> {
    let body = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let text = match header {
        Some(h) => format!("{h}\n{body}\n"),
        None => format!("{body}\n"),
    };
    atomic_write_text(path, &text)
}

// ===========================================================================
// 文件锁（旁车 .lock，跨平台 fd-lock）/ File lock (sidecar .lock, cross-platform)
// ===========================================================================
/// 旁车锁文件路径 `<path>.lock` / the sidecar lock path。
///
/// 锁加在**旁车** `.lock` 而非数据文件本身——数据文件每次写都被原子 rename 换掉，持有其 inode 上的锁会随
/// rename 失效。
fn lock_sidecar_path(data_path: &Path) -> PathBuf {
    let name = data_path
        .file_name()
        .map(|n| n.to_owned())
        .unwrap_or_default();
    let mut lock_name = name;
    lock_name.push(".lock");
    match data_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(lock_name),
        _ => PathBuf::from(lock_name),
    }
}

/// 持 `<data_path>.lock` 旁车排他锁执行 `work`（§6.3）/ Run `work` while holding the sidecar lock。
///
/// 被占时按**指数退避**重试 `retries` 次（每次 WARN，延迟封顶 `backoff_max`）；仍拿不到 → 返回
/// [`SettingsStoreError::Lock`]（fail-fast，绝不无锁写）。`work` 在持锁期间执行，返回后锁释放。
pub(crate) fn with_file_lock<T>(
    data_path: &Path,
    retries: u32,
    backoff_base: Duration,
    backoff_max: Duration,
    work: impl FnOnce() -> T,
) -> Result<T, SettingsStoreError> {
    let lock_path = lock_sidecar_path(data_path);
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| SettingsStoreError::io(&lock_path, e))?;
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| SettingsStoreError::io(&lock_path, e))?;
    let mut lock = fd_lock::RwLock::new(file);

    let mut delay = backoff_base;
    for attempt in 0..=retries {
        match lock.try_write() {
            Ok(_guard) => return Ok(work()), // 持锁执行；_guard 存活至 return，随后释放
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if attempt >= retries {
                    return Err(SettingsStoreError::Lock {
                        path: lock_path,
                        retries,
                    });
                }
                tracing::warn!(
                    lock = %lock_path.display(),
                    attempt = attempt + 1,
                    retries,
                    delay_ms = delay.as_millis() as u64,
                    "settings store lock busy, backing off"
                );
                std::thread::sleep(delay);
                delay = (delay * 2).min(backoff_max);
            }
            Err(e) => return Err(SettingsStoreError::io(&lock_path, e)),
        }
    }
    Err(SettingsStoreError::Lock {
        path: lock_path,
        retries,
    })
}

// ===========================================================================
// JSONC 读取 + 损坏恢复 / JSONC read + corruption recovery
// ===========================================================================
/// 剥离**前导**整行 `//` 注释（写保护头）与前导空行 / Strip the leading `//` header + blank lines。
///
/// 仅处理文件顶部连续的整行注释 / 空行，遇首个内容行即停——不是通用 JSONC（不处理行尾 `//`、块注释、
/// 字符串内 `//`），够用且对数据零误伤。
fn strip_jsonc_header(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut idx = 0;
    for line in &lines {
        let stripped = line.trim_start();
        if stripped.is_empty() || stripped.starts_with("//") {
            idx += 1;
        } else {
            break;
        }
    }
    lines[idx..].join("\n")
}

/// 当前 UTC 时间戳（紧凑、文件名安全）/ a filesystem-safe UTC timestamp for backup names。
fn backup_timestamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%S%6fZ").to_string()
}

/// 把损坏文件**移走**为 `<name>.corrupt-<ts>.bak`（§6.3）/ Move a corrupt file aside to a `.bak`。
///
/// 用原子 rename 整体移动（保留损坏内容到 `.bak`），原路径腾空——下次 save 重建全新文件，损坏数据不被静默
/// 永久覆盖。备份本身失败仅记 ERROR、返回 `None`（不阻断降级）。
fn backup_corrupt(path: &Path) -> Option<PathBuf> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let backup = path.with_file_name(format!("{name}.corrupt-{}.bak", backup_timestamp()));
    match std::fs::rename(path, &backup) {
        Ok(()) => {
            tracing::warn!(
                path = %path.display(),
                backup = %backup.display(),
                "corrupt materialized file backed up, degrading to empty config"
            );
            Some(backup)
        }
        Err(e) => {
            tracing::error!(
                path = %path.display(),
                backup = %backup.display(),
                error = %e,
                "failed to back up corrupt materialized file"
            );
            None
        }
    }
}

/// 读取 JSONC 物化文件（容错前导 `//` 头）**严格只读**：损坏 → Err，不改名/不备份。
///
/// 供迁移预检使用：现有 [`read_jsonc_with_recovery`] 会在损坏时 `backup_corrupt`（写入），
/// 破坏「冲突/损坏时零写入」的保证。
fn read_jsonc_strict(path: &Path) -> Result<Option<Map<String, Value>>, SettingsStoreError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SettingsStoreError::io(path, e)),
    };
    match serde_json::from_str::<Value>(&strip_jsonc_header(&raw)) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(SettingsStoreError::io(
            path,
            io::Error::new(io::ErrorKind::InvalidData, "root is not an object"),
        )),
        Err(e) => Err(SettingsStoreError::io(
            path,
            io::Error::new(io::ErrorKind::InvalidData, format!("corrupt JSON: {e}")),
        )),
    }
}

/// 读取 JSONC 物化文件（容错前导 `//` 头）+ 损坏恢复 / Read a JSONC materialized file with recovery。
///
/// - 文件缺失 → `None`（调用方按空配置处理）。
/// - I/O 读取错误 → `None`、**不**备份（文件可能仍完好、只是暂时不可读）。
/// - JSON 解析失败 / 根非对象（损坏）→ 备份 `.corrupt-<ts>.bak` **再**返回 `None`（§6.3）。
/// - 成功 → 原始对象 map（version / shape 校验交给上层 `coerce_*`）。
fn read_jsonc_with_recovery(path: &Path) -> Option<Map<String, Value>> {
    if !path.exists() {
        return None;
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "materialized file unreadable (kept on disk)");
            return None;
        }
    };
    match serde_json::from_str::<Value>(&strip_jsonc_header(&raw)) {
        Ok(Value::Object(map)) => Some(map),
        Ok(_) => {
            tracing::warn!(path = %path.display(), "materialized file root is not an object, backing up before degrade");
            backup_corrupt(path);
            None
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "materialized file corrupt, backing up before degrade");
            backup_corrupt(path);
            None
        }
    }
}

// ===========================================================================
// 路径解析 / Path resolution（基于 $A2C_SKILL_HOME）
// ===========================================================================
fn resolve_home(home: Option<&Path>, env: Option<&EnvMap>) -> PathBuf {
    home.map(Path::to_path_buf)
        .unwrap_or_else(|| resolve_skill_home(env))
}

/// `$A2C_SKILL_HOME/known_marketplaces.json` 路径 / Path to known_marketplaces.json。
pub fn known_marketplaces_path(home: Option<&Path>, env: Option<&EnvMap>) -> PathBuf {
    resolve_home(home, env).join(KNOWN_MARKETPLACES_FILENAME)
}

/// `$A2C_SKILL_HOME/installed_plugins.json` 路径 / Path to installed_plugins.json。
pub fn installed_plugins_path(home: Option<&Path>, env: Option<&EnvMap>) -> PathBuf {
    resolve_home(home, env).join(INSTALLED_PLUGINS_FILENAME)
}

/// `$A2C_SKILL_HOME/installed_plugins_intent.json` 路径 / Path to installed_plugins_intent.json。
pub fn installed_plugins_intent_path(home: Option<&Path>, env: Option<&EnvMap>) -> PathBuf {
    resolve_home(home, env).join(INSTALLED_PLUGINS_INTENT_FILENAME)
}

// ===========================================================================
// 手编痕迹容错 / Hand-edit tolerance（§6.3：WARN + in-memory + 下次 save 重写）
// ===========================================================================
/// 检测手编痕迹（version 不符 / 未知顶层键）并 WARN（不阻断、不丢已知字段）/ Warn on hand-edit traces。
fn warn_hand_edit(
    path: &Path,
    version: Option<&Value>,
    known_keys: &[&str],
    data: &Map<String, Value>,
) {
    let v = version.and_then(Value::as_u64);
    if v != Some(u64::from(MATERIALIZED_VERSION)) {
        tracing::warn!(
            path = %path.display(),
            version = ?version,
            expected = MATERIALIZED_VERSION,
            "materialized file has unexpected version; using in-memory, will rewrite on next save"
        );
    }
    let unknown: Vec<&String> = data
        .keys()
        .filter(|k| !known_keys.contains(&k.as_str()))
        .collect();
    if !unknown.is_empty() {
        tracing::warn!(
            path = %path.display(),
            keys = ?unknown,
            "materialized file has unexpected top-level keys (hand-edited?); ignoring them"
        );
    }
}

/// 把读到的对象 map 规整为 [`KnownMarketplacesFile`]（容错 + 手编 WARN）/ Coerce to the typed shape。
fn coerce_known_marketplaces(data: &Map<String, Value>, path: &Path) -> KnownMarketplacesFile {
    warn_hand_edit(
        path,
        data.get("version"),
        &["version", "marketplaces"],
        data,
    );
    let account = match data.get("marketplaces") {
        Some(Value::Object(_)) => serde_json::from_value::<KnownMarketplaces>(serde_json::json!({
            "marketplaces": data.get("marketplaces").cloned().unwrap_or(Value::Null)
        }))
        .unwrap_or_default(),
        Some(Value::Null) | None => KnownMarketplaces::default(),
        Some(_) => {
            tracing::warn!(path = %path.display(), "field 'marketplaces' is not an object; treating as empty");
            KnownMarketplaces::default()
        }
    };
    KnownMarketplacesFile {
        version: MATERIALIZED_VERSION,
        account,
    }
}

/// 把读到的对象 map 规整为 [`InstalledPluginsFile`]（容错 + 手编 WARN）/ Coerce to the typed shape。
fn coerce_installed_plugins(data: &Map<String, Value>, path: &Path) -> InstalledPluginsFile {
    warn_hand_edit(path, data.get("version"), &["version", "plugins"], data);
    let account = match data.get("plugins") {
        Some(Value::Object(_)) => serde_json::from_value::<InstalledPlugins>(serde_json::json!({
            "plugins": data.get("plugins").cloned().unwrap_or(Value::Null)
        }))
        .unwrap_or_default(),
        Some(Value::Null) | None => InstalledPlugins::default(),
        Some(_) => {
            tracing::warn!(path = %path.display(), "field 'plugins' is not an object; treating as empty");
            InstalledPlugins::default()
        }
    };
    InstalledPluginsFile {
        version: MATERIALIZED_VERSION,
        account,
    }
}

/// 把读到的对象 map 规整为 [`InstalledPluginsIntentFile`]（容错 + 手编 WARN + 丢非法 plugin id）/ Coerce。
fn coerce_installed_plugins_intent(
    data: &Map<String, Value>,
    path: &Path,
) -> InstalledPluginsIntentFile {
    warn_hand_edit(
        path,
        data.get("version"),
        &["version", "installedPlugins"],
        data,
    );
    let mut set: IndexSet<String> = IndexSet::new();
    match data.get("installedPlugins") {
        Some(Value::Array(arr)) => {
            for v in arr {
                match v.as_str() {
                    Some(s) if is_valid_enabled_plugin_key(s) => {
                        set.insert(s.to_string());
                    }
                    Some(s) => tracing::warn!(
                        path = %path.display(),
                        id = %s,
                        "installed_plugins_intent: dropping invalid plugin id (expect '<plugin>@<marketplace>')"
                    ),
                    None => tracing::warn!(
                        path = %path.display(),
                        "installed_plugins_intent: dropping non-string entry in 'installedPlugins'"
                    ),
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => tracing::warn!(
            path = %path.display(),
            "field 'installedPlugins' is not an array; treating as empty"
        ),
    }
    InstalledPluginsIntentFile {
        version: MATERIALIZED_VERSION,
        account: InstalledPluginsIntent {
            installed_plugins: set,
        },
    }
}

// ===========================================================================
// 严格只读规整（迁移预检用；结构损坏 → Err，不静默降级）/ Strict coercion
// ===========================================================================
/// 存储层接受的 plugin id：no-`@` 视为 local-only 透传；含 `@` 必须是合法 `<plugin>@<marketplace>`。
fn is_acceptable_stored_plugin_id(pid: &str) -> bool {
    if pid.is_empty() {
        false
    } else if pid.contains('@') {
        is_valid_enabled_plugin_key(pid)
    } else {
        true
    }
}

fn strict_coerce_err(path: &Path, reason: impl Into<String>) -> SettingsStoreError {
    SettingsStoreError::io(
        path,
        io::Error::new(io::ErrorKind::InvalidData, reason.into()),
    )
}

fn coerce_known_marketplaces_strict(
    data: &Map<String, Value>,
    path: &Path,
) -> Result<KnownMarketplacesFile, SettingsStoreError> {
    let account = match data.get("marketplaces") {
        Some(Value::Object(map)) => {
            let mut marketplaces = indexmap::IndexMap::new();
            for (name, value) in map {
                let display = crate::settings::redaction::untrusted_name_for_display(name);
                let entry: KnownMarketplaceEntry =
                    serde_json::from_value(value.clone()).map_err(|_| {
                        strict_coerce_err(
                            path,
                            format!("marketplaces entry {display:?} is invalid"),
                        )
                    })?;
                marketplaces.insert(name.clone(), entry);
            }
            KnownMarketplaces { marketplaces }
        }
        Some(Value::Null) | None => KnownMarketplaces::default(),
        Some(_) => {
            return Err(strict_coerce_err(
                path,
                "field 'marketplaces' is not an object",
            ))
        }
    };
    Ok(KnownMarketplacesFile {
        version: MATERIALIZED_VERSION,
        account,
    })
}

fn coerce_installed_plugins_strict_with_key_policy(
    data: &Map<String, Value>,
    path: &Path,
    validate_keys: bool,
) -> Result<InstalledPluginsFile, SettingsStoreError> {
    let account = match data.get("plugins") {
        Some(Value::Object(map)) => {
            let mut plugins = indexmap::IndexMap::new();
            for (pid, value) in map {
                if validate_keys && !is_acceptable_stored_plugin_id(pid) {
                    let display = crate::settings::redaction::untrusted_name_for_display(pid);
                    return Err(strict_coerce_err(
                        path,
                        format!("plugins key {display:?} is not a valid plugin id"),
                    ));
                }
                let display = crate::settings::redaction::untrusted_name_for_display(pid);
                let records: Vec<crate::settings::reconciler::InstalledPluginRecord> =
                    serde_json::from_value(value.clone()).map_err(|_| {
                        strict_coerce_err(path, format!("plugins entry {display:?} is invalid"))
                    })?;
                plugins.insert(pid.clone(), records);
            }
            InstalledPlugins { plugins }
        }
        Some(Value::Null) | None => InstalledPlugins::default(),
        Some(_) => return Err(strict_coerce_err(path, "field 'plugins' is not an object")),
    };
    Ok(InstalledPluginsFile {
        version: MATERIALIZED_VERSION,
        account,
    })
}

fn coerce_installed_plugins_strict(
    data: &Map<String, Value>,
    path: &Path,
) -> Result<InstalledPluginsFile, SettingsStoreError> {
    coerce_installed_plugins_strict_with_key_policy(data, path, true)
}

/// gc 运行期严格读取的规整：JSON/结构/记录类型严格（损坏 → Err、不改名备份，**整文件 fail-closed**，
/// 不逐 key 跳过畸形记录值），但**不**校验 pid key 合法性——手编 ledger 的凭据形态/编码 orphan pid
/// 必须可被列出并脱敏清理（#314）；迁移预检仍使用严格 key 校验的 [`coerce_installed_plugins_strict`]。
fn coerce_installed_plugins_strict_gc(
    data: &Map<String, Value>,
    path: &Path,
) -> Result<InstalledPluginsFile, SettingsStoreError> {
    coerce_installed_plugins_strict_with_key_policy(data, path, false)
}

fn coerce_installed_plugins_intent_strict(
    data: &Map<String, Value>,
    path: &Path,
) -> Result<InstalledPluginsIntentFile, SettingsStoreError> {
    let mut set: IndexSet<String> = IndexSet::new();
    match data.get("installedPlugins") {
        Some(Value::Array(arr)) => {
            for value in arr {
                let Some(pid) = value.as_str() else {
                    return Err(strict_coerce_err(
                        path,
                        "installedPlugins contains a non-string entry",
                    ));
                };
                if !is_acceptable_stored_plugin_id(pid) {
                    let display = crate::settings::redaction::untrusted_name_for_display(pid);
                    return Err(strict_coerce_err(
                        path,
                        format!("installedPlugins contains an invalid plugin id {display:?} (expect '<plugin>@<marketplace>')"),
                    ));
                }
                set.insert(pid.to_string());
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => {
            return Err(strict_coerce_err(
                path,
                "field 'installedPlugins' is not an array",
            ))
        }
    }
    Ok(InstalledPluginsIntentFile {
        version: MATERIALIZED_VERSION,
        account: InstalledPluginsIntent {
            installed_plugins: set,
        },
    })
}

// ===========================================================================
// 高层读写 / High-level load & save
// ===========================================================================
/// 加载 `known_marketplaces.json`（缺失 / 损坏 → 空配置）/ Load known_marketplaces.json。
pub fn load_known_marketplaces(home: Option<&Path>, env: Option<&EnvMap>) -> KnownMarketplacesFile {
    let path = known_marketplaces_path(home, env);
    match read_jsonc_with_recovery(&path) {
        Some(data) => coerce_known_marketplaces(&data, &path),
        None => empty_known_marketplaces(),
    }
}

/// 加载 `installed_plugins.json`（缺失 / 损坏 → 空配置）/ Load installed_plugins.json。
pub fn load_installed_plugins(home: Option<&Path>, env: Option<&EnvMap>) -> InstalledPluginsFile {
    let path = installed_plugins_path(home, env);
    match read_jsonc_with_recovery(&path) {
        Some(data) => coerce_installed_plugins(&data, &path),
        None => empty_installed_plugins(),
    }
}

/// 加载 `installed_plugins_intent.json`（缺失 / 损坏 → 空配置）/ Load the install-intent file。
///
/// ⚠️ 「缺失 → 空」既是降级也是**迁移触发信号**：boot 的一次性迁移据文件是否存在判定是否需回填（见
/// `Computer::boot_up`）。因此调用方若需区分「文件不存在」与「文件存在但空」，应改用
/// [`installed_plugins_intent_path`] + `Path::exists` 判定，而非仅看本函数返回的空集。
pub fn load_installed_plugins_intent(
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> InstalledPluginsIntentFile {
    let path = installed_plugins_intent_path(home, env);
    match read_jsonc_with_recovery(&path) {
        Some(data) => coerce_installed_plugins_intent(&data, &path),
        None => empty_installed_plugins_intent(),
    }
}

/// 严格只读加载 `known_marketplaces.json`：缺失 → 空；损坏 → Err（**不**改名备份）。
///
/// #326 十/十一轮：生产只读路径统一 strict——strict preflight、迁移/迁移 resume 预检、recovery/reconcile、
/// `resolve_snapshot`/`resolve_governance_snapshot` 以及 CLI/REPL 展示读取；损坏时零写入并降级+诊断。
/// 公共 [`load_known_marketplaces`] 仅保留为旧外部消费者兼容 API（容错 + 损坏备份降级），生产路径
/// 不应再调用它（`marketplace_migration` resume 的 manual/synthesized helper 也已 strict 化）。
pub(crate) fn load_known_marketplaces_strict(
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<KnownMarketplacesFile, SettingsStoreError> {
    let path = known_marketplaces_path(home, env);
    match read_jsonc_strict(&path)? {
        Some(data) => coerce_known_marketplaces_strict(&data, &path),
        None => Ok(empty_known_marketplaces()),
    }
}

/// 严格只读加载 `installed_plugins.json`：缺失 → 空；损坏 → Err（**不**改名备份）。
pub(crate) fn load_installed_plugins_strict(
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<InstalledPluginsFile, SettingsStoreError> {
    let path = installed_plugins_path(home, env);
    match read_jsonc_strict(&path)? {
        Some(data) => coerce_installed_plugins_strict(&data, &path),
        None => Ok(empty_installed_plugins()),
    }
}

/// gc 运行期严格加载 `installed_plugins.json`（#325 六次复审 🟡9）：损坏 JSON/结构/记录值 → Err 且不改名
/// 备份（整文件 fail-closed，不逐 key 跳过畸形记录）；但允许手编 ledger 的非标准 / 凭据形态 orphan pid
/// key（#314 展示脱敏与清理语义）。
pub(crate) fn load_installed_plugins_strict_gc(
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<InstalledPluginsFile, SettingsStoreError> {
    let path = installed_plugins_path(home, env);
    match read_jsonc_strict(&path)? {
        Some(data) => coerce_installed_plugins_strict_gc(&data, &path),
        None => Ok(empty_installed_plugins()),
    }
}

/// 严格只读加载 `installed_plugins_intent.json`：缺失 → 空；损坏 → Err（**不**改名备份）。
pub(crate) fn load_installed_plugins_intent_strict(
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<InstalledPluginsIntentFile, SettingsStoreError> {
    let path = installed_plugins_intent_path(home, env);
    match read_jsonc_strict(&path)? {
        Some(data) => coerce_installed_plugins_intent_strict(&data, &path),
        None => Ok(empty_installed_plugins_intent()),
    }
}

/// 三治理文件单个 strict 读失败（#326 十一轮 🟡4：preflight 聚合诊断用；file 为稳定文件名）。
pub(crate) struct GovernanceStoreStrictReadError {
    /// 数据文件名（如 `known_marketplaces.json`）。
    pub(crate) file: &'static str,
    /// strict 读错误。
    pub(crate) error: SettingsStoreError,
}

/// 收集 known / intent / ledger 三文件**全部** strict 读错误（不首错短路；零写入、不触发 loose
/// `.corrupt-*.bak` 改名）。
pub(crate) fn governance_store_strict_read_errors(
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Vec<GovernanceStoreStrictReadError> {
    let mut errors = Vec::new();
    if let Err(error) = load_known_marketplaces_strict(home, env) {
        errors.push(GovernanceStoreStrictReadError {
            file: "known_marketplaces.json",
            error,
        });
    }
    if let Err(error) = load_installed_plugins_intent_strict(home, env) {
        errors.push(GovernanceStoreStrictReadError {
            file: "installed_plugins_intent.json",
            error,
        });
    }
    if let Err(error) = load_installed_plugins_strict_gc(home, env) {
        errors.push(GovernanceStoreStrictReadError {
            file: "installed_plugins.json",
            error,
        });
    }
    errors
}

/// 严格 preflight 三个治理状态文件（known / intent / ledger）：任一损坏 → Err（首个错误），零写入、
/// 不触发 loose `.corrupt-*.bak` 改名。用于公开 add/refresh/remove/install/uninstall/enable/disable 入口；
/// 需要聚合全部文件错误时用 [`governance_store_strict_read_errors`]。
pub(crate) fn preflight_governance_stores_strict(
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<(), SettingsStoreError> {
    match governance_store_strict_read_errors(home, env)
        .into_iter()
        .next()
    {
        Some(first) => Err(first.error),
        None => Ok(()),
    }
}

/// 严格版 intent RMW（必提交）：损坏状态 fail-closed、不改名备份。
pub(crate) fn update_installed_plugins_intent_strict(
    mutator: impl FnOnce(&mut InstalledPluginsIntentFile),
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<InstalledPluginsIntentFile, SettingsStoreError> {
    Ok(try_update_installed_plugins_intent_strict(
        |current| {
            mutator(current);
            true
        },
        home,
        env,
    )?
    .expect("strict intent update always commits"))
}

/// 加锁 + 原子写 `known_marketplaces.json`（带写保护头 + `version`）/ Locked atomic write。
///
/// ⚠️ **不可**在已持有 `with_file_lock` 的上下文内调用；读-改-写请改用 [`update_known_marketplaces`]。
pub fn save_known_marketplaces(
    file: &KnownMarketplacesFile,
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<PathBuf, SettingsStoreError> {
    let path = known_marketplaces_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || atomic_write_json(&path, file, Some(WRITE_PROTECTION_HEADER)),
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))?;
    Ok(path)
}

/// 加锁 + 原子写 `installed_plugins.json`（带写保护头 + `version`）/ Locked atomic write。
///
/// ⚠️ **不可**在已持有 `with_file_lock` 的上下文内调用；读-改-写请改用 [`update_installed_plugins`]。
pub fn save_installed_plugins(
    file: &InstalledPluginsFile,
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<PathBuf, SettingsStoreError> {
    let path = installed_plugins_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || atomic_write_json(&path, file, Some(WRITE_PROTECTION_HEADER)),
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))?;
    Ok(path)
}

// ===========================================================================
// 持锁原子读-改-写 / Locked atomic read-modify-write（供 reconciler / installer / recorder）
// ===========================================================================
/// 持锁原子读-改-写 `known_marketplaces.json`（§6.3）/ Locked atomic read-modify-write。
///
/// **单把锁**覆盖 load→mutate→save，杜绝并发进程间的丢更新窗口。`mutator` 收到当前（已规整；缺失 / 损坏则
/// 为空）结构，就地改之；返回最终写入的结构。
///
/// 这是「持锁 RMW」的推荐入口；**不要**自行 `with_file_lock(p, .., || save_*(..))`（`save_*` 会再次加锁 →
/// [`SettingsStoreError::Lock`]）。
pub fn update_known_marketplaces(
    mutator: impl FnOnce(&mut KnownMarketplacesFile),
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<KnownMarketplacesFile, SettingsStoreError> {
    // 单一 RMW 真相：委托 checked 变体（persist=true），避免两段加锁体漂移。
    update_known_marketplaces_checked(home, env, |current| {
        mutator(current);
        (current.clone(), true)
    })
}

/// 持锁 read-check-write `known_marketplaces.json`（#272 注册提交点）/ Locked checked RMW.
///
/// `work` 在**文件锁内**执行并返回 `(值, 是否持久化)`——唯一性/引用判定与插入在同一把锁内完成，
/// 跨进程并发 add 不会双注册。`work` 内只做同步短操作（禁止 async / 嵌套 store 写）。
///
/// # Errors
/// 锁 / I/O 失败 → [`SettingsStoreError`]。
pub(crate) fn update_known_marketplaces_checked<T>(
    home: Option<&Path>,
    env: Option<&EnvMap>,
    work: impl FnOnce(&mut KnownMarketplacesFile) -> (T, bool),
) -> Result<T, SettingsStoreError> {
    let path = known_marketplaces_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || -> io::Result<T> {
            let mut current = match read_jsonc_with_recovery(&path) {
                Some(data) => coerce_known_marketplaces(&data, &path),
                None => empty_known_marketplaces(),
            };
            let (out, persist) = work(&mut current);
            if persist {
                current.version = MATERIALIZED_VERSION;
                atomic_write_json(&path, &current, Some(WRITE_PROTECTION_HEADER))?;
            }
            Ok(out)
        },
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))
}

/// 持锁原子读-改-写 `installed_plugins.json`（语义同 [`update_known_marketplaces`]）/ Locked atomic RMW。
pub fn update_installed_plugins(
    mutator: impl FnOnce(&mut InstalledPluginsFile),
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<InstalledPluginsFile, SettingsStoreError> {
    let path = installed_plugins_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || -> io::Result<InstalledPluginsFile> {
            let mut current = match read_jsonc_with_recovery(&path) {
                Some(data) => coerce_installed_plugins(&data, &path),
                None => empty_installed_plugins(),
            };
            mutator(&mut current);
            current.version = MATERIALIZED_VERSION;
            atomic_write_json(&path, &current, Some(WRITE_PROTECTION_HEADER))?;
            Ok(current)
        },
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))
}

fn store_error_to_io(error: SettingsStoreError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

/// 严格版 `installed_plugins` checked RMW：损坏状态 fail-closed（不触发 `.corrupt` 改名）。
pub(crate) fn update_installed_plugins_checked_strict<T>(
    home: Option<&Path>,
    env: Option<&EnvMap>,
    work: impl FnOnce(&mut InstalledPluginsFile) -> (T, bool),
) -> Result<T, SettingsStoreError> {
    update_installed_plugins_checked_strict_with_key_policy(home, env, true, work)
}

/// gc 运行期严格事务 RMW（#325 六次复审 🟡9）：JSON/结构严格（损坏 → Err 不备份/不重写），
/// 但保留手编 ledger 的非标准 orphan pid key，使 gc 能移除目标条目（#314）。
pub(crate) fn update_installed_plugins_checked_strict_gc<T>(
    home: Option<&Path>,
    env: Option<&EnvMap>,
    work: impl FnOnce(&mut InstalledPluginsFile) -> (T, bool),
) -> Result<T, SettingsStoreError> {
    update_installed_plugins_checked_strict_with_key_policy(home, env, false, work)
}

fn update_installed_plugins_checked_strict_with_key_policy<T>(
    home: Option<&Path>,
    env: Option<&EnvMap>,
    validate_keys: bool,
    work: impl FnOnce(&mut InstalledPluginsFile) -> (T, bool),
) -> Result<T, SettingsStoreError> {
    let path = installed_plugins_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || -> io::Result<T> {
            let mut current = match read_jsonc_strict(&path).map_err(store_error_to_io)? {
                Some(data) => {
                    coerce_installed_plugins_strict_with_key_policy(&data, &path, validate_keys)
                        .map_err(store_error_to_io)?
                }
                None => empty_installed_plugins(),
            };
            let (out, persist) = work(&mut current);
            if persist {
                current.version = MATERIALIZED_VERSION;
                atomic_write_json(&path, &current, Some(WRITE_PROTECTION_HEADER))?;
            }
            Ok(out)
        },
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))
}

/// 严格版 `known_marketplaces` checked RMW：损坏状态 fail-closed。
pub(crate) fn update_known_marketplaces_checked_strict<T>(
    home: Option<&Path>,
    env: Option<&EnvMap>,
    work: impl FnOnce(&mut KnownMarketplacesFile) -> (T, bool),
) -> Result<T, SettingsStoreError> {
    let path = known_marketplaces_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || -> io::Result<T> {
            let mut current = match read_jsonc_strict(&path).map_err(store_error_to_io)? {
                Some(data) => {
                    coerce_known_marketplaces_strict(&data, &path).map_err(store_error_to_io)?
                }
                None => empty_known_marketplaces(),
            };
            let (out, persist) = work(&mut current);
            if persist {
                current.version = MATERIALIZED_VERSION;
                atomic_write_json(&path, &current, Some(WRITE_PROTECTION_HEADER))?;
            }
            Ok(out)
        },
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))
}

/// 严格版 intent 可中止 RMW：损坏状态 fail-closed。
pub(crate) fn try_update_installed_plugins_intent_strict(
    mutator: impl FnOnce(&mut InstalledPluginsIntentFile) -> bool,
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<Option<InstalledPluginsIntentFile>, SettingsStoreError> {
    let path = installed_plugins_intent_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || -> io::Result<Option<InstalledPluginsIntentFile>> {
            let mut current = match read_jsonc_strict(&path).map_err(store_error_to_io)? {
                Some(data) => coerce_installed_plugins_intent_strict(&data, &path)
                    .map_err(store_error_to_io)?,
                None => empty_installed_plugins_intent(),
            };
            if !mutator(&mut current) {
                return Ok(None);
            }
            current.version = MATERIALIZED_VERSION;
            atomic_write_json(&path, &current, Some(WRITE_PROTECTION_HEADER))?;
            Ok(Some(current))
        },
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))
}

/// 持锁原子读-改-写 `installed_plugins_intent.json`（语义同 [`update_known_marketplaces`]）/ Locked atomic RMW。
///
/// install/uninstall 经此写全局安装意图（config-first）。缺失文件 → 空集起步；`mutator` 就地增删 id。
/// **落盘即建文件**——boot 迁移据此文件存在与否幂等（首次写入即标记迁移完成）。
pub fn update_installed_plugins_intent(
    mutator: impl FnOnce(&mut InstalledPluginsIntentFile),
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<InstalledPluginsIntentFile, SettingsStoreError> {
    Ok(update_installed_plugins_intent_locked(
        |current| {
            mutator(current);
            true
        },
        home,
        env,
    )?
    .expect("update_installed_plugins_intent always commits"))
}

/// 可中止的 intent RMW：`mutator` 返回 `false` → **不落盘**（文件逐字节不变）/ Abortable intent RMW.
///
/// #275 TOCTOU 复核用：锁内发现同裸名抢跑时放弃插入，避免「拒绝仍重写 intent」造成抢跑路径的
/// 非字节级变更。返回 `None` 表示放弃；`Some(file)` 表示已提交落盘。
#[cfg(test)]
pub(crate) fn try_update_installed_plugins_intent(
    mutator: impl FnOnce(&mut InstalledPluginsIntentFile) -> bool,
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<Option<InstalledPluginsIntentFile>, SettingsStoreError> {
    update_installed_plugins_intent_locked(mutator, home, env)
}

fn update_installed_plugins_intent_locked(
    mutator: impl FnOnce(&mut InstalledPluginsIntentFile) -> bool,
    home: Option<&Path>,
    env: Option<&EnvMap>,
) -> Result<Option<InstalledPluginsIntentFile>, SettingsStoreError> {
    let path = installed_plugins_intent_path(home, env);
    with_file_lock(
        &path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        || -> io::Result<Option<InstalledPluginsIntentFile>> {
            let mut current = match read_jsonc_with_recovery(&path) {
                Some(data) => coerce_installed_plugins_intent(&data, &path),
                None => empty_installed_plugins_intent(),
            };
            if !mutator(&mut current) {
                return Ok(None);
            }
            current.version = MATERIALIZED_VERSION;
            atomic_write_json(&path, &current, Some(WRITE_PROTECTION_HEADER))?;
            Ok(Some(current))
        },
    )?
    .map_err(|e| SettingsStoreError::io(&path, e))
}

/// 已装 plugin 所属 marketplace，按 `installedPlugins` 首次出现顺序（installed intent 优先）/
/// Marketplaces owning installed plugins, in installed-intent order.
///
/// 用于 CLI 离线重建 / refresh-all 的 **staging 排序**：已装 plugin 的源必须先于「仅添加」的源注册，
/// 否则跨 marketplace 同名 SKILL 的「先到者胜」会被字母序的 catalog 载入顺序错误仲裁。
pub fn installed_marketplace_order(home: Option<&Path>, env: Option<&EnvMap>) -> Vec<String> {
    // #326 八轮 🔴1：strict 只读（损坏返回空序并告警，不触发 loose `.corrupt-*` 改名）。
    let installed = match load_installed_plugins_intent_strict(home, env) {
        Ok(file) => file.account.installed_plugins,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "installed_marketplace_order: installed_plugins_intent.json strict read failed; using empty order"
            );
            return Vec::new();
        }
    };
    installed_marketplace_order_from_installed(&installed)
}

/// 从已加载的 `installedPlugins` 保序集合推导 marketplace 优先级（单次快照，不再二次读文件）/
/// derive marketplace priority from an already-loaded ordered install-intent set.
///
/// #326：与 `rebuild_registry` 的 plugin_filter 使用**同一份** installed 快照，避免并发下 priority 与
/// filter 来自不同快照；key 解析复用 `split_enabled_plugin_key` 合法性校验。
pub(crate) fn installed_marketplace_order_from_installed(
    installed: &indexmap::IndexSet<String>,
) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    for pid in installed {
        if let Some((_, marketplace)) = split_enabled_plugin_key(pid) {
            if !order.iter().any(|m| m == marketplace) {
                order.push(marketplace.to_string());
            }
        }
    }
    order
}

// ===========================================================================
// 普通 settings JSON 持锁写（无写保护头）/ Locked write of a plain settings JSON (no header)
// ===========================================================================
// 与 `update_*` 信封入口的区别：`settings.json` / `mcp.local.json` 是**人编意图层**——无 `version`
// 信封、无 `// 写保护` 头。plugin installer（SET-05 #69，`enabledPlugins`）与 MCP config 门控
// （SET-06 #71，`mcp.local.json` 数组）经此对人编文件做持锁原子 RMW，复用 store 的旁车锁 + 原子写
// 原语而不套 `version`/header 信封。`pub(crate)`：仅 settings 子模块内部接缝。

/// 持 `<path>.lock` 旁车锁执行 `work`（默认退避参数）/ Run `work` holding the sidecar lock。
///
/// 与 [`update_installed_plugins`] 共用 [`with_file_lock`] 的退避语义；供 installer / mcp_config 对
/// 人编 settings 文件做「持锁 load→mutate→write」（写体经 [`atomic_write_settings_json`]，无信封头）。
pub(crate) fn with_settings_lock<T>(
    path: &Path,
    work: impl FnOnce() -> T,
) -> Result<T, SettingsStoreError> {
    with_file_lock(
        path,
        DEFAULT_LOCK_RETRIES,
        DEFAULT_LOCK_BACKOFF_BASE,
        DEFAULT_LOCK_BACKOFF_MAX,
        work,
    )
}

/// 原子写一个**普通 settings JSON**（`header=None`——人编意图层，无写保护头）/ Atomic write, no header。
pub(crate) fn atomic_write_settings_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    atomic_write_json(path, value, None)
}

// ===========================================================================
// lastUpdated 语义 / lastUpdated semantics（供 recorder）
// ===========================================================================
/// 当前 UTC `lastUpdated` 时间戳（`%Y-%m-%dT%H:%M:%SZ`，对齐 Python）/ now ISO-8601 second-precision。
fn now_iso8601() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// 决定 `lastUpdated`：实际 clone/pull（`changed`）或无既有值 → 刷新为 `now`；纯复用 → 保留 `prior`。
///
/// 使该字段语义为「最后更新时间」而非「最后扫描时间」（§6.1）。对齐 Python
/// `now if (changed or not prior_last) else prior_last`（空串视为无既有值）。
fn resolve_last_updated(prior: Option<String>, changed: bool, now: &str) -> String {
    match prior {
        Some(prev) if !changed && !prev.is_empty() => prev,
        _ => now.to_string(),
    }
}

/// `clone_dir.resolve()` 等价：canonicalize（解析 symlink + 绝对化），失败回退词法归一 / resolve display path。
pub(crate) fn resolve_install_location(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| normalize_lexical(path))
        .display()
        .to_string()
}

/// #325：合成 `known_marketplaces` 条目的字段集（与 [`KnownMarketplaceRecord`] 同形 + 显式 baseline）。
#[derive(Clone, Copy)]
pub(crate) struct MarketplaceEntryFields<'a> {
    /// marketplace git 源。
    pub source: &'a Value,
    /// 显式 `manifestNameBaseline`（`None` → 保留 prior 基线）。
    pub manifest_name_baseline: Option<&'a str>,
    /// clone 落点。
    pub install_location: &'a Path,
    /// HEAD commit SHA。
    pub commit_sha: Option<&'a str>,
    /// autoUpdate 旗。
    pub auto_update: bool,
    /// 本次是否实际 clone/pull（决定 lastUpdated 是否刷新）。
    pub changed: bool,
}

/// 合成 `known_marketplaces` 条目（recorder 与 reconciler rebind 共用的单点字段组装）/ Compose an entry。
///
/// 以 `prior.extra` 为基底保留未知扩展键（#272），清除 recorder 管理的键后重写
/// `installLocation` / `lastUpdated` / `commitSha` / `autoUpdate`；`manifestNameBaseline`
/// 新值优先、`None` 时保留 prior。
pub(crate) fn compose_known_marketplace_entry(
    prior: Option<&KnownMarketplaceEntry>,
    fields: MarketplaceEntryFields<'_>,
) -> KnownMarketplaceEntry {
    let now = now_iso8601();
    let prior_last_updated = prior
        .and_then(|e| e.extra.get("lastUpdated"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let last_updated = resolve_last_updated(prior_last_updated, fields.changed, &now);

    let mut extra = prior.map(|e| e.extra.clone()).unwrap_or_default();
    for key in ["installLocation", "lastUpdated", "commitSha", "autoUpdate"] {
        extra.remove(key);
    }
    extra.insert(
        "installLocation".to_string(),
        Value::String(resolve_install_location(fields.install_location)),
    );
    extra.insert("lastUpdated".to_string(), Value::String(last_updated));
    if let Some(sha) = fields.commit_sha {
        extra.insert("commitSha".to_string(), Value::String(sha.to_string()));
    }
    if fields.auto_update {
        extra.insert("autoUpdate".to_string(), Value::Bool(true));
    }
    let manifest_name_baseline = fields
        .manifest_name_baseline
        .map(str::to_string)
        .or_else(|| prior.and_then(|e| e.manifest_name_baseline.clone()));
    KnownMarketplaceEntry {
        source: fields.source.clone(),
        manifest_name_baseline,
        extra,
    }
}

// ===========================================================================
// 治理存储接缝实现 / Governance store seam impl
// ===========================================================================
/// 基于物化文件的 [`SkillGovernanceStore`] 实现（闭合 #57 reconciler 接缝）/ file-backed governance store。
///
/// 持有解析后的 SKILL Home 与可选 env；读/写经本模块自由函数（原子写 + 文件锁 + 损坏恢复）。同一对象既实现
/// [`SkillGovernanceStore`]（供 [`reconcile`]）又实现 [`KnownMarketplaceRecorder`]（供
/// [`stage_marketplace_skills`]），经 [`as_recorder`](SkillGovernanceStore::as_recorder) 两用，保证 stage 写入与
/// reconcile 读回同一份 `known_marketplaces.json`。
///
/// trait 表面**无错误**（reconciler 失败降级铁律）：load 缺失 / 损坏 → 空；update / record 的锁或 I/O 失败 →
/// 记 ERROR 并降级（不抛、不阻断）。需要错误可见的调用方（CLI / installer）应直接用自由函数版本。
///
/// [`reconcile`]: crate::settings::reconciler::reconcile
/// [`stage_marketplace_skills`]: crate::skills::staging::stage_marketplace_skills
pub struct FileSkillGovernanceStore {
    home: PathBuf,
    env: Option<EnvMap>,
}

impl FileSkillGovernanceStore {
    /// 用显式 SKILL Home 构造（env 取进程环境）/ construct with an explicit SKILL Home。
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            env: None,
        }
    }

    /// 用显式 Home + 注入 env 构造（测试 / hermetic）/ construct with an explicit Home and injected env。
    pub fn with_env(home: impl Into<PathBuf>, env: EnvMap) -> Self {
        Self {
            home: home.into(),
            env: Some(env),
        }
    }

    /// 由 env 解析 SKILL Home 构造（对齐 [`resolve_skill_home`] 优先级）/ resolve Home from env。
    pub fn resolve(env: Option<&EnvMap>) -> Self {
        Self {
            home: resolve_skill_home(env),
            env: env.cloned(),
        }
    }

    /// 解析后的 SKILL Home / the resolved SKILL Home。
    pub fn home(&self) -> &Path {
        &self.home
    }

    fn env(&self) -> Option<&EnvMap> {
        self.env.as_ref()
    }
}

impl KnownMarketplaceRecorder for FileSkillGovernanceStore {
    fn record(&self, rec: KnownMarketplaceRecord<'_>) {
        self.record_with_baseline(rec, None);
    }

    fn record_with_baseline(&self, rec: KnownMarketplaceRecord<'_>, baseline: Option<&str>) {
        let res = update_known_marketplaces_checked_strict(Some(&self.home), self.env(), |file| {
            let prior = file.account.marketplaces.get(rec.name).cloned();
            let entry = compose_known_marketplace_entry(
                prior.as_ref(),
                MarketplaceEntryFields {
                    source: rec.source,
                    manifest_name_baseline: baseline,
                    install_location: rec.install_location,
                    commit_sha: rec.commit_sha,
                    auto_update: rec.auto_update,
                    changed: rec.changed,
                },
            );
            file.account
                .marketplaces
                .insert(rec.name.to_string(), entry);
            ((), true)
        });
        if let Err(e) = res {
            // 失败降级铁律：物化记录是诊断 / 对账元数据，丢失靠下次 reconcile 重建，不阻断 staging。
            tracing::error!(marketplace = %rec.name, error = %e, "failed to record known_marketplaces.json");
        }
    }
}

impl SkillGovernanceStore for FileSkillGovernanceStore {
    fn load_known_marketplaces(&self) -> KnownMarketplaces {
        // #326 八轮 🔴1：strict 只读失败降级空并告警（不触发 loose `.corrupt-*` 改名）。
        match load_known_marketplaces_strict(Some(&self.home), self.env()) {
            Ok(file) => file.account,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "load_known_marketplaces: strict read failed; using empty snapshot"
                );
                KnownMarketplaces::default()
            }
        }
    }

    fn update_known_marketplaces(&self, mutate: &mut dyn FnMut(&mut KnownMarketplaces)) {
        // #326 八轮 🔴1：strict RMW（不触发 loose `.corrupt-*` 改名/空写）。
        let res = update_known_marketplaces_checked_strict(Some(&self.home), self.env(), |file| {
            mutate(&mut file.account);
            ((), true)
        });
        if let Err(e) = res {
            tracing::error!(error = %e, "strict update known_marketplaces.json failed (fail-closed)");
        }
    }

    fn try_load_known_marketplaces(
        &self,
    ) -> Result<KnownMarketplaces, crate::settings::store::SettingsStoreError> {
        load_known_marketplaces_strict(Some(&self.home), self.env()).map(|f| f.account)
    }

    fn try_update_known_marketplaces(
        &self,
        work: &mut dyn FnMut(&mut KnownMarketplaces) -> bool,
    ) -> Result<(), crate::settings::store::SettingsStoreError> {
        update_known_marketplaces_checked_strict(Some(&self.home), self.env(), |file| {
            let persist = work(&mut file.account);
            ((), persist)
        })
    }

    fn load_installed_plugins(&self) -> InstalledPlugins {
        match load_installed_plugins_strict_gc(Some(&self.home), self.env()) {
            Ok(file) => file.account,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "load_installed_plugins: strict read failed; using empty snapshot"
                );
                InstalledPlugins::default()
            }
        }
    }

    fn try_load_installed_plugins(
        &self,
    ) -> Result<InstalledPlugins, crate::settings::store::SettingsStoreError> {
        load_installed_plugins_strict_gc(Some(&self.home), self.env()).map(|f| f.account)
    }

    fn update_installed_plugins(&self, mutate: &mut dyn FnMut(&mut InstalledPlugins)) {
        // #326 八轮 🔴1：strict RMW（损坏/畸形记录 fail-closed，不改名不空写）。
        let res =
            update_installed_plugins_checked_strict_gc(Some(&self.home), self.env(), |file| {
                mutate(&mut file.account);
                ((), true)
            });
        if let Err(e) = res {
            tracing::error!(error = %e, "strict update installed_plugins.json failed (fail-closed)");
        }
    }

    fn try_remove_installed_plugin(
        &self,
        pid: &str,
    ) -> Result<(), crate::settings::store::SettingsStoreError> {
        let drop_pid = pid.to_string();
        update_installed_plugins_checked_strict_gc(Some(&self.home), self.env(), |file| {
            let removed = file.account.plugins.shift_remove(&drop_pid).is_some();
            // 仅当确有条目被移除时写盘；pid 本就不存在时严格读已确认账本可解析且不含该 pid。
            (removed, removed)
        })?;
        Ok(())
    }

    fn load_installed_plugins_intent(&self) -> InstalledPluginsIntent {
        match load_installed_plugins_intent_strict(Some(&self.home), self.env()) {
            Ok(file) => file.account,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "load_installed_plugins_intent: strict read failed; using empty snapshot"
                );
                InstalledPluginsIntent::default()
            }
        }
    }

    fn try_load_installed_plugins_intent(
        &self,
    ) -> Result<InstalledPluginsIntent, crate::settings::store::SettingsStoreError> {
        load_installed_plugins_intent_strict(Some(&self.home), self.env()).map(|f| f.account)
    }

    fn update_installed_plugins_intent(&self, mutate: &mut dyn FnMut(&mut InstalledPluginsIntent)) {
        let res = update_installed_plugins_intent_strict(
            |file| mutate(&mut file.account),
            Some(&self.home),
            self.env(),
        );
        if let Err(e) = res {
            tracing::error!(
                error = %e,
                "strict update installed_plugins_intent.json failed (fail-closed)"
            );
        }
    }

    fn as_recorder(&self) -> &dyn KnownMarketplaceRecorder {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::reconciler::InstalledPluginRecord;
    use serde_json::json;
    use std::time::Duration;
    use tempfile::TempDir;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    // ---- installedPlugins 意图文件（v0.3.0）/ install-intent store -----------
    #[test]
    fn installed_plugins_intent_roundtrip_and_coerce_drops_invalid() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        // 空起步 + 文件不存在（迁移触发信号）。
        assert!(load_installed_plugins_intent(Some(home), None)
            .account
            .installed_plugins
            .is_empty());
        assert!(!installed_plugins_intent_path(Some(home), None).exists());

        // update RMW：加两个 id → 落盘建文件。
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("audit@acme".to_string());
                f.account.installed_plugins.insert("lint@acme".to_string());
            },
            Some(home),
            None,
        )
        .unwrap();
        assert!(installed_plugins_intent_path(Some(home), None).exists());
        let loaded = load_installed_plugins_intent(Some(home), None)
            .account
            .installed_plugins;
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains("audit@acme") && loaded.contains("lint@acme"));

        // coerce 丢非法项：手写含非法 id / 非字符串的文件，load 后仅合法项存留。
        let bad =
            json!({"version": 1, "installedPlugins": ["ok@mp", "no-at-sign", 123, "Bad_Name@mp"]});
        std::fs::write(
            installed_plugins_intent_path(Some(home), None),
            serde_json::to_string(&bad).unwrap(),
        )
        .unwrap();
        let loaded2 = load_installed_plugins_intent(Some(home), None)
            .account
            .installed_plugins;
        assert_eq!(
            loaded2.into_iter().collect::<Vec<_>>(),
            vec!["ok@mp".to_string()]
        );
    }

    #[test]
    fn try_update_intent_aborts_without_touching_file() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let path = installed_plugins_intent_path(Some(home), None);
        // 缺失文件 + abort → 文件仍不存在（不得因「落盘即建文件」副作用创建）。
        let out = try_update_installed_plugins_intent(|_| false, Some(home), None).unwrap();
        assert!(out.is_none());
        assert!(!path.exists());

        // 已有文件 + abort → 逐字节不变。
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("a@mp".to_string());
            },
            Some(home),
            None,
        )
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let out = try_update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("b@mp".to_string());
                false
            },
            Some(home),
            None,
        )
        .unwrap();
        assert!(out.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn installed_marketplace_order_follows_intent_sequence() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        update_installed_plugins_intent(
            |f| {
                f.account.installed_plugins.insert("alpha@mp-b".to_string());
                f.account.installed_plugins.insert("beta@mp-a".to_string());
                f.account.installed_plugins.insert("gamma@mp-b".to_string());
            },
            Some(home),
            None,
        )
        .unwrap();
        assert_eq!(
            installed_marketplace_order(Some(home), None),
            vec!["mp-b".to_string(), "mp-a".to_string()]
        );
    }

    #[test]
    fn installed_marketplace_order_from_installed_preserves_sequence_326() {
        let installed: indexmap::IndexSet<String> = [
            "beta@mp-b",
            "invalid-no-at",
            "alpha@mp-b",
            "gamma@mp-a",
            "delta@mp-c",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            installed_marketplace_order_from_installed(&installed),
            vec!["mp-b".to_string(), "mp-a".to_string(), "mp-c".to_string()],
            "同一 installed 快照保序去重；非法 key 跳过"
        );
    }

    // ---- 纯逻辑 / pure logic ------------------------------------------------
    #[test]
    fn strip_jsonc_header_drops_leading_comment_and_blanks() {
        let text = "// header\n\n{\n  \"a\": 1\n}\n";
        assert_eq!(strip_jsonc_header(text), "{\n  \"a\": 1\n}");
        // 无头不误伤 / no header → untouched body
        assert_eq!(strip_jsonc_header("{\"a\":1}"), "{\"a\":1}");
        // 行尾 // 不剥（仅前导整行）/ trailing // kept
        assert_eq!(strip_jsonc_header("{\"a\":1} // x"), "{\"a\":1} // x");
    }

    #[test]
    fn resolve_last_updated_refresh_vs_preserve() {
        // 无既有值 → now / no prior → now
        assert_eq!(resolve_last_updated(None, false, "NOW"), "NOW");
        // 既有值 + 未变 → 保留 / prior + unchanged → preserve
        assert_eq!(
            resolve_last_updated(Some("OLD".into()), false, "NOW"),
            "OLD"
        );
        // 既有值 + changed → now / prior + changed → now
        assert_eq!(resolve_last_updated(Some("OLD".into()), true, "NOW"), "NOW");
        // 空串视为无既有值 → now / empty prior → now
        assert_eq!(
            resolve_last_updated(Some(String::new()), false, "NOW"),
            "NOW"
        );
    }

    #[test]
    fn lock_sidecar_path_is_dotlock_sibling() {
        let p = Path::new("/tmp/home/known_marketplaces.json");
        assert_eq!(
            lock_sidecar_path(p),
            Path::new("/tmp/home/known_marketplaces.json.lock")
        );
    }

    // ---- 读写 round-trip / load-save round-trip -----------------------------
    #[test]
    fn save_then_load_known_marketplaces_roundtrip() {
        let home = TempDir::new().unwrap();
        let h = Some(home.path());
        let mut file = empty_known_marketplaces();
        file.account.marketplaces.insert(
            "acme".to_string(),
            KnownMarketplaceEntry {
                manifest_name_baseline: None,
                source: json!({"type": "git", "url": "https://example.com/acme.git"}),
                extra: {
                    let mut m = Map::new();
                    m.insert("installLocation".into(), json!("/home/acme"));
                    m.insert("autoUpdate".into(), json!(true));
                    m
                },
            },
        );
        let path = save_known_marketplaces(&file, h, None).unwrap();
        assert!(path.exists());

        // 写保护头在首行 / header on first line
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk.lines().next().unwrap(), WRITE_PROTECTION_HEADER);
        // 无临时文件残留（原子写）/ no tmp litter
        let litter: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            litter.is_empty(),
            "atomic write left tmp litter: {litter:?}"
        );

        let loaded = load_known_marketplaces(h, None);
        assert_eq!(loaded.version, MATERIALIZED_VERSION);
        let entry = loaded.account.marketplaces.get("acme").unwrap();
        assert_eq!(
            entry.source,
            json!({"type": "git", "url": "https://example.com/acme.git"})
        );
        assert_eq!(entry.extra.get("autoUpdate"), Some(&json!(true)));
    }

    #[test]
    fn save_then_load_installed_plugins_roundtrip() {
        let home = TempDir::new().unwrap();
        let h = Some(home.path());
        let mut file = empty_installed_plugins();
        file.account.plugins.insert(
            "figma@acme".to_string(),
            vec![InstalledPluginRecord {
                install_path: Some("/home/.plugins/figma".to_string()),
                mcp_servers: vec![crate::mcp_clients::model::BundleId::try_from(
                    "figma-mcp".to_string(),
                )
                .unwrap()],
                extra: {
                    let mut m = Map::new();
                    m.insert("scope".into(), json!("user"));
                    m
                },
            }],
        );
        save_installed_plugins(&file, h, None).unwrap();

        let loaded = load_installed_plugins(h, None);
        let recs = loaded.account.plugins.get("figma@acme").unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(
            recs[0].install_path.as_deref(),
            Some("/home/.plugins/figma")
        );
        assert_eq!(
            recs[0].mcp_servers,
            vec![crate::mcp_clients::model::BundleId::try_from("figma-mcp".to_string()).unwrap()]
        );
        assert_eq!(recs[0].extra.get("scope"), Some(&json!("user")));
    }

    #[test]
    fn load_missing_returns_empty() {
        let home = TempDir::new().unwrap();
        let km = load_known_marketplaces(Some(home.path()), None);
        assert!(km.account.marketplaces.is_empty());
        assert_eq!(km.version, MATERIALIZED_VERSION);
        let ip = load_installed_plugins(Some(home.path()), None);
        assert!(ip.account.plugins.is_empty());
    }

    // ---- 损坏恢复 / corruption recovery -------------------------------------
    #[test]
    fn corrupt_json_backed_up_and_degrades_then_rebuilds() {
        let home = TempDir::new().unwrap();
        let h = Some(home.path());
        let path = known_marketplaces_path(h, None);
        std::fs::write(&path, "{ this is not valid json ::::").unwrap();

        // load 触发损坏恢复：备份 .bak + 降级空 / corrupt → backup + empty
        let loaded = load_known_marketplaces(h, None);
        assert!(loaded.account.marketplaces.is_empty());
        assert!(!path.exists(), "corrupt file should have been moved aside");
        let baks: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("known_marketplaces.json.corrupt-") && n.ends_with(".bak")
            })
            .collect();
        assert_eq!(baks.len(), 1, "expected exactly one .bak backup");
        // 损坏内容保留在 .bak / corrupt content preserved
        let bak_content = std::fs::read_to_string(baks[0].path()).unwrap();
        assert!(bak_content.contains("not valid json"));

        // 下次 save 基于空账本重建 / next save rebuilds cleanly
        save_known_marketplaces(&empty_known_marketplaces(), h, None).unwrap();
        assert!(path.exists());
        let reloaded = load_known_marketplaces(h, None);
        assert!(reloaded.account.marketplaces.is_empty());
    }

    #[test]
    fn root_not_object_is_backed_up() {
        let home = TempDir::new().unwrap();
        let h = Some(home.path());
        let path = known_marketplaces_path(h, None);
        std::fs::write(&path, "[1, 2, 3]").unwrap(); // valid JSON, wrong shape
        let loaded = load_known_marketplaces(h, None);
        assert!(loaded.account.marketplaces.is_empty());
        assert!(!path.exists());
    }

    // ---- 手编痕迹容错 / hand-edit tolerance ---------------------------------
    #[test]
    fn hand_edited_version_and_unknown_keys_tolerated() {
        let home = TempDir::new().unwrap();
        let h = Some(home.path());
        let path = known_marketplaces_path(h, None);
        // 手编：version 异常 + 未知顶层键，但 marketplaces 有效 / odd version + unknown key + valid data
        let raw = json!({
            "version": 999,
            "marketplaces": {"acme": {"source": {"type": "git", "url": "u"}, "installLocation": "/x"}},
            "handEditedJunk": true
        });
        std::fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

        let loaded = load_known_marketplaces(h, None);
        // version 归一 / version normalized
        assert_eq!(loaded.version, MATERIALIZED_VERSION);
        // 已知数据存活、未知键被忽略（不进 account）/ known data survives, unknown key dropped
        let entry = loaded.account.marketplaces.get("acme").unwrap();
        assert_eq!(entry.extra.get("installLocation"), Some(&json!("/x")));
        assert!(!path.exists() || std::fs::read_to_string(&path).is_ok()); // 未触发损坏备份 / not corrupted
    }

    // ---- 文件锁 / file lock --------------------------------------------------
    #[test]
    fn file_lock_serializes_and_errors_after_retries() {
        let home = TempDir::new().unwrap();
        let data = known_marketplaces_path(Some(home.path()), None);

        // 外层持锁；内层对同一旁车 .lock 再 flock → WouldBlock → 退避 retries=1 耗尽 → Lock 错误。
        let outcome = with_file_lock(&data, 0, ms(1), ms(1), || {
            // 持锁期间内层争用 / inner contends while outer holds
            with_file_lock(&data, 1, ms(1), ms(2), || ())
        })
        .expect("outer lock should be acquired");
        match outcome {
            Err(SettingsStoreError::Lock { retries, .. }) => assert_eq!(retries, 1),
            other => panic!("expected inner Lock error, got {other:?}"),
        }
    }

    #[test]
    fn file_lock_runs_work_when_uncontended() {
        let home = TempDir::new().unwrap();
        let data = known_marketplaces_path(Some(home.path()), None);
        let got = with_file_lock(&data, 0, ms(1), ms(1), || 42).unwrap();
        assert_eq!(got, 42);
    }

    // ---- update RMW / locked read-modify-write ------------------------------
    #[test]
    fn update_known_marketplaces_is_atomic_rmw() {
        let home = TempDir::new().unwrap();
        let h = Some(home.path());
        update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "beta".into(),
                    KnownMarketplaceEntry {
                        manifest_name_baseline: None,
                        source: json!({"type": "git", "url": "b"}),
                        extra: Map::new(),
                    },
                );
            },
            h,
            None,
        )
        .unwrap();
        let loaded = load_known_marketplaces(h, None);
        assert!(loaded.account.marketplaces.contains_key("beta"));
    }

    // ---- 接缝 / governance store seam ---------------------------------------
    #[test]
    fn store_seam_load_update_and_recorder() {
        let home = TempDir::new().unwrap();
        let store = FileSkillGovernanceStore::new(home.path());

        // SkillGovernanceStore：空 → update 增 → reload 可见
        assert!(store.load_known_marketplaces().marketplaces.is_empty());
        store.update_known_marketplaces(&mut |km| {
            km.marketplaces.insert(
                "gamma".into(),
                KnownMarketplaceEntry {
                    manifest_name_baseline: None,
                    source: json!({"type": "git", "url": "g"}),
                    extra: Map::new(),
                },
            );
        });
        assert!(store
            .load_known_marketplaces()
            .marketplaces
            .contains_key("gamma"));

        // installed_plugins 接缝 / installed_plugins seam
        store.update_installed_plugins(&mut |ip| {
            ip.plugins
                .insert("p@m".into(), vec![InstalledPluginRecord::default()]);
        });
        assert!(store.load_installed_plugins().plugins.contains_key("p@m"));

        // as_recorder 指向同一 store / upcast yields the same store
        let _recorder: &dyn KnownMarketplaceRecorder = store.as_recorder();
    }

    #[test]
    fn recorder_sets_install_location_and_preserves_last_updated_on_reuse() {
        let home = TempDir::new().unwrap();
        let store = FileSkillGovernanceStore::new(home.path());
        let clone_dir = home.path().join("marketplace").join("acme");
        std::fs::create_dir_all(&clone_dir).unwrap();
        let source = json!({"type": "git", "url": "https://example.com/acme.git"});

        // 首次记录（changed=true）→ 写 installLocation / lastUpdated / autoUpdate
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &source,
            install_location: &clone_dir,
            commit_sha: Some("deadbeef"),
            auto_update: true,
            changed: true,
        });
        let after_first = load_known_marketplaces(Some(home.path()), None);
        let e1 = after_first.account.marketplaces.get("acme").unwrap();
        assert!(e1.extra.get("installLocation").is_some());
        assert_eq!(e1.extra.get("commitSha"), Some(&json!("deadbeef")));
        assert_eq!(e1.extra.get("autoUpdate"), Some(&json!(true)));
        let first_last = e1.extra.get("lastUpdated").cloned().unwrap();

        // 复用（changed=false）→ lastUpdated 保留 / reuse preserves lastUpdated
        store.record(KnownMarketplaceRecord {
            name: "acme",
            source: &source,
            install_location: &clone_dir,
            commit_sha: None,
            auto_update: false,
            changed: false,
        });
        let after_reuse = load_known_marketplaces(Some(home.path()), None);
        let e2 = after_reuse.account.marketplaces.get("acme").unwrap();
        assert_eq!(e2.extra.get("lastUpdated"), Some(&first_last));
        // commitSha / autoUpdate 在本次（无 sha + autoUpdate=false）整条替换后不再出现
        assert!(e2.extra.get("commitSha").is_none());
        assert!(e2.extra.get("autoUpdate").is_none());
    }

    // ---- #272 manifestNameBaseline / baseline recorder ---------------
    #[test]
    fn manifest_name_baseline_roundtrip_and_tolerance() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let path = known_marketplaces_path(Some(home), None);
        update_known_marketplaces(
            |file| {
                file.account.marketplaces.insert(
                    "acme".to_string(),
                    KnownMarketplaceEntry {
                        source: json!({"type": "git", "url": "https://example.com/acme.git"}),
                        manifest_name_baseline: Some("team-tools".to_string()),
                        extra: Map::new(),
                    },
                );
            },
            Some(home),
            None,
        )
        .unwrap();
        let loaded = load_known_marketplaces(Some(home), None).account;
        assert_eq!(
            loaded.marketplaces["acme"]
                .manifest_name_baseline
                .as_deref(),
            Some("team-tools")
        );
        // 物化文件带 JSONC 写保护头，用 store 自己的容错读取。
        let mut raw = read_jsonc_with_recovery(&path).expect("ledger file parses");
        assert_eq!(
            raw["marketplaces"]["acme"]["manifestNameBaseline"],
            json!("team-tools")
        );

        // 畸形基线 → None + 整份账本不得被清空。
        raw["marketplaces"]["acme"]["manifestNameBaseline"] = json!("Bad_Name");
        std::fs::write(&path, serde_json::to_string(&raw).unwrap()).unwrap();
        let loaded = load_known_marketplaces(Some(home), None).account;
        assert_eq!(loaded.marketplaces.len(), 1);
        assert!(loaded.marketplaces["acme"].manifest_name_baseline.is_none());
    }

    #[test]
    fn recorder_preserves_and_updates_baseline() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let store = FileSkillGovernanceStore::new(home);
        let source = json!({"type": "git", "url": "https://example.com/acme.git"});
        let clone_dir = home.join("marketplace/acme");
        std::fs::create_dir_all(&clone_dir).unwrap();
        let record = |changed: bool| KnownMarketplaceRecord {
            name: "acme",
            source: &source,
            install_location: &clone_dir,
            commit_sha: None,
            auto_update: false,
            changed,
        };

        store.record_with_baseline(record(true), Some("team-tools"));
        let loaded = load_known_marketplaces(Some(home), None).account;
        assert_eq!(
            loaded.marketplaces["acme"]
                .manifest_name_baseline
                .as_deref(),
            Some("team-tools")
        );

        // 不带 baseline 的后续 record → 保留既有基线。
        store.record(record(false));
        let loaded = load_known_marketplaces(Some(home), None).account;
        assert_eq!(
            loaded.marketplaces["acme"]
                .manifest_name_baseline
                .as_deref(),
            Some("team-tools")
        );

        // 显式新基线 → 覆盖。
        store.record_with_baseline(record(true), Some("team-tools-v2"));
        let loaded = load_known_marketplaces(Some(home), None).account;
        assert_eq!(
            loaded.marketplaces["acme"]
                .manifest_name_baseline
                .as_deref(),
            Some("team-tools-v2")
        );
    }

    #[test]
    fn checked_update_persists_only_when_requested() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let path = known_marketplaces_path(Some(home), None);
        let value = update_known_marketplaces_checked(Some(home), None, |file| {
            file.account
                .marketplaces
                .insert("ghost".to_string(), KnownMarketplaceEntry::default());
            (7u32, false)
        })
        .unwrap();
        assert_eq!(value, 7);
        assert!(!path.exists(), "persist=false must not write the ledger");

        update_known_marketplaces_checked(Some(home), None, |file| {
            file.account.marketplaces.insert(
                "acme".to_string(),
                KnownMarketplaceEntry {
                    source: json!({"type": "git", "url": "https://example.com/acme.git"}),
                    manifest_name_baseline: Some("acme".to_string()),
                    extra: Map::new(),
                },
            );
            ((), true)
        })
        .unwrap();
        assert!(load_known_marketplaces(Some(home), None)
            .account
            .marketplaces
            .contains_key("acme"));
    }

    /// #326 七轮 🟡10：strict_gc 只放宽 pid key 合法性，畸形记录值整文件 fail-closed（不改名/无备份）。
    #[test]
    fn strict_gc_fails_closed_on_malformed_record_value_without_backup_326() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();
        let path = installed_plugins_path(Some(home), None);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let raw = br#"{"version":1,"plugins":{"nonstandard key@mp":[{"installPath":"/tmp/x"}],"audit@acme":"not-an-array"}}"#;
        std::fs::write(&path, raw).unwrap();
        let err = load_installed_plugins_strict_gc(Some(home), None)
            .expect_err("malformed record value must fail closed");
        assert!(
            err.to_string().contains("plugins entry"),
            "error should identify malformed record: {err}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        let names: Vec<String> = std::fs::read_dir(home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.contains(".corrupt-") && !n.ends_with(".bak")),
            "no backup/corrupt rename: {names:?}"
        );
    }
}
