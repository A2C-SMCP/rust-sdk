/*!
* 文件名: staging.rs
* 作者: JQQ
* 创建日期: 2026/06/03
* 最后修改日期: 2026/06/03
* 版权: 2023 JQQ. All rights reserved.
* 依赖: tar, flate2, zip, reqwest, tokio, async-trait, regex, sha2, smcp, crate::skills::*
* 描述: SKILL staging —— 三源物化（user 就地 / marketplace git / mcp）+ 安全解包 + git 子进程
*       对标 Python computer/skills/staging.py / Three-source SKILL staging.
*/

//! SKILL staging：三源物化 / Three-source SKILL staging。
//!
//! 协议依据 / Protocol: a2c-smcp-protocol `skill.md` §3（MCP source 模式 mounted/archive/resources）、
//! §4（包根目录名 = frontmatter.name）、§9.2（staging 跨用户隔离）。对标 Python
//! `a2c_smcp/computer/skills/staging.py`（最大模块）。
//!
//! 三源 / Three sources：
//! - **user**：就地发现 `<home>/user/` + `<workdir>/.tfrobot/skills/`（**不复制**），name = 目录 basename。
//! - **marketplace**：`git clone --depth 1` catalog → 读 `marketplace.json` → 解析 plugin source（5 类）
//!   → 扫 `<plugin>/skills/<skill>/SKILL.md` → 注册（name = `<plugin>:<skill>`）。
//! - **mcp**：经 [`SkillResourceManager`] 枚举 `skill://` 资源，按 mounted/archive/resources 物化到
//!   `<home>/mcp/<bundle_id>/<skill>/`，name = `mcp:<bundle_id>:<frontmatter.name>`（#127：`<server>`
//!   段 = server 唯一身份 `bundle_id` 原样，**非** display 名——见 [`smcp::skill_name`] 模块文档）。
//!
//! 安全 / Security：tar.gz/zip 解包防 zip-slip（[`is_within`]）、拒符号/硬链接、解压累计 / 成员数 cap；
//! git 经 `tokio::process` **显式 argv**（非 shell，杜绝注入）+ `GIT_TERMINAL_PROMPT=0` 非交互。
//!
//! 失败降级铁律 / Failure isolation：任一 SKILL 物化/解析失败 → 记 ERROR、清理半成品、跳过该 SKILL，
//! **不**阻断其余、**不**向上层 panic（§1.5）。
//!
//! 集成接缝 / Integration seams（#67 store / #74 mcp manager 仍 OPEN）：MCP manager 经
//! [`SkillResourceManager`] trait 抽象、`known_marketplaces.json` 持久化经 [`KnownMarketplaceRecorder`]
//! trait 抽象、归档拉取经 [`ArchiveFetcher`] trait（默认 [`DefaultArchiveFetcher`] 用 reqwest）——三者由
//! 各自完成方注入，本模块不耦合其实现。

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::Duration;

use flate2::read::GzDecoder;
use regex::Regex;
use serde_json::{Map, Value};
use tokio::sync::RwLock;

use smcp::utils::path::{is_within, normalize_lexical};
use smcp::A2CSkillRef;

use crate::settings::redaction::{
    git_url_for_display, redact_git_urls_in_text, untrusted_name_for_display,
};
use crate::settings::{is_valid_marketplace_name, EnvMap};
use crate::skills::frontmatter::parse_skill_frontmatter;
use crate::skills::home::{
    marketplace_skill_dir, marketplace_work_dir, mcp_skill_dir, user_dropin_root,
    MARKETPLACE_STAGING_NS, MARKETPLACE_TRASH_NS, SOURCE_MARKETPLACE, SOURCE_MCP, SOURCE_USER,
};
use crate::skills::manifest::{
    check_strict_conflict, entry_is_strict, enumerate_bundled_server_files_checked,
    parse_marketplace_manifest, plugin_root_base as resolve_plugin_root_base,
    read_marketplace_manifest, read_marketplace_manifest_classified, read_plugin_metadata_checked,
    resolve_plugin_version, resolve_skill_override_dirs_checked, MarketplaceManifestReadError,
    PluginManifestError,
};
use crate::skills::naming::{
    synthesize_marketplace_name, synthesize_mcp_name, synthesize_user_name,
};
use crate::skills::registry::SkillRegistry;
use crate::skills::sources::{
    compare_marketplace_sources, marketplace_clone_url, resolve_plugin_source, GitCloneSpec,
    MarketplaceSourceRelation, ResolvedPluginSource, SkillSourceError,
};

pub(crate) use crate::skills::path_guard::{
    dir_resolves_within, path_walk_within_root, PathWalkError,
};

/// 包根入口文件名 / package-root entry filename。
pub const SKILL_MD: &str = "SKILL.md";
/// MCP SKILL 资源 URI 前缀 / MCP SKILL resource URI scheme。
pub const SKILL_URI_PREFIX: &str = "skill://";
/// plugin 内 SKILL 子树约定目录（SKILL 协议 §2）/ plugin SKILL convention subdir。
pub const SKILLS_SUBDIR: &str = "skills";
/// 独立 clone plugin 的命名空间目录（以 `.` 起首，与 catalog 物理隔离）/ external-plugin clone namespace。
pub const EXTERNAL_PLUGINS_NS: &str = ".plugins";
/// git clone/pull 默认超时 / Default git timeout（design §2.2：120s）。
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(120);
/// 归档下载超时（reqwest 默认无超时，慢速源会令 staging 无限挂起）/ Archive fetch timeout。
pub const ARCHIVE_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// 压缩态下载上限（64 MiB）/ compressed download cap。
pub const MAX_ARCHIVE_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
/// 解压累计字节上限（256 MiB）/ cumulative uncompressed cap。
pub const MAX_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
/// 归档成员数上限 / member-count cap。
pub const MAX_ARCHIVE_MEMBERS: usize = 10_000;

/// 合法 MCP source 物化模式 / valid MCP source materialization modes。
const MCP_SOURCE_MODES: &[&str] = &["mounted", "archive", "resources"];

// ssh:// 与 scp-like → https 回退解析（design §2.2）/ ssh→https rewrite patterns。
static SSH_SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ssh://(?:[^@/]+@)?([^/:]+)(?::\d+)?/(.+)$").unwrap());
static SSH_SCP_LIKE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\w.+-]+@([\w.-]+):(.+)$").unwrap());

/// staging 物化失败（穿越 / 校验 / 格式 / git 等）/ Materialization failure。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SkillStagingError(pub String);

impl SkillStagingError {
    fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

/// 路径边界守卫拒绝的稳定前缀（#325 五次复审 🟡7）：结构化 stage 结果据此把守卫拒绝升级为
/// fail-closed（不得被 per-plugin 降级吞掉）。
const PATH_GUARD_ERROR_PREFIX: &str = "path guard refusal: ";

fn path_guard_error(msg: impl Into<String>) -> SkillStagingError {
    SkillStagingError(format!("{PATH_GUARD_ERROR_PREFIX}{}", msg.into()))
}

fn is_path_guard_error(err: &SkillStagingError) -> bool {
    err.0.starts_with(PATH_GUARD_ERROR_PREFIX)
}

// ===========================================================================
// 集成接缝 trait / integration-seam traits
// ===========================================================================
/// 归档拉取替身（默认 [`DefaultArchiveFetcher`]）/ Archive fetcher (mockable)。
#[async_trait::async_trait]
pub trait ArchiveFetcher: Send + Sync {
    /// 拉取 `url` 的归档字节 / Fetch the archive bytes for `url`。
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, SkillStagingError>;
}

/// 默认归档拉取（reqwest GET + 下载上限后检）/ Default archive fetch via reqwest。
pub struct DefaultArchiveFetcher;

#[async_trait::async_trait]
impl ArchiveFetcher for DefaultArchiveFetcher {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, SkillStagingError> {
        let client = reqwest::Client::builder()
            .timeout(ARCHIVE_FETCH_TIMEOUT)
            .build()
            .map_err(|e| SkillStagingError::new(format!("archive client build failed: {e}")))?;
        let mut resp = client
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| SkillStagingError::new(format!("archive fetch failed: {e}")))?;
        // 流式累计：超 cap **立即**中止，峰值内存钳在 ~MAX_ARCHIVE_DOWNLOAD_BYTES（对齐 Python
        // iter_chunked）——防半受信 archive_uri 推送数 GB body 在事后 len 检查前耗尽内存。
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| SkillStagingError::new(format!("archive read failed: {e}")))?
        {
            if buf.len() as u64 + chunk.len() as u64 > MAX_ARCHIVE_DOWNLOAD_BYTES {
                return Err(SkillStagingError::new(format!(
                    "archive exceeds download size limit ({MAX_ARCHIVE_DOWNLOAD_BYTES} bytes)"
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }
}

/// 一个 MCP `skill://` 资源（manager 抽象，解耦 rmcp 具体类型）/ An MCP `skill://` resource。
#[derive(Debug, Clone)]
pub struct McpResource {
    /// 资源 URI（`skill://host/path`）/ resource URI。
    pub uri: String,
    /// 资源 `_meta`（`source` / `mount_dir` / `archive_*` 等）/ resource `_meta`。
    pub meta: Map<String, Value>,
}

/// MCP manager 接缝（#74 注入真实实现）/ MCP manager seam (real impl injected by #74)。
///
/// **身份寻址（#127）**：本接缝以 server 唯一身份 `bundle_id` 标注与寻址，**不使用** display `name`
/// （协议 §身份正交性：`name` 允许碰撞、永不做键）。mcp 形态 SKILL 的 name / `source` / 磁盘落点均由
/// 此 `bundle_id` 构成，故此处若退回 display 名，两个同名 server 会撞名并令其一的 SKILL 隐身。
#[async_trait::async_trait]
pub trait SkillResourceManager: Send + Sync {
    /// 完整消费 cursor 枚举 `(bundle_id, skill 资源)` / Enumerate `(bundle_id, skill resource)`。
    ///
    /// `bundle_id` 给定则仅枚举该 server（**按身份寻址**，非 display 名）。
    async fn list_skill_resources(
        &self,
        bundle_id: Option<&str>,
    ) -> Result<Vec<(String, McpResource)>, SkillStagingError>;

    /// 读取单个资源的字节（content 块已拼接；**按 `bundle_id` 寻址**）/ Read a resource's bytes by bundle_id。
    async fn read_resource(&self, bundle_id: &str, uri: &str)
        -> Result<Vec<u8>, SkillStagingError>;
}

/// 单 SKILL 物化/注册失败（#308）：保留该 URI 既有版本，不参与「成功全量列表缺席」移除。
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SkillMaterializationFailure {
    pub bundle_id: String,
    pub uri: String,
    pub message: String,
}

/// 刷新代际守卫（#308）：在 `registry.write()` 内**同步**检查该 bundle 的枚举结果是否仍为当前代，
/// 防止旧全量刷新晚于新状态完成并回写、复活已 stop/remove 的来源。
pub trait SkillStaleGate: Send + Sync {
    fn is_current(&self, bundle_id: &str) -> bool;
}

/// 一轮 MCP SKILL 物化结果（#308）。
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SkillStagingOutcome {
    /// 成功注册/更新的 name（保持 per-SKILL 交错次序）。
    pub registered: Vec<String>,
    /// 按 bundle 分组注册的 name（移除对账用）。
    pub registered_by_bundle: HashMap<String, Vec<String>>,
    /// 物化/注册失败（该 URI 既有版本保留）。
    pub materialization_failures: Vec<SkillMaterializationFailure>,
    /// 因代际过期被跳过的 bundle（不写 Registry）。
    pub skipped_stale_bundles: HashSet<String>,
}

/// `known_marketplaces.json` 物化记录入参 / Inputs for recording a known marketplace。
pub struct KnownMarketplaceRecord<'a> {
    /// marketplace 名 / marketplace name。
    pub name: &'a str,
    /// marketplace git 源 `{type:"git", url}` / the marketplace git source。
    pub source: &'a Value,
    /// clone 落点绝对路径 / clone install location。
    pub install_location: &'a Path,
    /// catalog HEAD commit SHA / catalog HEAD sha。
    pub commit_sha: Option<&'a str>,
    /// 物化记录的 autoUpdate 旗 / autoUpdate flag。
    pub auto_update: bool,
    /// 本次是否实际 clone/pull（决定 lastUpdated 是否刷新）/ whether an actual clone/pull happened。
    pub changed: bool,
}

/// `known_marketplaces.json` 持久化接缝（#67 SET-04 注入真实实现）/ Store seam (real impl by #67)。
pub trait KnownMarketplaceRecorder: Send + Sync {
    /// 记录一次 marketplace 物化（失败应自行降级、不抛）/ Record a marketplace materialization。
    fn record(&self, record: KnownMarketplaceRecord<'_>);

    /// 记录一次物化并**显式设置/保留** `manifestNameBaseline`（#272）。
    ///
    /// 默认实现忽略 baseline、退回 [`record`](Self::record)——旧 recorder 实现者零改动。真实 store
    /// （[`FileSkillGovernanceStore`](crate::settings::store::FileSkillGovernanceStore)）覆盖之。
    fn record_with_baseline(&self, record: KnownMarketplaceRecord<'_>, _baseline: Option<&str>) {
        self.record(record);
    }
}

// ===========================================================================
// frontmatter → A2CSkillRef 合成 / ref construction
// ===========================================================================
/// YAML 标量 → 字符串（字符串原样；其它走 JSON 表示）/ Scalar to string。
fn scalar_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `string | array` → `Vec<String>`（allowed-tools 归一）/ Normalize to a string list。
fn to_str_list(value: &Value) -> Vec<String> {
    match value {
        Value::Array(arr) => arr.iter().map(scalar_to_string).collect(),
        other => vec![scalar_to_string(other)],
    }
}

/// 把 frontmatter 派生的**可选**字段写入 ref（两源共用）/ Apply frontmatter-derived optional fields。
fn apply_frontmatter_optional_fields(
    skill_ref: &mut A2CSkillRef,
    frontmatter: &Map<String, Value>,
) {
    if let Some(v) = frontmatter.get("license").filter(|v| !v.is_null()) {
        skill_ref.license = Some(scalar_to_string(v));
    }
    if let Some(v) = frontmatter.get("compatibility").filter(|v| !v.is_null()) {
        skill_ref.compatibility = Some(scalar_to_string(v));
    }
    if let Some(v) = frontmatter
        .get("allowed-tools")
        .or_else(|| frontmatter.get("allowed_tools"))
        .filter(|v| !v.is_null())
    {
        skill_ref.allowed_tools = Some(to_str_list(v));
    }
    // tags 纯透传不校验（protocol skill.md §1.5）：严格 `list[str]` 才填 ref；畸形（非 Array / 混合元素）→
    // 省略 + DEBUG，SKILL 照常注册。**勿照抄 allowed-tools 归一**（to_str_list 强制 string|array→Vec\<String\>）
    // —— tags 口径不同：键缺席或畸形时响应键整个缺席（非 null）。
    if let Some(v) = frontmatter.get("tags") {
        let strs = v
            .as_array()
            .and_then(|items| items.iter().map(Value::as_str).collect::<Option<Vec<_>>>());
        match strs {
            Some(items) => {
                skill_ref.tags = Some(items.into_iter().map(String::from).collect());
            }
            None => tracing::debug!(
                tags = %v,
                "frontmatter 'tags' is not a string list; field omitted, SKILL still registers (protocol skill.md §1.5)"
            ),
        }
    }
    if let Some(Value::Object(m)) = frontmatter.get("metadata") {
        skill_ref.skill_metadata = Some(Value::Object(m.clone()));
    }
}

/// 取 frontmatter 必选 `description`（缺失 → `None`）/ Required `description`。
fn frontmatter_description(frontmatter: &Map<String, Value>) -> Option<String> {
    frontmatter
        .get("description")
        .filter(|v| !v.is_null())
        .map(scalar_to_string)
        .filter(|s| !s.is_empty())
}

/// 组装基础 ref（必选 4 字段 + 可选）/ Assemble a base ref with required + optional fields。
fn build_ref(
    name: String,
    source: String,
    uri: Option<String>,
    path: &Path,
    description: String,
    frontmatter: &Map<String, Value>,
    version: Option<String>,
) -> A2CSkillRef {
    let mut skill_ref = A2CSkillRef {
        name,
        source,
        uri,
        path: path.to_string_lossy().into_owned(),
        description,
        license: None,
        compatibility: None,
        allowed_tools: None,
        tags: None,
        version,
        skill_metadata: None,
    };
    apply_frontmatter_optional_fields(&mut skill_ref, frontmatter);
    skill_ref
}

// ===========================================================================
// 安全解包 / safe extraction
// ===========================================================================
/// 归一化并校验归档成员落点仍在 `dest` 内（防 `..` / 绝对路径穿越）/ Anti-traversal member target。
fn resolved_member_target(dest: &Path, member_name: &str) -> Result<PathBuf, SkillStagingError> {
    let target = normalize_lexical(&dest.join(member_name));
    if !is_within(&target, &normalize_lexical(dest)) {
        return Err(SkillStagingError::new(format!(
            "archive member escapes staging dir: {member_name:?}"
        )));
    }
    Ok(target)
}

/// 分块复制并累计校验解压上限（防 bomb）/ Chunked copy enforcing the cumulative extraction cap。
fn copy_capped<R: Read, W: Write>(
    src: &mut R,
    out: &mut W,
    already: u64,
) -> Result<u64, SkillStagingError> {
    let mut total = already;
    let mut buf = [0u8; 1 << 16];
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| SkillStagingError::new(format!("archive read error: {e}")))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_EXTRACTED_BYTES {
            return Err(SkillStagingError::new(format!(
                "archive exceeds extracted size limit ({MAX_EXTRACTED_BYTES} bytes)"
            )));
        }
        out.write_all(&buf[..n])
            .map_err(|e| SkillStagingError::new(format!("archive write error: {e}")))?;
    }
    Ok(total)
}

/// 清空并新建目标目录（重物化幂等）/ Clear and recreate the dest dir。
fn reset_dir(dest: &Path) -> Result<(), SkillStagingError> {
    if dest.exists() || dest.is_symlink() {
        let _ = std::fs::remove_dir_all(dest);
    }
    std::fs::create_dir_all(dest).map_err(|e| {
        SkillStagingError::new(format!("reset_dir failed for {}: {e}", dest.display()))
    })
}

fn io_err(e: std::io::Error) -> SkillStagingError {
    SkillStagingError::new(format!("io error: {e}"))
}

/// MCP SKILL 物化临时目录的全局序号（同进程唯一）/ process-unique staging nonce。
static MCP_STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// 物化临时目录（与最终安装目录同 parent、同文件系统，保证 rename 原子性）：
/// `<home>/mcp/<bid>/.<leaf>.staging-<pid>-<nonce>`（nonce 携 pid，降低多进程冲突）。
fn mcp_skill_staging_dir(home: &Path, bundle_id: &str, leaf: &str) -> PathBuf {
    let nonce = MCP_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    mcp_skill_dir(
        home,
        bundle_id,
        &format!(".{leaf}.staging-{}-{nonce}", std::process::id()),
    )
}

/// 物化临时目录 RAII guard：未 disarm 即 Drop 时删除（成功 install 后路径已被 rename 走，
/// Drop 的 remove 为 no-op）。覆盖 phase-2 stale、外层 timeout 取消、frontmatter 早退等所有路径。
struct StagingTempDir {
    path: PathBuf,
}

impl StagingTempDir {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 回收陈旧物化临时/备份目录（崩溃遗留）：仅处理 `<home>/mcp/<bid>/` 下以 `.` 开头且含
/// `.staging-` / `.bak-` 的条目；`min_age` 防止误删其它进程在途临时目录。
pub fn sweep_stale_mcp_staging_artifacts(home: &Path, min_age: Duration) {
    let Ok(bundles) = std::fs::read_dir(home.join(SOURCE_MCP)) else {
        return;
    };
    for bundle in bundles.flatten() {
        let Ok(entries) = std::fs::read_dir(bundle.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') || !(name.contains(".staging-") || name.contains(".bak-")) {
                continue;
            }
            let fresh = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age < min_age);
            if !fresh {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// 安装失败详情：是否丢失旧版本（备份恢复失败）/ install error details.
struct InstallStagedError {
    source: std::io::Error,
    old_version_lost: bool,
}

/// 把已完成物化的临时目录原子安装到 `final_dir`（原子性范围内不破坏旧版本）。
///
/// 已存在旧版本时先 rename 到备份；新版本 rename 失败则恢复旧版本。备份清理失败仅遗留
/// `.bak-<nonce>` 目录（不影响可见性）。
fn install_staged_dir(staged: &Path, final_dir: &Path) -> Result<(), InstallStagedError> {
    let fail = |source: std::io::Error| InstallStagedError {
        source,
        old_version_lost: false,
    };
    if let Some(parent) = final_dir.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    if !final_dir.exists() {
        return std::fs::rename(staged, final_dir).map_err(fail);
    }
    let file_name = final_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("skill");
    let nonce = MCP_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup =
        final_dir.with_file_name(format!(".{file_name}.bak-{}-{nonce}", std::process::id()));
    std::fs::rename(final_dir, &backup).map_err(fail)?;
    match std::fs::rename(staged, final_dir) {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(&backup);
            Ok(())
        }
        Err(source) => {
            // 恢复失败 = 旧版本已丢失：调用方必须丢弃对应 registry ref（否则悬空）。
            let restored = std::fs::rename(&backup, final_dir).is_ok();
            Err(InstallStagedError {
                source,
                old_version_lost: !restored,
            })
        }
    }
}

/// 安全解 `tar.gz`：拒符号/硬链接、成员数上限、解压累计上限、逐成员校验落点 / Safe tar.gz extraction。
fn extract_tar_gz(data: &[u8], dest: &Path) -> Result<(), SkillStagingError> {
    let mut archive = tar::Archive::new(GzDecoder::new(Cursor::new(data)));
    let mut extracted: u64 = 0;
    let mut count = 0usize;
    for entry in archive.entries().map_err(io_err)? {
        let mut entry = entry.map_err(io_err)?;
        count += 1;
        if count > MAX_ARCHIVE_MEMBERS {
            return Err(SkillStagingError::new(format!(
                "archive has too many members (> {MAX_ARCHIVE_MEMBERS})"
            )));
        }
        let et = entry.header().entry_type();
        if et.is_symlink() || et.is_hard_link() {
            let name = entry
                .path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(SkillStagingError::new(format!(
                "archive contains link member (rejected): {name:?}"
            )));
        }
        let name = entry.path().map_err(io_err)?.to_string_lossy().into_owned();
        let target = resolved_member_target(dest, &name)?;
        if et.is_dir() {
            std::fs::create_dir_all(&target).map_err(io_err)?;
        } else if et.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(io_err)?;
            }
            let mut out = std::fs::File::create(&target).map_err(io_err)?;
            extracted = copy_capped(&mut entry, &mut out, extracted)?;
        }
        // 其它类型（设备/FIFO 等）忽略。
    }
    Ok(())
}

/// 安全解 `zip`：成员数上限、解压累计上限、逐成员校验落点 / Safe zip extraction。
///
/// `zip` crate 不还原 in-zip 符号链接（写为普通文件），故无需 tar 那样的链接拒绝分支；落点校验已防穿越。
fn extract_zip(data: &[u8], dest: &Path) -> Result<(), SkillStagingError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(data))
        .map_err(|e| SkillStagingError::new(format!("zip open failed: {e}")))?;
    if archive.len() > MAX_ARCHIVE_MEMBERS {
        return Err(SkillStagingError::new(format!(
            "archive has too many members ({} > {MAX_ARCHIVE_MEMBERS})",
            archive.len()
        )));
    }
    let mut extracted: u64 = 0;
    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| SkillStagingError::new(format!("zip entry read failed: {e}")))?;
        let name = file.name().to_string();
        let target = resolved_member_target(dest, &name)?;
        if name.ends_with('/') {
            std::fs::create_dir_all(&target).map_err(io_err)?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(io_err)?;
            }
            let mut out = std::fs::File::create(&target).map_err(io_err)?;
            extracted = copy_capped(&mut file, &mut out, extracted)?;
        }
    }
    Ok(())
}

// ===========================================================================
// user 源 DropIn（就地发现，不复制）/ user-source in-place DropIn
// ===========================================================================
/// 枚举发现根下一级、含直接 `SKILL.md` 的 SKILL 目录（排序）/ One-level skill dirs with a direct SKILL.md。
fn iter_user_skill_dirs(root: &Path) -> Vec<PathBuf> {
    if !root.is_dir() {
        return Vec::new();
    }
    let mut children: Vec<PathBuf> = match std::fs::read_dir(root) {
        Ok(rd) => rd.filter_map(Result::ok).map(|e| e.path()).collect(),
        Err(_) => return Vec::new(),
    };
    children.sort();
    children
        .into_iter()
        .filter(|child| child.is_dir() && child.join(SKILL_MD).is_file())
        .collect()
}

/// 读就地 `SKILL.md` frontmatter 组装 user 源 ref（缺 description / 不可读 → `None`）/ Build a user-source ref。
fn build_user_ref(name: &str, skill_dir: &Path) -> Option<A2CSkillRef> {
    let skill_md = skill_dir.join(SKILL_MD);
    let text = match std::fs::read_to_string(&skill_md) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(name, path = %skill_md.display(), error = %e,
                "user SKILL SKILL.md unreadable, skipped");
            return None;
        }
    };
    let frontmatter = parse_skill_frontmatter(&text);
    let Some(description) = frontmatter_description(&frontmatter) else {
        tracing::error!(name, path = %skill_md.display(),
            "user SKILL frontmatter missing required 'description', skipped");
        return None;
    };
    if let Some(fm_name) = frontmatter.get("name").and_then(Value::as_str) {
        if fm_name != name {
            tracing::debug!(
                basename = name,
                frontmatter_name = fm_name,
                "user SKILL dir basename != frontmatter.name; basename is authoritative"
            );
        }
    }
    Some(build_ref(
        name.to_string(),
        SOURCE_USER.to_string(),
        None,
        &normalize_lexical(skill_dir),
        description,
        &frontmatter,
        None, // user 源无 manifest → 无 version
    ))
}

/// 枚举 user 源 DropIn 并注册进 Registry（就地发现、不复制）/ Discover user-source DropIn skills in place。
///
/// #98：仅扫 home 级全局 DropIn 根 `<home>/user/`（`Computer` 不再持有 workspace；workdir 范围 SKILL 改由
/// MCP `mcp` 源 + `skill://` 承载，对齐 protocol#10 / python-sdk#116）。name = 目录 basename（单段裸名）。
/// 单根下 basename 唯一；同名冲突（不同 basename 归一为同 name）记 WARN、后者胜。返回本次发现并成功注册/刷新
/// 的 name 列表（供 reconciler/watcher diff 孤儿）。
pub fn stage_user_skills(registry: &mut SkillRegistry, home: &Path) -> Vec<String> {
    // name → (ref, 发现目录)；后者覆盖前者。保插入序便于确定性。
    let mut winners: indexmap::IndexMap<String, (A2CSkillRef, PathBuf)> = indexmap::IndexMap::new();
    let root = normalize_lexical(&user_dropin_root(home));
    for skill_dir in iter_user_skill_dirs(&root) {
        let basename = skill_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let name = match synthesize_user_name(basename) {
            Ok(n) => n,
            Err(e) => {
                tracing::error!(path = %skill_dir.display(), reason = %e.reason,
                    "user DropIn skill dir name invalid, skipped");
                continue;
            }
        };
        let Some(skill_ref) = build_user_ref(&name, &skill_dir) else {
            continue;
        };
        if let Some((_, prev)) = winners.get(&name) {
            tracing::warn!(name = %name, at = %skill_dir.display(), shadows = %prev.display(),
                "user SKILL name collides with earlier DropIn (later entry wins)");
        }
        winners.insert(name, (skill_ref, skill_dir));
    }

    let mut registered = Vec::new();
    for (name, (skill_ref, _)) in winners {
        if registry.register_or_update(skill_ref) {
            registered.push(name);
        }
    }
    registered
}

// ===========================================================================
// git 操作（tokio 子进程，显式 argv）/ git operations
// ===========================================================================
/// 应用非交互 git 环境（`GIT_TERMINAL_PROMPT=0` 等）/ Apply a non-interactive git environment。
fn apply_git_env(cmd: &mut tokio::process::Command, env: Option<&EnvMap>) {
    if let Some(map) = env {
        cmd.env_clear();
        cmd.envs(map);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_ASKPASS", "");
    let has_ssh = match env {
        Some(m) => m.contains_key("GIT_SSH_COMMAND"),
        None => std::env::var_os("GIT_SSH_COMMAND").is_some(),
    };
    if !has_ssh {
        cmd.env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes");
    }
}

/// Git stderr 可能回显 clone URL；按本次命令中已知 URL 参数逐一替换为安全展示值。
fn sanitize_git_stderr(args: &[&str], stderr: &str) -> String {
    let known_args_redacted = args
        .iter()
        .filter(|arg| arg.contains("://") || SSH_SCP_LIKE_RE.is_match(arg))
        .fold(stderr.to_string(), |sanitized, raw_url| {
            let display = git_url_for_display(raw_url);
            let mut sanitized = sanitized.replace(*raw_url, &display);
            if SSH_SCP_LIKE_RE.is_match(raw_url) {
                if let Some((endpoint, _)) = raw_url.split_once(':') {
                    sanitized = sanitized.replace(endpoint, &display);
                }
            }
            sanitized
        });
    redact_git_urls_in_text(&known_args_redacted)
}

/// 执行 `git <args>` 并返回 stdout（非零退出 / 超时 → 错误）/ Run `git`, capture stdout。
async fn run_git(
    args: &[&str],
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<String, SkillStagingError> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    apply_git_env(&mut cmd, env);
    let child = cmd
        .spawn()
        .map_err(|e| SkillStagingError::new(format!("git spawn failed: {e}")))?;
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(SkillStagingError::new(format!("git io error: {e}"))),
        Err(_) => {
            return Err(SkillStagingError::new(format!(
                "git {} timed out after {timeout:?}",
                args.first().copied().unwrap_or("")
            )))
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let err = sanitize_git_stderr(args, stderr.trim());
        return Err(SkillStagingError::new(format!(
            "git {} failed (rc={:?}): {err}",
            args.first().copied().unwrap_or("operation"),
            output.status.code()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// 两个 marketplace 源 URL 是否可证明同源（含 SSH→HTTPS 回退等价，供 `no_clone` 重注册校验）。
///
/// `git_clone_with_fallback` 在 SSH 失败时会以 HTTPS 重试并把 origin 写成 HTTPS；账本/请求仍是 SSH 时
/// 应视为同源，而不是 fail-closed 误拒。
pub(crate) fn same_source_url(a: &str, b: &str) -> bool {
    a == b || ssh_to_https(a).as_deref() == Some(b) || ssh_to_https(b).as_deref() == Some(a)
}

/// SSH/scp-like URL → `https://` 回退候选（非 ssh 形态 → `None`）/ Rewrite an ssh URL to https。
fn ssh_to_https(url: &str) -> Option<String> {
    let u = url.trim();
    if let Some(c) = SSH_SCHEME_RE.captures(u) {
        return Some(format!("https://{}/{}", &c[1], &c[2]));
    }
    if let Some(c) = SSH_SCP_LIKE_RE.captures(u) {
        return Some(format!("https://{}/{}", &c[1], &c[2]));
    }
    None
}

/// 转 `Vec<String>` → `Vec<&str>`（run_git 入参）/ borrow helper。
fn as_str_args(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// #325 六次复审 🔴6：clone dest 统一守卫 + 安全清空（守卫失败零删改；重试路径复用同一函数）。
fn guard_and_reset_clone_dest(dest: &Path, home: &Path) -> Result<(), SkillStagingError> {
    if !dir_resolves_within(dest, home) {
        tracing::error!("git clone destination escapes SKILL Home or is symlink; refusing clone");
        return Err(path_guard_error(
            "git clone destination escapes SKILL Home or is symlink",
        ));
    }
    let _ = std::fs::remove_dir_all(dest);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(io_err)?;
    }
    Ok(())
}

/// `git clone` 到 `dest`（失败 SSH→HTTPS 回退）/ Clone with SSH→HTTPS fallback。
///
/// #325：入口与重试前均经 [`guard_and_reset_clone_dest`]（dest 必须落回 SKILL Home、拒 symlink/越界/
/// 普通文件叶子）；任一守卫失败立即 `Err(path_guard_error)`，不 clone。
async fn git_clone_with_fallback(
    clone_args: &[String],
    url: &str,
    dest: &Path,
    home: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(), SkillStagingError> {
    guard_and_reset_clone_dest(dest, home)?;
    let dest_s = dest.to_string_lossy().into_owned();
    let mut full: Vec<String> = vec!["clone".to_string()];
    full.extend(clone_args.iter().cloned());
    full.push("--".to_string());
    full.push(url.to_string());
    full.push(dest_s.clone());
    match run_git(&as_str_args(&full), timeout, env).await {
        Ok(_) => Ok(()),
        Err(first) => {
            let https = ssh_to_https(url);
            match https {
                Some(h) if h != url => {
                    tracing::warn!(
                        url = %git_url_for_display(url),
                        error = %first,
                        https = %git_url_for_display(&h),
                        "git clone failed; retrying via HTTPS"
                    );
                    guard_and_reset_clone_dest(dest, home)?;
                    let mut retry: Vec<String> = vec!["clone".to_string()];
                    retry.extend(clone_args.iter().cloned());
                    retry.push("--".to_string());
                    retry.push(h);
                    retry.push(dest_s);
                    run_git(&as_str_args(&retry), timeout, env)
                        .await
                        .map(|_| ())
                }
                _ => Err(first),
            }
        }
    }
}

/// marketplace catalog `git clone --depth 1` / shallow-clone the catalog。
async fn git_clone_marketplace(
    url: &str,
    dest: &Path,
    home: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(), SkillStagingError> {
    git_clone_with_fallback(
        &["--depth".to_string(), "1".to_string()],
        url,
        dest,
        home,
        timeout,
        env,
    )
    .await
}

/// 原地 `git pull --ff-only`；失败 → 全量重 clone / In-place pull, full re-clone on failure。
async fn git_refresh_marketplace(
    dest: &Path,
    url: &str,
    home: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(), SkillStagingError> {
    if !dir_resolves_within(dest, home) {
        tracing::error!("git refresh destination escapes SKILL Home or is symlink; refusing");
        return Err(path_guard_error(
            "git refresh destination escapes SKILL Home or is symlink",
        ));
    }
    let dest_s = dest.to_string_lossy().into_owned();
    if run_git(&["-C", &dest_s, "pull", "--ff-only"], timeout, env)
        .await
        .is_ok()
    {
        return Ok(());
    }
    tracing::warn!(dest = %dest.display(), "git pull failed; full re-clone");
    git_clone_marketplace(url, dest, home, timeout, env).await
}

/// 克隆独立 plugin 源（url/github/cnb/git-subdir）→ 返回 plugin 根 / Clone a standalone plugin source。
async fn git_clone_plugin(
    spec: &GitCloneSpec,
    dest: &Path,
    home: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<PathBuf, SkillStagingError> {
    if !dir_resolves_within(dest, home) {
        tracing::error!("plugin clone destination escapes SKILL Home or is symlink; refusing");
        return Err(path_guard_error(
            "plugin clone destination escapes SKILL Home or is symlink",
        ));
    }
    let clone_args: Vec<String> = if spec.sha.is_some() {
        vec![
            "--filter=blob:none".to_string(),
            "--no-checkout".to_string(),
        ]
    } else if spec.subdir.is_some() {
        let mut a = vec![
            "--filter=tree:0".to_string(),
            "--sparse".to_string(),
            "--depth".to_string(),
            "1".to_string(),
        ];
        if let Some(r) = &spec.git_ref {
            a.push("--branch".to_string());
            a.push(r.clone());
        }
        a
    } else {
        let mut a = vec!["--depth".to_string(), "1".to_string()];
        if let Some(r) = &spec.git_ref {
            a.push("--branch".to_string());
            a.push(r.clone());
        }
        a
    };

    git_clone_with_fallback(&clone_args, &spec.url, dest, home, timeout, env).await?;

    let dest_s = dest.to_string_lossy().into_owned();
    if let Some(sha) = &spec.sha {
        run_git(&["-C", &dest_s, "checkout", sha], timeout, env).await?;
    } else if let Some(subdir) = &spec.subdir {
        run_git(
            &["-C", &dest_s, "sparse-checkout", "set", subdir],
            timeout,
            env,
        )
        .await?;
    }

    Ok(match &spec.subdir {
        Some(subdir) => dest.join(subdir),
        None => dest.to_path_buf(),
    })
}

/// `dir` 自身是否为 git 仓库根（`rev-parse --show-toplevel` canonicalize 后等于 `canonicalize(dir)`）。
///
/// #325：git 的父级仓库发现会让 `git -C <非仓库目录>` 解析到父仓库（origin/HEAD 属于父仓库）；
/// 所有读取 clone origin / HEAD sha 的调用必须先证明目录本身是仓库根。
///
/// 额外约束（二次复审）：先 `symlink_metadata(dir)` 拒绝**叶子 symlink**（祖先 symlink 如
/// `/tmp → /private/tmp` 合法，经 canonicalize 对齐）；裸仓库没有工作树（`--show-toplevel` 失败）→ `false`。
pub(crate) async fn is_git_repo_root(dir: &Path, timeout: Duration, env: Option<&EnvMap>) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let Ok(real_dir) = std::fs::canonicalize(dir) else {
        return false;
    };
    let dir_s = dir.to_string_lossy().into_owned();
    let Ok(out) = run_git(
        &["-C", &dir_s, "rev-parse", "--show-toplevel"],
        timeout,
        env,
    )
    .await
    else {
        return false;
    };
    let top = out.trim();
    if top.is_empty() {
        return false;
    }
    std::fs::canonicalize(top)
        .ok()
        .is_some_and(|real_top| real_top == real_dir)
}

/// 安全删除 `.staging`/`.trash` 工作目录条目（普通目录 `remove_dir_all`；普通文件 `remove_file`；
/// symlink/越界拒绝，零跟随）。
///
/// 返回 `true` = 已不存在或删除成功；`false` = 守卫拒绝或 IO 失败。
fn remove_workdir_entry(path: &Path, home: &Path) -> bool {
    if path_walk_within_root(path, home, false, true).is_err() {
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(meta) if meta.file_type().is_symlink() => false,
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path).is_ok(),
        Ok(meta) if meta.file_type().is_file() => std::fs::remove_file(path).is_ok(),
        Ok(_) => false,
    }
}

/// `<clone>/origin` remote URL（失败 / 非仓库根 → `None`）/ the clone's origin remote URL。
///
/// #272 供 `no_clone` 重注册路径证明账本丢失的 catalog 与请求 source 同源。
/// #325：限定 `clone_dir` 自身为 git 仓库根，阻断父级仓库发现绕过。
pub(crate) async fn git_remote_origin(
    clone_dir: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Option<String> {
    if !is_git_repo_root(clone_dir, timeout, env).await {
        tracing::warn!(
            dir = %clone_dir.display(),
            "git remote origin skipped: not a git repository root"
        );
        return None;
    }
    git_remote_origin_at_verified_root(clone_dir, timeout, env).await
}

/// 读取已验证为 git 仓库根的目录 origin（不再重复 `rev-parse --show-toplevel`）。
async fn git_remote_origin_at_verified_root(
    clone_dir: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Option<String> {
    let dir = clone_dir.to_string_lossy().into_owned();
    run_git(&["-C", &dir, "remote", "get-url", "origin"], timeout, env)
        .await
        .ok()
        .map(|out| out.trim().to_string())
        .filter(|url| !url.is_empty())
}

/// 40（SHA-1）或 64（SHA-256）位十六进制完整对象 ID 校验。
fn is_full_commit_hex(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 解析 `HEAD^{commit}` 并校验完整 commit 对象 ID（#325 九次复审 🟡4：拒绝缺失/非 commit/损坏对象）。
///
/// 调用方必须已确认为 git 仓库根；`git rev-parse --verify --quiet HEAD^{commit}` 对 unborn HEAD、
/// 指向不存在对象或非 commit 对象（tree/blob）均失败，不会像裸 `rev-parse HEAD` 返回文本。
async fn resolve_head_commit_sha(
    dir_s: &str,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Option<String> {
    let out = run_git(
        &[
            "-C",
            dir_s,
            "rev-parse",
            "--verify",
            "--quiet",
            "HEAD^{commit}",
        ],
        timeout,
        env,
    )
    .await
    .ok()?;
    let sha = out.trim();
    is_full_commit_hex(sha).then(|| sha.to_string())
}

/// `git rev-parse --verify HEAD^{commit}`（失败 / 非仓库根 / 非 commit 对象 → `None`）/ HEAD commit sha。
///
/// #325：限定 `dest` 自身为 git 仓库根（防父级仓库发现把父仓库 HEAD 当 clone HEAD）；九次复审 🟡4：
/// 不再只判非空字符串，须可解析为完整 commit 对象 ID。
pub(crate) async fn git_head_sha(
    dest: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Option<String> {
    if !is_git_repo_root(dest, timeout, env).await {
        tracing::warn!(
            dest = %dest.display(),
            "git rev-parse HEAD skipped: not a git repository root"
        );
        return None;
    }
    let dest_s = dest.to_string_lossy().into_owned();
    let sha = resolve_head_commit_sha(&dest_s, timeout, env).await;
    if sha.is_none() {
        tracing::warn!(
            dest = %dest.display(),
            "git rev-parse --verify HEAD^{{commit}} failed or returned invalid commit object"
        );
    }
    sha
}

// ===========================================================================
// marketplace 源 git staging / marketplace-source git staging
// ===========================================================================
/// plugin 条目 ID = entry.name / The plugin entry name。
fn entry_plugin_name(entry: &Map<String, Value>) -> Result<String, SkillStagingError> {
    match entry.get("name").and_then(Value::as_str) {
        Some(n) if is_valid_marketplace_name(n.trim()) => Ok(n.trim().to_string()),
        Some(_) => Err(SkillStagingError::new(
            "plugin entry 'name' must be lowercase kebab-case (1-64 characters)",
        )),
        _ => Err(SkillStagingError::new(
            "plugin entry missing required 'name'",
        )),
    }
}

/// 独立 clone plugin 的落点 `<home>/marketplace/.plugins/<mp>/<plugin>/` / External plugin clone dir。
///
/// Git 源（`url`/`github`/`cnb`/`git-subdir`）的 `installPath` 等于该根，或（`git-subdir`）为其后代子目录。
/// 该根是 **plugin 独占**的删除边界：uninstall / gc 只允许删这里（#271）；相对源的 `installPath` 位于
/// 共享 catalog clone（`<home>/marketplace/<mp>/...`），属 marketplace 级缓存，由 marketplace remove/prune 清理。
pub(crate) fn external_plugin_dir(home: &Path, marketplace: &str, plugin: &str) -> PathBuf {
    home.join(SOURCE_MARKETPLACE)
        .join(EXTERNAL_PLUGINS_NS)
        .join(marketplace)
        .join(plugin)
}

/// 扫给定**容器目录**下 `<skill>/SKILL.md` 并注册 / Scan SKILL container dirs and register each。
///
/// #325 六次复审 🔴3：容器/每个 skill 目录/SKILL.md 均经 `path_walk_within_root` no-follow 校验；
/// 出现 symlink/逃逸 → `Err(path_guard_error)`（调用方 fail-closed），不读盘外内容。
fn scan_and_register_plugin_skills(
    marketplace: &str,
    plugin_name: &str,
    skill_dirs: &[PathBuf],
    plugin_root: &Path,
    version: Option<&str>,
    registry: &mut SkillRegistry,
    seen: &mut HashSet<String>,
) -> Result<Vec<String>, SkillStagingError> {
    // 容器去重（解析后路径），保序；先做路径守卫。
    let mut unique_dirs: Vec<PathBuf> = Vec::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    for d in skill_dirs {
        path_walk_within_root(d, plugin_root, false, false).map_err(|e| {
            path_guard_error(format!(
                "plugin skill container path is unsafe (symlink or escape): {e}"
            ))
        })?;
        let rp = normalize_lexical(d);
        if seen_dirs.insert(rp) {
            unique_dirs.push(d.clone());
        }
    }
    let existing: Vec<&PathBuf> = unique_dirs.iter().filter(|d| d.is_dir()).collect();
    if existing.is_empty() {
        tracing::warn!(
            marketplace,
            plugin = plugin_name,
            "plugin has no SKILL container dir; no SKILLs registered"
        );
        return Ok(Vec::new());
    }

    let mut registered = Vec::new();
    for skills_dir in existing {
        let mut entries: Vec<PathBuf> = match std::fs::read_dir(skills_dir) {
            Ok(rd) => {
                let mut dirs = Vec::new();
                for entry in rd.filter_map(Result::ok) {
                    let p = entry.path();
                    let meta = match std::fs::symlink_metadata(&p) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    if meta.file_type().is_symlink() {
                        return Err(path_guard_error(
                            "plugin skill entry is a symlink (refused)",
                        ));
                    }
                    if !meta.is_dir() {
                        continue;
                    }
                    path_walk_within_root(&p, plugin_root, false, false).map_err(|e| {
                        path_guard_error(format!("plugin skill package path is unsafe: {e}"))
                    })?;
                    dirs.push(p);
                }
                dirs
            }
            Err(_) => continue,
        };
        entries.sort();
        for skill_dir in entries {
            let skill_md = skill_dir.join(SKILL_MD);
            path_walk_within_root(&skill_md, plugin_root, false, true).map_err(|e| {
                path_guard_error(format!(
                    "plugin SKILL.md path is unsafe (symlink or escape): {e}"
                ))
            })?;
            if !skill_md.is_file() {
                continue;
            }
            let skill_basename = skill_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let text = match std::fs::read_to_string(&skill_md) {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(marketplace, plugin = plugin_name, skill = skill_basename,
                        error = %e, "plugin skill SKILL.md unreadable, skipped");
                    continue;
                }
            };
            let frontmatter = parse_skill_frontmatter(&text);
            let Some(description) = frontmatter_description(&frontmatter) else {
                tracing::error!(
                    marketplace,
                    plugin = plugin_name,
                    skill = skill_basename,
                    "missing frontmatter 'description', skipped"
                );
                continue;
            };
            let name = match synthesize_marketplace_name(plugin_name, skill_basename) {
                Ok(n) => n,
                Err(e) => {
                    tracing::error!(marketplace, plugin = plugin_name, skill = skill_basename,
                        reason = %e.reason, "skill name synthesis failed, skipped");
                    continue;
                }
            };
            if seen.contains(&name) {
                tracing::error!(name = %name, "duplicate marketplace SKILL name within run, keeping first");
                continue;
            }
            seen.insert(name.clone());
            let skill_ref = build_ref(
                name.clone(),
                format!("{SOURCE_MARKETPLACE}:{marketplace}"),
                None,
                &normalize_lexical(&skill_dir),
                description,
                &frontmatter,
                version.map(String::from),
            );
            if registry.register_or_update(skill_ref) {
                registered.push(name);
            }
        }
    }
    Ok(registered)
}

/// 外部 plugin 树事务动作（#325 七次复审 🔴1）：新建目录 → 失败删除；替换既有目录 → 旧目录先移入同根
/// guarded 备份，失败删除新目录并还原旧目录，全部 plugin 成功后才丢弃备份。
#[derive(Debug)]
enum ExternalPluginAction {
    Created(PathBuf),
    Replaced { original: PathBuf, backup: PathBuf },
}

/// 外部 plugin 备份目录名前缀（`.staging/plugin-backup-*`）。
const PLUGIN_BACKUP_PREFIX: &str = "plugin-backup-";

/// 外部 plugin 树事务（#325 七次复审 🔴1；八次复审 🟡2/🟡3/🟡10）：
/// - 新建目录记 undo（失败删除并清理空父目录）；
/// - 替换既有目录先把旧树移入 guarded `.staging/plugin-backup-*` 备份；**rename 前**落 sidecar marker
///   （保护活动备份不被并发 stale cleanup 按旧 mtime 误删；崩溃遗留按 marker mtime 24h TTL 回收）；
/// - `commit` 删除备份与 marker；`rollback`/`undo_*` 在删新树前严格确认备份是真实目录（拒 symlink/
///   缺失），备份不可用时保留新树并返回错误；显式 rollback 失败保留备份时 marker 升级为 retained
///   （永不 TTL 回收，等待人工恢复）；
/// - 未显式 commit/rollback 即 Drop（panic/取消）→ best-effort rollback。
#[derive(Debug)]
pub(crate) struct ExternalPluginTx {
    actions: Vec<ExternalPluginAction>,
    home: PathBuf,
    resolved: bool,
}

impl ExternalPluginTx {
    pub(crate) fn new(home: &Path) -> Self {
        Self {
            actions: Vec::new(),
            home: home.to_path_buf(),
            resolved: false,
        }
    }

    fn begin_replace(&mut self, ext_dir: &Path) -> Result<(), SkillStagingError> {
        let home = self.home.clone();
        match std::fs::symlink_metadata(ext_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(path_guard_error(
                        "existing external plugin tree is a symlink or non-directory",
                    ));
                }
                let backup = marketplace_work_dir(
                    &home,
                    MARKETPLACE_STAGING_NS,
                    &format!("{PLUGIN_BACKUP_PREFIX}{}", unique_work_id()),
                );
                if !dir_resolves_within(&backup, &home) {
                    return Err(path_guard_error(
                        "external plugin backup path escapes SKILL Home or is symlink",
                    ));
                }
                if let Some(parent) = backup.parent() {
                    std::fs::create_dir_all(parent).map_err(io_err)?;
                }
                // #325 八次复审 🔴2：先落 sidecar marker 再 rename——并发 cleanup 看到 marker 会按
                // marker 自身 mtime 做 TTL（active 备份不因旧目录 mtime>24h 被误删）。
                create_rollback_failed_marker(&backup, &home).map_err(|e| {
                    SkillStagingError::new(format!(
                        "failed to create external plugin backup marker: {e}"
                    ))
                })?;
                if let Err(e) = std::fs::rename(ext_dir, &backup) {
                    remove_rollback_failed_marker(&backup, &home);
                    return Err(SkillStagingError::new(format!(
                        "failed to back up existing external plugin tree: {e}"
                    )));
                }
                self.actions.push(ExternalPluginAction::Replaced {
                    original: ext_dir.to_path_buf(),
                    backup,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.actions
                    .push(ExternalPluginAction::Created(ext_dir.to_path_buf()));
            }
            Err(e) => {
                return Err(io_err(e));
            }
        }
        Ok(())
    }

    fn undo_action(action: ExternalPluginAction, home: &Path) -> Result<(), SkillStagingError> {
        match action {
            ExternalPluginAction::Created(dir) => {
                if !remove_workdir_entry(&dir, home) {
                    return Err(SkillStagingError::new(format!(
                        "failed to remove created external plugin tree: {}",
                        dir.display()
                    )));
                }
                // 清理空父目录（`.plugins/<mp>`，必要时 `.plugins`），恢复「操作前不存在」。
                let stop = home.join(SOURCE_MARKETPLACE);
                let mut cur = dir.parent();
                while let Some(parent) = cur {
                    if parent == stop || path_walk_within_root(parent, home, false, false).is_err()
                    {
                        break;
                    }
                    if std::fs::remove_dir(parent).is_err() {
                        break;
                    }
                    cur = parent.parent();
                }
                Ok(())
            }
            ExternalPluginAction::Replaced { original, backup } => {
                // #325 八次复审 🟡3：删新树前严格确认备份是真实目录（存在、非 symlink、守卫内）；
                // 不可用则保留新树并返回错误（不得因 dir_resolves_within 允许缺失叶子而先删新树）。
                if !external_plugin_backup_restorable(&backup, home) {
                    tracing::error!(
                        original = %original.display(),
                        backup = %backup.display(),
                        "external plugin backup missing or unsafe; keeping new tree"
                    );
                    return Err(SkillStagingError::new(format!(
                        "external plugin backup missing or unsafe: {}",
                        backup.display()
                    )));
                }
                if !remove_workdir_entry(&original, home) {
                    mark_external_plugin_backup_retained(&backup, home);
                    tracing::error!(
                        original = %original.display(),
                        backup = %backup.display(),
                        "failed to remove new external plugin tree during rollback; backup retained for manual recovery"
                    );
                    return Err(SkillStagingError::new(format!(
                        "failed to remove new external plugin tree during rollback: {}",
                        original.display()
                    )));
                }
                if let Err(e) = std::fs::rename(&backup, &original) {
                    mark_external_plugin_backup_retained(&backup, home);
                    tracing::error!(
                        original = %original.display(),
                        backup = %backup.display(),
                        error = %e,
                        "failed to restore external plugin backup; backup retained for manual recovery"
                    );
                    return Err(SkillStagingError::new(format!(
                        "failed to restore external plugin backup: {e}"
                    )));
                }
                remove_rollback_failed_marker(&backup, home);
                Ok(())
            }
        }
    }

    fn truncate_undo(&mut self, len: usize) -> Result<(), SkillStagingError> {
        let home = self.home.clone();
        let mut first_error: Option<SkillStagingError> = None;
        while self.actions.len() > len {
            if let Some(action) = self.actions.pop() {
                if let Err(e) = Self::undo_action(action, &home) {
                    tracing::error!(error = %e, "external plugin undo step failed");
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn undo_last(&mut self) -> Result<(), SkillStagingError> {
        let home = self.home.clone();
        match self.actions.pop() {
            Some(action) => Self::undo_action(action, &home),
            None => Ok(()),
        }
    }

    pub(crate) fn rollback(&mut self) -> Result<(), SkillStagingError> {
        let home = self.home.clone();
        let mut first_error: Option<SkillStagingError> = None;
        while let Some(action) = self.actions.pop() {
            if let Err(e) = Self::undo_action(action, &home) {
                tracing::error!(error = %e, "external plugin rollback step failed");
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
        self.resolved = true;
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub(crate) fn commit(&mut self) {
        self.resolved = true;
        let home = self.home.clone();
        for action in self.actions.drain(..) {
            if let ExternalPluginAction::Replaced { backup, .. } = action {
                if remove_workdir_entry(&backup, &home) {
                    remove_rollback_failed_marker(&backup, &home);
                } else {
                    tracing::warn!(
                        backup = %backup.display(),
                        "failed to discard external plugin backup after commit"
                    );
                }
            }
        }
    }
}

impl Drop for ExternalPluginTx {
    fn drop(&mut self) {
        if !self.resolved {
            if let Err(e) = self.rollback() {
                tracing::error!(
                    error = %e,
                    "external plugin tx dropped unresolved; rollback failed (backup marker retained)"
                );
            }
        }
    }
}

/// 外部 plugin 备份是否可安全还原：必须存在、lstat 为真实目录（拒 symlink）、并经共享路径守卫。
fn external_plugin_backup_restorable(backup: &Path, home: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(backup),
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir()
    ) && path_walk_within_root(backup, home, false, false).is_ok()
}

/// 解析 plugin source 并 clone/定位其根，返回 `(plugin_root, version_fallback_sha)` / Resolve & locate a plugin root。
///
/// # Errors
/// source 解析 / clone 失败 → [`SkillSourceError`] / [`SkillStagingError`]（调用方据失败降级）。
// `pub(crate)`：plugin installer（SET-05 #69）独立定位 plugin 根（在 stage 前读 bundled servers /
// 冲突预检 / 记录 installPath）；与 [`stage_one_plugin`] 复用同一定位逻辑、不重复 clone（缓存命中）。
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn locate_plugin_root(
    marketplace: &str,
    plugin_name: &str,
    entry: &Map<String, Value>,
    catalog_dir: &Path,
    plugin_root_base: &str,
    home: &Path,
    catalog_sha: Option<&str>,
    refresh: bool,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(PathBuf, Option<String>), SkillStagingError> {
    let mut tx = ExternalPluginTx::new(home);
    let result = locate_plugin_root_tx(
        marketplace,
        plugin_name,
        entry,
        catalog_dir,
        plugin_root_base,
        home,
        catalog_sha,
        refresh,
        timeout,
        env,
        &mut tx,
        true,
    )
    .await;
    match &result {
        Ok(_) => tx.commit(),
        Err(e) => {
            if let Err(rb) = tx.rollback() {
                tracing::error!(
                    error = %rb,
                    "failed to rollback external plugin tree after locate failure"
                );
                return Err(SkillStagingError::new(format!(
                    "{e}; failed to rollback external plugin tree: {rb}"
                )));
            }
        }
    }
    result
}

/// 判断既有外部 plugin clone 是否可安全复用，返回其 HEAD（`None` = 不复用，走 guarded re-clone）。
///
/// #325 七次复审 🔴2 / 八次复审 🔴1、🟡6、🟡14：
/// - `!ext_dir.exists()` → 不复用；
/// - `refresh && spec.sha.is_none()` → 不复用（且不读 HEAD，减少 git 子进程）；
/// - 其余情况一次读取 git 仓库根校验 + origin + HEAD（不重复 `rev-parse`/`--show-toplevel`）；
/// - 必须 HEAD 可解析（unborn/corrupt HEAD 不复用）；sha 锁定（sha-pin 例外）时 HEAD 必须等于 sha；
/// - 必须是 git 仓库根 + origin 与 `spec.url` 同源（`same_source_url` / `compare_marketplace_sources == Same`）。
async fn external_plugin_reusable_head(
    ext_dir: &Path,
    spec: &GitCloneSpec,
    refresh: bool,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Option<String> {
    if !ext_dir.exists() {
        return None;
    }
    if refresh && spec.sha.is_none() {
        return None;
    }
    if !is_git_repo_root(ext_dir, timeout, env).await {
        return None;
    }
    let dir_s = ext_dir.to_string_lossy().into_owned();
    let origin = run_git(&["-C", &dir_s, "remote", "get-url", "origin"], timeout, env)
        .await
        .ok()
        .map(|out| out.trim().to_string())
        .filter(|url| !url.is_empty())?;
    let head = resolve_head_commit_sha(&dir_s, timeout, env).await?;
    if let Some(sha) = &spec.sha {
        if &head != sha {
            return None;
        }
    }
    let same = same_source_url(&spec.url, &origin) || {
        let spec_source = serde_json::json!({"type": "git", "url": spec.url});
        let origin_source = serde_json::json!({"type": "git", "url": origin});
        compare_marketplace_sources(&origin_source, &spec_source) == MarketplaceSourceRelation::Same
    };
    same.then_some(head)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn locate_plugin_root_tx(
    marketplace: &str,
    plugin_name: &str,
    entry: &Map<String, Value>,
    catalog_dir: &Path,
    plugin_root_base: &str,
    home: &Path,
    catalog_sha: Option<&str>,
    refresh: bool,
    timeout: Duration,
    env: Option<&EnvMap>,
    tx: &mut ExternalPluginTx,
    allow_network_clone: bool,
) -> Result<(PathBuf, Option<String>), SkillStagingError> {
    // #325 五次复审 🔴4：catalog 路径先过共享边界守卫（catalog 自身/中间段 symlink/逃逸 → fail-closed，
    // 在任何读清单/plugin root 之前）。
    if !dir_resolves_within(catalog_dir, home) {
        tracing::error!(
            marketplace = %untrusted_name_for_display(marketplace),
            plugin = %plugin_name,
            "plugin locate: catalog directory escapes SKILL Home or is symlink; refusing"
        );
        return Err(path_guard_error(
            "plugin catalog path escapes SKILL Home or is symlink",
        ));
    }
    let Some(raw_source) = entry.get("source") else {
        return Err(SkillStagingError::new(
            "plugin entry missing required 'source'",
        ));
    };
    let resolved = resolve_plugin_source(raw_source, plugin_root_base)
        .map_err(|e: SkillSourceError| SkillStagingError::new(e.to_string()))?;
    // #278：只有 Local（marketplace clone 内相对源）根缺失才可能源于 0.5.0 旧卸载删除共享
    // catalog 子树；Git 源 clone 后根缺失属 manifest/subdir/clone 问题，不能误导用户去 remove。
    let is_local = matches!(&resolved, ResolvedPluginSource::Local(_));

    let (plugin_root, version_fallback) = match resolved {
        ResolvedPluginSource::Local(local) => {
            let plugin_root = normalize_lexical(&catalog_dir.join(&local.rel_path));
            if !is_within(&plugin_root, &normalize_lexical(catalog_dir)) {
                return Err(path_guard_error(format!(
                    "relative plugin source escapes marketplace clone: {:?}",
                    local.rel_path
                )));
            }
            // #325 五次复审 🔴4：plugin root 守卫（含中间段 symlink / 叶子非目录/逃逸）。
            if !dir_resolves_within(&plugin_root, home) {
                tracing::error!(
                    marketplace = %untrusted_name_for_display(marketplace),
                    plugin = %plugin_name,
                    "plugin root escapes SKILL Home or is symlink; refusing local plugin"
                );
                return Err(path_guard_error(
                    "plugin root escapes SKILL Home or is symlink",
                ));
            }
            (plugin_root, catalog_sha.map(String::from))
        }
        ResolvedPluginSource::Git(spec) => {
            let ext_dir = external_plugin_dir(home, marketplace, plugin_name);
            // #325 五次复审 🔴4：外部 plugin 树（`.plugins/...`）任何读写/clone 前守卫——`.plugins`
            // 中间 symlink / 叶子 symlink / 叶子普通文件一律拒绝，零删除零 clone 零注册。
            if !dir_resolves_within(&ext_dir, home) {
                tracing::error!(
                    marketplace = %untrusted_name_for_display(marketplace),
                    plugin = %plugin_name,
                    "external plugin tree escapes SKILL Home or is symlink; refusing"
                );
                return Err(path_guard_error(
                    "external plugin tree escapes SKILL Home or is symlink",
                ));
            }
            let head = match external_plugin_reusable_head(&ext_dir, &spec, refresh, timeout, env)
                .await
            {
                Some(head) => Some(head),
                None if !allow_network_clone => {
                    return Err(SkillStagingError::new(
                        "external plugin tree missing or unusable; offline mode does not clone",
                    ));
                }
                None => {
                    // #325 七次复审 🔴1：外部树替换纳入事务——先把旧目录移入 guarded 备份（不存在则记新建），
                    // 全部 plugin 成功后由外层 commit 丢弃备份；失败由调用方 rollback 还原/删除。
                    tx.begin_replace(&ext_dir)?;
                    match git_clone_plugin(&spec, &ext_dir, home, timeout, env).await {
                        Ok(_) => git_head_sha(&ext_dir, timeout, env).await,
                        Err(e) => {
                            if let Err(rb) = tx.undo_last() {
                                tracing::error!(error = %rb, "failed to rollback external plugin tree after clone failure");
                                return Err(SkillStagingError::new(format!(
                                    "{e}; failed to rollback external plugin tree: {rb}"
                                )));
                            }
                            return Err(e);
                        }
                    }
                }
            };
            let plugin_root = match &spec.subdir {
                Some(subdir) => ext_dir.join(subdir),
                None => ext_dir,
            };
            if !dir_resolves_within(&plugin_root, home) {
                tracing::error!(
                    marketplace = %untrusted_name_for_display(marketplace),
                    plugin = %plugin_name,
                    "plugin root escapes SKILL Home or is symlink; refusing"
                );
                return Err(path_guard_error(
                    "plugin root escapes SKILL Home or is symlink",
                ));
            }
            (plugin_root, head)
        }
    };

    if !plugin_root.is_dir() {
        // #278：0.5.1 之前的卸载会删除共享 catalog 子树（相对源插件），且 `marketplace refresh`
        // 的 `git pull` 保留本地删除、无法可靠自愈——错误里给出完整恢复链（B 方案，不自动迁移）：
        // ① 先确认**上游**仓库仍有该路径（本地 clone 就是被破坏的 repo，看它会误判为 manifest 失真），
        //    并记下 URL / 注册名 / autoUpdate / 各插件 scope、projectPath、version。受损插件已被旧版
        //    uninstall 移除安装意图与账本 → `plugin list`/`plugin info` 可能查不到，须从原安装命令或
        //    shell 历史取；取不到就按默认 user scope / 当前版本恢复；
        // ② remove 默认级联卸载该 marketplace 全部插件并撤销 trust，`--keep-plugins` 会留孤儿账本；
        // ③ 重加必须 `--name` 沿用原名（否则从 URL 派生新名、旧 pid install 失败），autoUpdate 需重设；
        // ④ 逐插件按原 scope 重装（project/local 以 cwd 作 projectPath，须在原项目目录执行；多 scope
        //    各装一次）；`--version` 仅写回账本 version 字段、**不锁定内容**；此前启用的重新 enable。
        // 文案只用字面占位符：marketplace 名/相对路径可能内嵌 URL 派生凭据，一律不回显。
        let msg = if is_local {
            "plugin root not found after source resolution. This may be a marketplace catalog \
             damaged by a pre-0.5.1 uninstall (relative-source plugins). If so, first confirm the \
             path exists in the upstream marketplace repo (not the local clone), and record the \
             source URL, registered name, autoUpdate flag, and each plugin's scope/projectPath/\
             version. Note: damaged plugins were already uninstalled by the old version, so \
             'plugin list --available'/'plugin info' may no longer list them -- recover those \
             values from your original install command or shell history, otherwise restore with \
             the default scope and current version. Recover with: 'marketplace remove <name>' \
             (WARNING: cascades uninstall of ALL plugins from that marketplace and revokes its \
             trust; do NOT pass --keep-plugins), then 'marketplace add <git-url> --trust' (the \
             registered name comes from the manifest top-level name; if it differs from the old \
             name, migrate references first with 'marketplace migrate' -- see \
             docs/computer/marketplace-name-migration.md; add --auto-update if it was set), reinstall each \
             plugin per original scope (project/local: run inside the original project directory; \
             '--version' only restores the ledger version field, it does not pin content), and \
             'plugin enable <plugin>@<name>' for plugins previously enabled. See \
             https://github.com/A2C-SMCP/rust-sdk/blob/v0.5.1/docs/computer/marketplace-0.5.1-migration.md"
        } else {
            "plugin root not found after source resolution"
        };
        return Err(SkillStagingError::new(msg));
    }
    Ok((plugin_root, version_fallback))
}

/// 解析 plugin source → 定位根 → 扫描注册其 SKILL / Resolve source, locate root, scan & register。
#[allow(clippy::too_many_arguments)]
async fn stage_one_plugin(
    marketplace: &str,
    plugin_name: &str,
    entry: &Map<String, Value>,
    catalog_dir: &Path,
    plugin_root_base: &str,
    home: &Path,
    registry: &mut SkillRegistry,
    seen: &mut HashSet<String>,
    catalog_sha: Option<&str>,
    refresh: bool,
    timeout: Duration,
    env: Option<&EnvMap>,
    tx: &mut ExternalPluginTx,
    offline: bool,
) -> Result<Vec<String>, SkillStagingError> {
    let (plugin_root, version_fallback) = locate_plugin_root_tx(
        marketplace,
        plugin_name,
        entry,
        catalog_dir,
        plugin_root_base,
        home,
        catalog_sha,
        refresh,
        timeout,
        env,
        tx,
        !offline,
    )
    .await?;
    let plugin_manifest = read_plugin_metadata_checked(&plugin_root).map_err(|e| {
        path_guard_error(format!(
            "plugin manifest path rejected (symlink or escape): {e}"
        ))
    })?;
    // #325 七次复审 🟡12：mcp-servers 目录/条目在 staging 即做 no-follow 枚举守卫（mcp-servers dir 或
    // 任一 json/条目 symlink/逃逸 → path guard refusal 升级为整体 stage 失败，不等到 install）。
    enumerate_bundled_server_files_checked(&plugin_root).map_err(|e| {
        path_guard_error(format!(
            "plugin mcp-servers path rejected (symlink or escape): {e}"
        ))
    })?;
    // strict mode 冲突检测（§4.4）：strict=false + plugin.json 声明组件 → 错误（外层降级）。
    check_strict_conflict(entry, &plugin_manifest)
        .map_err(|e: PluginManifestError| SkillStagingError::new(e.to_string()))?;
    let version = resolve_plugin_version(entry, &plugin_manifest, version_fallback.as_deref());
    let skill_dirs = plugin_skill_container_dirs(
        entry,
        &plugin_manifest,
        &plugin_root,
        entry_is_strict(entry),
    )
    .map_err(|e| {
        path_guard_error(format!(
            "plugin skills path rejected (symlink or escape): {e}"
        ))
    })?;
    scan_and_register_plugin_skills(
        marketplace,
        plugin_name,
        &skill_dirs,
        &plugin_root,
        version.as_deref(),
        registry,
        seen,
    )
}

/// plugin 的 SKILL 容器目录集合：约定 `<root>/skills` + 覆写目录（`entry.skills` 恒取，
/// `plugin.json.skills` 仅 strict）/ SKILL container dirs for a plugin root。
///
/// #325 六次复审 🔴3：容器/覆盖目录均做 no-follow 路径守卫（symlink/逃逸 → Err）。
/// 与 [`scan_and_register_plugin_skills`] 的扫描入口同源，供 enable 预检与 staging 共用。
pub(crate) fn plugin_skill_container_dirs(
    entry: &Map<String, Value>,
    plugin_manifest: &Map<String, Value>,
    plugin_root: &Path,
    strict: bool,
) -> Result<Vec<PathBuf>, PluginManifestError> {
    let base = plugin_root.join(SKILLS_SUBDIR);
    path_walk_within_root(&base, plugin_root, false, false).map_err(|e| {
        PluginManifestError(format!(
            "skills container path is unsafe (symlink or escape): {e}"
        ))
    })?;
    let mut dirs = vec![base];
    dirs.extend(resolve_skill_override_dirs_checked(
        entry,
        plugin_manifest,
        plugin_root,
        strict,
    )?);
    Ok(dirs)
}

/// 容器目录中是否存在至少一个可投影 SKILL 包（`<dir>/<skill>/SKILL.md` 是文件）。
///
/// #325 六次复审 🔴3：safe 版本校验容器/每个 skill 目录/SKILL.md 无 symlink/越界，违规 → Err。
/// 镜像 [`scan_and_register_plugin_skills`] 的最小可投影判据（不解析 frontmatter）；用于 enable 预检判断
/// 「插件声明的 skills 内容是否还在」，**不**替代 staging 的逐 skill 校验与降级。
pub(crate) fn has_projectable_skill(
    skill_dirs: &[PathBuf],
    plugin_root: &Path,
) -> Result<bool, PluginManifestError> {
    let mut found = false;
    for dir in skill_dirs {
        path_walk_within_root(dir, plugin_root, false, false).map_err(|e| {
            PluginManifestError(format!(
                "skills container path is unsafe (symlink or escape): {e}"
            ))
        })?;
        if !dir.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| PluginManifestError(format!("skills container unreadable: {e}")))?;
        for entry in entries.filter_map(Result::ok) {
            let p = entry.path();
            let meta = std::fs::symlink_metadata(&p)
                .map_err(|e| PluginManifestError(format!("skill entry stat failed: {e}")))?;
            if meta.file_type().is_symlink() {
                return Err(PluginManifestError(
                    "skill entry is a symlink (refused)".to_string(),
                ));
            }
            if !meta.is_dir() {
                continue;
            }
            path_walk_within_root(&p, plugin_root, false, false)
                .map_err(|e| PluginManifestError(format!("skill directory path is unsafe: {e}")))?;
            let skill_md = p.join(SKILL_MD);
            path_walk_within_root(&skill_md, plugin_root, false, true).map_err(|e| {
                PluginManifestError(format!("SKILL.md path is unsafe (symlink or escape): {e}"))
            })?;
            if skill_md.is_file() {
                // #325 六次复审 🔴3：不提前返回——同容器后续 symlink 条目也必须被拒绝（防隐藏恶意 repo）。
                found = true;
            }
        }
    }
    Ok(found)
}

/// marketplace 源 staging 选项 / options for [`stage_marketplace_skills`]。
#[derive(Default)]
pub struct MarketplaceStageOptions<'a> {
    /// 仅物化这些 plugin（`None` = 全部）；#62 注入 enabledPlugins ∩ installed / plugin allowlist。
    pub plugin_filter: Option<&'a HashSet<String>>,
    /// 物化记录的 autoUpdate 旗 / autoUpdate flag。
    pub auto_update: bool,
    /// `true` → 已存在 catalog 走 pull（**#325 起被守卫拒绝**，见 [`stage_marketplace_skills`]）、
    /// clone 缺失时正常 clone / refresh mode.
    pub refresh: bool,
    /// 单次 git 操作超时（`None` → [`DEFAULT_GIT_TIMEOUT`]）/ per-op timeout。
    pub timeout: Option<Duration>,
    /// git 子进程环境（`None` → 进程环境）/ git env。
    pub env: Option<&'a EnvMap>,
    /// `known_marketplaces.json` 记录器（`None` → 跳过记录，#67 注入）/ store recorder。
    pub recorder: Option<&'a dyn KnownMarketplaceRecorder>,
    /// `true` → 严格离线复用：缺失/不可用的外部 Git plugin 树不得 clone（逐 plugin 降级），仅本地树可复用。
    /// #326 七轮 🟡8：rebuild/recovery/reconcile 离线分支必须置 true；默认 false（显式 refresh/install 在线路径）。
    pub offline: bool,
}

/// clone/refresh **单个** marketplace 并物化其 plugin SKILL → 注册进 Registry / Stage one marketplace's SKILLs。
///
/// 公开 wrapper 返回本次成功注册 / 刷新的 SKILL name 列表；plugin 级失败降级跳过。**结构化内部结果**
/// （crate 内部 `stage_marketplace_skills_checked`）在路径守卫拒绝 / clone 失败 / 清单不可读 / `plugins`
/// 非数组时返回 `failure: Some(...)` 且不写 recorder/账本，管理调用方（recovery / install / enable /
/// reconcile）fail-closed 使用该结果。
///
/// # ⚠️ 低层原语（#267 审查 🟡6 / #325 强制守卫 / #326 六轮）
/// `refresh = true` 时本函数走**原地 `git pull`**，**不**执行 §5.14 来料清单名预校验；clone 缺失时亦走
/// 低层 `git_clone_marketplace`（**不**做 baseline/§5.14 清单身份预校验，也没有 known baseline 参数）。
/// 管理入口（rebuild / recovery / `marketplace add/refresh` / `reconcile` / install/enable ensure）MUST NOT
/// 直接依赖本函数做身份校验——它们必须经 `refresh_marketplace_clone` / `refresh_marketplace_working_copy` /
/// `stage_marketplace_offline_or_clone_guarded` / 共享 installer ensure 的守卫路径（fetch → 清单校验 →
/// ff / staged swap 或离线校验）。
///
/// #325 起守卫**强制**：clone 已存在且 `refresh=true` 时本函数直接拒绝执行（ERROR + 返回空，不 pull、
/// 不写账本）。clone 缺失时 `refresh=true` 仍正常 clone（无既有内容可绕过）。crate 内测试夹具如需
/// 低层原地 pull，使用 crate 内部的 `stage_marketplace_skills_unguarded`（非公开 API，仅 `cfg(test)`）。
pub async fn stage_marketplace_skills(
    name: &str,
    source: &Value,
    registry: &mut SkillRegistry,
    home: &Path,
    options: MarketplaceStageOptions<'_>,
) -> Vec<String> {
    // #325 七次复审 🟡13：失败（守卫/清单/结构）必须回滚 staging 前 registry 快照并返回空——不得把
    // failure 前已部分注册的 SKILL 留在 registry（rebuild_registry 等公开调用方据此 fail-closed）。
    let snapshot = registry.clone();
    let result =
        stage_marketplace_skills_inner(name, source, registry, home, options, false, true).await;
    if result.failure.is_some() {
        *registry = snapshot;
        Vec::new()
    } else {
        result.registered
    }
}

/// #325 五次复审 🟡7：结构化 stage 结果（成功列表 + 可选失败状态）。
///
/// 公开 [`stage_marketplace_skills`] 仍返回 `Vec<String>`；管理调用方（recovery / install / enable /
/// reconcile）改用 [`stage_marketplace_skills_checked`] 以便在守卫拒绝 / 克隆失败 / 清单不可读时
/// fail-closed（不写账本/意图、不报恢复成功）。
#[derive(Debug, Clone, Default)]
pub(crate) struct MarketplaceStageResult {
    /// 本次成功注册 / 刷新的 SKILL 名列表。
    pub registered: Vec<String>,
    /// #326 十二轮 🟡5：per-plugin 降级跳过/失败但未升级整体失败的 plugin 名（供 recovery 不误报 restored）。
    pub failed_plugins: Vec<String>,
    /// 守卫/预检失败（`Some` = 必须 fail-closed；`None` = 成功或仅 plugin 级降级跳过）。
    pub failure: Option<MarketplaceStageError>,
    /// 失败细分类（#325 七次复审 🟡15；供 refresh 独立诊断码；不改变公开错误变体）。
    pub failure_class: Option<MarketplaceFailureClass>,
    /// stage 观测到的 clone HEAD（不依赖 recorder；供 offline persist 前重验）。
    pub commit_sha: Option<String>,
    /// stage 观测到的清单内容摘要（sha256；供 persist 前检测 plugins 内容漂移）。
    pub manifest_digest: Option<String>,
}

/// 清单内容摘要（sha256 of canonical JSON map）/ manifest content digest。
pub(crate) fn manifest_digest(manifest: &Map<String, Value>) -> Option<String> {
    serde_json::to_vec(manifest)
        .ok()
        .map(|bytes| smcp::utils::hash::sha256_hex(&bytes))
}

fn stage_failure(failure: MarketplaceStageError) -> MarketplaceStageResult {
    stage_failure_class(failure, None)
}

fn stage_failure_class(
    failure: MarketplaceStageError,
    failure_class: Option<MarketplaceFailureClass>,
) -> MarketplaceStageResult {
    MarketplaceStageResult {
        registered: Vec::new(),
        failed_plugins: Vec::new(),
        failure: Some(failure),
        failure_class,
        commit_sha: None,
        manifest_digest: None,
    }
}

/// crate 内部结构化 stage（供 recovery / installer / reconciler 等管理调用方使用）。
pub(crate) async fn stage_marketplace_skills_checked(
    name: &str,
    source: &Value,
    registry: &mut SkillRegistry,
    home: &Path,
    options: MarketplaceStageOptions<'_>,
) -> MarketplaceStageResult {
    stage_marketplace_skills_inner(name, source, registry, home, options, false, true).await
}

/// 离线 no-clone 结构化 stage：缺失 catalog clone 时返回结构化失败，绝不 clone（#326 十二轮 🟡6）。
pub(crate) async fn stage_marketplace_skills_checked_no_clone(
    name: &str,
    source: &Value,
    registry: &mut SkillRegistry,
    home: &Path,
    options: MarketplaceStageOptions<'_>,
) -> MarketplaceStageResult {
    stage_marketplace_skills_inner(name, source, registry, home, options, false, false).await
}

/// #325（crate 内部/测试夹具）：显式允许低层 `refresh=true` 的原地 `git pull`（绕过 §5.14 来料校验）。
///
/// 仅供 crate 内测试夹具与非管理底层复用；公开 API 不暴露该旁路。
#[cfg(test)]
pub(crate) async fn stage_marketplace_skills_unguarded(
    name: &str,
    source: &Value,
    registry: &mut SkillRegistry,
    home: &Path,
    options: MarketplaceStageOptions<'_>,
) -> Vec<String> {
    stage_marketplace_skills_inner(name, source, registry, home, options, true, true)
        .await
        .registered
}

async fn stage_marketplace_skills_inner(
    name: &str,
    source: &Value,
    registry: &mut SkillRegistry,
    home: &Path,
    options: MarketplaceStageOptions<'_>,
    allow_unguarded_refresh: bool,
    allow_clone_missing: bool,
) -> MarketplaceStageResult {
    let timeout = options.timeout.unwrap_or(DEFAULT_GIT_TIMEOUT);
    let env = options.env;

    // 防御纵深：name 直接作路径段，仅接受严格 kebab marketplace 名（拒 `..` / `/` 穿越）。
    if !is_valid_marketplace_name(name) {
        tracing::error!(
            marketplace = %untrusted_name_for_display(name),
            "marketplace name invalid (strict-kebab 1-64), skipped"
        );
        return stage_failure(MarketplaceStageError::InvalidRegisteredName);
    }

    let url = match marketplace_clone_url(source) {
        Ok(u) => u,
        Err(_) => {
            tracing::error!(marketplace = name, "invalid marketplace source, skipped");
            return stage_failure(MarketplaceStageError::SourceInvalid);
        }
    };

    let clone_dir = marketplace_skill_dir(home, name, &[]);
    // #325 四次复审：clone/refresh 前先过共享路径边界守卫（叶子/中间段 symlink/逃逸 → 拒绝，不读不注册）。
    if !dir_resolves_within(&clone_dir, home) {
        tracing::error!(
            marketplace = name,
            "marketplace clone path escapes SKILL Home or is symlink; skipped"
        );
        return stage_failure(MarketplaceStageError::WorkDirIo {
            marketplace: name.to_string(),
        });
    }
    let mut changed = false;
    let clone_result = if clone_dir.exists() {
        if options.refresh {
            if !allow_unguarded_refresh {
                // #325：强制守卫——原地 pull 绕过 §5.14 来料清单名校验，必须走守卫原语。
                tracing::error!(
                    marketplace = %name,
                    "stage_marketplace_skills: refusing unguarded refresh=true on existing clone \
                     (use refresh_marketplace_working_copy / refresh_marketplace_clone)"
                );
                return stage_failure(MarketplaceStageError::WorkDirIo {
                    marketplace: name.to_string(),
                });
            }
            changed = true;
            git_refresh_marketplace(&clone_dir, &url, home, timeout, env).await
        } else {
            Ok(())
        }
    } else if allow_clone_missing {
        changed = true;
        git_clone_marketplace(&url, &clone_dir, home, timeout, env).await
    } else {
        tracing::error!(
            marketplace = name,
            "stage_marketplace_skills: offline/no-clone mode refusing clone for missing clone"
        );
        return stage_failure(MarketplaceStageError::CloneFailed {
            marketplace: name.to_string(),
        });
    };
    if let Err(e) = clone_result {
        tracing::error!(marketplace = name, error = %e, "clone/refresh failed, skipped");
        return stage_failure(MarketplaceStageError::CloneFailed {
            marketplace: name.to_string(),
        });
    }

    let commit_sha = git_head_sha(&clone_dir, timeout, env).await;
    let manifest = match read_marketplace_manifest_classified(&clone_dir) {
        Ok(m) => m,
        Err(e) => {
            let failure_class = classify_manifest_read_error(&e);
            let err = e.into_error();
            tracing::error!(marketplace = name, error = %err, "manifest invalid, skipped (clone kept)");
            // #325 六次复审 🟡7：清单不可读必须 fail-closed（不再 false-health 空成功）。
            return stage_failure_class(MarketplaceStageError::ManifestUnreadable, failure_class);
        }
    };
    if let Err(class) = validate_manifest_plugins_array(&manifest) {
        tracing::error!(
            marketplace = name,
            "manifest 'plugins' is missing or not an array, skipped"
        );
        return stage_failure_class(MarketplaceStageError::ManifestUnreadable, Some(class));
    }
    let manifest_digest = manifest_digest(&manifest);

    let (registered, failed_plugins, failure) = stage_plugins_from_manifest(
        name,
        &manifest,
        &clone_dir,
        registry,
        home,
        options.plugin_filter,
        commit_sha.as_deref(),
        options.refresh,
        timeout,
        env,
        options.offline,
    )
    .await;
    // #325 五次复审 🟡7：守卫/清单失败不写账本记录（fail-closed）；仅健康 stage 记录。
    if failure.is_none() {
        if let Some(recorder) = options.recorder {
            recorder.record(KnownMarketplaceRecord {
                name,
                source,
                install_location: &normalize_lexical(&clone_dir),
                commit_sha: commit_sha.as_deref(),
                auto_update: options.auto_update,
                changed,
            });
        }
    }
    MarketplaceStageResult {
        registered,
        failed_plugins,
        failure,
        failure_class: None,
        commit_sha,
        manifest_digest,
    }
}

/// 从已就位 catalog 的清单逐个 stage plugin（失败降级跳过）/ Stage plugins from a materialized catalog。
#[allow(clippy::too_many_arguments)]
async fn stage_plugins_from_manifest(
    name: &str,
    manifest: &Map<String, Value>,
    clone_dir: &Path,
    registry: &mut SkillRegistry,
    home: &Path,
    plugin_filter: Option<&HashSet<String>>,
    commit_sha: Option<&str>,
    refresh: bool,
    timeout: Duration,
    env: Option<&EnvMap>,
    offline: bool,
) -> (Vec<String>, Vec<String>, Option<MarketplaceStageError>) {
    let mut registered: Vec<String> = Vec::new();
    let mut failed_plugins: Vec<String> = Vec::new();
    let Some(plugins) = manifest_plugins_array(manifest) else {
        tracing::error!(
            marketplace = name,
            "manifest 'plugins' is not an array, skipped"
        );
        // #325 六次复审 🟡7：结构非法 → ManifestUnreadable（fail-closed）。
        return (
            registered,
            failed_plugins,
            Some(MarketplaceStageError::ManifestUnreadable),
        );
    };

    let plugin_root_base = resolve_plugin_root_base(manifest);
    let mut seen: HashSet<String> = HashSet::new();
    let mut tx = ExternalPluginTx::new(home);
    for entry_val in plugins {
        let Some(entry) = entry_val.as_object() else {
            tracing::error!(marketplace = name, "non-object plugin entry, skipped");
            continue;
        };
        let plugin_name = match entry_plugin_name(entry) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(marketplace = name, error = %e, "plugin entry invalid, skipped");
                continue;
            }
        };
        if let Some(filter) = plugin_filter {
            if !filter.contains(&plugin_name) {
                continue;
            }
        }
        let actions_before = tx.actions.len();
        match stage_one_plugin(
            name,
            &plugin_name,
            entry,
            clone_dir,
            &plugin_root_base,
            home,
            registry,
            &mut seen,
            commit_sha,
            refresh,
            timeout,
            env,
            &mut tx,
            offline,
        )
        .await
        {
            Ok(names) => registered.extend(names),
            Err(e) => {
                // 本 plugin 自身可能已替换/新建外部树：先撤回本 plugin 的动作，再按错误类型决定整体。
                if let Err(rb) = tx.truncate_undo(actions_before) {
                    tracing::error!(
                        marketplace = name,
                        plugin = %plugin_name,
                        error = %rb,
                        "failed to undo external plugin tree change after plugin staging failure"
                    );
                    if let Err(rb2) = tx.rollback() {
                        tracing::error!(marketplace = name, error = %rb2, "external plugin tree rollback also failed");
                    }
                    failed_plugins.push(plugin_name.clone());
                    return (
                        registered,
                        failed_plugins,
                        Some(MarketplaceStageError::WorkDirIo {
                            marketplace: name.to_string(),
                        }),
                    );
                }
                tracing::error!(marketplace = name, plugin = %plugin_name, error = %e,
                    "plugin staging failed, skipped");
                // #325 五次复审 🟡7：路径守卫拒绝（`.plugins`/catalog/plugin root 逃逸/symlink）
                // 不得被 per-plugin 降级吞掉——升级为结构化失败，管理调用方 fail-closed。
                if is_path_guard_error(&e) {
                    // #325 七次复审 🔴1：任一 plugin 失败（guard 等）回滚本 stage 已做的外部 plugin 树变更。
                    if let Err(rb) = tx.rollback() {
                        tracing::error!(
                            marketplace = name,
                            error = %rb,
                            "external plugin tree rollback failed after guard failure"
                        );
                    }
                    failed_plugins.push(plugin_name.clone());
                    return (
                        registered,
                        failed_plugins,
                        Some(MarketplaceStageError::WorkDirIo {
                            marketplace: name.to_string(),
                        }),
                    );
                }
                // #326 十二轮 🟡5：per-plugin 降级失败记录 plugin 名，供 recovery 不计入 restored_plugins。
                failed_plugins.push(plugin_name);
            }
        }
    }
    // 全部 plugin 处理完毕（含 per-plugin 降级跳过）：提交外部树事务，丢弃旧树备份。
    tx.commit();
    (registered, failed_plugins, None)
}

// ===========================================================================
// #272 marketplace 身份核心：staging 原语 / identity staging primitives
// ===========================================================================
/// marketplace 注册 / stage 的结构化失败 / Structured marketplace staging failures。
///
/// 载荷只含已校验 kebab 名或脱敏文案；**不回显**原始清单 `name` / URL。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MarketplaceStageError {
    /// 注册名非法（不应发生；防御纵深）。
    #[error("marketplace name is invalid")]
    InvalidRegisteredName,
    /// marketplace source 形态非法。
    #[error("marketplace source is invalid")]
    SourceInvalid,
    /// clone / pull / fetch 失败。
    #[error("clone/refresh failed for marketplace {marketplace:?}")]
    CloneFailed { marketplace: String },
    /// 工作目录 rename / swap 失败。
    #[error("marketplace work-dir operation failed for {marketplace:?}")]
    WorkDirIo { marketplace: String },
    /// 既有 marketplace 目录存在但无法证明为匹配 source 的托管 git clone（fail-closed 保留用户内容）。
    #[error(
        "existing directory for marketplace {marketplace:?} is not a managed git clone for the requested source; refusing to replace (preserve user content)"
    )]
    SwapTargetUnmanaged { marketplace: String },
    /// 清单缺失、不可读或结构非法（如 `plugins` 非数组）。
    #[error("marketplace manifest is missing or unreadable")]
    ManifestUnreadable,
    /// 清单顶层 `name` 缺失。
    #[error("marketplace manifest is missing the required top-level 'name'")]
    ManifestNameMissing,
    /// 清单顶层 `name` 非法。
    #[error("marketplace manifest 'name' must be lowercase kebab-case (1-64 characters)")]
    ManifestNameInvalid,
    /// refresh 时清单名与基线不一致。
    #[error(
        "marketplace manifest name changed for {marketplace:?}: baseline {baseline:?}, incoming {incoming:?}"
    )]
    ManifestNameChanged {
        marketplace: String,
        baseline: String,
        incoming: String,
    },
    /// 显式期望名与清单名不一致（`AddMarketplaceParams.name`，D6 B）。
    #[error("expected marketplace name {expected:?} does not match manifest name {actual:?}")]
    ExpectedNameMismatch { expected: String, actual: String },
}

/// refresh 来料清单改名（§5.14 refresh 改名 MUST 拒绝；旧注册/内容/能力保留）/ manifest renamed。
pub(crate) const REASON_MANIFEST_NAME_CHANGED: &str = "marketplace_manifest_name_changed";
/// refresh 来料清单缺失顶层 `name`（有 baseline 时 fail-closed）/ incoming manifest missing name。
pub(crate) const REASON_MANIFEST_NAME_MISSING: &str = "marketplace_manifest_name_missing";
/// refresh 来料清单 `name` 非法（有 baseline 时 fail-closed）/ incoming manifest name invalid。
pub(crate) const REASON_MANIFEST_NAME_INVALID: &str = "marketplace_manifest_name_invalid";
/// refresh 来料清单存在但不可读/损坏（预校验拒绝，不落盘）/ incoming manifest unreadable。
pub(crate) const REASON_MANIFEST_UNREADABLE: &str = "marketplace_manifest_unreadable";

impl MarketplaceStageError {
    /// 「清单身份预校验拒绝」的稳定 reason（§5.14 validation）/ Stable reason for identity rejections.
    ///
    /// `Some` = 拒绝分支**未提交任何内容**（旧注册/内容/能力必须保留、不降级）；`None` = 其它失败
    /// （clone / I-O / 配置 / 期望名不匹配），可走既有降级语义。**单一权威**：reconcile / install 的
    /// 失败分类与结构化日志均经此方法，避免多处 `match` 漂移（#267 审查 🟡）。
    pub(crate) fn manifest_identity_reason(&self) -> Option<&'static str> {
        match self {
            Self::ManifestNameChanged { .. } => Some(REASON_MANIFEST_NAME_CHANGED),
            Self::ManifestNameMissing => Some(REASON_MANIFEST_NAME_MISSING),
            Self::ManifestNameInvalid => Some(REASON_MANIFEST_NAME_INVALID),
            Self::ManifestUnreadable => Some(REASON_MANIFEST_UNREADABLE),
            _ => None,
        }
    }
}

/// marketplace 注册 / stage 的结构化结果 / Structured marketplace staging outcome。
#[derive(Debug, Clone, Default)]
pub(crate) struct MarketplaceStageOutcome {
    /// 本次成功注册 / 刷新的 SKILL 名。
    pub registered: Vec<String>,
    /// #326 十二轮 🟡5：per-plugin 失败但未升级整体失败的 plugin 名。
    pub failed_plugins: Vec<String>,
    /// 本次是否实际提交了新内容（clone / pull / swap）。
    pub changed: bool,
    /// `Some` = 未提交任何内容，旧 clone / 旧能力不变。
    pub failure: Option<MarketplaceStageError>,
    /// 失败细分类（#325 七次复审 🟡15；供 refresh_marketplaces 独立诊断码）。
    pub failure_class: Option<MarketplaceFailureClass>,
    /// 成功路径的 legacy advisory（类别 + 已可安全展示的文案）。
    pub advisory: Option<(ManifestAdvisory, String)>,
    /// 本次校验/物化绑定的清单名 baseline（`None` = 不写/保留既有；供调用方决定是否 pin）/#326。
    pub applied_baseline: Option<String>,
    /// 本次校验/物化绑定的 commit sha（ff=validated sha / swap=after_sha / 同 commit=当前 HEAD；
    /// 供 rebind 落账前重验「当前 HEAD 仍是本次提交的 commit」，拒绝并发 HEAD 前进）。
    pub commit_sha: Option<String>,
}

/// legacy refresh advisory 类别 / legacy advisory kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManifestAdvisory {
    /// 清单名与注册名不同（已记录基线，保留旧名）。
    Mismatch,
    /// 清单缺失顶层 `name`（保留旧名）。
    Missing,
    /// 清单顶层 `name` 非法（保留旧名）。
    Invalid,
}

/// 清单顶层 name 的解析分类 / Parsed manifest-name classification.
enum ManifestName {
    /// 合法严格 kebab 名。
    Name(String),
    /// 字段缺失 / null / 非字符串。
    Missing,
    /// 字段存在但非严格 kebab。
    Invalid,
}

fn manifest_name_check(manifest: &Map<String, Value>) -> ManifestName {
    match crate::skills::manifest::marketplace_manifest_name(manifest) {
        Ok(name) => ManifestName::Name(name),
        Err(crate::skills::manifest::ManifestNameError::Missing) => ManifestName::Missing,
        Err(crate::skills::manifest::ManifestNameError::Invalid) => ManifestName::Invalid,
    }
}

/// #325 七次复审 🟡15：refresh 失败细分——路径不安全 / 清单结构非法 vs 内容损坏（`None`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MarketplaceFailureClass {
    /// manifest 路径 symlink/逃逸（路径守卫拒绝）。
    ManifestPathUnsafe,
    /// manifest `plugins` 缺失/非数组（结构非法）。
    ManifestStructureInvalid,
    /// #326 十轮 🟡9：既有 clone 的 untracked 文件保全冲突/复制失败——可恢复的降级错误（旧 catalog 仍可用），
    /// 不等同于目录守卫拒绝（`SwapTargetUnmanaged` / 真路径守卫 `WorkDirIo`）。
    UntrackedPreservationFailed,
}

/// 内部携带失败细分类的 stage 错误（不改变公开 [`MarketplaceStageError`] 变体）。
#[derive(Debug)]
pub(crate) struct ClassifiedStageError {
    pub(crate) error: MarketplaceStageError,
    pub(crate) class: Option<MarketplaceFailureClass>,
}

impl ClassifiedStageError {
    fn plain(error: MarketplaceStageError) -> Self {
        Self { error, class: None }
    }

    fn manifest_unreadable(class: Option<MarketplaceFailureClass>) -> Self {
        Self {
            error: MarketplaceStageError::ManifestUnreadable,
            class,
        }
    }
}

/// 来料清单加载结果（区分缺失/内容损坏/路径不安全/已解析）/ classified manifest input.
#[derive(Debug)]
enum ManifestLoad {
    Parsed(Map<String, Value>),
    Missing,
    UnreadableContent,
    PathUnsafe,
}

impl ManifestLoad {
    fn from_disk(catalog_dir: &Path) -> Self {
        match read_marketplace_manifest_classified(catalog_dir) {
            Ok(m) => Self::Parsed(m),
            Err(MarketplaceManifestReadError::PathUnsafe(_)) => Self::PathUnsafe,
            Err(MarketplaceManifestReadError::Missing(_)) => Self::Missing,
            Err(MarketplaceManifestReadError::Unreadable(_)) => Self::UnreadableContent,
        }
    }

    fn from_fetched(fetched: Option<&Map<String, Value>>, present: bool) -> Self {
        match fetched {
            Some(m) => Self::Parsed(m.clone()),
            None if present => Self::UnreadableContent,
            None => Self::Missing,
        }
    }
}

/// 清单名策略裁决结果 / Result of applying the manifest-name policy.
#[derive(Debug, Clone, Default)]
pub(crate) struct PolicyDecision {
    /// 本次应写入/保留的基线（`None` = 不写，保留既有）。
    pub(crate) applied_baseline: Option<String>,
    /// 可展示的 legacy advisory（类别 + 文案）。
    pub(crate) advisory: Option<(ManifestAdvisory, String)>,
}

/// 裁决来料清单（`baseline = None` 即 legacy；**不改动任何内容**）/ Apply the manifest policy.
///
/// #325：结构校验（`plugins` 必须为数组，缺失/非数组 → `ManifestUnreadable` + 结构失败分类）与顶层 name
/// 策略统一在此执行——refresh / offline / rebind 共用同一口径；路径不安全/内容损坏由 [`ManifestLoad`]
/// 区分（失败分类供 refresh 给出独立诊断，公开错误仍为 `ManifestUnreadable`）。
fn apply_manifest_policy(
    registered: &str,
    baseline: Option<&str>,
    load: &ManifestLoad,
) -> Result<PolicyDecision, ClassifiedStageError> {
    let manifest = match load {
        ManifestLoad::PathUnsafe => {
            return Err(ClassifiedStageError::manifest_unreadable(Some(
                MarketplaceFailureClass::ManifestPathUnsafe,
            )));
        }
        ManifestLoad::UnreadableContent => {
            return Err(ClassifiedStageError::manifest_unreadable(None));
        }
        ManifestLoad::Missing => {
            // 清单文件缺失：legacy 可保留旧名继续（内容刷新照常），新注册拒绝。
            return match baseline {
                Some(_) => Err(ClassifiedStageError::plain(
                    MarketplaceStageError::ManifestNameMissing,
                )),
                None => Ok(PolicyDecision {
                    advisory: Some((
                        ManifestAdvisory::Missing,
                        format!(
                            "legacy marketplace {registered:?} refreshed; manifest top-level \
                             'name' is missing (registered name kept)"
                        ),
                    )),
                    ..PolicyDecision::default()
                }),
            };
        }
        ManifestLoad::Parsed(m) => m,
    };
    if let Err(class) = validate_manifest_plugins_array(manifest) {
        return Err(ClassifiedStageError::manifest_unreadable(Some(class)));
    }
    match manifest_name_check(manifest) {
        ManifestName::Name(name) => match baseline {
            Some(base) if name != base => Err(ClassifiedStageError::plain(
                MarketplaceStageError::ManifestNameChanged {
                    marketplace: registered.to_string(),
                    baseline: base.to_string(),
                    incoming: name,
                },
            )),
            Some(base) => Ok(PolicyDecision {
                applied_baseline: Some(base.to_string()),
                advisory: None,
            }),
            None => Ok(PolicyDecision {
                advisory: (name != registered).then(|| {
                    (
                        ManifestAdvisory::Mismatch,
                        format!(
                            "legacy marketplace {registered:?} refreshed; manifest name \
                             {name:?} recorded as baseline (registered name kept)"
                        ),
                    )
                }),
                applied_baseline: Some(name),
            }),
        },
        ManifestName::Missing => match baseline {
            Some(_) => Err(ClassifiedStageError::plain(
                MarketplaceStageError::ManifestNameMissing,
            )),
            None => Ok(PolicyDecision {
                advisory: Some((
                    ManifestAdvisory::Missing,
                    format!(
                        "legacy marketplace {registered:?} refreshed; manifest top-level \
                         'name' is missing (registered name kept)"
                    ),
                )),
                ..PolicyDecision::default()
            }),
        },
        ManifestName::Invalid => match baseline {
            Some(_) => Err(ClassifiedStageError::plain(
                MarketplaceStageError::ManifestNameInvalid,
            )),
            None => Ok(PolicyDecision {
                advisory: Some((
                    ManifestAdvisory::Invalid,
                    format!(
                        "legacy marketplace {registered:?} refreshed; manifest top-level \
                         'name' is invalid (registered name kept)"
                    ),
                )),
                ..PolicyDecision::default()
            }),
        },
    }
}

/// 取清单 `plugins` 数组（#325 八次复审 🟡15：列表结构校验单一 helper，避免多处内联漂移）。
pub(crate) fn manifest_plugins_array(manifest: &Map<String, Value>) -> Option<&[Value]> {
    manifest
        .get("plugins")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

/// 清单 `plugins` 是否为数组。
pub(crate) fn manifest_plugins_array_ok(manifest: &Map<String, Value>) -> bool {
    manifest_plugins_array(manifest).is_some()
}

/// 校验清单 `plugins` 为数组，非法返回 [`MarketplaceFailureClass::ManifestStructureInvalid`]。
pub(crate) fn validate_manifest_plugins_array(
    manifest: &Map<String, Value>,
) -> Result<(), MarketplaceFailureClass> {
    if manifest_plugins_array_ok(manifest) {
        Ok(())
    } else {
        Err(MarketplaceFailureClass::ManifestStructureInvalid)
    }
}

/// 清单读取错误的失败分类单一映射（`PathUnsafe` → `ManifestPathUnsafe`，其余 `None`）。
pub(crate) fn classify_manifest_read_error(
    error: &MarketplaceManifestReadError,
) -> Option<MarketplaceFailureClass> {
    match error {
        MarketplaceManifestReadError::PathUnsafe(_) => {
            Some(MarketplaceFailureClass::ManifestPathUnsafe)
        }
        _ => None,
    }
}

/// 统一清单结构校验（#325 七次复审 🟡6/🟡15）：`plugins` 必须存在且为数组，否则 `ManifestUnreadable`。
pub(crate) fn require_manifest_plugins_array(
    manifest: &Map<String, Value>,
) -> Result<(), MarketplaceStageError> {
    validate_manifest_plugins_array(manifest).map_err(|_| MarketplaceStageError::ManifestUnreadable)
}

/// #325：离线复用既有 clone 前的清单校验（与 refresh 路径同一策略，但**清单文件缺失一律 fail**）。
///
/// 复用 [`apply_manifest_policy`]（结构校验 `plugins` 数组 + baseline 语义；legacy `baseline = None`
/// 接受 name 缺失/非法/改名并返回 advisory），返回完整 [`PolicyDecision`]（含 `applied_baseline`，
/// 供 reconciler 持久化 legacy 观测基线）。**`ManifestLoad::Missing`（清单文件缺失）无论 baseline 是否为
/// None 均视为 `ManifestUnreadable`**（离线复用没有上游来料可自愈，不得报健康；ensure 可随后走 guarded
/// staged-swap 修复，其他离线复用入口 fail-closed）。路径不安全/内容损坏同样拒绝。
pub(crate) fn validate_marketplace_manifest_for_offline_reuse(
    registered: &str,
    baseline: Option<&str>,
    clone_dir: &Path,
    home: &Path,
) -> Result<PolicyDecision, MarketplaceStageError> {
    // #325 四次复审：离线复用入口先做共享路径边界守卫（叶子/中间段 symlink/逃逸 → 拒绝，
    // 不读取盘外清单、不注册盘外 SKILL）。
    if !dir_resolves_within(clone_dir, home) {
        tracing::error!(
            marketplace = %untrusted_name_for_display(registered),
            "offline marketplace clone escapes SKILL Home or is symlink; refusing reuse"
        );
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: registered.to_string(),
        });
    }
    let load = ManifestLoad::from_disk(clone_dir);
    if matches!(load, ManifestLoad::Missing) {
        tracing::error!(
            marketplace = %untrusted_name_for_display(registered),
            "offline marketplace clone is missing manifest; refusing reuse"
        );
        return Err(MarketplaceStageError::ManifestUnreadable);
    }
    apply_manifest_policy(registered, baseline, &load).map_err(|ce| ce.error)
}

/// 统一离线复用校验（#326 六轮/十轮/十一轮）：清单/baseline 校验 + 共享 existing-clone 身份校验
/// （路径 + git 仓库根 + origin 同源 + gitfile 策略：非破坏性复用允许合法 worktree gitfile，拒绝 `.git` symlink）。
///
/// 身份校验单次探测 git 根 + origin（避免重复 root 探针）；离线非 git 目录映射 `WorkDirIo`。
/// reconciler / materialize_plugin(离线账本重建) / staging helper / ensure 共用，避免「phase1 复用校验通过但
/// phase1.5/2 因非 git catalog 或异源仓半恢复」的口径漂移。失败 fail-closed，零读写。
pub(crate) async fn validate_marketplace_clone_offline_reuse(
    registered: &str,
    baseline: Option<&str>,
    source: &Value,
    clone_dir: &Path,
    home: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<PolicyDecision, MarketplaceStageError> {
    let decision =
        validate_marketplace_manifest_for_offline_reuse(registered, baseline, clone_dir, home)?;
    match inspect_existing_git_clone_target(clone_dir, registered, source, timeout, env, true)
        .await?
    {
        ExistingCloneProbe::Managed => Ok(decision),
        ExistingCloneProbe::Missing | ExistingCloneProbe::NotGit { .. } => {
            tracing::error!(
                marketplace = %untrusted_name_for_display(registered),
                "offline marketplace clone is not a git repository root; refusing reuse"
            );
            Err(MarketplaceStageError::WorkDirIo {
                marketplace: registered.to_string(),
            })
        }
    }
}

/// 非破坏性复用探测（#326 十一轮 🟡5/🟢9）：区分可复用 / 不存在或空非 git 目录（可 fallback clone）/
/// 终态拒绝。`ManifestNameChanged/Missing/Invalid/Unreadable`、`WorkDirIo`、`SwapTargetUnmanaged`
/// 均作为终态错误直接上抛；仅缺失目录 / 空非 git 目录返回 `Ok(None)`。
pub(crate) async fn probe_existing_clone_for_offline_reuse(
    registered: &str,
    baseline: Option<&str>,
    source: &Value,
    clone_dir: &Path,
    home: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<Option<PolicyDecision>, MarketplaceStageError> {
    if !dir_resolves_within(clone_dir, home) {
        tracing::error!(
            marketplace = %untrusted_name_for_display(registered),
            "add reuse probe: clone path escapes SKILL Home or is symlink; refusing"
        );
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: registered.to_string(),
        });
    }
    let meta = match std::fs::symlink_metadata(clone_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(MarketplaceStageError::WorkDirIo {
                marketplace: registered.to_string(),
            })
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: registered.to_string(),
        });
    }
    let non_empty = std::fs::read_dir(clone_dir)
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(true);
    if !non_empty {
        return Ok(None);
    }
    // #326 十二轮 🟡9：先做廉价清单校验，再跑 git root/origin 探测；清单损坏/改名候选零 git 子进程。
    // 仅既无 `.git` 条目又无清单文件的普通目录直接归 unmanaged（不读盘、不触 git）；其余任何候选
    // （含无 `.git` 的损坏清单目录）都先按清单优先分类，再判定 git 身份。
    let has_git_entry = std::fs::symlink_metadata(clone_dir.join(".git")).is_ok();
    let manifest_present = std::fs::symlink_metadata(
        clone_dir
            .join(crate::skills::manifest::MARKETPLACE_MANIFEST_DIR)
            .join(crate::skills::manifest::MARKETPLACE_MANIFEST),
    )
    .is_ok();
    if !has_git_entry && !manifest_present {
        tracing::error!(
            marketplace = %untrusted_name_for_display(registered),
            "add reuse probe: existing directory is not a git repository root and contains files; refusing (preserve user content)"
        );
        return Err(MarketplaceStageError::SwapTargetUnmanaged {
            marketplace: registered.to_string(),
        });
    }
    let decision =
        validate_marketplace_manifest_for_offline_reuse(registered, baseline, clone_dir, home)?;
    if !has_git_entry {
        tracing::error!(
            marketplace = %untrusted_name_for_display(registered),
            "add reuse probe: existing directory is not a git repository root; refusing (preserve user content)"
        );
        return Err(MarketplaceStageError::SwapTargetUnmanaged {
            marketplace: registered.to_string(),
        });
    }
    match inspect_existing_git_clone_target(clone_dir, registered, source, timeout, env, true)
        .await?
    {
        ExistingCloneProbe::Managed => Ok(Some(decision)),
        ExistingCloneProbe::Missing | ExistingCloneProbe::NotGit { .. } => {
            tracing::error!(
                marketplace = %untrusted_name_for_display(registered),
                "add reuse probe: existing directory is not a managed git repository root; refusing (preserve user content)"
            );
            Err(MarketplaceStageError::SwapTargetUnmanaged {
                marketplace: registered.to_string(),
            })
        }
    }
}

/// 统一 legacy manifest-name advisory 文案（含 `applied_baseline`；#326 六轮）。
///
/// ensure / rebuild / recovery / reconcile / materialize_offline 共用，避免各处丢弃 applied_baseline。
pub(crate) fn format_manifest_advisory(
    scope: &str,
    marketplace: &str,
    advisory: &Option<(ManifestAdvisory, String)>,
    applied_baseline: Option<&str>,
) -> Option<String> {
    let (kind, message) = advisory.as_ref()?;
    let kind = match kind {
        ManifestAdvisory::Mismatch => "mismatch",
        ManifestAdvisory::Missing => "missing",
        ManifestAdvisory::Invalid => "invalid",
    };
    Some(format!(
        "{scope}: marketplace {marketplace:?} legacy manifest-name advisory ({kind}, applied_baseline={applied_baseline:?}): {message}"
    ))
}

/// 回滚失败标记的**sidecar** 后缀：`.trash/<id>.rollback-failed`（与不可信的旧 clone 树物理隔离；
/// 不再写入旧 clone 内部，防止旧树内 symlink/恶意文件导致跟随写入或清理误跳过）。
const ROLLBACK_FAILED_MARKER_SUFFIX: &str = ".rollback-failed";

/// sidecar 标记路径：`<trash 同目录>/<id>.rollback-failed`。
fn rollback_failed_marker_path(work_entry: &Path) -> Option<PathBuf> {
    let name = work_entry.file_name()?;
    let mut marker_name = name.to_os_string();
    marker_name.push(ROLLBACK_FAILED_MARKER_SUFFIX);
    Some(work_entry.with_file_name(marker_name))
}

/// 仅当 sidecar 存在且 `symlink_metadata` 确认为**普通文件**（非 symlink/目录）才算标记命中；
/// symlink 不跟随、其它类型忽略（#325 五次复审 🔴5）。
fn rollback_failed_marker_present(work_entry: &Path) -> bool {
    let Some(marker) = rollback_failed_marker_path(work_entry) else {
        return false;
    };
    matches!(
        std::fs::symlink_metadata(&marker),
        Ok(meta) if meta.file_type().is_file()
    )
}

/// symlink-safe 创建 sidecar rollback-failed 标记：父路径守卫 + `create_new(true)`（O_CREAT|O_EXCL，
/// POSIX 语义下遇既有文件/symlink 直接失败，绝不跟随）；Unix 追加 `O_NOFOLLOW`。已存在 → 拒绝覆盖。
fn create_rollback_failed_marker(work_entry: &Path, home: &Path) -> std::io::Result<()> {
    let marker = rollback_failed_marker_path(work_entry).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "rollback-failed marker path has no file name",
        )
    })?;
    path_walk_within_root(&marker, home, false, true).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "rollback-failed marker path escapes SKILL Home or contains symlink",
        )
    })?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(&marker)?;
    file.write_all(b"rollback-failed")
}

/// 安全删除 sidecar 标记（成功提交/成功回滚后调用）：仅删除常规文件，symlink/越界拒绝/忽略。
fn remove_rollback_failed_marker(work_entry: &Path, home: &Path) {
    let Some(marker) = rollback_failed_marker_path(work_entry) else {
        return;
    };
    let Ok(meta) = std::fs::symlink_metadata(&marker) else {
        return;
    };
    if !meta.file_type().is_file() {
        return;
    }
    let _ = remove_workdir_entry(&marker, home);
}

/// 显式 rollback 失败后保留的 plugin 备份 marker 内容（#325 九次复审 🟡3）：与普通
/// `rollback-failed`（active/crash 24h TTL）区分——retained 永不 TTL 回收，等待人工恢复。
const RETAINED_PLUGIN_BACKUP_MARKER: &[u8] = b"external-plugin-backup-retained";

/// 标记文件是否普通文件且内容精确等于 `expected`（no-follow；symlink/非普通文件 → false）。
fn marker_file_has_content(marker: &Path, expected: &[u8]) -> bool {
    match std::fs::symlink_metadata(marker) {
        Ok(meta) if meta.file_type().is_file() => {}
        _ => return false,
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let Ok(mut file) = opts.open(marker) else {
        return false;
    };
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).is_ok() && buf == expected
}

/// 是否为显式 rollback 失败保留的 plugin 备份（marker 内容为 retained → 永不 TTL 回收）。
fn external_plugin_backup_marker_retained(work_entry: &Path) -> bool {
    let Some(marker) = rollback_failed_marker_path(work_entry) else {
        return false;
    };
    marker_file_has_content(&marker, RETAINED_PLUGIN_BACKUP_MARKER)
}

/// 将 plugin 备份 sidecar marker 升级为 retained（显式 rollback 失败、旧树唯一副本保留待恢复）。
/// 保持既有 marker 文件（若缺失则先按 guarded create_new 创建），再 no-follow 覆写内容；失败仅 ERROR。
fn mark_external_plugin_backup_retained(work_entry: &Path, home: &Path) {
    let Some(marker) = rollback_failed_marker_path(work_entry) else {
        return;
    };
    if path_walk_within_root(&marker, home, false, true).is_err() {
        tracing::error!(
            marker = %marker.display(),
            "retained backup marker path unsafe; cannot mark for manual recovery"
        );
        return;
    }
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            tracing::error!(
                marker = %marker.display(),
                "retained backup marker is not a regular file; cannot mark"
            );
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(ce) = create_rollback_failed_marker(work_entry, home) {
                tracing::error!(
                    marker = %marker.display(),
                    error = %ce,
                    "failed to create retained backup marker"
                );
                return;
            }
        }
        Err(e) => {
            tracing::error!(
                marker = %marker.display(),
                error = %e,
                "failed to inspect backup marker for retained upgrade"
            );
            return;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(&marker) {
        Ok(mut file) => {
            if let Err(e) = file.write_all(RETAINED_PLUGIN_BACKUP_MARKER) {
                tracing::error!(
                    marker = %marker.display(),
                    error = %e,
                    "failed to mark external plugin backup as retained"
                );
            }
        }
        Err(e) => {
            tracing::error!(
                marker = %marker.display(),
                error = %e,
                "failed to open backup marker for retained upgrade"
            );
        }
    }
}

// #325 六次复审 🟡12：swap failpoint seam（仅测试）：注入 rename 第 N 次失败 / marker 创建失败。
#[cfg(test)]
thread_local! {
    static SWAP_RENAME_CALL: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static SWAP_RENAME_FAIL_MASK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static SWAP_FAIL_MARKER_CREATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn reset_swap_failpoints() {
    SWAP_RENAME_CALL.with(|c| c.set(0));
    SWAP_RENAME_FAIL_MASK.with(|c| c.set(0));
    SWAP_FAIL_MARKER_CREATE.with(|c| c.set(false));
}

/// 测试辅助：设置 failpoint 后 await `f`，返回前重置（panic 时守卫也会重置）。
#[cfg(test)]
pub(crate) async fn with_swap_failpoints<R>(
    rename_fail_mask: u32,
    fail_marker_create: bool,
    f: impl std::future::Future<Output = R>,
) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            reset_swap_failpoints();
        }
    }
    reset_swap_failpoints();
    SWAP_RENAME_FAIL_MASK.with(|c| c.set(rename_fail_mask));
    SWAP_FAIL_MARKER_CREATE.with(|c| c.set(fail_marker_create));
    let _guard = Guard;
    f.await
}

/// swap 内 rename（测试可注入失败）；仅在 `swap_staged_into_place` 内使用。
fn swap_rename(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    {
        let call = SWAP_RENAME_CALL.with(|c| {
            let n = c.get() + 1;
            c.set(n);
            n
        });
        let mask = SWAP_RENAME_FAIL_MASK.with(|c| c.get());
        if call <= 31 && (mask & (1u32 << call)) != 0 {
            return Err(std::io::Error::other("injected swap rename failure"));
        }
    }
    std::fs::rename(from, to)
}

/// swap 标记创建（测试可注入失败）；失败时调用方必须在触碰旧 clone 前中止。
fn create_swap_marker(work_entry: &Path, home: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    {
        if SWAP_FAIL_MARKER_CREATE.with(|c| c.replace(false)) {
            return Err(std::io::Error::other("injected swap marker create failure"));
        }
    }
    create_rollback_failed_marker(work_entry, home)
}

/// 工作目录唯一 id（进程 + 纳秒 + 进程内序号）/ unique work-dir id.
fn unique_work_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}-{seq}", std::process::id())
}

/// best-effort 清理崩溃遗留的 `.staging` / `.trash` 目录（仅删超过 24h 的；不碰并发中的新目录）。
///
/// #325 四次复审 + 五次复审 🔴5/🟡8：root 与每个 entry 都经共享路径守卫（symlink/逃逸不得遍历或删除）；
/// 清理只检查 **sidecar** 标记（普通文件才跳过，symlink/其它忽略并走正常 TTL）；旧 clone 内部的
/// 同名文件完全忽略；普通文件条目按 `remove_file` 清理（不再泄漏）。
///
/// #325 八次复审 🔴2：`.staging/plugin-backup-*` 备份在 rename 前落 sidecar marker；active 备份以
/// marker mtime 为创建时间（旧源目录 mtime 即使 >24h 也不误删），崩溃遗留超过 TTL 后连同 marker 回收
/// （仍逐段 no-follow 守卫）。#325 九次复审 🟡3：显式 rollback 失败保留的备份 marker 内容升级为
/// retained（`external-plugin-backup-retained`），永不 TTL 回收（与 `.trash` rollback-failed 语义一致）。
fn cleanup_stale_workdirs(home: &Path) {
    const TTL: Duration = Duration::from_secs(24 * 60 * 60);
    for ns in [MARKETPLACE_STAGING_NS, MARKETPLACE_TRASH_NS] {
        let root = marketplace_work_dir(home, ns, "");
        if !dir_resolves_within(&root, home) {
            tracing::warn!(
                namespace = ns,
                "stale workdir cleanup skipped: root escapes SKILL Home or is symlink"
            );
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_name = path.file_name().and_then(|n| n.to_str());
            let is_marker = file_name.is_some_and(|n| n.ends_with(ROLLBACK_FAILED_MARKER_SUFFIX));
            let is_plugin_backup = ns == MARKETPLACE_STAGING_NS
                && file_name.is_some_and(|n| n.starts_with(PLUGIN_BACKUP_PREFIX));
            if path_walk_within_root(&path, home, false, true).is_err() {
                tracing::warn!(
                    namespace = ns,
                    "stale workdir cleanup skipped: entry escapes SKILL Home or is symlink"
                );
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let stale = meta
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > TTL);
            if is_marker {
                // #325 六次复审 🟡12：有对应 trash 条目的标记保留（保护旧 clone）；无对应条目且陈旧
                // 的 regular-file 标记可安全回收（symlink/非普通文件已在 path_walk/lstat 被拒/忽略）。
                if !meta.file_type().is_file() {
                    continue;
                }
                let Some(base_name) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_suffix(ROLLBACK_FAILED_MARKER_SUFFIX))
                else {
                    continue;
                };
                let sibling = path.with_file_name(base_name);
                if std::fs::symlink_metadata(&sibling).is_ok() {
                    continue;
                }
                if stale {
                    let _ = remove_workdir_entry(&path, home);
                }
                continue;
            }
            if meta.is_dir() {
                if rollback_failed_marker_present(&path) {
                    if is_plugin_backup {
                        if external_plugin_backup_marker_retained(&path) {
                            tracing::warn!(
                                namespace = ns,
                                "stale workdir cleanup skipped: external plugin backup retained after explicit rollback failure (manual recovery required)"
                            );
                            continue;
                        }
                        // 备份的「创建时间」取 marker mtime（目录自身继承旧源 mtime，不可用于 TTL）。
                        let marker_stale = rollback_failed_marker_path(&path)
                            .and_then(|m| std::fs::symlink_metadata(m).ok())
                            .filter(|m| m.file_type().is_file())
                            .and_then(|m| m.modified().ok())
                            .and_then(|modified| modified.elapsed().ok())
                            .is_some_and(|age| age > TTL);
                        if marker_stale
                            && path_walk_within_root(&path, home, false, false).is_ok()
                            && remove_workdir_entry(&path, home)
                        {
                            remove_rollback_failed_marker(&path, home);
                            tracing::warn!(
                                namespace = ns,
                                "stale external plugin backup expired after TTL; removed"
                            );
                        } else {
                            tracing::warn!(
                                namespace = ns,
                                "stale workdir cleanup skipped: active or recoverable external plugin backup marker present"
                            );
                        }
                        continue;
                    }
                    tracing::warn!(
                        namespace = ns,
                        "stale workdir cleanup skipped: rollback-failed marker present"
                    );
                    continue;
                }
                if stale && path_walk_within_root(&path, home, false, false).is_ok() {
                    let _ = std::fs::remove_dir_all(&path);
                }
            } else if meta.file_type().is_file() && stale {
                let _ = remove_workdir_entry(&path, home);
            }
        }
    }
}

/// 已 clone 到 `.staging` 的 marketplace（未提交；Drop 时自动清理）/ A staged, uncommitted clone.
#[derive(Debug)]
pub(crate) struct StagedMarketplaceClone {
    /// `.staging/<id>` 目录。
    pub dir: PathBuf,
    /// 清单（不可读 → `None`）。
    pub manifest: Option<Map<String, Value>>,
    /// 清单文件是否存在（区分「缺失」与「存在但解析失败」）。
    pub manifest_present: bool,
    committed: bool,
    /// 所属 SKILL Home（Drop 清理前做共享路径边界守卫）/ owning SKILL Home for guarded Drop cleanup.
    home: PathBuf,
}

impl Drop for StagedMarketplaceClone {
    fn drop(&mut self) {
        if !self.committed {
            // #325 五次复审 🟡8：Drop 清理同样经路径守卫（symlink/逃逸拒绝；普通文件 safe remove_file）。
            let _ = remove_workdir_entry(&self.dir, &self.home);
            // #326 十二轮 🟡11：清理空 `.staging` 父目录（仅空目录可删，并发 staging 不受影响）。
            cleanup_empty_staging_parent(&self.dir, &self.home);
        }
    }
}

/// staging 临时条目移除后，若 `.staging` 父目录为空则一并清理（symlink/逃逸守卫后仅 remove_dir）。
fn cleanup_empty_staging_parent(path: &Path, home: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    if parent.file_name().and_then(|n| n.to_str()) != Some(MARKETPLACE_STAGING_NS) {
        return;
    }
    if !dir_resolves_within(parent, home) {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(parent) {
        if !meta.file_type().is_symlink() && meta.is_dir() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// clone marketplace 到 `.staging` 并读清单（clone 失败才返回 Err）/ Clone into a staging work dir.
pub(crate) async fn clone_marketplace_to_staging(
    source: &Value,
    home: &Path,
    timeout: Option<Duration>,
    env: Option<&EnvMap>,
) -> Result<StagedMarketplaceClone, MarketplaceStageError> {
    let timeout = timeout.unwrap_or(DEFAULT_GIT_TIMEOUT);
    let url = marketplace_clone_url(source).map_err(|_| MarketplaceStageError::SourceInvalid)?;
    // 崩溃遗留清理（24h 阈值）；并发中的新目录不受影响。
    cleanup_stale_workdirs(home);
    let dir = marketplace_work_dir(home, MARKETPLACE_STAGING_NS, &unique_work_id());
    // #325 四次复审：创建 `.staging` 工作目录前先守卫（中间段 symlink + 缺失叶子逃逸）。
    if !dir_resolves_within(&dir, home) {
        tracing::error!(
            "marketplace staging workdir escapes SKILL Home or is symlink; refusing clone"
        );
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: String::new(),
        });
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).map_err(|_| MarketplaceStageError::WorkDirIo {
            marketplace: String::new(),
        })?;
    }
    git_clone_marketplace(&url, &dir, home, timeout, env)
        .await
        .map_err(|e| {
            // 失败零残留：清理 half-clone 的 `.staging/<id>`（不等 24h sweep；仅守卫通过才删）。
            let _ = remove_workdir_entry(&dir, home);
            cleanup_empty_staging_parent(&dir, home);
            // 保留脱敏后的 git 原因（run_git 已 sanitize），避免 CLI "see logs" 却无日志。
            tracing::error!(error = %e, "marketplace clone failed");
            MarketplaceStageError::CloneFailed {
                marketplace: String::new(),
            }
        })?;
    let manifest_path = dir
        .join(crate::skills::manifest::MARKETPLACE_MANIFEST_DIR)
        .join(crate::skills::manifest::MARKETPLACE_MANIFEST);
    let manifest_present = manifest_path.is_file();
    let manifest = read_marketplace_manifest(&dir).ok();
    Ok(StagedMarketplaceClone {
        dir,
        manifest,
        manifest_present,
        committed: false,
        home: home.to_path_buf(),
    })
}

/// add 的已准备态（清单名已确定、尚未提交）/ Prepared add: name resolved, not committed yet.
pub(crate) struct PreparedMarketplaceAdd {
    /// 未提交的 staging clone（Drop 清理）。
    pub staged: StagedMarketplaceClone,
    /// 清单顶层 name（已校验）。
    pub manifest_name: String,
}

/// clone 到 staging、读清单并校验注册名 / Prepare an add (clone + manifest-name validation).
///
/// `expected_name`（D6 B）是**期望清单名**：不匹配 → [`MarketplaceStageError::ExpectedNameMismatch`]。
pub(crate) async fn prepare_marketplace_add(
    source: &Value,
    expected_name: Option<&str>,
    home: &Path,
    timeout: Option<Duration>,
    env: Option<&EnvMap>,
) -> Result<PreparedMarketplaceAdd, MarketplaceStageError> {
    let staged = clone_marketplace_to_staging(source, home, timeout, env).await?;
    let Some(manifest) = staged.manifest.clone() else {
        return Err(MarketplaceStageError::ManifestUnreadable);
    };
    let manifest_name = match manifest_name_check(&manifest) {
        ManifestName::Name(name) => name,
        ManifestName::Missing => return Err(MarketplaceStageError::ManifestNameMissing),
        ManifestName::Invalid => return Err(MarketplaceStageError::ManifestNameInvalid),
    };
    if let Some(expected) = expected_name {
        if expected != manifest_name {
            return Err(MarketplaceStageError::ExpectedNameMismatch {
                expected: expected.to_string(),
                actual: manifest_name,
            });
        }
    }
    Ok(PreparedMarketplaceAdd {
        staged,
        manifest_name,
    })
}

/// 已提交的 marketplace clone（含被换下的旧 clone 备份）/ A committed clone with its displaced backup.
#[derive(Debug)]
pub(crate) struct CommittedMarketplace {
    /// 就位目录 `<home>/marketplace/<name>`。
    pub dir: PathBuf,
    trash: Option<PathBuf>,
    /// 所属 SKILL Home（删除旧备份前做共享路径边界守卫）。
    home: PathBuf,
}

impl CommittedMarketplace {
    /// 删除旧 clone 备份（账本/物化成功后调用）/ Drop the displaced backup after a successful commit.
    ///
    /// #325 六次复审：成功删除旧树后一并清理 sidecar 标记；删除失败（旧树仍受标记保护）则保留标记。
    pub(crate) fn discard_trash(&self) {
        if let Some(trash) = &self.trash {
            if remove_workdir_entry(trash, &self.home) {
                remove_rollback_failed_marker(trash, &self.home);
            } else {
                tracing::error!(
                    "discard_trash skipped: trash path escapes SKILL Home, is symlink, or removal failed"
                );
            }
        }
    }

    /// 回滚本次 swap：把新 clone 移走、旧 clone 从 trash 还原（如有）、删除 sidecar 标记。
    ///
    /// 用于 add/refresh 在 swap 之后、物化失败时恢复调用前磁盘状态；失败保持 fail-closed（旧 clone
    /// 若有标记保护不被清理）。
    pub(crate) fn rollback(&self) -> Result<(), MarketplaceStageError> {
        let name = self
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let err = || MarketplaceStageError::WorkDirIo {
            marketplace: name.clone(),
        };
        if !dir_resolves_within(&self.dir, &self.home) {
            tracing::error!(
                marketplace = name,
                "rollback: final dir escapes SKILL Home or is symlink; refusing"
            );
            return Err(err());
        }
        if let Some(t) = &self.trash {
            if !dir_resolves_within(t, &self.home) {
                tracing::error!(
                    marketplace = name,
                    "rollback: trash dir escapes SKILL Home or is symlink; refusing"
                );
                return Err(err());
            }
            let new_trash =
                marketplace_work_dir(&self.home, MARKETPLACE_TRASH_NS, &unique_work_id());
            if !dir_resolves_within(&new_trash, &self.home) {
                return Err(err());
            }
            if let Some(parent) = new_trash.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // 1) 新 clone 先移入临时 trash，再 2) 旧 clone 从 trash 还原到 final。
            if std::fs::rename(&self.dir, &new_trash).is_err() {
                tracing::error!(
                    marketplace = name,
                    "rollback: failed to move new clone aside; old clone retained in trash"
                );
                return Err(err());
            }
            if std::fs::rename(t, &self.dir).is_err() {
                tracing::error!(
                    marketplace = name,
                    "rollback: failed to restore old clone from trash; sidecar marker retained"
                );
                let _ = std::fs::rename(&new_trash, &self.dir);
                return Err(err());
            }
            if !remove_workdir_entry(&new_trash, &self.home) {
                tracing::warn!(
                    marketplace = name,
                    "rollback: failed to remove displaced new clone from trash"
                );
            }
            remove_rollback_failed_marker(t, &self.home);
            Ok(())
        } else {
            // 原无 clone（自愈/首次 swap）：直接移除新 clone。
            if remove_workdir_entry(&self.dir, &self.home) {
                Ok(())
            } else {
                tracing::error!(
                    marketplace = name,
                    "rollback: failed to remove newly swapped clone"
                );
                Err(err())
            }
        }
    }
}

/// existing-clone 单次身份探测结果（#326 十一轮 🟡9：合并 root+origin 探测，避免重复 git 子进程）。
enum ExistingCloneProbe {
    /// 目录不存在（缺失）。
    Missing,
    /// 目录存在但不是 git 仓库根（附是否非空）。
    NotGit { non_empty: bool },
    /// 合法 git 仓库根且 origin 与请求 source 同源。
    Managed,
}

/// 共享 existing-clone 身份校验（#326 十轮/十一轮）：路径元数据（symlink/非目录拒绝）+ `.git` 策略
/// （symlink 拒绝；`allow_gitfile` 决定 worktree regular gitfile 是否允许）+ git 仓库根 + origin 同源。
/// 单次调用只执行一次 git 根探测与一次 origin 读取。
///
/// - `allow_gitfile=false`（swap / fetch 原地改写路径）：仅接受真实 `.git` 目录——regular gitfile（worktree）
///   可能指向受管边界外的 gitdir，swap 会令主仓 worktree 悬空、refresh 可能改写外部 gitdir。
/// - `allow_gitfile=true`（非破坏性复用：add 幂等/复用、离线校验）：接受合法 worktree gitfile；只读/物化
///   不改写 git 元数据。
async fn inspect_existing_git_clone_target(
    final_dir: &Path,
    name: &str,
    source: &Value,
    timeout: Duration,
    env: Option<&EnvMap>,
    allow_gitfile: bool,
) -> Result<ExistingCloneProbe, MarketplaceStageError> {
    let meta = match std::fs::symlink_metadata(final_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingCloneProbe::Missing)
        }
        Err(_) => {
            return Err(MarketplaceStageError::WorkDirIo {
                marketplace: name.to_string(),
            })
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: name.to_string(),
        });
    }
    if let Ok(git_meta) = std::fs::symlink_metadata(final_dir.join(".git")) {
        let is_gitfile = !git_meta.is_dir();
        if git_meta.file_type().is_symlink() || (is_gitfile && !allow_gitfile) {
            tracing::error!(
                marketplace = name,
                allow_gitfile,
                "existing clone .git is a symlink or disallowed gitfile; refusing (preserve user content)"
            );
            return Err(MarketplaceStageError::SwapTargetUnmanaged {
                marketplace: name.to_string(),
            });
        }
    }
    let non_empty = std::fs::read_dir(final_dir)
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(true);
    if !is_git_repo_root(final_dir, timeout, env).await {
        return Ok(ExistingCloneProbe::NotGit { non_empty });
    }
    let requested = marketplace_clone_url(source).ok();
    let Some(origin) = git_remote_origin_at_verified_root(final_dir, timeout, env).await else {
        tracing::error!(
            marketplace = name,
            "existing clone git repository has no readable origin; refusing (preserve user content)"
        );
        return Err(MarketplaceStageError::SwapTargetUnmanaged {
            marketplace: name.to_string(),
        });
    };
    let origin_source = serde_json::json!({"type": "git", "url": origin});
    let same = requested
        .as_deref()
        .is_some_and(|url| same_source_url(url, &origin))
        || compare_marketplace_sources(source, &origin_source) == MarketplaceSourceRelation::Same;
    if !same {
        tracing::error!(
            marketplace = name,
            "existing clone git origin does not match requested source; refusing (preserve user content)"
        );
        return Err(MarketplaceStageError::SwapTargetUnmanaged {
            marketplace: name.to_string(),
        });
    }
    Ok(ExistingCloneProbe::Managed)
}

async fn validate_existing_git_clone_target(
    final_dir: &Path,
    name: &str,
    source: &Value,
    timeout: Duration,
    env: Option<&EnvMap>,
    allow_gitfile: bool,
) -> Result<bool, MarketplaceStageError> {
    match inspect_existing_git_clone_target(final_dir, name, source, timeout, env, allow_gitfile)
        .await?
    {
        ExistingCloneProbe::Missing => Ok(false),
        ExistingCloneProbe::NotGit { non_empty: false } => Ok(false),
        ExistingCloneProbe::NotGit { non_empty: true } => {
            tracing::error!(
                marketplace = name,
                "existing directory is not a valid git repository root and contains files; refusing (preserve user content)"
            );
            Err(MarketplaceStageError::SwapTargetUnmanaged {
                marketplace: name.to_string(),
            })
        }
        ExistingCloneProbe::Managed => Ok(true),
    }
}

/// 校验既有 swap 目标：不存在/空非 git 目录 → `Ok(false)`（可自愈替换）；有效 git 仓库根且 origin 与
/// 请求 source 同源 → `Ok(true)`（托管 clone）；其它非 git 非空/非仓库根/`.git` symlink/regular gitfile
/// （git worktree 外部 gitdir）/origin 不匹配 → `Err(SwapTargetUnmanaged)` fail-closed 保留旧目录与用户内容。
pub(crate) async fn validate_existing_swap_target(
    final_dir: &Path,
    name: &str,
    source: &Value,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<bool, MarketplaceStageError> {
    validate_existing_git_clone_target(final_dir, name, source, timeout, env, false).await
}

/// 非破坏性复用校验（add 幂等/复用；#326 十轮 🟡8）：与 [`validate_existing_swap_target`] 同样校验路径、
/// git 仓库根与 origin 同源，但**允许**合法 worktree regular gitfile（不会 swap/改写外部 gitdir）。
pub(crate) async fn validate_existing_clone_reuse_target(
    final_dir: &Path,
    name: &str,
    source: &Value,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<bool, MarketplaceStageError> {
    validate_existing_git_clone_target(final_dir, name, source, timeout, env, true).await
}

/// 把 staging clone 原子换入 `<home>/marketplace/<name>`（旧内容先移入 `.trash`）/ Swap into place.
///
/// #325 六次复审 🟡12：旧 clone 移入 trash **之前**先创建 sidecar `.rollback-failed` 标记（创建失败
/// 立即中止且不碰旧 clone）；成功提交/成功回滚时清理标记；回滚失败/崩溃则标记留存保护旧树。
///
/// #326 八轮 🔴2：既有目录必须经 [`validate_existing_swap_target`] 证明是匹配 source 的托管 git clone
/// （真实仓库根 + origin 同源），否则 fail-closed 保留用户内容。
async fn swap_staged_into_place(
    mut staged: StagedMarketplaceClone,
    home: &Path,
    name: &str,
    source: &Value,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<CommittedMarketplace, MarketplaceStageError> {
    let final_dir = marketplace_skill_dir(home, name, &[]);
    // #325 四次复审：final_dir / staged.dir / trash 路径全部先过共享边界守卫，未验证路径不 rename/remove。
    if !dir_resolves_within(&final_dir, home) {
        tracing::error!(
            marketplace = name,
            "swap target escapes SKILL Home or is symlink; refusing swap"
        );
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: name.to_string(),
        });
    }
    if !dir_resolves_within(&staged.dir, home) {
        tracing::error!(
            marketplace = name,
            "staged clone path escapes SKILL Home or is symlink; refusing swap"
        );
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: name.to_string(),
        });
    }
    // #326 八轮 🔴2：既有目录必须证明是匹配请求 source 的托管 git clone（真实仓库根 + origin 同源）；
    // 空非 git 目录允许自愈替换，非 git 非空/无效 .git/无关 git 仓 fail-closed 保留用户内容。
    let _managed_existing =
        validate_existing_swap_target(&final_dir, name, source, timeout, env).await?;
    if let Some(parent) = final_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|_| MarketplaceStageError::WorkDirIo {
            marketplace: name.to_string(),
        })?;
    }
    let trash = if final_dir.exists() {
        let t = marketplace_work_dir(home, MARKETPLACE_TRASH_NS, &unique_work_id());
        if !dir_resolves_within(&t, home) {
            tracing::error!(
                marketplace = name,
                "trash path escapes SKILL Home or is symlink; refusing swap"
            );
            return Err(MarketplaceStageError::WorkDirIo {
                marketplace: name.to_string(),
            });
        }
        if let Some(parent) = t.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 先创建保护标记；失败则中止 swap，旧 clone 未被触碰。
        if let Err(e) = create_swap_marker(&t, home) {
            tracing::error!(
                marketplace = name,
                error = %e,
                "failed to create swap rollback-failed marker; aborting before touching old clone"
            );
            return Err(MarketplaceStageError::WorkDirIo {
                marketplace: name.to_string(),
            });
        }
        if swap_rename(&final_dir, &t).is_err() {
            remove_rollback_failed_marker(&t, home);
            return Err(MarketplaceStageError::WorkDirIo {
                marketplace: name.to_string(),
            });
        }
        Some(t)
    } else {
        None
    };
    if swap_rename(&staged.dir, &final_dir).is_err() {
        if let Some(t) = &trash {
            if swap_rename(t, &final_dir).is_ok() {
                // 回滚成功：旧 clone 已还原，清除保护标记。
                remove_rollback_failed_marker(t, home);
            } else {
                tracing::error!(
                    marketplace = name,
                    trash = %t.display(),
                    "swap rollback failed: old clone retained in trash with sidecar rollback-failed marker"
                );
            }
        }
        return Err(MarketplaceStageError::WorkDirIo {
            marketplace: name.to_string(),
        });
    }
    staged.committed = true;
    Ok(CommittedMarketplace {
        dir: final_dir,
        trash,
        home: home.to_path_buf(),
    })
}

/// 提交已准备的 add（swap 就位，不写账本）/ Commit a prepared add into `<home>/marketplace/<name>`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn commit_prepared_marketplace(
    prepared: PreparedMarketplaceAdd,
    home: &Path,
    source: &Value,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<CommittedMarketplace, MarketplaceStageError> {
    let name = prepared.manifest_name.clone();
    swap_staged_into_place(prepared.staged, home, &name, source, timeout, env).await
}

/// [`materialize_marketplace_clone`] 选项 / options for materializing a committed clone.
pub(crate) struct MarketplaceMaterializeOptions<'a> {
    /// 物化记录的 autoUpdate 旗。
    pub auto_update: bool,
    /// 本次是否实际改变了内容（决定 lastUpdated）。
    pub changed: bool,
    /// `true` → refresh 语义（独立 plugin clone 重拉）。
    pub refresh: bool,
    /// git env。
    pub env: Option<&'a EnvMap>,
    /// 账本记录器。
    pub recorder: Option<&'a dyn KnownMarketplaceRecorder>,
    /// 本次应写入的 `manifestNameBaseline`（`None` = 保留既有）。
    pub manifest_name_baseline: Option<&'a str>,
    /// 仅物化这些 plugin（`None` = 全量；#267 reconcile/install 传 enabled/单 plugin）。
    pub plugin_filter: Option<&'a HashSet<String>>,
}

/// 从**已就位**的 clone 记录账本并 stage plugins（无 git clone/pull）/ Record + stage from a committed clone.
///
/// 返回结构化 stage 结果（成功列表 + 可选失败；`refresh_marketplace_clone` 将其失败上抛）。
pub(crate) async fn materialize_marketplace_clone(
    name: &str,
    source: &Value,
    clone_dir: &Path,
    registry: &mut SkillRegistry,
    home: &Path,
    options: MarketplaceMaterializeOptions<'_>,
) -> MarketplaceStageResult {
    let timeout = DEFAULT_GIT_TIMEOUT;
    let commit_sha = git_head_sha(clone_dir, timeout, options.env).await;
    let manifest = match read_marketplace_manifest_classified(clone_dir) {
        Ok(m) => m,
        Err(e) => {
            let failure_class = classify_manifest_read_error(&e);
            let err = e.into_error();
            tracing::error!(marketplace = name, error = %err, "manifest invalid, skipped (clone kept)");
            return stage_failure_class(MarketplaceStageError::ManifestUnreadable, failure_class);
        }
    };
    if let Err(class) = validate_manifest_plugins_array(&manifest) {
        tracing::error!(
            marketplace = name,
            "manifest 'plugins' is missing or not an array, skipped"
        );
        return stage_failure_class(MarketplaceStageError::ManifestUnreadable, Some(class));
    }
    let manifest_digest = manifest_digest(&manifest);
    let (registered, failed_plugins, failure) = stage_plugins_from_manifest(
        name,
        &manifest,
        clone_dir,
        registry,
        home,
        options.plugin_filter,
        commit_sha.as_deref(),
        options.refresh,
        timeout,
        options.env,
        false,
    )
    .await;
    // #325 五次复审 🟡7：失败（守卫拒绝 / 清单坏 / plugins 非数组）不写账本元数据，直接 fail-closed。
    if failure.is_none() {
        if let Some(recorder) = options.recorder {
            recorder.record_with_baseline(
                KnownMarketplaceRecord {
                    name,
                    source,
                    install_location: &normalize_lexical(clone_dir),
                    commit_sha: commit_sha.as_deref(),
                    auto_update: options.auto_update,
                    changed: options.changed,
                },
                options.manifest_name_baseline,
            );
        }
    }
    MarketplaceStageResult {
        registered,
        failed_plugins,
        failure,
        failure_class: None,
        commit_sha,
        manifest_digest,
    }
}

/// `git fetch` 后读来料清单（绑定 `rev-parse` 得到的 **sha**），返回（分类后的来料清单, sha）。
///
/// 清单在来料 commit 中缺失 → `Missing`；路径不安全（manifest 或 `.tfrobot-plugin` 为 symlink）→
/// `PathUnsafe`；内容损坏 → `UnreadableContent`；fetch/解析失败 → `Err`（调用方回退 staged clone）。
///
/// **身份绑定（#267 审查 🔴）**：清单读取必须用 `rev-parse FETCH_HEAD` 得到的**显式 sha**，而不是可变的
/// `FETCH_HEAD` 引用——并发 fetch 可在 rev-parse 与 show 之间改写 `FETCH_HEAD`，令「校验的清单」与
/// 「提交的 commit」脱钩。仅在 sha 无法解析（`None`）时才回退 `FETCH_HEAD`（此时调用方也不会 ff）。
///
/// **shallow clone 先 `--unshallow`**：`--depth 1` fetch 会把来料 tip 变成 shallow root，随后
/// `merge --ff-only` 报 unrelated histories（实测），ff 提交路径失效；unshallow 一次后增量 fetch 可正常 ff。
async fn fetch_incoming_manifest(
    clone_dir: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(ManifestLoad, Option<String>), SkillStagingError> {
    // #325：禁止对非仓库根目录执行 fetch（否则 git 会沿父目录改写父仓库 FETCH_HEAD/objects）。
    if !is_git_repo_root(clone_dir, timeout, env).await {
        return Err(SkillStagingError::new(format!(
            "not a git repository root: {}",
            clone_dir.display()
        )));
    }
    let dir = clone_dir.to_string_lossy().into_owned();
    let shallow = run_git(
        &["-C", &dir, "rev-parse", "--is-shallow-repository"],
        timeout,
        env,
    )
    .await
    .map(|out| out.trim() == "true")
    .unwrap_or(false);
    let fetch_args: Vec<&str> = if shallow {
        vec!["-C", &dir, "fetch", "--unshallow", "origin", "HEAD"]
    } else {
        vec!["-C", &dir, "fetch", "origin", "HEAD"]
    };
    run_git(&fetch_args, timeout, env).await?;
    let sha = run_git(&["-C", &dir, "rev-parse", "FETCH_HEAD"], timeout, env)
        .await?
        .trim()
        .to_string();
    let sha = (!sha.is_empty()).then_some(sha);
    let detailed =
        read_manifest_at_commit_detailed(clone_dir, sha.as_deref(), timeout, env).await?;
    let load = if detailed.path_unsafe {
        ManifestLoad::PathUnsafe
    } else {
        ManifestLoad::from_fetched(detailed.manifest.as_ref(), detailed.present)
    };
    Ok((load, sha))
}

/// commit 树中 manifest 路径的形态分类（#325 八次复审 🟡7）。
enum CommitManifestTree {
    /// 普通文件（`100644`/`100755`）。
    Regular,
    /// 不存在（或叶子为目录/中间非目录但不存在文件）。
    Missing,
    /// manifest 文件或祖先目录是 symlink / 非目录组件（路径不安全）。
    PathUnsafe,
}

/// 给定 commit 详细清单读取结果。
struct CommitManifestRead {
    manifest: Option<Map<String, Value>>,
    present: bool,
    path_unsafe: bool,
}

/// 用一次 `git ls-tree` 检查 commit 中 `.tfrobot-plugin` 与 `.tfrobot-plugin/marketplace.json` 的 entry
/// mode：识别 symlink（120000）/ 非目录祖先，避免 `git show`/`cat-file` 跨 symlink 失败被误当 Missing。
async fn commit_manifest_tree_state(
    clone_dir: &Path,
    commit: &str,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<CommitManifestTree, SkillStagingError> {
    let dir = clone_dir.to_string_lossy().into_owned();
    let manifest_dir = crate::skills::manifest::MARKETPLACE_MANIFEST_DIR;
    let full_path = format!(
        "{}/{}",
        manifest_dir,
        crate::skills::manifest::MARKETPLACE_MANIFEST
    );
    let out = run_git(
        &[
            "-C",
            &dir,
            "ls-tree",
            "-z",
            commit,
            "--",
            manifest_dir,
            &full_path,
        ],
        timeout,
        env,
    )
    .await?;
    let mut regular = false;
    for entry in out.split(' ').filter(|e| !e.is_empty()) {
        let Some((meta, path)) = entry.split_once('\t') else {
            return Err(SkillStagingError::new(format!(
                "unexpected git ls-tree entry: {entry:?}"
            )));
        };
        let mode = meta.split_whitespace().next().unwrap_or("");
        if path == manifest_dir {
            if mode != "040000" {
                return Ok(CommitManifestTree::PathUnsafe);
            }
        } else if path == full_path {
            if mode == "120000" {
                return Ok(CommitManifestTree::PathUnsafe);
            }
            if mode.starts_with("100") {
                regular = true;
            } else if mode != "040000" {
                return Ok(CommitManifestTree::PathUnsafe);
            }
        }
    }
    Ok(if regular {
        CommitManifestTree::Regular
    } else {
        CommitManifestTree::Missing
    })
}

/// 读指定 commit 的 marketplace 清单（`sha` 给定时**绑定该 sha**，`None` 才回退 `FETCH_HEAD`），
/// 并保留路径不安全分类（#325 八次复审 🟡7：祖先/叶子 symlink 不再被误当 Missing）。
async fn read_manifest_at_commit_detailed(
    clone_dir: &Path,
    sha: Option<&str>,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<CommitManifestRead, SkillStagingError> {
    let dir = clone_dir.to_string_lossy().into_owned();
    let commit = sha.unwrap_or("FETCH_HEAD");
    let path = format!(
        "{}/{}",
        crate::skills::manifest::MARKETPLACE_MANIFEST_DIR,
        crate::skills::manifest::MARKETPLACE_MANIFEST
    );
    match commit_manifest_tree_state(clone_dir, commit, timeout, env).await? {
        CommitManifestTree::PathUnsafe => {
            return Ok(CommitManifestRead {
                manifest: None,
                present: false,
                path_unsafe: true,
            });
        }
        CommitManifestTree::Missing => {
            return Ok(CommitManifestRead {
                manifest: None,
                present: false,
                path_unsafe: false,
            });
        }
        CommitManifestTree::Regular => {}
    }
    match run_git(
        &["-C", &dir, "show", &format!("{commit}:{path}")],
        timeout,
        env,
    )
    .await
    {
        Ok(text) => {
            let manifest = parse_marketplace_manifest(&text)
                .map_err(|e| SkillStagingError::new(e.to_string()))?;
            Ok(CommitManifestRead {
                manifest: Some(manifest),
                present: true,
                path_unsafe: false,
            })
        }
        Err(_) => Ok(CommitManifestRead {
            manifest: None,
            present: true,
            path_unsafe: false,
        }),
    }
}

/// 读指定 commit 的 marketplace 清单（`sha` 给定时**绑定该 sha**，`None` 才回退 `FETCH_HEAD`）。
///
/// 返回 `(清单, 该 commit 中清单文件是否存在)`：解析失败 → `Err`；文件缺失/路径不安全 → `(None, false)`；
/// 存在但不可读（`git show` 失败）→ `(None, true)`。
///
/// 抽为独立函数供并发回归测试直接调用：先 fetch 得到 sha X，再让 `FETCH_HEAD` 指向 Y，断言按 X 读取。
async fn read_manifest_at_commit(
    clone_dir: &Path,
    sha: Option<&str>,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(Option<Map<String, Value>>, bool), SkillStagingError> {
    let detailed = read_manifest_at_commit_detailed(clone_dir, sha, timeout, env).await?;
    Ok((detailed.manifest, detailed.present))
}

/// #325：读取 clone `HEAD` 提交中的 marketplace 清单（**限定 clone 自身为 git 仓库根**）。
///
/// 返回语义同 [`read_manifest_at_commit`]（commit 绑定 `HEAD`）：解析失败/不可读 → `Err`；
/// 文件缺失 → `Ok((None, false))`；非仓库根 → `Err`。rebind 的 baseline 必须来自已提交的 HEAD
/// 而不是可能被脏改的工作树。
pub(crate) async fn read_manifest_at_head(
    clone_dir: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(Option<Map<String, Value>>, bool), SkillStagingError> {
    if !is_git_repo_root(clone_dir, timeout, env).await {
        return Err(SkillStagingError::new(format!(
            "not a git repository root: {}",
            clone_dir.display()
        )));
    }
    read_manifest_at_commit(clone_dir, Some("HEAD"), timeout, env).await
}

/// 工作树是否有 **tracked** 修改（staged/unstaged；`git status --porcelain --untracked-files=no` 非空）。
///
/// #325 七次复审 🟡8：ff 前检测，tracked 脏则改走 staged swap，避免 `reset --hard` 回滚抹掉本地修改；
/// #325 八次复审 🟡5：untracked（`.DS_Store`/用户备注等）不视为 dirty，ff 保留它们，不因误判 swap 被
/// 整树替换删除；git status 失败按 dirty fail-safe。
async fn git_worktree_is_dirty(clone_dir: &Path, timeout: Duration, env: Option<&EnvMap>) -> bool {
    let dir = clone_dir.to_string_lossy().into_owned();
    match run_git(
        &["-C", &dir, "status", "--porcelain", "--untracked-files=no"],
        timeout,
        env,
    )
    .await
    {
        Ok(out) => !out.trim().is_empty(),
        Err(e) => {
            tracing::warn!(
                dir = %clone_dir.display(),
                error = %e,
                "git status failed; treating marketplace clone worktree as dirty"
            );
            true
        }
    }
}

/// `git merge --ff-only <sha>`（只提交**已校验**的 commit）/ Fast-forward to the validated commit sha.
///
/// **必须传显式 sha 而非 `FETCH_HEAD`**：同一 home 的 clone 可能被并发 git 操作（另一进程的
/// `marketplace refresh` / install / reconcile）改写 `FETCH_HEAD`；按可变引用 merge 会 ff 到未经本进程
/// 校验清单的 commit，绕过 §5.14 改名守卫（#267 审查 🟡）。
async fn fast_forward_to(
    clone_dir: &Path,
    sha: &str,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(), SkillStagingError> {
    // #325：禁止对非仓库根目录执行 merge --ff-only（否则会改动父仓库）。
    if !is_git_repo_root(clone_dir, timeout, env).await {
        return Err(SkillStagingError::new(format!(
            "not a git repository root: {}",
            clone_dir.display()
        )));
    }
    let dir = clone_dir.to_string_lossy().into_owned();
    run_git(&["-C", &dir, "merge", "--ff-only", sha], timeout, env)
        .await
        .map(|_| ())
}

/// catalog 工作副本刷新结果（**未物化**——SKILL 注册由调用方决定）/ A refreshed catalog working copy.
///
/// `committed.is_some()` = 本次经 staged clone swap（携带待清理的旧树 `.trash`）；`None` = 既有 clone
/// fast-forward（或同 commit 无变化）。调用方在物化/使用完毕后调 [`discard_trash`](Self::discard_trash)。
#[derive(Debug)]
pub(crate) struct MarketplaceWorkingCopy {
    /// 就位目录 `<home>/marketplace/<name>`。
    pub dir: PathBuf,
    /// 本次是否实际提交了新内容（clone / ff / swap）。
    pub changed: bool,
    /// 本次校验/物化绑定的 commit sha（ff=validated sha / swap=after_sha / 同 commit=当前 HEAD）。
    pub commit_sha: Option<String>,
    /// refresh 前 HEAD（ff 失败回滚用；swap/新建时由 committed rollback 处理）。
    pub before_sha: Option<String>,
    /// 本次应写入/保留的 `manifestNameBaseline`（`None` = 不写，保留既有）。
    pub applied_baseline: Option<String>,
    /// 成功路径的 legacy advisory（类别 + 已可安全展示的文案）。
    pub advisory: Option<(ManifestAdvisory, String)>,
    /// swap 路径的被替换旧树（需在锁外/物化后清理）。
    committed: Option<CommittedMarketplace>,
}

impl MarketplaceWorkingCopy {
    /// 删除 swap 路径遗留的旧 clone 备份（fast-forward 路径 no-op）。仅由调用方显式调用（成功或
    /// 明确失败出口；#325 八次复审 🟡9：隐式 Drop 不清理，取消/panic 时旧树+marker 保留供恢复）。
    pub(crate) fn discard_trash(&self) {
        if let Some(c) = &self.committed {
            c.discard_trash();
        }
    }

    /// 回滚本次 refresh 工作副本（swap: 还原 trash + 移除新 clone；ff: reset --hard 回 before_sha）。
    ///
    /// #325 七次复审 🟡8：ff 路径缺少 `before_sha` 时返回错误（不静默成功，避免半态被误判为已回滚）。
    pub(crate) async fn rollback(
        &self,
        timeout: Duration,
        env: Option<&EnvMap>,
    ) -> Result<(), MarketplaceStageError> {
        if let Some(c) = &self.committed {
            // 失败时 trash+marker 保留供恢复（Drop 不会 discard）。
            return c.rollback();
        }
        if self.changed {
            let Some(before) = &self.before_sha else {
                tracing::error!(
                    dir = %self.dir.display(),
                    "refresh rollback: ff working copy has no before_sha; refusing silent success"
                );
                return Err(MarketplaceStageError::WorkDirIo {
                    marketplace: String::new(),
                });
            };
            return git_reset_hard(&self.dir, before, timeout, env)
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "refresh rollback: git reset --hard failed");
                    MarketplaceStageError::WorkDirIo {
                        marketplace: String::new(),
                    }
                });
        }
        Ok(())
    }
}

// #325 八次复审 🟡9：不实现隐式 Drop 清理——materialize await 期间 panic/取消（select!/shutdown）
// 会删除唯一旧 catalog 备份与 marker（新 clone 已就位、registry 可能部分注册）。旧树+marker 保留供恢复；
// 成功/正常失败由调用方显式 `discard_trash` / `rollback`（install_plugin 经包装器在正常返回路径清理）。

/// `git reset --hard <sha>`（限定仓库根；refresh 失败回滚用）。
async fn git_reset_hard(
    clone_dir: &Path,
    sha: &str,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(), SkillStagingError> {
    if !is_git_repo_root(clone_dir, timeout, env).await {
        return Err(SkillStagingError::new(format!(
            "not a git repository root: {}",
            clone_dir.display()
        )));
    }
    let dir = clone_dir.to_string_lossy().into_owned();
    run_git(&["-C", &dir, "reset", "--hard", sha], timeout, env)
        .await
        .map(|_| ())
}

/// refresh 单个 marketplace 的 **catalog 工作副本**：fetch → 校验来料清单 → ff / staged swap
/// （#272 / runtime-contract §5.14）。**不**注册 SKILL、**不**写账本。
///
/// `baseline = Some(b)` → 来料清单名必须等于 `b`，否则结构化失败且不碰工作树；`None` → legacy，
/// 接受改名并返回 `applied_baseline` + advisory。
///
/// 该半部供两条路径复用：① [`refresh_marketplace_clone`]（refresh/reconcile：刷新后物化）；
/// ② `install_plugin{refresh:true}` 的**物化前改名校验**（拒绝时任何外部 plugin clone / registry 都未触碰）。
#[allow(clippy::too_many_arguments, dead_code)]
pub(crate) async fn refresh_marketplace_working_copy(
    name: &str,
    source: &Value,
    home: &Path,
    baseline: Option<&str>,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<MarketplaceWorkingCopy, MarketplaceStageError> {
    refresh_marketplace_working_copy_classified(name, source, home, baseline, timeout, env)
        .await
        .map_err(|ce| ce.error)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn refresh_marketplace_working_copy_classified(
    name: &str,
    source: &Value,
    home: &Path,
    baseline: Option<&str>,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<MarketplaceWorkingCopy, ClassifiedStageError> {
    if !is_valid_marketplace_name(name) {
        return Err(ClassifiedStageError::plain(
            MarketplaceStageError::InvalidRegisteredName,
        ));
    }
    if marketplace_clone_url(source).is_err() {
        return Err(ClassifiedStageError::plain(
            MarketplaceStageError::SourceInvalid,
        ));
    }
    let clone_dir = marketplace_skill_dir(home, name, &[]);
    // #325 四次复审：进入 `exists()` 分支前**无条件**守卫（中间段 symlink + 缺失叶子可逃逸；
    // dir_resolves_within 允许叶子不存在并校验既有前缀解析回 real home）。
    if !dir_resolves_within(&clone_dir, home) {
        tracing::error!(
            marketplace = name,
            "marketplace clone path escapes SKILL Home or is symlink; refusing refresh"
        );
        return Err(ClassifiedStageError::plain(
            MarketplaceStageError::WorkDirIo {
                marketplace: name.to_string(),
            },
        ));
    }

    if clone_dir.exists() {
        // #326 八轮 🔴2：先校验既有目标是匹配 source 的托管 clone；非 git 非空/无效 .git/无关 git 仓
        // fail-closed（不 fetch/clone/替换，保留用户内容）。
        validate_existing_swap_target(&clone_dir, name, source, timeout, env)
            .await
            .map_err(ClassifiedStageError::plain)?;
        // #325：非仓库根目录（如 skill home 位于用户 git 仓库内、clone 目录是普通目录）禁止执行
        // fetch/merge——git 会沿父目录发现父仓库并改写其 FETCH_HEAD / refs / 工作树；直接走 staged
        // clone 自愈（校验后原子 swap 替换脏/非法目录），不触碰父仓库。
        if !is_git_repo_root(&clone_dir, timeout, env).await {
            tracing::warn!(
                marketplace = name,
                "existing marketplace clone is not a git repository root; refreshing via staged clone"
            );
            return refresh_working_copy_via_staged_clone(
                name, source, home, baseline, timeout, env,
            )
            .await;
        }
        let head = git_head_sha(&clone_dir, timeout, env).await;
        // #267 审查 🟡：物化读取的是**工作树**清单，须校验；但本地不合法不应判死刑——先看上游来料：
        //   - 来料合法而本地不合法（脏改名 / 损坏 / 缺失）→ staged clone 强制替换工作树（自愈）；
        //   - 来料也不合法 → 以来料拒绝（§5.14）；
        //   - fetch 失败 + 本地不合法 → fail-closed 本地身份拒绝（不得让脏工作树进入物化）；
        //   - fetch 失败 + 本地合法 → 既有 staged clone 回退。
        let local_load = ManifestLoad::from_disk(&clone_dir);
        // #326 六轮：本地 clone 缺 manifest 一律视为本地不合法（即使 legacy baseline=None），使上游健康时
        // 走 staged clone 自愈、不可达时 fail-closed；不得把缺清单当健康 working copy 复用。
        let local = if matches!(local_load, ManifestLoad::Missing) {
            Err(ClassifiedStageError::manifest_unreadable(None))
        } else {
            apply_manifest_policy(name, baseline, &local_load)
        };

        match fetch_incoming_manifest(&clone_dir, timeout, env).await {
            Ok((incoming_load, incoming_sha)) => {
                let incoming_decision = apply_manifest_policy(name, baseline, &incoming_load)?;
                if let Err(local_failure) = local {
                    // 上游来料合法、本地不合法 → staged swap 自愈；swap 失败也不得回落脏工作树。
                    return match refresh_working_copy_via_staged_clone(
                        name, source, home, baseline, timeout, env,
                    )
                    .await
                    {
                        Ok(copy) => Ok(copy),
                        Err(_) => Err(local_failure),
                    };
                }
                let same_commit = incoming_sha
                    .as_deref()
                    .is_some_and(|sha| Some(sha) == head.as_deref());
                let mut changed = false;
                let mut commit_sha = incoming_sha.clone();
                if !same_commit {
                    // #267 审查 🟡：只 ff 到**校验过的 sha**（FETCH_HEAD 可被并发 fetch 改写）。
                    let Some(validated_sha) = incoming_sha else {
                        return refresh_working_copy_via_staged_clone(
                            name, source, home, baseline, timeout, env,
                        )
                        .await;
                    };
                    if head.is_none() {
                        // #325 八次复审 🟡4：中断 clone/unborn HEAD（before_sha=None）不能 ff，但可经
                        // staged clone 自愈（不依赖 before_sha）；不得永久 Failed。
                        tracing::warn!(
                            marketplace = name,
                            "marketplace clone HEAD unreadable (before_sha=None); refreshing via staged clone"
                        );
                        return refresh_working_copy_via_staged_clone(
                            name, source, home, baseline, timeout, env,
                        )
                        .await;
                    }
                    if git_worktree_is_dirty(&clone_dir, timeout, env).await {
                        tracing::warn!(
                            marketplace = name,
                            "marketplace clone worktree is dirty; refreshing via staged clone"
                        );
                        return refresh_working_copy_via_staged_clone(
                            name, source, home, baseline, timeout, env,
                        )
                        .await;
                    }
                    if fast_forward_to(&clone_dir, &validated_sha, timeout, env)
                        .await
                        .is_err()
                    {
                        // 非 ff / 本地修改 / shallow 历史不可判定 → staged clone 重新校验后 swap。
                        return refresh_working_copy_via_staged_clone(
                            name, source, home, baseline, timeout, env,
                        )
                        .await;
                    }
                    changed = true;
                    commit_sha = Some(validated_sha);
                }
                // #267 审查 🟡9：baseline / advisory 一律以**来料（HEAD）**裁决——不得用本地脏工作树
                // 裁决钉住 legacy baseline（脏改动可能给出非 HEAD 的名字）。
                return Ok(MarketplaceWorkingCopy {
                    dir: clone_dir,
                    changed,
                    commit_sha,
                    before_sha: head,
                    applied_baseline: incoming_decision.applied_baseline,
                    advisory: incoming_decision.advisory,
                    committed: None,
                });
            }
            Err(_) => {
                return match local {
                    // fetch 失败 + 本地合法 → 既有 staged clone 回退（仍不动旧内容）。
                    Ok(_) => {
                        refresh_working_copy_via_staged_clone(
                            name, source, home, baseline, timeout, env,
                        )
                        .await
                    }
                    // fetch 失败 + 本地不合法 → 无上游可自愈，fail-closed 本地身份拒绝。
                    Err(local_failure) => Err(local_failure),
                };
            }
        }
    }

    refresh_working_copy_via_staged_clone(name, source, home, baseline, timeout, env).await
}

/// 将旧 clone 的 untracked 文件保全到 staged 新树（#325 九次复审 🟡2）。
///
/// `git ls-files --others -z` 列出全部 untracked（含被 ignore 的 `.DS_Store` 等）；无路径碰撞时复制到
/// staged 树（随后 swap 进新树），碰撞（上游新增同路径 / 父路径被 symlink 占用）或复制失败则返回 Err，
/// 调用方 fail-closed 放弃 swap、保留旧 clone 与用户文件（不得静默丢弃）。旧目录非 git 仓库：空目录可安全
/// 替换（自愈空 catalog），**非空目录 fail-closed 保留旧树**（无法区分用户附加文件，绝不静默丢弃）。
async fn preserve_untracked_files_into_staged(
    old_clone: &Path,
    staged: &Path,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<(), SkillStagingError> {
    if !old_clone.exists() {
        return Ok(());
    }
    if !is_git_repo_root(old_clone, timeout, env).await {
        let non_empty = std::fs::read_dir(old_clone)
            .map(|mut rd| rd.next().is_some())
            .unwrap_or(true);
        if non_empty {
            return Err(SkillStagingError::new(
                "existing catalog is not a git repository root and contains files; refusing to replace (preserve user content)",
            ));
        }
        return Ok(());
    }
    let dir_s = old_clone.to_string_lossy().into_owned();
    let out = run_git(&["-C", &dir_s, "ls-files", "--others", "-z"], timeout, env).await?;
    for raw in out.split('\0').filter(|s| !s.is_empty()) {
        let rel = Path::new(raw);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(SkillStagingError::new(format!(
                "unsafe untracked path: {raw}"
            )));
        }
        let src = old_clone.join(rel);
        let dst = staged.join(rel);
        if std::fs::symlink_metadata(&dst).is_ok() {
            return Err(SkillStagingError::new(format!(
                "untracked file collides with refreshed content: {raw}"
            )));
        }
        let mut ancestor = dst.parent();
        while let Some(parent) = ancestor {
            if parent == staged {
                break;
            }
            if let Ok(meta) = std::fs::symlink_metadata(parent) {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(SkillStagingError::new(format!(
                        "untracked path parent collides with refreshed content: {raw}"
                    )));
                }
            }
            ancestor = parent.parent();
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(io_err)?;
        }
        let meta = std::fs::symlink_metadata(&src).map_err(io_err)?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&src).map_err(io_err)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dst).map_err(io_err)?;
            #[cfg(not(unix))]
            {
                let _ = target;
                return Err(SkillStagingError::new(format!(
                    "cannot preserve untracked symlink on this platform: {raw}"
                )));
            }
        } else if meta.is_file() {
            std::fs::copy(&src, &dst).map_err(io_err)?;
        } else {
            return Err(SkillStagingError::new(format!(
                "untracked entry is not a regular file or symlink: {raw}"
            )));
        }
    }
    Ok(())
}

/// staged clone 回退路径：clone → 校验 → swap（未物化）/ Fallback refresh via a staged clone.
async fn refresh_working_copy_via_staged_clone(
    name: &str,
    source: &Value,
    home: &Path,
    baseline: Option<&str>,
    timeout: Duration,
    env: Option<&EnvMap>,
) -> Result<MarketplaceWorkingCopy, ClassifiedStageError> {
    // 旧内容若无 clone 则视为「有变化」（自愈）；有 clone 则按 HEAD 比较，避免同 commit 重 clone 误报 Updated。
    let clone_dir = marketplace_skill_dir(home, name, &[]);
    validate_existing_swap_target(&clone_dir, name, source, timeout, env)
        .await
        .map_err(ClassifiedStageError::plain)?;
    let before_sha = if clone_dir.exists() {
        git_head_sha(&clone_dir, timeout, env).await
    } else {
        None
    };
    let staged = clone_marketplace_to_staging(source, home, Some(timeout), env)
        .await
        .map_err(ClassifiedStageError::plain)?;
    let load = match &staged.manifest {
        Some(m) => ManifestLoad::Parsed(m.clone()),
        None => match ManifestLoad::from_disk(&staged.dir) {
            ManifestLoad::Missing if staged.manifest_present => ManifestLoad::UnreadableContent,
            other => other,
        },
    };
    let decision = apply_manifest_policy(name, baseline, &load)?;
    // #325 九次复审 🟡2：swap 会替换整棵旧 clone；先保全旧 clone 的 untracked 文件（无碰撞迁移，碰撞/
    // 复制失败 fail-closed 保留旧 clone 与用户文件）。
    if clone_dir.exists() {
        if let Err(e) =
            preserve_untracked_files_into_staged(&clone_dir, &staged.dir, timeout, env).await
        {
            tracing::warn!(
                marketplace = name,
                error = %e,
                "refresh: untracked file collision or copy failure; keeping old clone"
            );
            return Err(ClassifiedStageError {
                error: MarketplaceStageError::WorkDirIo {
                    marketplace: name.to_string(),
                },
                class: Some(MarketplaceFailureClass::UntrackedPreservationFailed),
            });
        }
    }
    let committed = swap_staged_into_place(staged, home, name, source, timeout, env)
        .await
        .map_err(ClassifiedStageError::plain)?;
    let after_sha = git_head_sha(&committed.dir, timeout, env).await;
    let changed = before_sha != after_sha;
    Ok(MarketplaceWorkingCopy {
        dir: committed.dir.clone(),
        changed,
        commit_sha: after_sha,
        before_sha,
        applied_baseline: decision.applied_baseline,
        advisory: decision.advisory,
        committed: Some(committed),
    })
}

/// refresh 单个 marketplace：先取来料清单校验，再提交并物化（#272 / runtime-contract §5.14）。
///
/// `baseline = Some(b)` → 来料清单名必须等于 `b`，否则结构化失败且不碰工作树；`None` → legacy，
/// 接受改名并记录基线 + advisory。成功返回 `registered/changed/advisory`。
///
/// `plugin_filter`：仅物化这些 plugin（`None` = 全量；reconcile/install 传 enabled/单 plugin）。
/// `refresh_plugins`：外部 Git plugin 源是否重 clone（reconcile 首次克隆传 `false`，显式 refresh 传 `true`）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn refresh_marketplace_clone(
    name: &str,
    source: &Value,
    registry: &mut SkillRegistry,
    home: &Path,
    baseline: Option<&str>,
    auto_update: bool,
    timeout: Duration,
    env: Option<&EnvMap>,
    recorder: Option<&dyn KnownMarketplaceRecorder>,
    plugin_filter: Option<&HashSet<String>>,
    refresh_plugins: bool,
) -> MarketplaceStageOutcome {
    let copy = match refresh_marketplace_working_copy_classified(
        name, source, home, baseline, timeout, env,
    )
    .await
    {
        Ok(c) => c,
        Err(classified) => {
            return MarketplaceStageOutcome {
                failure: Some(classified.error),
                failure_class: classified.class,
                ..MarketplaceStageOutcome::default()
            };
        }
    };
    let registry_snapshot = registry.clone();
    let staged = materialize_marketplace_clone(
        name,
        source,
        &copy.dir,
        registry,
        home,
        MarketplaceMaterializeOptions {
            auto_update,
            changed: copy.changed,
            refresh: refresh_plugins,
            env,
            recorder,
            manifest_name_baseline: copy.applied_baseline.as_deref(),
            plugin_filter,
        },
    )
    .await;
    if let Some(failure) = staged.failure {
        let failure_class = staged.failure_class;
        let advisory = copy.advisory.clone();
        let commit_sha = copy.commit_sha.clone();
        let applied_baseline = copy.applied_baseline.clone();
        // #325 六次复审 🔴5：物化失败必须回滚工作副本（swap 还原旧树 / ff reset HEAD）并恢复
        // registry 快照；不得先 discard_trash 删除旧 clone。
        if let Err(rollback_err) = copy.rollback(timeout, env).await {
            tracing::error!(
                marketplace = name,
                error = %rollback_err,
                "refresh rollback failed after materialize failure"
            );
        }
        *registry = registry_snapshot;
        return MarketplaceStageOutcome {
            registered: Vec::new(),
            failed_plugins: Vec::new(),
            changed: false,
            failure: Some(failure),
            failure_class,
            advisory,
            applied_baseline,
            commit_sha,
        };
    }
    let advisory = copy.advisory.clone();
    let commit_sha = copy.commit_sha.clone();
    let applied_baseline = copy.applied_baseline.clone();
    let changed = copy.changed;
    copy.discard_trash();
    MarketplaceStageOutcome {
        registered: staged.registered,
        failed_plugins: staged.failed_plugins,
        changed,
        failure: None,
        failure_class: None,
        advisory,
        applied_baseline,
        commit_sha,
    }
}

/// #326 五/六轮：rebuild/recovery 的 marketplace stage 统一入口。
///
/// - **已存在 clone**：经统一 [`validate_marketplace_clone_offline_reuse`]（清单/baseline/path + git 根）
///   校验；合法则离线复用（`refresh=false` 不触网）；任何不合法（清单缺失/损坏/改名、非 git 根、路径
///   守卫）→ **fail-closed 返回 structured failure**（不触网、不改写旧树；**不**走 guarded refresh）。
/// - **clone 缺失**：走 guarded [`refresh_marketplace_clone`]（baseline/§5.14 清单名校验 + staged swap；
///   绝不走 unguarded `stage_marketplace_skills` 的直 clone）。
/// - 失败结构化返回，registry 由调用方/refresh 恢复快照；不注册任何内容前失败。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stage_marketplace_offline_or_clone_guarded(
    name: &str,
    source: &Value,
    baseline: Option<&str>,
    auto_update: bool,
    registry: &mut SkillRegistry,
    home: &Path,
    plugin_filter: &HashSet<String>,
    timeout: Duration,
    env: Option<&EnvMap>,
    recorder: Option<&dyn KnownMarketplaceRecorder>,
) -> MarketplaceStageOutcome {
    stage_marketplace_offline_or_clone_guarded_with_mode(
        name,
        source,
        baseline,
        auto_update,
        registry,
        home,
        plugin_filter,
        timeout,
        env,
        recorder,
        false,
    )
    .await
}

/// 带 offline/no-clone 模式的 guarded stage（#326 十二轮 🟡6）：`offline_no_clone=true` 时缺失 clone
/// 返回结构化 `CloneFailed` 失败、绝不 clone/写盘；存在 clone 时内部 stage 同样禁止缺目录 fallback clone。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stage_marketplace_offline_or_clone_guarded_with_mode(
    name: &str,
    source: &Value,
    baseline: Option<&str>,
    auto_update: bool,
    registry: &mut SkillRegistry,
    home: &Path,
    plugin_filter: &HashSet<String>,
    timeout: Duration,
    env: Option<&EnvMap>,
    recorder: Option<&dyn KnownMarketplaceRecorder>,
    offline_no_clone: bool,
) -> MarketplaceStageOutcome {
    let clone_dir = marketplace_skill_dir(home, name, &[]);
    if clone_dir.exists() {
        // 既有 clone：统一离线校验；不合法 fail-closed（不触网、不改写），只有缺失 clone 才 guarded clone。
        let decision = match validate_marketplace_clone_offline_reuse(
            name, baseline, source, &clone_dir, home, timeout, env,
        )
        .await
        {
            Ok(decision) => decision,
            Err(failure) => {
                tracing::error!(
                    marketplace = name,
                    error = %failure,
                    "offline marketplace reuse rejected (manifest/baseline/git-root/path); fail-closed"
                );
                return MarketplaceStageOutcome {
                    failure: Some(failure),
                    ..MarketplaceStageOutcome::default()
                };
            }
        };
        let options = MarketplaceStageOptions {
            plugin_filter: Some(plugin_filter),
            auto_update,
            refresh: false,
            timeout: Some(timeout),
            env,
            recorder,
            offline: true,
        };
        let staged = if offline_no_clone {
            stage_marketplace_skills_checked_no_clone(name, source, registry, home, options).await
        } else {
            stage_marketplace_skills_checked(name, source, registry, home, options).await
        };
        return MarketplaceStageOutcome {
            registered: staged.registered,
            failed_plugins: staged.failed_plugins,
            changed: false,
            failure: staged.failure,
            failure_class: staged.failure_class,
            advisory: decision.advisory,
            applied_baseline: decision.applied_baseline,
            commit_sha: staged.commit_sha,
        };
    }
    if offline_no_clone {
        tracing::error!(
            marketplace = name,
            "offline/no-clone guarded stage: marketplace clone missing; refusing clone (structured failure)"
        );
        return MarketplaceStageOutcome {
            failure: Some(MarketplaceStageError::CloneFailed {
                marketplace: name.to_string(),
            }),
            ..MarketplaceStageOutcome::default()
        };
    }
    refresh_marketplace_clone(
        name,
        source,
        registry,
        home,
        baseline,
        auto_update,
        timeout,
        env,
        recorder,
        Some(plugin_filter),
        false,
    )
    .await
}

// ===========================================================================
// mcp 源物化 / mcp-source materialization
// ===========================================================================
/// `skill://host/a/b` → `a/b`（host 之后路径，无前导 `/`）/ URI path after host。
fn uri_path(uri: &str) -> &str {
    let rest = uri.strip_prefix(SKILL_URI_PREFIX).unwrap_or(uri);
    match rest.split_once('/') {
        Some((_host, path)) => path,
        None => "",
    }
}

/// SKILL 根 URI 的首路径段（provisional staging 目录名）/ first path segment of a SKILL root URI。
fn uri_leaf(uri: &str) -> &str {
    let path = uri_path(uri);
    path.split('/').next().unwrap_or("")
}

/// #318：该 source 的资源中是否存在**可物化的 SKILL 根**（与 staging 的 root/leaf 判定同源）。
///
/// 供刷新引擎在 staging 超时时只归因「真正有待物化工作」的 source——仅有被覆盖子资源或
/// 非法 leaf（空 / `.` / `..`）的健康 source 不应被降级或退避。
pub(crate) fn has_materializable_skill_roots(resources: &[McpResource]) -> bool {
    let (roots, _covered) = partition_roots(resources);
    roots
        .iter()
        .any(|res| is_safe_root_leaf(uri_leaf(res.uri.as_str())))
}

/// SKILL 根 URI 的 leaf 是否可安全用作 staging 目录名（拒绝空 leaf 与 `.`/`..`，
/// 防畸形 URI 把落点/删除面放大到父目录）。staging 主循环与
/// [`has_materializable_skill_roots`] 共用同一规则（#318，避免两处分叉）。
fn is_safe_root_leaf(leaf: &str) -> bool {
    !leaf.is_empty() && leaf != "." && leaf != ".."
}

/// 真前缀归属：`uri` 位于 `root_uri` 之下（以 `root_uri + "/"` 为界，全 URI 串口径）。
/// 覆盖判定与 resources 子资源过滤共用同一谓词（#188，与 Python `_is_under` 同构）。
fn is_under(uri: &str, root_uri: &str) -> bool {
    uri.strip_prefix(root_uri)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// 把单 server 全量 skill:// 资源切分为「根」与「被覆盖者」（#188：URI 前缀归属优先于 `_meta.source`）。
///
/// 带 `_meta.source` ∈ [`MCP_SOURCE_MODES`] 者先全量收集为候选；候选间按真前缀 [`is_under`]
/// （与 resources 子资源过滤同一谓词）判定覆盖——被覆盖者从根集合排除：其 meta 是 provider 在
/// 非根资源上的多余声明，物化 / 注册一律跳过，日志降级由调用方负责。最长前缀 = 立即父
/// （嵌套链经逐条 DEBUG 可重建）。覆盖者须为有效根（[`uri_leaf`] 非空）：leaf-less 候选自身走
/// 调用方既有 ERROR 分支，不得静默吞其名下的合法根。无 `source` 的资源不是候选、不覆盖别人、
/// 也不被排除（仍由覆盖者按 resources 模式作为普通子资源物化）。保持 candidates 原相对顺序
/// （`seen_this_run` 先到者语义依赖此序）。
///
/// 返回 `(roots, covered)`——根列表（保序）与被覆盖映射 `{被覆盖 URI: 覆盖者 URI}`（插入序，
/// 同键后写覆盖与 Python dict 语义一致）。
fn partition_roots(
    resources: &[McpResource],
) -> (Vec<McpResource>, indexmap::IndexMap<String, String>) {
    let candidates: Vec<&McpResource> = resources
        .iter()
        .filter(|res| {
            res.meta
                .get("source")
                .and_then(Value::as_str)
                .is_some_and(|mode| MCP_SOURCE_MODES.contains(&mode))
        })
        .collect();
    let mut covered: indexmap::IndexMap<String, String> = indexmap::IndexMap::new();
    for res in &candidates {
        let uri = res.uri.as_str();
        let mut coverer: Option<&str> = None;
        for other in &candidates {
            let other_uri = other.uri.as_str();
            if other_uri == uri || uri_leaf(other_uri).is_empty() {
                continue; // 自身 / leaf-less 候选不得作覆盖者
            }
            if is_under(uri, other_uri) && coverer.is_none_or(|c| other_uri.len() > c.len()) {
                coverer = Some(other_uri);
            }
        }
        if let Some(c) = coverer {
            covered.insert(uri.to_string(), c.to_string());
        }
    }
    let roots = candidates
        .into_iter()
        .filter(|res| !covered.contains_key(res.uri.as_str()))
        .cloned()
        .collect();
    (roots, covered)
}

/// mounted：复制 `_meta.mount_dir` 本地目录树进 staging（自包含，不留符号链接）/ mounted materialization。
fn materialize_mounted(meta: &Map<String, Value>, dest: &Path) -> Result<(), SkillStagingError> {
    let mount_dir = meta
        .get("mount_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| SkillStagingError::new("mounted source missing 'mount_dir'"))?;
    let src = Path::new(mount_dir);
    if !src.is_dir() {
        return Err(SkillStagingError::new(format!(
            "mounted source dir not found: {mount_dir:?}"
        )));
    }
    reset_dir(dest)?;
    copy_tree_no_symlinks(src, dest)
}

/// 递归复制目录树，跳过符号链接（自包含，沙箱 realpath 不外逃）/ Recursive copy skipping symlinks。
fn copy_tree_no_symlinks(src: &Path, dest: &Path) -> Result<(), SkillStagingError> {
    std::fs::create_dir_all(dest).map_err(io_err)?;
    for entry in std::fs::read_dir(src).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        let file_type = entry.file_type().map_err(io_err)?;
        if file_type.is_symlink() {
            continue; // 跳过符号链接
        }
        let target = dest.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree_no_symlinks(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &target).map_err(io_err)?;
        }
    }
    Ok(())
}

/// archive：拉取 → 校验 sha256（若声明）→ 按格式安全解包 / archive materialization。
async fn materialize_archive(
    meta: &Map<String, Value>,
    dest: &Path,
    fetcher: &dyn ArchiveFetcher,
) -> Result<(), SkillStagingError> {
    let uri = meta
        .get("archive_uri")
        .and_then(Value::as_str)
        .ok_or_else(|| SkillStagingError::new("archive source missing 'archive_uri'"))?;
    let fmt = meta
        .get("archive_format")
        .and_then(Value::as_str)
        .unwrap_or("");
    if fmt != "tar.gz" && fmt != "zip" {
        return Err(SkillStagingError::new(format!(
            "unsupported archive_format: {fmt:?} (expect 'tar.gz' | 'zip')"
        )));
    }
    let data = fetcher.fetch(uri).await?;
    if data.len() as u64 > MAX_ARCHIVE_DOWNLOAD_BYTES {
        return Err(SkillStagingError::new(format!(
            "archive exceeds download size limit ({} > {MAX_ARCHIVE_DOWNLOAD_BYTES} bytes)",
            data.len()
        )));
    }
    if let Some(expected) = meta.get("archive_sha256").and_then(Value::as_str) {
        let actual = smcp::utils::hash::sha256_hex(&data);
        if actual != expected.to_lowercase() {
            return Err(SkillStagingError::new(format!(
                "archive sha256 mismatch: expected {expected}, got {actual}"
            )));
        }
    }
    reset_dir(dest)?;
    if fmt == "tar.gz" {
        extract_tar_gz(&data, dest)
    } else {
        extract_zip(&data, dest)
    }
}

/// resources：逐个读子资源，按相对路径安全写入 staging / resources materialization。
async fn materialize_resources(
    manager: &dyn SkillResourceManager,
    bundle_id: &str,
    root_uri: &str,
    sub_resources: &[McpResource],
    dest: &Path,
) -> Result<(), SkillStagingError> {
    reset_dir(dest)?;
    let root_path = uri_path(root_uri);
    let mut wrote_any = false;
    for res in sub_resources {
        let sub_path = uri_path(&res.uri);
        // 去掉 "<root_path>/" 前缀。
        let rel = sub_path
            .strip_prefix(root_path)
            .and_then(|r| r.strip_prefix('/'))
            .unwrap_or("");
        if rel.is_empty() {
            continue;
        }
        let target = resolved_member_target(dest, rel)?;
        let bytes = manager.read_resource(bundle_id, &res.uri).await?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io_err)?;
        }
        std::fs::write(&target, &bytes).map_err(io_err)?;
        wrote_any = true;
    }
    if !wrote_any {
        return Err(SkillStagingError::new(format!(
            "resources-mode SKILL has no sub-resources under {root_uri:?}"
        )));
    }
    Ok(())
}

/// 读 frontmatter → 真冲突拒绝 → 校正包根目录名 → register/update（失败 → `None`）/ Finalize one mcp SKILL。
///
/// `bundle_id` 同时构成合成 name 的 `<server>` 段、`source` 与磁盘落点的分组目录（#127：三者同源于
/// server 唯一身份，此前是 raw display 名 + 其规范化结果**两个**标识并行）。
fn finalize_and_register(
    bundle_id: &str,
    meta: &Map<String, Value>,
    staged: &Path,
    root_uri: &str,
    home: &Path,
    registry: &mut SkillRegistry,
    seen_this_run: &mut HashSet<String>,
) -> Option<String> {
    let skill_md = staged.join(SKILL_MD);
    if !skill_md.is_file() {
        tracing::error!(uri = root_uri, "staged SKILL missing SKILL.md, skipped");
        let _ = std::fs::remove_dir_all(staged);
        return None;
    }
    let text = std::fs::read_to_string(&skill_md).ok()?;
    let frontmatter = parse_skill_frontmatter(&text);
    let fm_name = frontmatter
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let description = frontmatter_description(&frontmatter);
    let (Some(fm_name), Some(description)) = (fm_name, description) else {
        tracing::error!(
            uri = root_uri,
            "frontmatter missing required 'name'/'description', skipped"
        );
        let _ = std::fs::remove_dir_all(staged);
        return None;
    };
    let name = match synthesize_mcp_name(bundle_id, fm_name) {
        Ok(n) => n,
        Err(e) => {
            tracing::error!(uri = root_uri, reason = %e.reason, "skill name synthesis failed, skipped");
            let _ = std::fs::remove_dir_all(staged);
            return None;
        }
    };
    // 真冲突（本 run 内不同 SKILL 合成同 name）须在 rename 落盘前拒绝（否则覆盖先到者磁盘文件）。
    if seen_this_run.contains(&name) {
        tracing::error!(name = %name, uri = root_uri,
            "duplicate synthesized SKILL name within staging run, keeping first");
        let _ = std::fs::remove_dir_all(staged);
        return None;
    }
    seen_this_run.insert(name.clone());

    // 包根目录名校正为 frontmatter.name（§4）。
    // #308：物化在**独立临时目录**完成，此处才原子替换最终安装目录；任何失败都不触碰旧版本。
    // 此前 materialize 直接写 `<home>/mcp/<bid>/<uri_leaf>`——当 leaf == frontmatter.name 时它就是
    // 安装目录，失败清理会摧毁已安装技能。现统一 temp → 原子替换（staging 布局属 SDK 自治；
    // Python 侧由架构师同步 python-sdk#317）。
    let final_dir = mcp_skill_dir(home, bundle_id, fm_name);
    if let Err(failure) = install_staged_dir(staged, &final_dir) {
        if failure.old_version_lost {
            tracing::error!(
                uri = root_uri,
                error = %failure.source,
                "install staged SKILL failed and old version could not be restored; dropping ref"
            );
            if let Ok(name) = synthesize_mcp_name(bundle_id, fm_name) {
                registry.unregister(&name);
            }
        } else {
            tracing::error!(
                uri = root_uri,
                error = %failure.source,
                "install staged SKILL failed, old version kept"
            );
        }
        return None;
    }

    let version = meta
        .get("version")
        .filter(|v| !v.is_null())
        .map(scalar_to_string);
    let skill_ref = build_ref(
        name.clone(),
        format!("mcp:{bundle_id}"),
        Some(root_uri.to_string()),
        &final_dir,
        description,
        &frontmatter,
        version,
    );
    registry.register_or_update(skill_ref).then_some(name)
}

/// 枚举并物化 mcp 源 SKILL，注册进 Registry / Enumerate, materialize and register mcp-source SKILLs。
///
/// `bundle_id` 给定则仅物化该 server（**按身份寻址**，非 display 名）。`fetcher` 为归档拉取替身
/// （`None` → [`DefaultArchiveFetcher`]）。返回成功注册（或刷新）的 SKILL name 列表。
///
/// **磁盘落点按 `bundle_id` 分组（#127）**：`<home>/mcp/<bundle_id>/<skill>/`。升级前若某 server 的
/// display 名规范化结果 ≠ 其 `bundle_id`（含 CJK / 连续 `__` / 首尾 `_-` / 显式指定 `bundle_id` 等边角
/// 情形），旧 `<home>/mcp/<旧段>/` 目录会**留在盘上**——全量重挂时其 name 经 registry 孤儿对账标 orphan、
/// 对 Agent 不可见（`get_skills` / `get_skill` 不返回），仅占磁盘，可由用户手动清理。常见情形（display 名
/// 本就是 ASCII kebab）缺省生成结果与旧规范化结果一致，落点不变、无残留。
///
/// **两阶段持锁（#77 INT 硬化）**：写锁 **不再** 跨 `materialize_*` 的网络/FS await 持有——
/// `registry` 改为 `&RwLock<SkillRegistry>`，按 SKILL 仅在 `finalize_and_register`（FS rename + 内存注册，
/// 同步无 await）**短持写锁**；`materialize_archive`（归档网络下载）/ `materialize_resources`（MCP
/// `read_resource`）**不持任何 Registry 锁**。期间 `client:get_skills` / `get_skill_ref` 读不再被慢/卡
/// fetch 阻塞（修复 Python 单事件循环掩盖、Rust 暴露的尾延迟竞争）。
///
/// **刻意保持** per-SKILL 的 `materialize → finalize` **交错次序**（而非"全部 materialize 后再批量
/// register"）：finalize 内含 `staged → final_dir` 的 rename，其相对 materialize 的次序决定了
/// `finalize_and_register` 注释所述「A.frontmatter.name == B.uri-leaf」rename 冲突边界的可观测行为
/// （与 Python `staging.py` 逐行一致的跨 SDK 边界，**不在 Rust 单侧改变**）。批量化会重排该次序、
/// 改变此边界，故采用「per-SKILL 短持写锁」取得相同的"锁不跨网络"收益而不动语义。
/// 失败隔离不变：单 SKILL materialize 失败 → skip + 清理 staged。
pub async fn stage_mcp_skills(
    manager: &dyn SkillResourceManager,
    registry: &RwLock<SkillRegistry>,
    home: &Path,
    bundle_id: Option<&str>,
    fetcher: Option<&dyn ArchiveFetcher>,
) -> Result<Vec<String>, SkillStagingError> {
    let pairs = manager.list_skill_resources(bundle_id).await?;
    let outcome =
        stage_mcp_skills_from_resources(manager, registry, home, pairs, None, fetcher).await;
    Ok(outcome.registered)
}

/// 由**已枚举**的 `(bundle_id, resource)` 物化并注册（#308 刷新引擎入口）。
///
/// 与 [`stage_mcp_skills`] 的区别：枚举由调用方完成（需保留 per-server 成败语义——成功全量列表是
/// 移除权威，失败/超时保留既有 refs），本函数只负责物化 + finalize；`gate` 在写锁内**同步**校验
/// 代际，过期 bundle 不写 Registry。返回结构化 outcome（注册分组 / 失败 URI / 过期 bundle）供刷新
/// 引擎对账。
pub async fn stage_mcp_skills_from_resources(
    manager: &dyn SkillResourceManager,
    registry: &RwLock<SkillRegistry>,
    home: &Path,
    pairs: Vec<(String, McpResource)>,
    gate: Option<&dyn SkillStaleGate>,
    fetcher: Option<&dyn ArchiveFetcher>,
) -> SkillStagingOutcome {
    let default_fetcher = DefaultArchiveFetcher;
    let fetch: &dyn ArchiveFetcher = fetcher.unwrap_or(&default_fetcher);

    let mut by_server: indexmap::IndexMap<String, Vec<McpResource>> = indexmap::IndexMap::new();
    for (bid, res) in pairs {
        by_server.entry(bid).or_default().push(res);
    }

    let mut outcome = SkillStagingOutcome::default();
    let mut seen_this_run: HashSet<String> = HashSet::new();
    for (bid, resources) in &by_server {
        // #188：先按 URI 前缀归属切分——被其他根覆盖的资源（provider 在非根资源上多声明了
        // `_meta.source`）不再走根物化路径，日志降级（归属判断优先于 meta 判断）。
        let (roots, covered) = partition_roots(resources);
        if !covered.is_empty() {
            tracing::warn!(
                bundle = %bid, count = covered.len(),
                "skill:// resource(s) declared as SKILL roots are covered by other roots \
                 (provider-declared _meta.source on non-root resources); root materialization skipped"
            );
            for (uri, coverer) in &covered {
                tracing::debug!(
                    bundle = %bid, uri = %uri, coverer = %coverer,
                    "skill resource covered by skill resource (immediate parent); skipping"
                );
            }
        }
        for res in &roots {
            let mode = res.meta.get("source").and_then(Value::as_str).unwrap_or(""); // partition_roots 已保证 ∈ MCP_SOURCE_MODES
            let root_uri = res.uri.as_str();
            let leaf = uri_leaf(root_uri);
            // 拒绝空 leaf 与 `.`/`..`（防畸形 URI 把落点/删除面放大到父目录）。
            if !is_safe_root_leaf(leaf) {
                tracing::error!(
                    uri = root_uri,
                    "skill root URI has no safe path segment, skipped"
                );
                continue;
            }
            // #308：代际预检（不持 Registry 锁）——过期结果直接跳过（尚未创建临时目录）。
            if gate.is_some_and(|g| !g.is_current(bid)) {
                outcome.skipped_stale_bundles.insert(bid.clone());
                continue;
            }
            // 物化在 RAII 临时目录中进行：任何未成功 install 的路径（物化失败 / 早退 / stale /
            // 外层 timeout 取消）都会由 Drop 清理，绝不触碰已安装目录。
            let staged = StagingTempDir::new(mcp_skill_staging_dir(home, bid, leaf));
            // phase 1（不持 Registry 锁）：物化到临时目录——archive 网络下载 / resources MCP read_resource。
            let materialize = match mode {
                "mounted" => materialize_mounted(&res.meta, staged.path()),
                "archive" => materialize_archive(&res.meta, staged.path(), fetch).await,
                _ => {
                    let subs: Vec<McpResource> = resources
                        .iter()
                        .filter(|r| is_under(&r.uri, root_uri))
                        .cloned()
                        .collect();
                    materialize_resources(manager, bid, root_uri, &subs, staged.path()).await
                }
            };
            if let Err(e) = materialize {
                tracing::error!(uri = root_uri, mode, error = %e, "materialize failed, skipped");
                outcome
                    .materialization_failures
                    .push(SkillMaterializationFailure {
                        bundle_id: bid.clone(),
                        uri: root_uri.to_string(),
                        message: e.to_string(),
                    });
                continue;
            }
            // phase 2（短持写锁）：finalize（FS rename + 内存注册，同步无 await）。写锁不跨 materialize
            // 网络，并严格保持 per-SKILL materialize→finalize 交错。
            let mut reg = registry.write().await;
            // #308：写锁内二次校验，关闭「枚举后、finalize 前发生 stop/remove」的竞态；
            // 过期时跳过（临时目录由 RAII guard 清理）。
            if gate.is_some_and(|g| !g.is_current(bid)) {
                outcome.skipped_stale_bundles.insert(bid.clone());
                drop(reg);
                continue;
            }
            match finalize_and_register(
                bid,
                &res.meta,
                staged.path(),
                root_uri,
                home,
                &mut reg,
                &mut seen_this_run,
            ) {
                Some(name) => {
                    outcome.registered.push(name.clone());
                    outcome
                        .registered_by_bundle
                        .entry(bid.clone())
                        .or_default()
                        .push(name);
                }
                None => outcome
                    .materialization_failures
                    .push(SkillMaterializationFailure {
                        bundle_id: bid.clone(),
                        uri: root_uri.to_string(),
                        message: "finalize failed".to_string(),
                    }),
            }
            drop(reg);
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tracing::instrument::WithSubscriber;

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl CapturedLogs {
        fn contents(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    // ---- 安全解包 / safe extraction ----
    #[test]
    fn test_resolved_member_target_rejects_traversal() {
        let tmp = TempDir::new().unwrap();
        assert!(resolved_member_target(tmp.path(), "a/b.txt").is_ok());
        assert!(resolved_member_target(tmp.path(), "../escape").is_err());
        assert!(resolved_member_target(tmp.path(), "a/../../escape").is_err());
        assert!(resolved_member_target(tmp.path(), "/abs/path").is_err());
    }

    fn make_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, &data[..]).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn test_extract_tar_gz_ok() {
        // 注：tar::Builder 在写入时即拒绝 `..` 成员（无法经安全 API 构造恶意 tar），故 zip-slip 防线由
        // resolved_member_target 的单测（test_resolved_member_target_rejects_traversal）覆盖；此处验证良性解包。
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("out");
        let archive = make_tar_gz(&[
            ("SKILL.md", b"---\nname: x\n---\nbody"),
            ("refs/a.txt", b"hi"),
        ]);
        extract_tar_gz(&archive, &dest).unwrap();
        assert!(dest.join("SKILL.md").is_file());
        assert_eq!(fs::read(dest.join("refs/a.txt")).unwrap(), b"hi");
    }

    #[test]
    fn test_extract_zip_ok_and_slip() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("z");
        let mut buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts: zip::write::FileOptions<()> = zip::write::FileOptions::default();
            zw.start_file("SKILL.md", opts).unwrap();
            zw.write_all(b"---\nname: x\n---\nb").unwrap();
            zw.start_file("sub/note.txt", opts).unwrap();
            zw.write_all(b"hi").unwrap();
            zw.finish().unwrap();
        }
        extract_zip(&buf, &dest).unwrap();
        assert!(dest.join("SKILL.md").is_file());
        assert_eq!(fs::read(dest.join("sub/note.txt")).unwrap(), b"hi");
        // zip-slip 成员。
        let mut evil = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut evil));
            let opts: zip::write::FileOptions<()> = zip::write::FileOptions::default();
            zw.start_file("../escape.txt", opts).unwrap();
            zw.write_all(b"x").unwrap();
            zw.finish().unwrap();
        }
        assert!(extract_zip(&evil, &tmp.path().join("z2")).is_err());
    }

    // ---- ssh→https ----
    #[test]
    fn test_ssh_to_https() {
        assert_eq!(
            ssh_to_https("ssh://git@github.com:22/owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(
            ssh_to_https("git@github.com:owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(ssh_to_https("https://github.com/owner/repo.git"), None);
        assert_eq!(ssh_to_https("file:///tmp/repo"), None);
    }

    #[tokio::test]
    async fn test_git_failure_diagnostics_redact_url_credentials() {
        const SECRET_URL: &str = "https://cnb:FAKE_TOKEN@127.0.0.1:1/repo.git?token=QUERY#FRAGMENT";
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("clone");
        let dest_s = dest.to_string_lossy().into_owned();
        let err = run_git(
            &["clone", "--", SECRET_URL, &dest_s],
            Duration::from_secs(10),
            None,
        )
        .await
        .unwrap_err();
        let public_forms = format!("{err}\n{err:?}");
        assert!(public_forms.contains("git clone failed"));
        for secret in ["cnb", "FAKE_TOKEN", "QUERY", "FRAGMENT", SECRET_URL] {
            assert!(
                !public_forms.contains(secret),
                "git diagnostic leaked {secret:?}: {public_forms}"
            );
        }
    }

    #[test]
    fn test_git_stderr_redacts_abbreviated_scp_endpoint() {
        for (source, stderr, secrets) in [
            (
                "alice@my_host:org/repo.git",
                "alice@my_host: Permission denied (publickey).",
                ["alice", "unused"],
            ),
            (
                "用户@例子.公司:org/repo.git",
                "用户@例子.公司: Permission denied (publickey).",
                ["用户", "例子.公司"],
            ),
            (
                "alice@my_host:org/repo.git",
                "alice@my_host's password:",
                ["alice", "my_host"],
            ),
        ] {
            let rendered = sanitize_git_stderr(&["clone", "--", source], stderr);
            assert!(
                rendered.contains(crate::settings::redaction::REDACTED_GIT_SOURCE),
                "{rendered}"
            );
            for secret in secrets {
                assert!(!rendered.contains(secret), "{rendered}");
            }
        }
    }

    // ---- ref 合成 / ref construction ----
    #[test]
    fn test_apply_frontmatter_optional_fields() {
        let fm = serde_json::json!({
            "license": "MIT",
            "compatibility": "1.0",
            "allowed-tools": ["a", "b"],
            "metadata": {"k": "v"}
        });
        let mut r = build_ref(
            "s".into(),
            "user".into(),
            None,
            Path::new("/abs/s"),
            "d".into(),
            fm.as_object().unwrap(),
            None,
        );
        assert_eq!(r.license.as_deref(), Some("MIT"));
        assert_eq!(r.compatibility.as_deref(), Some("1.0"));
        assert_eq!(
            r.allowed_tools.as_deref(),
            Some(&["a".to_string(), "b".to_string()][..])
        );
        assert!(r.skill_metadata.is_some());
        // 标量 allowed-tools 归一为单元素列表。
        let fm2 = serde_json::json!({"allowed_tools": "solo"});
        apply_frontmatter_optional_fields(&mut r, fm2.as_object().unwrap());
        assert_eq!(r.allowed_tools.as_deref(), Some(&["solo".to_string()][..]));
    }

    /// tags 纯透传不校验（protocol skill.md §1.5）：严格 `list[str]` 才填 ref；畸形 → 省略 + DEBUG。
    /// 对拍 python `_apply_frontmatter_optional_fields`（6e3e0e3）：键存在判断区分「键缺席（跳过）」vs
    /// 「畸形（省略 + DEBUG 日志，SKILL 照常注册）」；**勿抄 allowed-tools 归一**。
    #[test]
    fn test_apply_frontmatter_tags_strict_string_list() {
        let build = |fm: serde_json::Value| {
            build_ref(
                "s".into(),
                "user".into(),
                None,
                Path::new("/abs/s"),
                "d".into(),
                fm.as_object().unwrap(),
                None,
            )
        };

        // 严格 list[str] → 填 ref（透传，不归一）。
        let r = build(serde_json::json!({"tags": ["a", "b"]}));
        assert_eq!(
            r.tags.as_deref(),
            Some(&["a".to_string(), "b".to_string()][..])
        );

        // 空数组 → Some([])：0 条合法（python 对拍：isinstance 全空 all 成立 → 填）。
        let r = build(serde_json::json!({"tags": []}));
        assert_eq!(r.tags, Some(Vec::new()));

        // 键缺席 → tags 保持 None（键整个缺席，非 null；wire 断言见 smcp round_trip）。
        let r = build(serde_json::json!({}));
        assert_eq!(r.tags, None);

        // 畸形（非 Array / 混合元素）→ 省略字段（不触发拒绝路径），SKILL 照常注册。
        for bad in [
            serde_json::json!("solo"),
            serde_json::json!(null),
            serde_json::json!({"k": "v"}),
            serde_json::json!(["a", 1]),
        ] {
            let r = build(serde_json::json!({ "tags": bad }));
            assert_eq!(r.tags, None, "malformed tags should be omitted: {bad}");
        }
    }

    // ---- user 源 staging（就地，仅 home 级）/ user-source staging (home-only) ----
    #[test]
    fn test_stage_user_skills_home_only_no_workdir_dimension() {
        // #98：仅扫 <home>/user/；workdir 的 .tfrobot/skills/ 不再是发现维度（对齐 python-sdk#116）。
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        // <home>/user/my-helper/SKILL.md
        let user_skill = home.join("user/my-helper");
        fs::create_dir_all(&user_skill).unwrap();
        fs::write(
            user_skill.join("SKILL.md"),
            "---\nname: my-helper\ndescription: from home\ntags: [gen, work]\n---\nbody",
        )
        .unwrap();
        // <home>/user/other-skill/SKILL.md
        let other = home.join("user/other-skill");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("SKILL.md"), "---\ndescription: other\n---\nb").unwrap();
        // 非 kebab basename → 跳过。
        let bad = home.join("user/Bad_Name");
        fs::create_dir_all(&bad).unwrap();
        fs::write(bad.join("SKILL.md"), "---\ndescription: bad\n---\nb").unwrap();
        // workdir/.tfrobot/skills/proj-a/SKILL.md —— #98 后**不**应被发现。
        let wd_skill = tmp.path().join("wd/.tfrobot/skills/proj-a");
        fs::create_dir_all(&wd_skill).unwrap();
        fs::write(wd_skill.join("SKILL.md"), "---\ndescription: proj\n---\nb").unwrap();

        let mut reg = SkillRegistry::new();
        let names = stage_user_skills(&mut reg, &home);
        assert!(names.contains(&"my-helper".to_string()));
        assert!(names.contains(&"other-skill".to_string()));
        assert!(!names.contains(&"Bad_Name".to_string()));
        assert!(!names.contains(&"proj-a".to_string())); // workdir 维度已移除
        assert!(reg.resolve("proj-a").is_none());
        // home DropIn 就地注册。
        let r = reg.resolve("my-helper").unwrap();
        assert_eq!(r.description, "from home");
        assert_eq!(r.source, "user");
        assert!(r.uri.is_none()); // user 源无 uri
                                  // tags 透传：frontmatter `tags: [gen, work]` → ref（单点覆盖 user 源）。
        assert_eq!(
            r.tags.as_deref(),
            Some(&["gen".to_string(), "work".to_string()][..])
        );
    }

    // ---- marketplace 源 git staging（真实 git，离线 file://）/ real-git integration ----
    fn git(args: &[&str], cwd: &Path) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git available");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn test_stage_marketplace_skills_relative_plugin() {
        let tmp = TempDir::new().unwrap();
        // 构造源仓库：.tfrobot-plugin/marketplace.json + plugins/audit/skills/code-review/SKILL.md
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name": "acme", "plugins": [{"name": "audit", "source": "./plugins/audit"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let url = format!("file://{}", repo.display());
        let source = serde_json::json!({"type": "git", "url": url});
        let mut reg = SkillRegistry::new();
        let names = stage_marketplace_skills(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert_eq!(names, vec!["audit:code-review".to_string()]);
        let r = reg.resolve("audit:code-review").unwrap();
        assert_eq!(r.source, "marketplace:acme");
        assert_eq!(r.description, "review code");
        assert!(r.uri.is_none());
    }

    /// #278：相对 source 根缺失（0.5.1 之前版本的卸载删除 catalog 子树）→ 错误携带恢复指引；
    /// marketplace 名 / 相对路径 / catalog 路径一律**不插值**（占位符，对抗 token 形态泄漏）。
    #[tokio::test]
    async fn locate_plugin_root_local_missing_reports_recovery_hint_278() {
        let tmp = TempDir::new().unwrap();
        let catalog = tmp.path().join("catalog-ghp-fake-token");
        fs::create_dir_all(&catalog).unwrap();
        let entry = serde_json::json!({ "source": "./plugins/audit-ghp-fake-token" });
        let err = locate_plugin_root(
            "acme-ghp-fake-token",
            "audit",
            entry.as_object().unwrap(),
            &catalog,
            ".",
            tmp.path(),
            None,
            false,
            std::time::Duration::from_secs(5),
            None,
        )
        .await
        .expect_err("catalog 子树缺失应报错");
        let msg = err.to_string();
        assert!(
            msg.contains("plugin root not found after source resolution"),
            "保留原错误句: {msg}"
        );
        assert!(
            msg.contains("marketplace remove <name>"),
            "须给出级联移除命令: {msg}"
        );
        assert!(
            msg.contains("marketplace add <git-url> --trust"),
            "须给出重加命令: {msg}"
        );
        assert!(
            msg.contains("upstream marketplace repo (not the local clone)"),
            "须要求查上游提交树（本地 clone 即被破坏 repo）: {msg}"
        );
        assert!(
            msg.contains("each plugin's scope/projectPath/version"),
            "破坏性 remove 前须先记录 URL/注册名/插件/scope/projectPath/version: {msg}"
        );
        assert!(
            msg.contains("plugin list --available"),
            "默认 plugin list 隐藏 installed-disabled，须用 --available: {msg}"
        );
        assert!(
            msg.contains("already uninstalled by the old version")
                && msg.contains("may no longer list them"),
            "受损插件已不在账本/意图，提示须说明查不到（caveat）: {msg}"
        );
        assert!(
            msg.contains("original install command or shell history")
                && msg.contains("the default scope and current version"),
            "取不到历史值时须给默认恢复口径: {msg}"
        );
        assert!(
            msg.contains("run inside the original project directory"),
            "project/local scope 须在原项目目录执行（cwd 即 projectPath）: {msg}"
        );
        assert!(
            msg.contains("does not pin content"),
            "--version 仅恢复账本字段、不锁定内容: {msg}"
        );
        assert!(
            msg.contains("--auto-update if it was set"),
            "须提示恢复 autoUpdate: {msg}"
        );
        assert!(
            msg.contains("plugin enable <plugin>@<name>"),
            "须提醒 re-enable（install 不激活）: {msg}"
        );
        assert!(
            msg.contains("cascades uninstall of ALL plugins"),
            "须警告级联卸载该 marketplace 全部插件: {msg}"
        );
        assert!(
            msg.contains("do NOT pass --keep-plugins"),
            "须明示不要 --keep-plugins: {msg}"
        );
        assert!(
            msg.contains("marketplace add <git-url> --trust"),
            "重加命令（注册名取清单 name，#272）: {msg}"
        );
        assert!(
            msg.contains("manifest top-level name"),
            "须说明注册名来清单顶层 name: {msg}"
        );
        assert!(
            msg.contains("reinstall each plugin"),
            "须要求逐插件重装: {msg}"
        );
        assert!(
            msg.contains("pre-0.5.1"),
            "受影响版本须覆盖全部旧版本（0.2.2–0.5.0）: {msg}"
        );
        assert!(
            msg.contains(
                "https://github.com/A2C-SMCP/rust-sdk/blob/v0.5.1/docs/computer/marketplace-0.5.1-migration.md"
            ),
            "发布物用户须能打开文档（绝对 URL，非仓库相对路径）: {msg}"
        );
        // 零泄漏：名字/路径中的 token 形态、catalog 绝对路径均不得回显。
        assert!(
            !msg.contains("ghp-fake-token"),
            "不得回显名称/路径 token: {msg}"
        );
        assert!(
            !msg.contains(&catalog.display().to_string()),
            "不得回显 catalog 路径: {msg}"
        );
    }

    /// #278：Git 源（clone 成功但 subdir 缺失）属 manifest/仓库问题，保持原错误句，不误加 catalog 指引。
    #[tokio::test]
    async fn locate_plugin_root_git_missing_subdir_keeps_generic_message_278() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("README.md"), "x").unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);

        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let entry = serde_json::json!({
            "source": {"source": "git-subdir", "url": format!("file://{}", repo.display()), "path": "missing-sub"}
        });
        let err = locate_plugin_root(
            "acme",
            "audit",
            entry.as_object().unwrap(),
            &home.join("catalog"),
            ".",
            &home,
            None,
            true,
            std::time::Duration::from_secs(30),
            None,
        )
        .await
        .expect_err("git-subdir 缺失应报错");
        let msg = err.to_string();
        assert!(
            msg.contains("plugin root not found after source resolution"),
            "{msg}"
        );
        assert!(
            !msg.contains("marketplace remove"),
            "Git 源不得误加 catalog 恢复指引: {msg}"
        );
    }

    #[tokio::test]
    async fn test_plugin_source_error_log_redacts_url_credentials() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[
                {"name":"audit","source":{"source":"url","url":"ftp://cnb:FAKE_TOKEN@example.com/org/repo.git?token=QUERY#FRAGMENT"}},
                {"name":"prefix","source":"key=https://user:PW_PREFIX@example.com/org/repo.git"},
                {"name":"scp","source":"key=git@example.com:org/repo.git"},
                {"name":"x=https://alice:PW_NAME@example.com/repo.git","source":{"source":"url","url":"bogus"}},
                {"name":"local-leak","source":"./x=https://alice:PW_LOCAL@example.com/repo.git"}
            ]}"#,
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(logs.clone())
            .finish();
        let mut registry = SkillRegistry::new();
        let names = stage_marketplace_skills(
            "acme",
            &source,
            &mut registry,
            &home,
            MarketplaceStageOptions::default(),
        )
        .with_subscriber(subscriber)
        .await;

        assert!(names.is_empty());
        let rendered = logs.contents();
        assert!(
            rendered.contains("plugin staging failed, skipped"),
            "{rendered}"
        );
        for secret in [
            "cnb",
            "FAKE_TOKEN",
            "QUERY",
            "FRAGMENT",
            "user",
            "PW_PREFIX",
            "PW_NAME",
            "PW_LOCAL",
            "git@example.com",
        ] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }

    #[tokio::test]
    async fn test_invalid_marketplace_name_log_redacts_embedded_credentials() {
        let tmp = TempDir::new().unwrap();
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(logs.clone())
            .finish();
        let mut registry = SkillRegistry::new();
        let names = stage_marketplace_skills(
            "x=https://public.example/a=https://user2:PW_TWO@secret.example/repo.git",
            &serde_json::json!({"type": "git", "url": "https://example.com/repo.git"}),
            &mut registry,
            tmp.path(),
            MarketplaceStageOptions::default(),
        )
        .with_subscriber(subscriber)
        .await;

        assert!(names.is_empty());
        let rendered = logs.contents();
        assert!(rendered.contains("marketplace name invalid"), "{rendered}");
        for secret in ["user2", "PW_TWO"] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }

    // ---- mcp 源物化（fake manager，mounted 模式）/ mcp materialization with a fake manager ----
    struct FakeManager {
        mount_src: PathBuf,
    }

    #[async_trait::async_trait]
    impl SkillResourceManager for FakeManager {
        async fn list_skill_resources(
            &self,
            _server: Option<&str>,
        ) -> Result<Vec<(String, McpResource)>, SkillStagingError> {
            let mut meta = Map::new();
            meta.insert("source".into(), Value::String("mounted".into()));
            meta.insert(
                "mount_dir".into(),
                Value::String(self.mount_src.to_string_lossy().into_owned()),
            );
            meta.insert("version".into(), Value::String("2.1".into()));
            Ok(vec![(
                "tfrobot-tools".to_string(),
                McpResource {
                    uri: "skill://tfrobot-tools/raw-leaf".to_string(),
                    meta,
                },
            )])
        }

        async fn read_resource(
            &self,
            _server: &str,
            _uri: &str,
        ) -> Result<Vec<u8>, SkillStagingError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn test_stage_mcp_mounted_canonicalizes_dir_name() {
        let tmp = TempDir::new().unwrap();
        // 被挂载的源目录：SKILL.md frontmatter.name = real-name（包根名应被校正）。
        let mount = tmp.path().join("mount");
        fs::create_dir_all(&mount).unwrap();
        fs::write(
            mount.join("SKILL.md"),
            "---\nname: real-name\ndescription: mounted skill\n---\nbody",
        )
        .unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let manager = FakeManager { mount_src: mount };
        // #77：stage_mcp_skills 现取 `&RwLock<SkillRegistry>`（内部 per-skill 短持写锁）。
        let reg = RwLock::new(SkillRegistry::new());
        let names = stage_mcp_skills(&manager, &reg, &home, None, None)
            .await
            .unwrap();
        // name = mcp:<server>:<frontmatter.name>，包根目录名校正为 real-name。
        assert_eq!(names, vec!["mcp:tfrobot-tools:real-name".to_string()]);
        let reg = reg.into_inner();
        let r = reg.resolve("mcp:tfrobot-tools:real-name").unwrap();
        assert_eq!(r.source, "mcp:tfrobot-tools");
        assert_eq!(r.version.as_deref(), Some("2.1"));
        assert!(r.path.ends_with("mcp/tfrobot-tools/real-name"));
        assert!(Path::new(&r.path).join("SKILL.md").is_file());
    }

    // ---- #188：URI 前缀归属优先于 _meta.source（镜像 python-sdk#188）----
    /// 可配置 stub：全量回放 `(bundle_id, resource)` 清单 + `uri → bytes` 读取映射。
    struct StubManager {
        resources: Vec<(String, McpResource)>,
        reads: HashMap<String, Vec<u8>>,
    }

    #[async_trait::async_trait]
    impl SkillResourceManager for StubManager {
        async fn list_skill_resources(
            &self,
            bundle_id: Option<&str>,
        ) -> Result<Vec<(String, McpResource)>, SkillStagingError> {
            Ok(self
                .resources
                .iter()
                .filter(|(bid, _)| bundle_id.is_none_or(|f| f == bid))
                .cloned()
                .collect())
        }

        async fn read_resource(
            &self,
            _bundle_id: &str,
            uri: &str,
        ) -> Result<Vec<u8>, SkillStagingError> {
            self.reads
                .get(uri)
                .cloned()
                .ok_or_else(|| SkillStagingError::new(format!("no read for {uri}")))
        }
    }

    fn mcp_res(uri: &str, meta: Map<String, Value>) -> McpResource {
        McpResource {
            uri: uri.to_string(),
            meta,
        }
    }

    fn source_meta(source: &str) -> Map<String, Value> {
        let mut meta = Map::new();
        meta.insert("source".into(), Value::String(source.into()));
        meta
    }

    /// 日志断言用 subscriber：捕获全部级别（含 DEBUG），无时间戳/目标噪声。
    fn capture_subscriber(logs: CapturedLogs) -> impl tracing::Subscriber {
        tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs)
            .finish()
    }

    /// 建一个 mounted SKILL 源目录（含 SKILL.md），返回其 `_meta` 与目录路径。
    fn make_mount(tmp: &Path, name: &str) -> (Map<String, Value>, PathBuf) {
        make_mount_named(tmp, name, name)
    }

    /// 同上，但 frontmatter name 与目录名解耦（测包根目录名校正路径）。
    fn make_mount_named(
        tmp: &Path,
        dir_name: &str,
        fm_name: &str,
    ) -> (Map<String, Value>, PathBuf) {
        let dir = tmp.join(format!("mount_{dir_name}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {fm_name}\ndescription: mounted {fm_name}\n---\nbody"),
        )
        .unwrap();
        let mut meta = source_meta("mounted");
        meta.insert(
            "mount_dir".into(),
            Value::String(dir.to_string_lossy().into_owned()),
        );
        (meta, dir)
    }

    /// #188 规则 1+2：provider 给根+子资源全部打 `_meta.source` → 被根前缀覆盖的子资源
    /// 不再当独立根物化（无 ERROR 刷屏、无 staging 目录抖动）——归属判断优先于 meta 判断。
    /// pre-fix 症状：被覆盖子资源 materialize 时 `reset_dir` 抹掉真根已落盘内容 + ERROR 刷屏。
    #[tokio::test]
    async fn test_stage_mcp_resources_covered_child_with_source_meta_not_materialized_as_root() {
        let root_uri = "skill://h/my-skill";
        let sub1_uri = "skill://h/my-skill/SKILL.md";
        let sub2_uri = "skill://h/my-skill/assets/logo.bin";
        let plain_uri = "skill://h/my-skill/notes.md";
        let root = mcp_res(root_uri, source_meta("resources"));
        let sub1 = mcp_res(sub1_uri, source_meta("resources")); // 不合规：子资源携带 source
        let sub2 = mcp_res(sub2_uri, source_meta("resources"));
        let plain = McpResource {
            uri: plain_uri.to_string(),
            meta: Map::new(), // 无 source：普通子资源，仍按 resources 模式被真根物化
        };
        let mut reads = HashMap::new();
        reads.insert(
            sub1_uri.to_string(),
            b"---\nname: my-skill\ndescription: covered skill\n---\nbody".to_vec(),
        );
        reads.insert(sub2_uri.to_string(), b"\x00\x01\x02".to_vec());
        reads.insert(plain_uri.to_string(), b"note".to_vec());
        let manager = StubManager {
            resources: vec![
                ("srv".to_string(), root),
                ("srv".to_string(), sub1),
                ("srv".to_string(), sub2),
                ("srv".to_string(), plain),
            ],
            reads,
        };
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let logs = CapturedLogs::default();
        let subscriber = capture_subscriber(logs.clone());
        let reg = RwLock::new(SkillRegistry::new());
        let names = stage_mcp_skills(&manager, &reg, &home, None, None)
            .with_subscriber(subscriber)
            .await
            .unwrap();

        assert_eq!(names, vec!["mcp:srv:my-skill".to_string()]); // 仅真根注册一次
        assert_eq!(reg.read().await.len(), 1);
        let r = reg.read().await.resolve("mcp:srv:my-skill").unwrap();
        let path = Path::new(&r.path);
        assert!(path.join("SKILL.md").is_file());
        assert_eq!(
            fs::read(path.join("assets/logo.bin")).unwrap(),
            b"\x00\x01\x02"
        );
        assert_eq!(fs::read(path.join("notes.md")).unwrap(), b"note"); // 无 source 子资源照常物化
                                                                       // 被覆盖资源：每 bundle 一条汇总 WARNING + 逐条 DEBUG；不得出现任何 ERROR（pre-fix 是 ERROR 刷屏）
        let rendered = logs.contents();
        assert!(!rendered.contains("ERROR"), "{rendered}");
        assert_eq!(
            rendered.matches("covered by other roots").count(),
            1,
            "{rendered}"
        );
        assert!(rendered.contains("(immediate parent)"), "{rendered}");
        assert!(
            rendered.contains(&format!("uri={sub1_uri} coverer={root_uri}")),
            "{rendered}"
        );
        assert!(rendered.contains(sub2_uri), "{rendered}");
    }

    /// #188 嵌套链 A>B>C（均 mounted）：B、C 均被排除（覆盖判定不看覆盖者自身是否被覆盖），
    /// 仅 A 注册；DEBUG 记立即父（B→A、C→B 最长前缀覆盖者）。mounted 无子资源枚举，链式覆盖可干净表达。
    #[tokio::test]
    async fn test_stage_mcp_nested_covered_roots_mounted_only_a_registered() {
        let tmp = TempDir::new().unwrap();
        let (meta_a, _) = make_mount(tmp.path(), "a");
        let (meta_b, _) = make_mount(tmp.path(), "b");
        let (meta_c, _) = make_mount(tmp.path(), "c");
        let manager = StubManager {
            resources: vec![
                ("srv".to_string(), mcp_res("skill://h/a", meta_a)),
                ("srv".to_string(), mcp_res("skill://h/a/b", meta_b)),
                ("srv".to_string(), mcp_res("skill://h/a/b/c", meta_c)),
            ],
            reads: HashMap::new(),
        };
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let logs = CapturedLogs::default();
        let subscriber = capture_subscriber(logs.clone());
        let reg = RwLock::new(SkillRegistry::new());
        let names = stage_mcp_skills(&manager, &reg, &home, None, None)
            .with_subscriber(subscriber)
            .await
            .unwrap();

        assert_eq!(names, vec!["mcp:srv:a".to_string()]); // 仅最外层根注册
        assert_eq!(reg.read().await.len(), 1);
        let rendered = logs.contents();
        assert!(!rendered.contains("ERROR"), "{rendered}");
        assert_eq!(
            rendered.matches("covered by other roots").count(),
            1,
            "{rendered}"
        );
        // 立即父语义：B→A、C→B（最长前缀覆盖者）
        assert!(
            rendered.contains("uri=skill://h/a/b coverer=skill://h/a\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("uri=skill://h/a/b/c coverer=skill://h/a/b\n"),
            "{rendered}"
        );
    }

    /// 无 `_meta.source` 的 skill:// 资源（子资源 / 未声明）→ 非 SKILL 根 → 跳过。
    /// 守护循环头重构：skip 逻辑从 `continue` 移入根归属切分后语义不变。
    #[tokio::test]
    async fn test_stage_mcp_resource_without_source_meta_skipped() {
        let plain = McpResource {
            uri: "skill://h/not-a-root".to_string(),
            meta: Map::new(),
        };
        let manager = StubManager {
            resources: vec![("srv".to_string(), plain)],
            reads: HashMap::new(),
        };
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let reg = RwLock::new(SkillRegistry::new());
        let names = stage_mcp_skills(&manager, &reg, &home, None, None)
            .await
            .unwrap();
        assert!(names.is_empty());
        assert_eq!(reg.read().await.len(), 0);
    }

    /// #188 纯函数：leaf-less 候选不得覆盖别人；未被覆盖的 leaf-less 保留在 roots（ERROR 分支可达）；保序。
    #[test]
    fn test_partition_roots_leafless_guard_and_order() {
        let leafless = mcp_res("skill://h", source_meta("resources"));
        let a = mcp_res("skill://h/a", source_meta("resources"));
        let sub_a = mcp_res("skill://h/a/SKILL.md", source_meta("resources")); // 被 a 覆盖
        let plain = McpResource {
            uri: "skill://h/a/notes.md".to_string(),
            meta: Map::new(), // 无 source：非候选、不覆盖、不被排除
        };

        let (roots, covered) = partition_roots(&[leafless, a, sub_a, plain]);

        let root_uris: Vec<&str> = roots.iter().map(|r| r.uri.as_str()).collect();
        assert_eq!(root_uris, vec!["skill://h", "skill://h/a"]); // 保序；leafless 未被覆盖
        assert_eq!(
            covered
                .iter()
                .map(|(u, c)| (u.as_str(), c.as_str()))
                .collect::<Vec<_>>(),
            vec![("skill://h/a/SKILL.md", "skill://h/a")]
        );
    }

    /// #188 纯函数：嵌套 A>B>C 记立即父（B→A、C→B）；重复 URI 不自覆盖（去重属范围外，保持现状）；
    /// sibling 边界 `x` 与 `xy` 互不覆盖（真前缀以 `/` 为界）。
    #[test]
    fn test_partition_roots_nested_chain_duplicate_and_sibling_boundary() {
        let a = mcp_res("skill://h/a", source_meta("resources"));
        let b = mcp_res("skill://h/a/b", source_meta("resources"));
        let c = mcp_res("skill://h/a/b/c", source_meta("resources"));
        let dup = mcp_res("skill://h/a", source_meta("resources"));
        let x = mcp_res("skill://h/x", source_meta("resources"));
        let xy = mcp_res("skill://h/xy", source_meta("resources"));

        let (roots, covered) = partition_roots(&[a, b, c, dup, x, xy]);

        let root_uris: Vec<&str> = roots.iter().map(|r| r.uri.as_str()).collect();
        assert_eq!(
            root_uris,
            vec!["skill://h/a", "skill://h/a", "skill://h/x", "skill://h/xy"]
        ); // 重复副本都留在 roots；sibling 不互覆盖
        assert_eq!(
            covered
                .iter()
                .map(|(u, c)| (u.as_str(), c.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("skill://h/a/b", "skill://h/a"),
                ("skill://h/a/b/c", "skill://h/a/b")
            ]
        );
    }

    /// #188 前缀边界（集成级）：`skill://h/x` 不得覆盖 `skill://h/xy`（必须整段 `x/` 为界）。
    #[tokio::test]
    async fn test_stage_mcp_prefix_boundary_sibling_xy_not_covered() {
        let tmp = TempDir::new().unwrap();
        let (meta_x, _) = make_mount(tmp.path(), "x");
        let (meta_xy, _) = make_mount(tmp.path(), "xy");
        let manager = StubManager {
            resources: vec![
                ("srv".to_string(), mcp_res("skill://h/x", meta_x)),
                ("srv".to_string(), mcp_res("skill://h/xy", meta_xy)),
            ],
            reads: HashMap::new(),
        };
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let reg = RwLock::new(SkillRegistry::new());
        let mut names = stage_mcp_skills(&manager, &reg, &home, None, None)
            .await
            .unwrap();
        names.sort();
        assert_eq!(
            names,
            vec!["mcp:srv:x".to_string(), "mcp:srv:xy".to_string()]
        );
        assert_eq!(reg.read().await.len(), 2);
    }

    /// #188 mode 统一：resources 父根下挂 mounted 子根 → 归属优先于 meta，子根不当根；
    /// 子 URI 仍经 `read_resource` 按文件物化到父 staging（`mount_dir` 被忽略）。
    #[tokio::test]
    async fn test_stage_mcp_mounted_child_covered_by_resources_parent() {
        let parent_uri = "skill://h/p";
        let child_uri = "skill://h/p/child";
        let md_uri = "skill://h/p/SKILL.md";
        let tmp = TempDir::new().unwrap();
        // mount 内含 SKILL.md（name=child）——若被当根物化会注册为 mcp:srv:child
        let (child_meta, _) = make_mount(tmp.path(), "child");
        let mut reads = HashMap::new();
        reads.insert(
            md_uri.to_string(),
            b"---\nname: parent\ndescription: covered parent\n---\nbody".to_vec(),
        );
        reads.insert(child_uri.to_string(), b"covered".to_vec());
        let manager = StubManager {
            resources: vec![
                (
                    "srv".to_string(),
                    mcp_res(parent_uri, source_meta("resources")),
                ),
                ("srv".to_string(), mcp_res(child_uri, child_meta)),
                (
                    "srv".to_string(),
                    McpResource {
                        uri: md_uri.to_string(),
                        meta: Map::new(),
                    },
                ),
            ],
            reads,
        };
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let logs = CapturedLogs::default();
        let subscriber = capture_subscriber(logs.clone());
        let reg = RwLock::new(SkillRegistry::new());
        let names = stage_mcp_skills(&manager, &reg, &home, None, None)
            .with_subscriber(subscriber)
            .await
            .unwrap();

        assert_eq!(names, vec!["mcp:srv:parent".to_string()]); // mounted 子根被排除，不注册
        assert_eq!(reg.read().await.len(), 1);
        let r = reg.read().await.resolve("mcp:srv:parent").unwrap();
        assert!(Path::new(&r.path).join("SKILL.md").is_file());
        let rendered = logs.contents();
        assert!(!rendered.contains("ERROR"), "{rendered}");
        assert!(rendered.contains(child_uri), "{rendered}"); // DEBUG 指认被覆盖
    }

    /// #188 规则 3：真正独立的坏根（resources 无任何子资源）仍 ERROR + 跳过，且不阻断兄弟。
    #[tokio::test]
    async fn test_stage_mcp_independent_bad_root_still_errors_sibling_unaffected() {
        let tmp = TempDir::new().unwrap();
        // good 的 frontmatter name 与 leaf 解耦（fine-skill），走包根目录名校正路径
        let (good_meta, _) = make_mount_named(tmp.path(), "good", "fine-skill");
        let manager = StubManager {
            resources: vec![
                ("srv".to_string(), mcp_res("skill://h/good", good_meta)),
                (
                    "srv".to_string(),
                    mcp_res("skill://h/lonely", source_meta("resources")),
                ),
            ],
            reads: HashMap::new(), // lonely 无任何子资源 → 物化失败
        };
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let logs = CapturedLogs::default();
        let subscriber = capture_subscriber(logs.clone());
        let reg = RwLock::new(SkillRegistry::new());
        let names = stage_mcp_skills(&manager, &reg, &home, None, None)
            .with_subscriber(subscriber)
            .await
            .unwrap();

        assert_eq!(names, vec!["mcp:srv:fine-skill".to_string()]); // 合法兄弟不受牵连
        assert_eq!(reg.read().await.len(), 1);
        let srv_dir = home.join("mcp/srv");
        assert!(!srv_dir.join("lonely").exists());
        // #308：坏根物化在独立临时目录，RAII 必须清理，不得遗留 `.lonely.staging-*`。
        let leaked: Vec<String> = fs::read_dir(&srv_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".staging-") || name.contains(".bak-"))
            .collect();
        assert!(leaked.is_empty(), "staging temp leaked: {leaked:?}");
        let rendered = logs.contents();
        assert!(rendered.contains("materialize failed"), "{rendered}");
    }

    // ---- #77：写锁不跨 materialize 网络 fetch（archive 模式回归守卫）----
    /// 列出单个 `archive` 源 SKILL（字节由 fetcher 决定）/ lists one archive-source SKILL。
    struct ArchiveManager;

    #[async_trait::async_trait]
    impl SkillResourceManager for ArchiveManager {
        async fn list_skill_resources(
            &self,
            _server: Option<&str>,
        ) -> Result<Vec<(String, McpResource)>, SkillStagingError> {
            let mut meta = Map::new();
            meta.insert("source".into(), Value::String("archive".into()));
            meta.insert(
                "archive_uri".into(),
                Value::String("https://example.test/skill.tar.gz".into()),
            );
            meta.insert("archive_format".into(), Value::String("tar.gz".into()));
            Ok(vec![(
                "tfrobot-tools".to_string(),
                McpResource {
                    uri: "skill://tfrobot-tools/pkg".to_string(),
                    meta,
                },
            )])
        }

        async fn read_resource(
            &self,
            _server: &str,
            _uri: &str,
        ) -> Result<Vec<u8>, SkillStagingError> {
            Ok(Vec::new())
        }
    }

    /// fetch（模拟网络下载）期间断言 Registry **未被写锁占用**——直接证明 #77：写锁不跨 materialize 网络。
    /// 旧实现（调用方跨整个 stage 持写锁）会令此 `try_read` 返回 `Err`，从而捕获回归。
    struct AssertUnlockedFetcher {
        registry: std::sync::Arc<RwLock<SkillRegistry>>,
        body: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl ArchiveFetcher for AssertUnlockedFetcher {
        async fn fetch(&self, _url: &str) -> Result<Vec<u8>, SkillStagingError> {
            assert!(
                self.registry.try_read().is_ok(),
                "#77 regression: skill_registry MUST NOT be write-locked during archive fetch"
            );
            Ok(self.body.clone())
        }
    }

    #[tokio::test]
    async fn test_stage_mcp_archive_does_not_hold_write_lock_during_fetch() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let body = make_tar_gz(&[(
            "SKILL.md",
            b"---\nname: pkg\ndescription: archived skill\n---\nbody",
        )]);
        let registry = std::sync::Arc::new(RwLock::new(SkillRegistry::new()));
        let fetcher = AssertUnlockedFetcher {
            registry: registry.clone(),
            body,
        };
        let names = stage_mcp_skills(&ArchiveManager, &registry, &home, None, Some(&fetcher))
            .await
            .unwrap();
        // fetch 期间的 try_read 断言已通过（写锁未跨网络），且 finalize 阶段完成注册。
        assert_eq!(names, vec!["mcp:tfrobot-tools:pkg".to_string()]);
        assert!(registry
            .read()
            .await
            .resolve("mcp:tfrobot-tools:pkg")
            .is_some());
    }

    // ── #267 审查 🔴/🟡：清单读取绑定 sha / 工作树自愈 / legacy baseline ─────────

    fn build_named_repo(repo: &Path, name: &str) {
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            serde_json::json!({
                "name": name,
                "plugins": [{"name": "audit", "source": "./plugins/audit"}]
            })
            .to_string(),
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: d\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
    }

    fn set_repo_name(repo: &Path, name: &str) {
        let path = repo.join(".tfrobot-plugin/marketplace.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        value["name"] = serde_json::json!(name);
        fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "rename"], repo);
    }

    fn rev_parse(dir: &Path, reference: &str) -> String {
        let out = std::process::Command::new("git")
            .args(["-C", dir.to_str().unwrap(), "rev-parse", reference])
            .output()
            .expect("git available");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    async fn clone_with_stage(repo: &Path, home: &Path) -> serde_json::Value {
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let mut reg = SkillRegistry::new();
        stage_marketplace_skills(
            "acme",
            &source,
            &mut reg,
            home,
            MarketplaceStageOptions::default(),
        )
        .await;
        source
    }

    /// #267 审查 🔴：清单读取必须绑定 `rev-parse` 得到的 sha——`FETCH_HEAD` 被并发 fetch 改写后，
    /// 按旧 sha 读取仍应得到**校验时**的清单。
    #[tokio::test]
    async fn read_manifest_at_commit_binds_validated_sha_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        build_named_repo(&repo, "acme");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let _source = clone_with_stage(&repo, &home).await;
        let clone = marketplace_skill_dir(&home, "acme", &[]);

        // 上游改名 v2 → fetch，锁定 sha X 与 FETCH_HEAD。
        set_repo_name(&repo, "acme-v2");
        git(&["fetch", "origin", "HEAD"], &clone);
        let sha_x = rev_parse(&clone, "FETCH_HEAD");
        let (m, present) =
            read_manifest_at_commit(&clone, Some(&sha_x), Duration::from_secs(30), None)
                .await
                .unwrap();
        assert!(present);
        assert_eq!(m.unwrap()["name"], "acme-v2");

        // 再次 fetch 把 FETCH_HEAD 移到 v3；按旧 sha X 读取仍应是 v2（绑定生效）。
        set_repo_name(&repo, "acme-v3");
        git(&["fetch", "origin", "HEAD"], &clone);
        let (m_bound, _) =
            read_manifest_at_commit(&clone, Some(&sha_x), Duration::from_secs(30), None)
                .await
                .unwrap();
        assert_eq!(
            m_bound.unwrap()["name"],
            "acme-v2",
            "按校验 sha 读取不得跟随被改写的 FETCH_HEAD"
        );
        // `None` 回退 FETCH_HEAD（现为 v3）——仅 sha 无法解析时使用。
        let (m_head, _) = read_manifest_at_commit(&clone, None, Duration::from_secs(30), None)
            .await
            .unwrap();
        assert_eq!(m_head.unwrap()["name"], "acme-v3");
    }

    /// #267 审查 🟡3：本地工作树清单损坏、上游来料合法 → staged swap 自愈（不永久 failed）。
    #[tokio::test]
    async fn working_copy_heals_corrupt_local_manifest_from_healthy_upstream_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        build_named_repo(&repo, "acme");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let source = clone_with_stage(&repo, &home).await;
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        fs::write(
            clone.join(".tfrobot-plugin/marketplace.json"),
            "{corrupt-local",
        )
        .unwrap();

        let copy = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            Some("acme"),
            Duration::from_secs(30),
            None,
        )
        .await
        .expect("上游来料合法时应自愈，而不是永久失败");
        copy.discard_trash();
        let text = fs::read_to_string(clone.join(".tfrobot-plugin/marketplace.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).expect("工作树已替换为健康清单");
        assert_eq!(value["name"], "acme");
    }

    /// #267 审查 🟡3：fetch 失败 + 本地工作树不合法 → fail-closed 身份拒绝（不得让脏工作树进入物化）。
    #[tokio::test]
    async fn working_copy_rejects_corrupt_local_manifest_when_upstream_unreachable_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        build_named_repo(&repo, "acme");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let source = clone_with_stage(&repo, &home).await;
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        fs::write(
            clone.join(".tfrobot-plugin/marketplace.json"),
            "{corrupt-local",
        )
        .unwrap();
        fs::remove_dir_all(&repo).unwrap();

        let err = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            Some("acme"),
            Duration::from_secs(30),
            None,
        )
        .await
        .expect_err("本地损坏 + 上游不可达必须 fail-closed");
        assert!(
            matches!(err, MarketplaceStageError::ManifestUnreadable),
            "{err:?}"
        );
    }

    /// #267 审查 🟡9：legacy（baseline None）same-commit 复用路径的 baseline 以 **HEAD** 裁决，
    /// 不得用本地脏工作树的名字钉基线。
    #[tokio::test]
    async fn working_copy_legacy_same_commit_pins_baseline_from_head_267() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        build_named_repo(&repo, "acme");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let source = clone_with_stage(&repo, &home).await;
        let clone = marketplace_skill_dir(&home, "acme", &[]);

        // 本地工作树改成合法但不同的名字（HEAD 未变 → same-commit 路径）。
        let path = clone.join(".tfrobot-plugin/marketplace.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        value["name"] = serde_json::json!("acme-dirty");
        fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();

        let copy = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            None, // legacy
            Duration::from_secs(30),
            None,
        )
        .await
        .expect("legacy 接受改名（保留旧注册名）");
        assert_eq!(
            copy.applied_baseline.as_deref(),
            Some("acme"),
            "legacy same-commit 的 baseline 必须来自 HEAD，而不是本地脏工作树"
        );
        copy.discard_trash();
    }

    /// #325 二次复审 🔴2：clone 目录是普通目录（非 git 仓库根）且 skill home 位于父 git 仓库内时，
    /// refresh 不得对 clone_dir 跑 fetch/merge（否则 git 沿父目录改写父仓库 FETCH_HEAD/refs/工作树）；
    /// 走 staged clone 自愈并保持父仓库 HEAD/refs/FETCH_HEAD/跟踪文件不变。
    #[tokio::test]
    async fn refresh_non_repo_root_clone_inside_parent_repo_heals_without_touching_parent_325() {
        let tmp = TempDir::new().unwrap();
        let upstream = tmp.path().join("upstream");
        build_named_repo(&upstream, "acme");
        let upstream_url = format!("file://{}", upstream.display());

        // 父仓库：用户 git 仓库，含自己的提交、跟踪文件、origin=上游。
        let parent = tmp.path().join("parent");
        fs::create_dir_all(parent.join(".tfrobot-plugin")).unwrap();
        fs::write(parent.join("marker.txt"), "parent-marker").unwrap();
        fs::write(
            parent.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"parent-root","plugins":[]}"#,
        )
        .unwrap();
        git(&["init", "-q"], &parent);
        git(&["add", "-A"], &parent);
        git(&["commit", "-qm", "parent init"], &parent);
        git(&["remote", "add", "origin", &upstream_url], &parent);
        let parent_head_before = rev_parse(&parent, "HEAD");
        let parent_head_file = fs::read(parent.join(".git/HEAD")).unwrap();
        let parent_packed_refs_before = fs::read_to_string(parent.join(".git/packed-refs")).ok();
        let parent_fetch_before = fs::read(parent.join(".git/FETCH_HEAD")).ok();
        let parent_marker_before = fs::read(parent.join("marker.txt")).unwrap();
        let parent_manifest_before =
            fs::read(parent.join(".tfrobot-plugin/marketplace.json")).unwrap();

        // skill home 在父仓库内；clone 是空的普通目录（非 git 仓库根）→ staged clone 自愈。
        // 非空非 git 目录按 #326 六轮 fail-closed（不静默清除用户内容）。
        let home = parent.join("home");
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        fs::create_dir_all(&clone).unwrap();
        let source = serde_json::json!({"type": "git", "url": upstream_url});

        let copy = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            Some("acme"),
            Duration::from_secs(30),
            None,
        )
        .await
        .expect("非仓库根 clone 应走 staged clone 自愈");
        copy.discard_trash();

        // 父仓库完全未动。
        assert_eq!(rev_parse(&parent, "HEAD"), parent_head_before);
        assert_eq!(
            fs::read(parent.join(".git/HEAD")).unwrap(),
            parent_head_file
        );
        assert_eq!(
            fs::read_to_string(parent.join(".git/packed-refs")).ok(),
            parent_packed_refs_before
        );
        assert_eq!(
            fs::read(parent.join(".git/FETCH_HEAD")).ok(),
            parent_fetch_before,
            "父仓库 FETCH_HEAD 不得被改写"
        );
        assert_eq!(
            fs::read(parent.join("marker.txt")).unwrap(),
            parent_marker_before,
            "父仓库跟踪工作树不得被改写"
        );
        assert_eq!(
            fs::read(parent.join(".tfrobot-plugin/marketplace.json")).unwrap(),
            parent_manifest_before
        );
        // clone 被安全替换为自愈后的仓库根。
        assert!(is_git_repo_root(&clone, Duration::from_secs(30), None).await);
        assert!(clone.join(".git").exists());
        assert_eq!(copy.dir, clone);
        assert!(copy.changed);
    }

    /// #325 二次复审 🟡5：`is_git_repo_root` / `dir_resolves_within`——worktree 根 true、子目录 false、
    /// bare false、叶子 symlink 拒绝、祖先 symlink 合法、中间段 symlink 逃逸拒绝。
    #[cfg(unix)]
    #[tokio::test]
    async fn git_repo_root_guard_leaf_symlink_bare_and_symlinked_ancestor_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        build_named_repo(&repo, "acme");
        let timeout = Duration::from_secs(30);
        assert!(
            is_git_repo_root(&repo, timeout, None).await,
            "worktree 根应为 true"
        );
        assert!(
            !is_git_repo_root(&repo.join(".tfrobot-plugin"), timeout, None).await,
            "子目录非仓库根应为 false"
        );
        let bare = tmp.path().join("bare.git");
        git(
            &["init", "--bare", "-q", bare.to_str().unwrap()],
            tmp.path(),
        );
        assert!(
            !is_git_repo_root(&bare, timeout, None).await,
            "bare 仓库无工作树应为 false"
        );
        let leaf_link = tmp.path().join("leaf-link");
        symlink(&repo, &leaf_link).unwrap();
        assert!(
            !is_git_repo_root(&leaf_link, timeout, None).await,
            "叶子 symlink 指向仓库根必须拒绝"
        );

        // 祖先 symlink（类似 /tmp → /private/tmp）合法。
        let real = tmp.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let nested = real.join("repo");
        build_named_repo(&nested, "acme");
        let alias = tmp.path().join("alias");
        symlink(&real, &alias).unwrap();
        assert!(
            is_git_repo_root(&alias.join("repo"), timeout, None).await,
            "祖先 symlink 应合法"
        );

        // 中间段 symlink 逃逸边界校验。
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("acme")).unwrap();
        symlink(&outside, root.join("mp")).unwrap();
        assert!(
            !dir_resolves_within(&root.join("mp/acme"), &root),
            "中间段 symlink 逃逸必须拒绝"
        );
        assert!(dir_resolves_within(&repo, tmp.path()), "正常目录在边界内");
        assert!(
            !dir_resolves_within(&leaf_link, tmp.path()),
            "叶子 symlink 逃逸必须拒绝"
        );
    }

    /// #325 四次复审 🔴1/🟡12：`dir_resolves_within` 边界表——`..`/相对/不存在安全叶子/root 自身
    /// symlink/祖先 symlink/叶子 symlink/中间段 symlink/root 自身。
    #[cfg(unix)]
    #[test]
    fn dir_resolves_within_boundary_matrix_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace/acme")).unwrap();
        // 正常存在。
        assert!(dir_resolves_within(&home.join("marketplace/acme"), &home));
        // `..` 路径段拒绝。
        assert!(!dir_resolves_within(
            &home.join("marketplace/../acme"),
            &home
        ));
        // 相对路径拒绝。
        assert!(!dir_resolves_within(Path::new("marketplace/acme"), &home));
        // 不存在的安全叶子允许。
        assert!(dir_resolves_within(
            &home.join("marketplace/missing/deep"),
            &home
        ));
        // root 自身路径拒绝（必须严格在其下）。
        assert!(!dir_resolves_within(&home, &home));
        // 盘外路径拒绝。
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        assert!(!dir_resolves_within(&outside.join("acme"), &home));
        // 叶子 symlink 拒绝。
        let leaf_link = home.join("marketplace/leaf-link");
        symlink(&outside, &leaf_link).unwrap();
        assert!(!dir_resolves_within(&leaf_link, &home));
        // 中间段 symlink + 缺失叶子拒绝。
        symlink(&outside, home.join("mp-link")).unwrap();
        assert!(!dir_resolves_within(&home.join("mp-link/missing"), &home));
        // root 自身为 symlink（指向真实 home）允许。
        let real_home = tmp.path().join("real-home");
        fs::create_dir_all(real_home.join("marketplace/acme")).unwrap();
        let root_link = tmp.path().join("root-link");
        symlink(&real_home, &root_link).unwrap();
        assert!(dir_resolves_within(
            &root_link.join("marketplace/acme"),
            &root_link
        ));
        // 祖先 symlink（类似 /tmp→/private/tmp）合法。
        let real = tmp.path().join("real");
        fs::create_dir_all(real.join("home/marketplace/acme")).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&real, &alias).unwrap();
        assert!(dir_resolves_within(
            &alias.join("home/marketplace/acme"),
            &alias.join("home")
        ));
    }

    /// #325 四次复审 🔴1：所有 marketplace clone 写/删入口对「中间段 symlink + 缺失叶子」逃逸守卫：
    /// clone_marketplace_to_staging / refresh_marketplace_working_copy / stage_marketplace_skills /
    /// validate_offline / swap_staged_into_place（final_dir 与 trash）；盘外树零新建/删除。
    #[cfg(unix)]
    #[tokio::test]
    async fn marketplace_write_paths_reject_intermediate_symlink_missing_leaf_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let upstream = tmp.path().join("upstream");
        build_named_repo(&upstream, "acme");
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", upstream.display())});
        let timeout = Duration::from_secs(30);

        // 场景 A：home/marketplace 为逃逸 symlink，叶子 acme 缺失。
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, home.join("marketplace")).unwrap();

        let err = clone_marketplace_to_staging(&source, &home, Some(timeout), None)
            .await
            .expect_err("clone_marketplace_to_staging 必须拒绝逃逸");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        let err =
            refresh_marketplace_working_copy("acme", &source, &home, Some("acme"), timeout, None)
                .await
                .expect_err("refresh 必须拒绝逃逸");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        let mut reg = SkillRegistry::new();
        let skills = stage_marketplace_skills(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(skills.is_empty());
        assert!(reg.is_empty());
        let err = validate_marketplace_manifest_for_offline_reuse(
            "acme",
            Some("acme"),
            &home.join("marketplace/acme"),
            &home,
        )
        .expect_err("validate_offline 必须拒绝逃逸");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "盘外树不得有任何新建/删除"
        );

        // 场景 B：swap final_dir 逃逸（staged 目录在安全边界内）。
        let home_b = tmp.path().join("home-b");
        fs::create_dir_all(&home_b).unwrap();
        let outside_b = tmp.path().join("outside-b");
        fs::create_dir_all(&outside_b).unwrap();
        symlink(&outside_b, home_b.join("marketplace")).unwrap();
        let staged_dir = home_b.join("safe-staged");
        fs::create_dir_all(&staged_dir).unwrap();
        let staged = StagedMarketplaceClone {
            dir: staged_dir.clone(),
            manifest: None,
            manifest_present: false,
            committed: false,
            home: home_b.clone(),
        };
        let err = swap_staged_into_place(staged, &home_b, "acme", &source, timeout, None)
            .await
            .expect_err("swap final_dir 逃逸必须拒绝");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        assert!(!staged_dir.exists(), "安全 staged 目录由 Drop 清理");
        assert!(fs::read_dir(&outside_b).unwrap().next().is_none());

        // 场景 C：swap trash 路径为 symlink → 拒绝（旧 clone 保留、盘外不动）。
        let home_c = tmp.path().join("home-c");
        let final_dir = home_c.join("marketplace/acme");
        fs::create_dir_all(&final_dir).unwrap();
        git(&["init", "-q"], &final_dir);
        git(
            &["remote", "add", "origin", source["url"].as_str().unwrap()],
            &final_dir,
        );
        fs::write(final_dir.join("SENTINEL"), b"old").unwrap();
        let outside_c = tmp.path().join("outside-c");
        fs::create_dir_all(&outside_c).unwrap();
        symlink(&outside_c, home_c.join("marketplace/.trash")).unwrap();
        let staged_dir_c = home_c.join("safe-staged");
        fs::create_dir_all(&staged_dir_c).unwrap();
        let staged_c = StagedMarketplaceClone {
            dir: staged_dir_c,
            manifest: None,
            manifest_present: false,
            committed: false,
            home: home_c.clone(),
        };
        let err = swap_staged_into_place(staged_c, &home_c, "acme", &source, timeout, None)
            .await
            .expect_err("swap trash symlink 必须拒绝");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        assert!(final_dir.join("SENTINEL").exists(), "旧 clone 保留");
        assert!(fs::read_dir(&outside_c).unwrap().next().is_none());

        // 场景 D：叶子 symlink 指向盘外合法仓库根 → stage/refresh/validate 均拒绝、不注册盘外 SKILL。
        let home_d = tmp.path().join("home-d");
        fs::create_dir_all(home_d.join("marketplace")).unwrap();
        let outside_repo = tmp.path().join("outside-repo");
        build_named_repo(&outside_repo, "acme");
        symlink(&outside_repo, home_d.join("marketplace/acme")).unwrap();
        let mut reg_d = SkillRegistry::new();
        let skills = stage_marketplace_skills(
            "acme",
            &source,
            &mut reg_d,
            &home_d,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(skills.is_empty());
        assert!(reg_d.is_empty());
        let err =
            refresh_marketplace_working_copy("acme", &source, &home_d, Some("acme"), timeout, None)
                .await
                .expect_err("leaf symlink clone 必须拒绝");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        let err = validate_marketplace_manifest_for_offline_reuse(
            "acme",
            Some("acme"),
            &home_d.join("marketplace/acme"),
            &home_d,
        )
        .expect_err("leaf symlink validate 必须拒绝");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        assert!(outside_repo
            .join(".tfrobot-plugin/marketplace.json")
            .exists());
    }

    /// #325 四次复审 🔴1/🟡11：stale workdir 清理跳过 symlink root/entry 与 rollback-failed 标记条目。
    #[cfg(unix)]
    #[test]
    fn cleanup_stale_workdirs_skips_symlink_roots_entries_and_marked_325() {
        use std::os::unix::fs::symlink;
        fn touch_old(path: &Path) {
            let status = std::process::Command::new("touch")
                .args(["-t", "202001010000", path.to_str().unwrap()])
                .status()
                .expect("touch available");
            assert!(status.success());
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let outside = tmp.path().join("outside");
        let victim = outside.join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep"), b"x").unwrap();
        touch_old(&victim);
        touch_old(&outside);
        // root 为 symlink：不得遍历/删除盘外旧目录。
        symlink(&outside, home.join("marketplace/.staging")).unwrap();
        cleanup_stale_workdirs(&home);
        assert!(victim.exists(), "symlink root 指向的盘外旧目录不得被删");
        fs::remove_file(home.join("marketplace/.staging")).unwrap();

        // 真实 root 内的 symlink entry：不得删除其指向的盘外目录。
        fs::create_dir_all(home.join("marketplace/.staging")).unwrap();
        symlink(&victim, home.join("marketplace/.staging/link-entry")).unwrap();
        let _ = std::process::Command::new("touch")
            .args([
                "-h",
                "-t",
                "202001010000",
                home.join("marketplace/.staging/link-entry")
                    .to_str()
                    .unwrap(),
            ])
            .status();
        cleanup_stale_workdirs(&home);
        assert!(victim.exists(), "symlink entry 目标不得被删");
        assert!(fs::symlink_metadata(home.join("marketplace/.staging/link-entry")).is_ok());

        // 带 sidecar rollback-failed 标记的旧 trash 条目保留；未标记旧条目正常清理。
        fs::create_dir_all(home.join("marketplace/.trash/marked")).unwrap();
        fs::write(
            home.join("marketplace/.trash/marked.rollback-failed"),
            b"rollback-failed",
        )
        .unwrap();
        touch_old(&home.join("marketplace/.trash/marked"));
        let unmarked = home.join("marketplace/.trash/unmarked");
        fs::create_dir_all(&unmarked).unwrap();
        touch_old(&unmarked);
        cleanup_stale_workdirs(&home);
        assert!(
            home.join("marketplace/.trash/marked").exists(),
            "sidecar rollback-failed 标记条目必须跳过清理"
        );
        assert!(!unmarked.exists(), "未标记旧条目应被清理");
    }

    /// #325 五次复审 🟡8：目录用途守卫拒绝已存在叶子普通文件 / 中间段普通文件；root 缺失/悬空 symlink/
    /// 普通文件边界 fail-closed。
    #[cfg(unix)]
    #[test]
    fn dir_resolves_within_rejects_leaf_and_intermediate_files_and_bad_roots_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        // 叶子普通文件拒绝。
        let leaf_file = home.join("marketplace/acme");
        fs::write(&leaf_file, b"not-a-dir").unwrap();
        assert!(!dir_resolves_within(&leaf_file, &home));
        // 中间段普通文件拒绝。
        let mid_file = home.join("mid-file");
        fs::write(&mid_file, b"x").unwrap();
        assert!(!dir_resolves_within(&home.join("mid-file/child"), &home));
        // 缺失安全叶子仍允许。
        assert!(dir_resolves_within(
            &home.join("marketplace/new/deep"),
            &home
        ));
        // root 缺失（且后续段全缺失）允许。
        let missing_root = tmp.path().join("missing-root");
        assert!(dir_resolves_within(
            &missing_root.join("marketplace/acme"),
            &missing_root
        ));
        // root 为悬空 symlink → 拒绝。
        let dangling_root = tmp.path().join("dangling-root");
        symlink(tmp.path().join("nowhere"), &dangling_root).unwrap();
        assert!(!dir_resolves_within(
            &dangling_root.join("marketplace/acme"),
            &dangling_root
        ));
        // root 为普通文件 → 拒绝。
        let file_root = tmp.path().join("file-root");
        fs::write(&file_root, b"x").unwrap();
        assert!(!dir_resolves_within(&file_root.join("child"), &file_root));
    }

    /// #325 五次复审 🔴5：sidecar rollback-failed 标记 symlink-safe 创建/读取；旧 clone 内同名 symlink
    /// 不导致盘外写入也不误跳过清理；sidecar symlink 被忽略；普通文件垃圾条目按 remove_file 清理。
    #[cfg(unix)]
    #[test]
    fn rollback_marker_sidecar_symlink_safety_and_trash_file_cleanup_325() {
        use std::os::unix::fs::symlink;
        fn touch_old(path: &Path) {
            let status = std::process::Command::new("touch")
                .args(["-t", "202001010000", path.to_str().unwrap()])
                .status()
                .expect("touch available");
            assert!(status.success());
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let trash = home.join("marketplace/.trash");
        fs::create_dir_all(&trash).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep"), b"keep").unwrap();

        // 1) 正常 sidecar 创建为普通文件；二次创建拒绝覆盖（create_new）。
        let entry = trash.join("work1");
        fs::create_dir_all(&entry).unwrap();
        fs::write(entry.join("old"), b"old").unwrap();
        let marker = rollback_failed_marker_path(&entry).unwrap();
        assert_eq!(marker, trash.join("work1.rollback-failed"));
        create_rollback_failed_marker(&entry, &home).unwrap();
        assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_file());
        assert_eq!(fs::read(&marker).unwrap(), b"rollback-failed");
        assert!(
            create_rollback_failed_marker(&entry, &home).is_err(),
            "既有标记必须拒绝覆盖"
        );
        assert_eq!(fs::read(&marker).unwrap(), b"rollback-failed");

        // 2) sidecar 是 symlink → 创建拒绝且盘外目标不写入。
        let entry2 = trash.join("work2");
        fs::create_dir_all(&entry2).unwrap();
        let marker2 = rollback_failed_marker_path(&entry2).unwrap();
        symlink(outside.join("keep"), &marker2).unwrap();
        assert!(create_rollback_failed_marker(&entry2, &home).is_err());
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");

        // 3) 旧 clone 内部 `.rollback-failed` 为指向盘外的 symlink：不跳过清理、盘外不写入。
        let entry3 = trash.join("work3");
        fs::create_dir_all(&entry3).unwrap();
        symlink(outside.join("keep"), entry3.join(".rollback-failed")).unwrap();
        touch_old(&entry3);

        // 4) 旧普通文件 trash 条目应被 remove_file 清理；普通 marker 文件保留。
        let junk = trash.join("junk-file");
        fs::write(&junk, b"junk").unwrap();
        touch_old(&junk);
        touch_old(&entry);
        touch_old(&entry2);

        cleanup_stale_workdirs(&home);
        assert!(entry.exists(), "普通 sidecar 标记条目必须跳过清理");
        assert!(marker.exists(), "普通 marker 文件保留");
        assert!(
            !entry2.exists(),
            "sidecar symlink 不算标记 → 旧目录按 TTL 正常清理"
        );
        assert!(
            fs::symlink_metadata(&marker2).is_ok(),
            "marker 文件本身不清"
        );
        assert!(!entry3.exists(), "旧 clone 内部同名 symlink 不得误跳过清理");
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
        assert!(!junk.exists(), "旧普通文件条目必须按 remove_file 清理");

        // 5) sidecar 父目录（.trash）是逃逸 symlink → 创建拒绝且盘外不落 marker。
        let home_b = tmp.path().join("home-b");
        fs::create_dir_all(home_b.join("marketplace")).unwrap();
        let outside_b = tmp.path().join("outside-b");
        fs::create_dir_all(&outside_b).unwrap();
        symlink(&outside_b, home_b.join("marketplace/.trash")).unwrap();
        let entry_b = home_b.join("marketplace/.trash/work");
        assert!(create_rollback_failed_marker(&entry_b, &home_b).is_err());
        assert!(
            fs::read_dir(&outside_b).unwrap().next().is_none(),
            "盘外不得落 marker"
        );
    }

    /// #325 五次复审 🟡8：Drop / discard_trash 逃逸拒绝（盘外目标不动）；普通文件 trash 按 remove_file；
    /// swap 遇 final_dir 普通文件 fail-closed（不删文件、staged Drop 清理）。
    #[cfg(unix)]
    #[tokio::test]
    async fn drop_discard_trash_and_swap_guard_escape_and_files_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace/.staging")).unwrap();
        fs::create_dir_all(home.join("marketplace/.trash")).unwrap();
        let outside = tmp.path().join("outside");
        let victim = outside.join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep"), b"x").unwrap();

        // Staged Drop：dir 为指向盘外的 symlink → 不删除目标；dir 词法越界 → 不删除。
        let staged_link = home.join("marketplace/.staging/link");
        symlink(&victim, &staged_link).unwrap();
        drop(StagedMarketplaceClone {
            dir: staged_link.clone(),
            manifest: None,
            manifest_present: false,
            committed: false,
            home: home.clone(),
        });
        assert!(victim.join("keep").exists());
        assert!(fs::symlink_metadata(&staged_link).is_ok());
        drop(StagedMarketplaceClone {
            dir: victim.clone(),
            manifest: None,
            manifest_present: false,
            committed: false,
            home: home.clone(),
        });
        assert!(victim.join("keep").exists());

        // discard_trash 逃逸 symlink → 拒绝；普通文件 → remove_file。
        let escape = home.join("marketplace/.trash/escape");
        symlink(&victim, &escape).unwrap();
        let committed = CommittedMarketplace {
            dir: home.join("marketplace/acme"),
            trash: Some(escape.clone()),
            home: home.clone(),
        };
        committed.discard_trash();
        assert!(victim.join("keep").exists());
        assert!(fs::symlink_metadata(&escape).is_ok());

        let plain = home.join("marketplace/.trash/plain-file");
        fs::write(&plain, b"junk").unwrap();
        let committed_file = CommittedMarketplace {
            dir: home.join("marketplace/acme"),
            trash: Some(plain.clone()),
            home: home.clone(),
        };
        committed_file.discard_trash();
        assert!(!plain.exists(), "trash 普通文件必须被 remove_file 清理");

        // swap final_dir 为普通文件 → fail-closed，文件不被删除，staged Drop 清理临时目录。
        let home2 = tmp.path().join("home2");
        fs::create_dir_all(home2.join("marketplace")).unwrap();
        fs::write(home2.join("marketplace/acme"), b"afile").unwrap();
        let staged_dir = home2.join("marketplace/.staging/s1");
        fs::create_dir_all(&staged_dir).unwrap();
        fs::write(staged_dir.join("x"), b"x").unwrap();
        let staged = StagedMarketplaceClone {
            dir: staged_dir.clone(),
            manifest: None,
            manifest_present: false,
            committed: false,
            home: home2.clone(),
        };
        let swap_source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
        let err = swap_staged_into_place(
            staged,
            &home2,
            "acme",
            &swap_source,
            Duration::from_secs(5),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(home2.join("marketplace/acme")).unwrap(), b"afile");
        assert!(!staged_dir.exists(), "staged 目录由 Drop 清理");
    }

    /// #325 五次复审 🔴4：`.plugins` 中间 symlink 逃逸 → locate_plugin_root / git clone dest 守卫拒绝，
    /// 盘外既有 plugin 树零删改、零注册；叶子普通文件 dest 同样拒绝。
    #[cfg(unix)]
    #[tokio::test]
    async fn plugins_symlink_escape_and_git_clone_dest_guard_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        let skill = plugin_repo.join("skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "init"], &plugin_repo);
        let plugin_url = format!("file://{}", plugin_repo.display());

        let home = tmp.path().join("home");
        let catalog_dir = home.join("marketplace/acme");
        fs::create_dir_all(&catalog_dir).unwrap();
        let outside = tmp.path().join("outside");
        let outside_plugin = outside.join("acme/audit");
        fs::create_dir_all(&outside_plugin).unwrap();
        fs::write(outside_plugin.join("KEEP"), b"outside").unwrap();
        // 盘外既有 **git** plugin 树：旧实现会读取/复用或 refresh 覆盖它；守卫必须零触碰。
        git(&["init", "-q"], &outside_plugin);
        git(&["add", "-A"], &outside_plugin);
        git(&["commit", "-qm", "outside"], &outside_plugin);
        let outside_head_before = rev_parse(&outside_plugin, "HEAD");
        symlink(&outside, home.join("marketplace/.plugins")).unwrap();

        let entry = serde_json::json!({
            "source": {"source": "url", "url": plugin_url}
        });
        let timeout = Duration::from_secs(30);
        for refresh in [false, true] {
            let err = locate_plugin_root(
                "acme",
                "audit",
                entry.as_object().unwrap(),
                &catalog_dir,
                ".",
                &home,
                None,
                refresh,
                timeout,
                None,
            )
            .await
            .expect_err("`.plugins` symlink 必须拒绝");
            assert!(
                err.to_string().contains("escapes SKILL Home or is symlink"),
                "{refresh}: {err}"
            );
            assert_eq!(
                fs::read(outside_plugin.join("KEEP")).unwrap(),
                b"outside",
                "盘外既有树零删改"
            );
            assert_eq!(
                rev_parse(&outside_plugin, "HEAD"),
                outside_head_before,
                "盘外既有 git 树 HEAD 不得前进/重 clone"
            );
            assert!(fs::symlink_metadata(home.join("marketplace/.plugins"))
                .unwrap()
                .file_type()
                .is_symlink());
        }

        // 直接调用 clone helper：dest 经 `.plugins` symlink 逃逸 → 拒绝且不触碰盘外。
        let dest = home.join("marketplace/.plugins/acme/audit");
        let args = vec!["--depth".to_string(), "1".to_string()];
        let err = git_clone_with_fallback(&args, &plugin_url, &dest, &home, timeout, None)
            .await
            .expect_err("clone dest symlink escape 必须拒绝");
        assert!(err.to_string().contains("escapes SKILL Home or is symlink"));
        assert_eq!(fs::read(outside_plugin.join("KEEP")).unwrap(), b"outside");

        // dest 叶子为普通文件 → 拒绝（不得把文件当目录 remove_dir_all/clone）。
        let home2 = tmp.path().join("home2");
        let dest2 = home2.join("marketplace/.plugins/acme/audit");
        fs::create_dir_all(dest2.parent().unwrap()).unwrap();
        fs::write(&dest2, b"afile").unwrap();
        let err = git_clone_with_fallback(&args, &plugin_url, &dest2, &home2, timeout, None)
            .await
            .expect_err("clone dest 普通文件必须拒绝");
        assert!(err.to_string().contains("escapes SKILL Home or is symlink"));
        assert_eq!(fs::read(&dest2).unwrap(), b"afile");

        // 经 stage_marketplace_skills_checked：catalog 合法但 `.plugins` symlink → plugin root 守卫
        // 拒绝升级为结构化 failure，零注册、盘外树不动。
        let home_s = tmp.path().join("home-stage");
        let catalog_s = home_s.join("marketplace/acme");
        fs::create_dir_all(catalog_s.join(".tfrobot-plugin")).unwrap();
        fs::write(
            catalog_s.join(".tfrobot-plugin/marketplace.json"),
            serde_json::json!({
                "name": "acme",
                "plugins": [{"name": "audit", "source": {"source": "url", "url": plugin_url}}]
            })
            .to_string(),
        )
        .unwrap();
        let outside_s = tmp.path().join("outside-stage");
        let outside_plugin_s = outside_s.join("acme/audit");
        fs::create_dir_all(&outside_plugin_s).unwrap();
        fs::write(outside_plugin_s.join("KEEP"), b"outside").unwrap();
        symlink(&outside_s, home_s.join("marketplace/.plugins")).unwrap();
        let source = serde_json::json!({"type": "git", "url": plugin_url});
        let mut reg = SkillRegistry::new();
        let staged = stage_marketplace_skills_checked(
            "acme",
            &source,
            &mut reg,
            &home_s,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(staged.registered.is_empty());
        assert!(
            matches!(
                staged.failure,
                Some(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{:?}",
            staged.failure
        );
        assert!(reg.is_empty(), "不得注册任何盘外 SKILL");
        assert_eq!(fs::read(outside_plugin_s.join("KEEP")).unwrap(), b"outside");
    }

    /// #325 五次复审 🟡7：stage 守卫拒绝（home/marketplace symlink 逃逸）→ 结构化结果携带 failure，
    /// 公开 wrapper 仍返回空列表；盘外零创建。
    #[cfg(unix)]
    #[tokio::test]
    async fn stage_guard_refusal_structured_failure_and_public_wrapper_empty_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        build_named_repo(&repo, "acme");
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, home.join("marketplace")).unwrap();

        let mut reg = SkillRegistry::new();
        let staged = stage_marketplace_skills_checked(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(staged.registered.is_empty());
        assert!(
            matches!(
                staged.failure,
                Some(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{:?}",
            staged.failure
        );
        assert!(reg.is_empty());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());

        // 公开 wrapper 保持 Vec 签名。
        let mut reg2 = SkillRegistry::new();
        let names = stage_marketplace_skills(
            "acme",
            &source,
            &mut reg2,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(names.is_empty());
        assert!(reg2.is_empty());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
    }

    /// #325 四次复审 🟡12：`fetch_incoming_manifest` / `fast_forward_to` 对非仓库根直调拒绝，不改父仓库。
    #[tokio::test]
    async fn fetch_incoming_manifest_and_fast_forward_reject_non_repo_root_325() {
        let tmp = TempDir::new().unwrap();
        let parent = tmp.path().join("parent");
        build_named_repo(&parent, "acme");
        let plain = parent.join("plain-dir");
        fs::create_dir_all(&plain).unwrap();
        let head_before = rev_parse(&parent, "HEAD");
        let timeout = Duration::from_secs(30);
        let err = fetch_incoming_manifest(&plain, timeout, None)
            .await
            .expect_err("非仓库根 fetch 必须拒绝");
        assert!(
            err.to_string().contains("not a git repository root"),
            "{err}"
        );
        let err = fast_forward_to(&plain, "deadbeef", timeout, None)
            .await
            .expect_err("非仓库根 merge 必须拒绝");
        assert!(
            err.to_string().contains("not a git repository root"),
            "{err}"
        );
        assert_eq!(rev_parse(&parent, "HEAD"), head_before);
        assert!(
            !parent.join(".git/FETCH_HEAD").exists(),
            "不得沿父目录写 FETCH_HEAD"
        );
    }

    /// #325 六次复审 🔴1：路径守卫同时支持 canonical path + lexical symlink root（/var→/private/var）。
    #[cfg(unix)]
    #[test]
    fn path_walk_supports_canonical_path_with_lexical_symlink_root_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        let real_home = real.join("home");
        fs::create_dir_all(real_home.join("marketplace/acme")).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&real, &alias).unwrap();
        let root_lex = alias.join("home");
        let path_lex = root_lex.join("marketplace/acme");
        let path_canon = fs::canonicalize(&path_lex).unwrap();
        let root_canon = fs::canonicalize(&root_lex).unwrap();
        assert!(path_walk_within_root(&path_lex, &root_lex, false, false).is_ok());
        assert!(
            path_walk_within_root(&path_canon, &root_lex, false, false).is_ok(),
            "canonical path + lexical symlink root 应接受"
        );
        assert!(path_walk_within_root(&path_canon, &root_canon, false, false).is_ok());
        // 外部 canonical 路径拒绝。
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let outside_canon = fs::canonicalize(&outside).unwrap();
        assert!(path_walk_within_root(&outside_canon, &root_lex, false, false).is_err());
        assert!(path_walk_within_root(&outside_canon, &root_canon, false, false).is_err());
        // root 内叶/中间 symlink 仍拒绝（即使 canonical 形式前缀匹配）。
        let link = real_home.join("marketplace/link");
        symlink(&outside, &link).unwrap();
        assert!(path_walk_within_root(&link, &root_lex, false, false).is_err());
        assert!(path_walk_within_root(&link, &root_canon, false, false).is_err());
    }

    struct CountingRecorder(Arc<Mutex<usize>>);
    impl KnownMarketplaceRecorder for CountingRecorder {
        fn record(&self, _rec: KnownMarketplaceRecord<'_>) {
            *self.0.lock().unwrap() += 1;
        }
    }

    /// #325 六次复审 🟡7：清单不可读 / `plugins` 非数组必须 fail-closed（stage_checked /
    /// materialize 均返回 ManifestUnreadable 且不写 recorder/账本）。
    #[tokio::test]
    async fn manifest_unreadable_and_nonarray_plugins_fail_closed_no_recorder_325() {
        for (case, content) in [
            ("corrupt-json", "{ not valid json"),
            ("plugins-not-array", r#"{"name":"acme","plugins":{}}"#),
        ] {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            let clone_dir = marketplace_skill_dir(&home, "acme", &[]);
            fs::create_dir_all(clone_dir.join(".tfrobot-plugin")).unwrap();
            fs::write(clone_dir.join(".tfrobot-plugin/marketplace.json"), content).unwrap();
            let source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
            let count = Arc::new(Mutex::new(0usize));
            let recorder = CountingRecorder(count.clone());

            let mut reg = SkillRegistry::new();
            let staged = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions {
                    recorder: Some(&recorder),
                    ..Default::default()
                },
            )
            .await;
            assert!(
                matches!(
                    staged.failure,
                    Some(MarketplaceStageError::ManifestUnreadable)
                ),
                "{case}: {:?}",
                staged.failure
            );
            assert!(staged.registered.is_empty());
            assert_eq!(*count.lock().unwrap(), 0, "{case}: 失败不得写 recorder");

            let materialized = materialize_marketplace_clone(
                "acme",
                &source,
                &clone_dir,
                &mut reg,
                &home,
                MarketplaceMaterializeOptions {
                    auto_update: false,
                    changed: false,
                    refresh: false,
                    env: None,
                    recorder: Some(&recorder),
                    manifest_name_baseline: None,
                    plugin_filter: None,
                },
            )
            .await;
            assert!(
                matches!(
                    materialized.failure,
                    Some(MarketplaceStageError::ManifestUnreadable)
                ),
                "{case}: {:?}",
                materialized.failure
            );
            assert_eq!(*count.lock().unwrap(), 0, "{case}: 失败不得写 recorder");
            assert!(reg.is_empty());
        }
    }

    /// #325 六次复审 🔴6：clone dest 守卫 helper 对 symlink / 普通文件叶子 fail-closed（初始与 HTTPS
    /// 重试路径共用），安全缺失叶子允许且创建父目录。
    #[cfg(unix)]
    #[test]
    fn clone_dest_guard_helper_rejects_symlink_and_regular_file_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep"), b"x").unwrap();
        let parent = home.join("marketplace/.plugins/acme");
        fs::create_dir_all(&parent).unwrap();
        let dest_link = parent.join("audit");
        symlink(&outside, &dest_link).unwrap();
        let err = guard_and_reset_clone_dest(&dest_link, &home).expect_err("symlink dest 必须拒绝");
        assert!(err.to_string().contains("escapes SKILL Home or is symlink"));
        assert!(outside.join("keep").exists());
        assert!(fs::symlink_metadata(&dest_link)
            .unwrap()
            .file_type()
            .is_symlink());

        let dest_file = parent.join("plain");
        fs::write(&dest_file, b"file").unwrap();
        assert!(guard_and_reset_clone_dest(&dest_file, &home).is_err());
        assert_eq!(fs::read(&dest_file).unwrap(), b"file");

        let safe_dest = home.join("marketplace/.plugins/other/plugin");
        guard_and_reset_clone_dest(&safe_dest, &home).expect("安全缺失叶子允许");
        assert!(safe_dest.parent().unwrap().is_dir());
    }

    /// #325 六次复审 🔴3：repo 内被消费子路径（manifest/plugin.json/mcp-servers/skills/override）为
    /// symlink → 拒绝、不读盘外、不注册、盘外内容不泄漏。
    #[cfg(unix)]
    #[tokio::test]
    async fn malicious_repo_child_symlinks_rejected_325() {
        use std::os::unix::fs::symlink;
        let source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
        let make_clone = |tmp: &TempDir| -> (PathBuf, PathBuf) {
            let home = tmp.path().join("home");
            let clone = marketplace_skill_dir(&home, "acme", &[]);
            fs::create_dir_all(&clone).unwrap();
            (home, clone)
        };
        let write_manifest = |clone: &Path, plugins: serde_json::Value| {
            fs::create_dir_all(clone.join(".tfrobot-plugin")).unwrap();
            fs::write(
                clone.join(".tfrobot-plugin/marketplace.json"),
                serde_json::json!({"name": "acme", "plugins": plugins}).to_string(),
            )
            .unwrap();
        };
        let write_skill = |dir: &Path, desc: &str| {
            fs::create_dir_all(dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: code-review\ndescription: {desc}\n---\nbody"),
            )
            .unwrap();
        };

        // 1) `.tfrobot-plugin` dir symlink（manifest 指向盘外）。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            let outside = tmp.path().join("outside-meta");
            fs::create_dir_all(&outside).unwrap();
            fs::write(
                outside.join("marketplace.json"),
                r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
            )
            .unwrap();
            symlink(&outside, clone.join(".tfrobot-plugin")).unwrap();
            let mut reg = SkillRegistry::new();
            let res = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions::default(),
            )
            .await;
            assert!(matches!(
                res.failure,
                Some(MarketplaceStageError::ManifestUnreadable)
            ));
            assert!(reg.is_empty());
        }
        // 2) marketplace.json file symlink。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            fs::create_dir_all(clone.join(".tfrobot-plugin")).unwrap();
            let outside = tmp.path().join("outside-manifest.json");
            fs::write(
                &outside,
                r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
            )
            .unwrap();
            symlink(&outside, clone.join(".tfrobot-plugin/marketplace.json")).unwrap();
            let mut reg = SkillRegistry::new();
            let res = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions::default(),
            )
            .await;
            assert!(matches!(
                res.failure,
                Some(MarketplaceStageError::ManifestUnreadable)
            ));
            assert!(reg.is_empty());
        }
        // 3) plugin.json symlink（metadata 指向盘外 secret）。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            write_manifest(
                &clone,
                serde_json::json!([{"name":"audit","source":"./plugins/audit"}]),
            );
            let plugin_root = clone.join("plugins/audit");
            write_skill(&plugin_root.join("skills/code-review"), "good");
            fs::create_dir_all(plugin_root.join(".tfrobot-plugin")).unwrap();
            let outside = tmp.path().join("outside-plugin.json");
            fs::write(
                &outside,
                r#"{"version":"SECRET_PLUGIN_VER","description":"SECRET_PLUGIN_DESC"}"#,
            )
            .unwrap();
            symlink(&outside, plugin_root.join(".tfrobot-plugin/plugin.json")).unwrap();
            let mut reg = SkillRegistry::new();
            let res = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions::default(),
            )
            .await;
            assert!(
                matches!(res.failure, Some(MarketplaceStageError::WorkDirIo { .. })),
                "{:?}",
                res.failure
            );
            assert!(reg.is_empty());
            let rendered = format!("{:?}", reg.all_refs());
            assert!(!rendered.contains("SECRET_PLUGIN"));
        }
        // 4) mcp-servers dir symlink & 5) mcp json symlink。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            write_manifest(
                &clone,
                serde_json::json!([{"name":"audit","source":"./plugins/audit"}]),
            );
            let plugin_root = clone.join("plugins/audit");
            write_skill(&plugin_root.join("skills/code-review"), "good");
            let outside_dir = tmp.path().join("outside-mcp");
            fs::create_dir_all(&outside_dir).unwrap();
            fs::write(
                outside_dir.join("evil.json"),
                r#"{"type":"stdio","name":"evil","server_parameters":{"command":"x"}}"#,
            )
            .unwrap();
            symlink(&outside_dir, plugin_root.join("mcp-servers")).unwrap();
            assert!(crate::skills::manifest::load_bundled_servers(&plugin_root).is_err());
            let _ = home;
        }
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            write_manifest(
                &clone,
                serde_json::json!([{"name":"audit","source":"./plugins/audit"}]),
            );
            let plugin_root = clone.join("plugins/audit");
            write_skill(&plugin_root.join("skills/code-review"), "good");
            fs::create_dir_all(plugin_root.join("mcp-servers")).unwrap();
            let outside = tmp.path().join("outside-server.json");
            fs::write(
                &outside,
                r#"{"type":"stdio","name":"secret-mcp","server_parameters":{"command":"x"}}"#,
            )
            .unwrap();
            symlink(&outside, plugin_root.join("mcp-servers/secret-mcp.json")).unwrap();
            assert!(crate::skills::manifest::load_bundled_servers(&plugin_root).is_err());
            let _ = home;
        }
        // 6) skills container symlink。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            write_manifest(
                &clone,
                serde_json::json!([{"name":"audit","source":"./plugins/audit"}]),
            );
            let plugin_root = clone.join("plugins/audit");
            fs::create_dir_all(&plugin_root).unwrap();
            let outside = tmp.path().join("outside-skills");
            write_skill(&outside.join("evil"), "SECRET_SKILL_DESC");
            symlink(&outside, plugin_root.join("skills")).unwrap();
            let mut reg = SkillRegistry::new();
            let res = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions::default(),
            )
            .await;
            assert!(
                matches!(res.failure, Some(MarketplaceStageError::WorkDirIo { .. })),
                "{:?}",
                res.failure
            );
            assert!(reg.is_empty());
        }
        // 7) skill dir symlink。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            write_manifest(
                &clone,
                serde_json::json!([{"name":"audit","source":"./plugins/audit"}]),
            );
            let plugin_root = clone.join("plugins/audit");
            fs::create_dir_all(plugin_root.join("skills")).unwrap();
            let outside = tmp.path().join("outside-skill-dir");
            write_skill(&outside, "SECRET_SKILL_DESC");
            symlink(&outside, plugin_root.join("skills/evil")).unwrap();
            let mut reg = SkillRegistry::new();
            let res = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions::default(),
            )
            .await;
            assert!(
                matches!(res.failure, Some(MarketplaceStageError::WorkDirIo { .. })),
                "{:?}",
                res.failure
            );
            assert!(reg.is_empty());
        }
        // 8) SKILL.md symlink。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            write_manifest(
                &clone,
                serde_json::json!([{"name":"audit","source":"./plugins/audit"}]),
            );
            let plugin_root = clone.join("plugins/audit");
            let skill_dir = plugin_root.join("skills/evil");
            fs::create_dir_all(&skill_dir).unwrap();
            let outside = tmp.path().join("outside-skill.md");
            write_skill(&tmp.path().join("outside-pkg"), "SECRET_SKILL_DESC");
            let outside_md = fs::read(tmp.path().join("outside-pkg/SKILL.md")).unwrap();
            fs::write(&outside, &outside_md).unwrap();
            symlink(&outside, skill_dir.join("SKILL.md")).unwrap();
            let mut reg = SkillRegistry::new();
            let res = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions::default(),
            )
            .await;
            assert!(
                matches!(res.failure, Some(MarketplaceStageError::WorkDirIo { .. })),
                "{:?}",
                res.failure
            );
            assert!(reg.is_empty());
        }
        // 9) override dir symlink。
        {
            let tmp = TempDir::new().unwrap();
            let (home, clone) = make_clone(&tmp);
            write_manifest(
                &clone,
                serde_json::json!([{"name":"audit","source":"./plugins/audit","skills":"./extra"}]),
            );
            let plugin_root = clone.join("plugins/audit");
            fs::create_dir_all(&plugin_root).unwrap();
            let outside = tmp.path().join("outside-override");
            write_skill(&outside.join("evil"), "SECRET_SKILL_DESC");
            symlink(&outside, plugin_root.join("extra")).unwrap();
            let mut reg = SkillRegistry::new();
            let res = stage_marketplace_skills_checked(
                "acme",
                &source,
                &mut reg,
                &home,
                MarketplaceStageOptions::default(),
            )
            .await;
            assert!(
                matches!(res.failure, Some(MarketplaceStageError::WorkDirIo { .. })),
                "{:?}",
                res.failure
            );
            assert!(reg.is_empty());
            let rendered = format!("{:?}", reg.all_refs());
            assert!(!rendered.contains("SECRET_SKILL"));
        }
    }

    /// #325 六次复审 🟡12：swap sidecar 标记生命周期与 failpoint 真实失败分支。
    #[cfg(unix)]
    #[tokio::test]
    async fn swap_failpoint_marker_lifecycle_and_cleanup_325() {
        let swap_source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
        let timeout = Duration::from_secs(5);
        fn touch_old(path: &Path) {
            let status = std::process::Command::new("touch")
                .args(["-t", "202001010000", path.to_str().unwrap()])
                .status()
                .expect("touch available");
            assert!(status.success());
        }
        fn make_staged(home: &Path, content: &[u8]) -> StagedMarketplaceClone {
            let dir = marketplace_work_dir(home, MARKETPLACE_STAGING_NS, &unique_work_id());
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("NEW"), content).unwrap();
            StagedMarketplaceClone {
                dir,
                manifest: None,
                manifest_present: false,
                committed: false,
                home: home.to_path_buf(),
            }
        }
        fn setup_old(home: &Path) -> PathBuf {
            let final_dir = marketplace_skill_dir(home, "acme", &[]);
            fs::create_dir_all(&final_dir).unwrap();
            // #326 八轮 🔴2：swap 要求匹配 source 的真实 git 仓库 root；本夹具模拟既有托管 clone。
            git(&["init", "-q"], &final_dir);
            git(
                &["remote", "add", "origin", "https://example.com/acme.git"],
                &final_dir,
            );
            fs::write(final_dir.join("OLD"), b"old").unwrap();
            final_dir
        }

        // A) 成功提交：旧 clone 在 trash + sidecar 标记存在；discard_trash 一并清理。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(home.join("marketplace")).unwrap();
            let final_dir = setup_old(&home);
            let staged = make_staged(&home, b"new");
            let committed = with_swap_failpoints(
                0,
                false,
                swap_staged_into_place(staged, &home, "acme", &swap_source, timeout, None),
            )
            .await
            .expect("swap 成功");
            assert_eq!(fs::read(final_dir.join("NEW")).unwrap(), b"new");
            let trash_root = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
            let entries: Vec<PathBuf> = fs::read_dir(&trash_root)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect();
            assert_eq!(entries.len(), 2, "trash dir + marker: {entries:?}");
            assert!(entries.iter().any(|p| p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(ROLLBACK_FAILED_MARKER_SUFFIX))));
            committed.discard_trash();
            assert!(
                fs::read_dir(&trash_root).unwrap().next().is_none(),
                "成功提交后 trash+marker 清理"
            );
        }
        // B) 标记创建失败 → 中止 swap、旧 clone 未触碰、无 trash/marker。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(home.join("marketplace")).unwrap();
            let final_dir = setup_old(&home);
            let staged = make_staged(&home, b"new");
            let staged_dir = staged.dir.clone();
            let res = with_swap_failpoints(
                0,
                true,
                swap_staged_into_place(staged, &home, "acme", &swap_source, timeout, None),
            )
            .await;
            assert!(res.is_err());
            assert_eq!(fs::read(final_dir.join("OLD")).unwrap(), b"old");
            assert!(!final_dir.join("NEW").exists());
            assert!(!staged_dir.exists(), "staged 由 Drop 清理");
            let trash_root = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
            assert!(!trash_root.exists() || fs::read_dir(&trash_root).unwrap().next().is_none());
        }
        // C) 第二次 rename 失败但回滚成功 → 旧 clone 还原、标记清理。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(home.join("marketplace")).unwrap();
            let final_dir = setup_old(&home);
            let staged = make_staged(&home, b"new");
            let res = with_swap_failpoints(
                1 << 2,
                false,
                swap_staged_into_place(staged, &home, "acme", &swap_source, timeout, None),
            )
            .await;
            assert!(res.is_err());
            assert_eq!(fs::read(final_dir.join("OLD")).unwrap(), b"old");
            assert!(!final_dir.join("NEW").exists());
            let trash_root = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
            assert!(
                !trash_root.exists() || fs::read_dir(&trash_root).unwrap().next().is_none(),
                "回滚成功必须清理 trash 与 marker"
            );
        }
        // D) 第二次 rename + 回滚 rename 均失败 → 旧 clone 留在 trash、标记留存保护；cleanup 跳过；
        //    手工删除旧 clone 后陈旧无主 marker 被清理。
        {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            fs::create_dir_all(home.join("marketplace")).unwrap();
            let final_dir = setup_old(&home);
            let staged = make_staged(&home, b"new");
            let staged_dir = staged.dir.clone();
            let res = with_swap_failpoints(
                (1 << 2) | (1 << 3),
                false,
                swap_staged_into_place(staged, &home, "acme", &swap_source, timeout, None),
            )
            .await;
            assert!(res.is_err());
            assert!(!final_dir.exists());
            assert!(!staged_dir.exists(), "staged 由 Drop 清理");
            let trash_root = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
            let entries: Vec<PathBuf> = fs::read_dir(&trash_root)
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect();
            let old_trash = entries
                .iter()
                .find(|p| {
                    !p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(ROLLBACK_FAILED_MARKER_SUFFIX))
                })
                .cloned()
                .expect("旧 clone trash 目录");
            let marker = entries
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(ROLLBACK_FAILED_MARKER_SUFFIX))
                })
                .cloned()
                .expect("sidecar marker");
            assert!(old_trash.join("OLD").exists());
            assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_file());
            touch_old(&old_trash);
            cleanup_stale_workdirs(&home);
            assert!(old_trash.exists(), "带普通标记的旧 clone 必须跳过清理");
            fs::remove_dir_all(&old_trash).unwrap();
            touch_old(&marker);
            cleanup_stale_workdirs(&home);
            assert!(!marker.exists(), "无对应 trash 的陈旧标记可安全回收");
        }
    }

    /// #325 七次复审 🔴3：反向 canonical root + lexical path（symlink alias）与 missing-root 边界。
    #[cfg(unix)]
    #[test]
    fn path_walk_supports_lexical_path_with_canonical_root_and_missing_root_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        let real_home = real.join("home");
        fs::create_dir_all(real_home.join("marketplace/acme")).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&real, &alias).unwrap();
        let root_canon = fs::canonicalize(&real_home).unwrap();
        let path_lex = alias.join("home/marketplace/acme");
        assert!(
            path_walk_within_root(&path_lex, &root_canon, false, false).is_ok(),
            "lexical path + canonical symlink-ancestor root 应接受"
        );
        let missing_leaf = alias.join("home/marketplace/acme/new");
        assert!(path_walk_within_root(&missing_leaf, &root_canon, false, false).is_ok());
        // root 内 symlink 仍拒绝（原 lexical 组件逐段 lstat）。
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let link = real_home.join("marketplace/link");
        symlink(&outside, &link).unwrap();
        assert!(path_walk_within_root(
            &alias.join("home/marketplace/link"),
            &root_canon,
            false,
            false
        )
        .is_err());
        assert!(path_walk_within_root(&outside, &root_canon, false, false).is_err());
        // missing root：canonical root + lexical alias path（借已存在祖先对齐后拼回尾段）。
        let missing_root_canon = root_canon.join("future-home");
        let missing_path_lex = alias.join("home/future-home/plugin");
        assert!(
            path_walk_within_root(&missing_path_lex, &missing_root_canon, true, false).is_ok(),
            "canonical 缺失 root + lexical path 应能对齐"
        );
        assert!(
            path_walk_within_root(&missing_path_lex, &missing_root_canon, false, false).is_err(),
            "allow_missing_root=false 必须拒绝缺失 root"
        );
        // lexical 缺失 root 既有行为保持；canonical path + canonical missing root 词法前缀亦保持。
        let missing_root_lex = alias.join("home/absent");
        assert!(
            path_walk_within_root(&missing_root_lex.join("x"), &missing_root_lex, true, false)
                .is_ok()
        );
        assert!(path_walk_within_root(
            &missing_root_canon.join("x"),
            &missing_root_canon,
            true,
            false
        )
        .is_ok());
    }

    fn make_plugin_git_repo(repo: &Path, description: &str) -> String {
        let skill = repo.join("skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: code-review\ndescription: {description}\n---\nbody"),
        )
        .unwrap();
        git(&["init", "-q"], repo);
        git(&["add", "-A"], repo);
        git(&["commit", "-qm", "init"], repo);
        format!("file://{}", repo.display())
    }

    fn write_acme_manifest(home: &Path, plugins: Value) {
        let catalog = marketplace_skill_dir(home, "acme", &[]);
        fs::create_dir_all(catalog.join(".tfrobot-plugin")).unwrap();
        fs::write(
            catalog.join(".tfrobot-plugin/marketplace.json"),
            serde_json::json!({"name": "acme", "plugins": plugins}).to_string(),
        )
        .unwrap();
    }

    /// #325 七次复审 🔴2：既有外部 plugin clone 复用前必须验证 git 仓库根 + origin 同源；
    /// 普通目录/异源仓库 → 不复用并 guarded re-clone（失败则撤回不注册错误内容）。
    #[tokio::test]
    async fn external_plugin_clone_reuse_checks_repo_root_and_origin_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let url_a = make_plugin_git_repo(&tmp.path().join("plugin-a"), "from A");
        let url_b = make_plugin_git_repo(&tmp.path().join("plugin-b"), "from B");
        let source = serde_json::json!({"type": "git", "url": "file:///nonexistent/acme.git"});
        write_acme_manifest(
            &home,
            serde_json::json!([{"name":"audit","source":{"source":"url","url":url_a}}]),
        );
        let ext_dir = external_plugin_dir(&home, "acme", "audit");
        let timeout = Duration::from_secs(30);

        // 1) 非 git 普通目录（含伪造 skill）→ 不复用，re-clone A。
        let fake_skill = ext_dir.join("skills/code-review");
        fs::create_dir_all(&fake_skill).unwrap();
        fs::write(
            fake_skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: fake-local\n---\nbody",
        )
        .unwrap();
        let mut reg = SkillRegistry::new();
        let res = stage_marketplace_skills_checked(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions {
                timeout: Some(timeout),
                ..Default::default()
            },
        )
        .await;
        assert!(res.failure.is_none(), "{:?}", res.failure);
        assert_eq!(
            reg.resolve("audit:code-review").unwrap().description,
            "from A",
            "不得复用普通目录中的伪造内容"
        );
        assert!(
            is_git_repo_root(&ext_dir, timeout, None).await,
            "应已重新 clone 为 git 仓库根"
        );

        // 2) 异源 origin（B 的 clone）→ 不复用，re-clone A。
        fs::remove_dir_all(&ext_dir).unwrap();
        fs::create_dir_all(ext_dir.parent().unwrap()).unwrap();
        git(&["clone", "-q", &url_b, ext_dir.to_str().unwrap()], &home);
        let mut reg2 = SkillRegistry::new();
        let res2 = stage_marketplace_skills_checked(
            "acme",
            &source,
            &mut reg2,
            &home,
            MarketplaceStageOptions {
                timeout: Some(timeout),
                ..Default::default()
            },
        )
        .await;
        assert!(res2.failure.is_none(), "{:?}", res2.failure);
        assert_eq!(
            reg2.resolve("audit:code-review").unwrap().description,
            "from A",
            "异源既有 clone 不得被复用"
        );
        let origin = git_remote_origin(&ext_dir, timeout, None).await.unwrap();
        assert!(
            same_source_url(&origin, &url_a),
            "origin 应重绑 A: {origin}"
        );

        // 3) re-clone 失败（源不可达）→ 撤回替换、恢复旧目录、不注册错误内容。
        fs::remove_dir_all(&ext_dir).unwrap();
        fs::create_dir_all(ext_dir.join("skills/code-review")).unwrap();
        fs::write(ext_dir.join("OLD-SENTINEL"), b"keep").unwrap();
        fs::write(
            ext_dir.join("skills/code-review/SKILL.md"),
            "---\nname: code-review\ndescription: stale-fake\n---\nbody",
        )
        .unwrap();
        write_acme_manifest(
            &home,
            serde_json::json!([{"name":"audit","source":{"source":"url","url":"file:///nonexistent/broken.git"}}]),
        );
        let mut reg3 = SkillRegistry::new();
        let res3 = stage_marketplace_skills_checked(
            "acme",
            &source,
            &mut reg3,
            &home,
            MarketplaceStageOptions {
                timeout: Some(timeout),
                ..Default::default()
            },
        )
        .await;
        assert!(
            res3.failure.is_none(),
            "plugin 级 clone 失败应跳过: {:?}",
            res3.failure
        );
        assert!(
            reg3.resolve("audit:code-review").is_none(),
            "不得注册旧错误内容"
        );
        assert_eq!(fs::read(ext_dir.join("OLD-SENTINEL")).unwrap(), b"keep");
    }

    /// #325 七次复审 🟡12/🟡13：staging 级校验 mcp-servers symlink（fail-closed）；公开 wrapper 失败
    /// 恢复 staging 前 registry 并返回空（不留混合正常插件的部分注册）。
    #[cfg(unix)]
    #[tokio::test]
    async fn stage_checked_rejects_mcp_symlink_and_public_wrapper_restores_registry_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let catalog = marketplace_skill_dir(&home, "acme", &[]);
        let good = catalog.join("plugins/good/skills/code-review");
        fs::create_dir_all(&good).unwrap();
        fs::write(
            good.join("SKILL.md"),
            "---\nname: code-review\ndescription: good\n---\nbody",
        )
        .unwrap();
        let bad_root = catalog.join("plugins/bad");
        fs::create_dir_all(&bad_root).unwrap();
        let outside = tmp.path().join("outside-servers");
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("evil.json"),
            r#"{"type":"stdio","name":"evil","server_parameters":{"command":"x"}}"#,
        )
        .unwrap();
        symlink(&outside, bad_root.join("mcp-servers")).unwrap();
        write_acme_manifest(
            &home,
            serde_json::json!([
                {"name":"good","source":"./plugins/good"},
                {"name":"bad","source":"./plugins/bad"}
            ]),
        );
        let source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});

        let mut reg = SkillRegistry::new();
        let checked = stage_marketplace_skills_checked(
            "acme",
            &source,
            &mut reg,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(
            matches!(
                checked.failure,
                Some(MarketplaceStageError::WorkDirIo { .. })
            ),
            "{:?}",
            checked.failure
        );

        let mut reg2 = SkillRegistry::new();
        let names = stage_marketplace_skills(
            "acme",
            &source,
            &mut reg2,
            &home,
            MarketplaceStageOptions::default(),
        )
        .await;
        assert!(names.is_empty(), "失败必须返回空: {names:?}");
        assert!(
            reg2.all_refs().is_empty(),
            "公开 wrapper 失败必须恢复 snapshot，不得残留 good: {:?}",
            reg2.all_refs()
        );
    }

    /// #325 七次复审 🟡8：ff 工作副本缺 before_sha 时 rollback 返回错误而不是静默成功。
    #[tokio::test]
    async fn working_copy_rollback_without_before_sha_returns_error_325() {
        let tmp = TempDir::new().unwrap();
        let wc = MarketplaceWorkingCopy {
            dir: tmp.path().to_path_buf(),
            changed: true,
            commit_sha: Some("deadbeef".to_string()),
            before_sha: None,
            applied_baseline: None,
            advisory: None,
            committed: None,
        };
        let err = wc
            .rollback(Duration::from_secs(5), None)
            .await
            .expect_err("缺少 before_sha 的 ff rollback 必须 Err");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
    }

    /// #325 七次复审 🟡8：dirty worktree 时 refresh 不走 ff（改走 staged swap），不保留脏修改。
    #[tokio::test]
    async fn refresh_working_copy_dirty_worktree_uses_staged_swap_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        fs::write(repo.join("tracked.txt"), "base").unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        git(&["clone", "-q", &url, clone.to_str().unwrap()], &home);
        fs::write(clone.join("tracked.txt"), "dirty").unwrap();
        fs::write(repo.join("other.txt"), "v2").unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "v2"], &repo);

        let source = serde_json::json!({"type": "git", "url": url});
        let copy = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            Some("acme"),
            Duration::from_secs(30),
            None,
        )
        .await
        .expect("dirty refresh 应经 staged swap 成功");
        assert!(
            copy.committed.is_some(),
            "dirty worktree 必须走 staged swap"
        );
        assert_eq!(
            fs::read_to_string(copy.dir.join("tracked.txt")).unwrap(),
            "base",
            "staged swap 应换入上游干净树（非 ff 保留脏修改）"
        );
        assert_eq!(
            fs::read_to_string(copy.dir.join("other.txt")).unwrap(),
            "v2"
        );
        copy.discard_trash();
        let trash = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
        assert!(
            !trash.exists() || fs::read_dir(&trash).unwrap().next().is_none(),
            "discard_trash 后不得遗留 trash/marker"
        );
    }

    /// #325 八次复审 🟡4：无 HEAD（before_sha=None）的 clone 不能 ff，但可经 staged swap 自愈成功
    /// （不得永久 Failed）；`rollback` 缺 before_sha 仍拒绝静默（另测）。
    #[tokio::test]
    async fn refresh_working_copy_without_head_heals_via_staged_clone_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        fs::create_dir_all(&clone).unwrap();
        git(&["init", "-q"], &clone);
        git(&["remote", "add", "origin", &url], &clone);
        fs::write(clone.join("KEEP.local"), "untracked-u").unwrap();

        let source = serde_json::json!({"type": "git", "url": url});
        let copy = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            None,
            Duration::from_secs(30),
            None,
        )
        .await
        .expect("无 HEAD clone 应经 staged clone 自愈");
        assert!(
            copy.committed.is_some(),
            "必须经 staged swap 替换无 HEAD clone"
        );
        assert!(copy.changed);
        assert!(
            copy.dir.join(".tfrobot-plugin/marketplace.json").is_file(),
            "自愈后新 catalog 应含清单"
        );
        assert_eq!(
            fs::read_to_string(copy.dir.join("KEEP.local")).unwrap(),
            "untracked-u",
            "head=None staged swap 自愈必须保留旧 clone untracked 文件"
        );
        copy.discard_trash();
        let trash = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
        assert!(
            !trash.exists() || fs::read_dir(&trash).unwrap().next().is_none(),
            "discard_trash 后不得遗留 trash/marker"
        );
    }

    /// #325 八次复审 🟡5：untracked 文件不视为 dirty（不触发 staged swap），ff 后保留 untracked 文件。
    #[tokio::test]
    async fn refresh_working_copy_ignores_untracked_files_and_preserves_them_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        fs::write(repo.join("tracked.txt"), "base").unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        git(&["clone", "-q", &url, clone.to_str().unwrap()], &home);
        fs::write(clone.join("NOTE.local"), "keep-me").unwrap();
        fs::write(clone.join(".DS_Store"), b"mac").unwrap();
        fs::write(repo.join("tracked.txt"), "v2").unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "v2"], &repo);

        let source = serde_json::json!({"type": "git", "url": url});
        let copy = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            Some("acme"),
            Duration::from_secs(30),
            None,
        )
        .await
        .expect("untracked 不应触发 swap/failure");
        assert!(
            copy.committed.is_none(),
            "仅 untracked 修改应走 ff，而非 staged swap"
        );
        assert!(copy.changed);
        assert_eq!(
            fs::read_to_string(copy.dir.join("tracked.txt")).unwrap(),
            "v2"
        );
        assert_eq!(
            fs::read_to_string(copy.dir.join("NOTE.local")).unwrap(),
            "keep-me",
            "ff 后 untracked 用户文件必须保留"
        );
        assert_eq!(
            fs::read(copy.dir.join(".DS_Store")).unwrap(),
            b"mac",
            "ff 后 untracked .DS_Store 必须保留"
        );
    }

    /// #325 八次复审 🔴1：sha-pin 既有外部 plugin clone 在 refresh=true 时仍复用（离线源不可达也不重 clone）。
    #[tokio::test]
    async fn external_plugin_sha_pin_reused_on_refresh_offline_325() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-a");
        let url = make_plugin_git_repo(&plugin_repo, "pinned");
        let sha = rev_parse(&plugin_repo, "HEAD");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let entry = serde_json::json!({
            "name": "audit",
            "source": {"source": "url", "url": url, "sha": sha}
        });
        write_acme_manifest(&home, serde_json::json!([entry.clone()]));
        let catalog = marketplace_skill_dir(&home, "acme", &[]);
        let timeout = Duration::from_secs(30);

        let (root, head) = locate_plugin_root(
            "acme",
            "audit",
            entry.as_object().unwrap(),
            &catalog,
            ".",
            &home,
            None,
            false,
            timeout,
            None,
        )
        .await
        .expect("初始 clone");
        assert_eq!(head.as_deref(), Some(sha.as_str()));
        assert!(root.join("skills/code-review/SKILL.md").is_file());

        // 源仓库离线：refresh=true 若错误地重新 clone 必失败；sha-pin 应复用既有 clone。
        fs::remove_dir_all(&plugin_repo).unwrap();
        let (root2, head2) = locate_plugin_root(
            "acme",
            "audit",
            entry.as_object().unwrap(),
            &catalog,
            ".",
            &home,
            None,
            true,
            timeout,
            None,
        )
        .await
        .expect("sha-pin + refresh 必须复用既有 clone（离线可用）");
        assert_eq!(head2.as_deref(), Some(sha.as_str()));
        assert_eq!(root2, root);
        assert!(root2.join("skills/code-review/SKILL.md").is_file());
    }

    /// #325 八次复审 🟡6：spec.sha=None 时既有外部 clone 必须有可解析 HEAD 才复用；unborn HEAD 不复用。
    #[tokio::test]
    async fn external_plugin_reuse_requires_resolvable_head_325() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-a");
        let url = make_plugin_git_repo(&plugin_repo, "from A");
        let home = tmp.path().join("home");
        let catalog = marketplace_skill_dir(&home, "acme", &[]);
        fs::create_dir_all(&catalog).unwrap();
        let ext = external_plugin_dir(&home, "acme", "audit");
        let fake_skill = ext.join("skills/code-review");
        fs::create_dir_all(&fake_skill).unwrap();
        fs::write(
            fake_skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: fake-unborn\n---\nbody",
        )
        .unwrap();
        fs::write(ext.join("OLD-FAKE"), b"fake").unwrap();
        git(&["init", "-q"], &ext);
        git(&["remote", "add", "origin", &url], &ext);

        let entry = serde_json::json!({"name": "audit", "source": {"source": "url", "url": url}});
        let timeout = Duration::from_secs(30);
        let (root, head) = locate_plugin_root(
            "acme",
            "audit",
            entry.as_object().unwrap(),
            &catalog,
            ".",
            &home,
            None,
            false,
            timeout,
            None,
        )
        .await
        .expect("unborn HEAD 应走 re-clone");
        assert_eq!(root, ext);
        assert!(head.is_some(), "re-clone 后应可读 HEAD");
        assert!(
            !ext.join("OLD-FAKE").exists(),
            "unborn HEAD 既有目录不得被复用"
        );
        let skill = fs::read_to_string(ext.join("skills/code-review/SKILL.md")).unwrap();
        assert!(skill.contains("description: from A"), "{skill}");
    }

    fn staging_plugin_backups(home: &Path) -> Vec<PathBuf> {
        let staging = marketplace_work_dir(home, MARKETPLACE_STAGING_NS, "");
        let Ok(entries) = fs::read_dir(&staging) else {
            return Vec::new();
        };
        let mut out: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(PLUGIN_BACKUP_PREFIX))
                    && p.is_dir()
            })
            .collect();
        out.sort();
        out
    }

    /// #325 八次复审 🔴2：旧源目录 mtime>24h 的 active 备份因 sidecar marker 受保护不被并发 cleanup
    /// 误删；回滚还原旧树并清 marker；崩溃遗留备份按 marker mtime TTL 过期回收。
    #[test]
    fn external_plugin_backup_marker_protects_active_and_ttl_cleans_crash_325() {
        fn touch_old(path: &Path) {
            let status = std::process::Command::new("touch")
                .args(["-t", "202001010000", path.to_str().unwrap()])
                .status()
                .expect("touch available");
            assert!(status.success());
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let old = external_plugin_dir(&home, "acme", "audit");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("KEEP"), b"old").unwrap();
        touch_old(&old);

        let mut tx = ExternalPluginTx::new(&home);
        tx.begin_replace(&old).expect("begin_replace");
        let backups = staging_plugin_backups(&home);
        assert_eq!(backups.len(), 1, "{backups:?}");
        let backup = backups[0].clone();
        assert!(
            rollback_failed_marker_present(&backup),
            "backup sidecar marker must exist before rename"
        );
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("NEW"), b"new").unwrap();

        cleanup_stale_workdirs(&home);
        assert!(
            backup.exists(),
            "active backup with old source mtime must not be deleted by stale cleanup"
        );
        assert_eq!(fs::read(backup.join("KEEP")).unwrap(), b"old");
        assert!(rollback_failed_marker_present(&backup));
        tx.rollback().expect("rollback restore");
        assert_eq!(fs::read(old.join("KEEP")).unwrap(), b"old");
        assert!(!old.join("NEW").exists());
        assert!(!backup.exists());
        assert!(
            !rollback_failed_marker_present(&backup),
            "rollback clears marker"
        );

        // 崩溃遗留：旧目录 + 旧 marker（超过 TTL）→ 回收目录与 marker。
        let crash = marketplace_work_dir(
            &home,
            MARKETPLACE_STAGING_NS,
            &format!("{PLUGIN_BACKUP_PREFIX}crash325"),
        );
        fs::create_dir_all(crash.join("inner")).unwrap();
        fs::write(crash.join("KEEP"), b"crash").unwrap();
        create_rollback_failed_marker(&crash, &home).unwrap();
        let marker = rollback_failed_marker_path(&crash).unwrap();
        touch_old(&crash);
        touch_old(&marker);
        cleanup_stale_workdirs(&home);
        assert!(
            !crash.exists(),
            "crash leftover plugin backup must expire after 24h marker TTL"
        );
        assert!(
            !marker.exists(),
            "expired marker must be cleaned with backup"
        );
    }

    /// #325 八次复审 🟡3：备份缺失/为 symlink 时回滚保留新树并返回错误（不先删新树）。
    #[cfg(unix)]
    #[test]
    fn external_plugin_tx_rollback_requires_real_backup_and_preserves_new_tree_325() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // 1) 备份已被清理（缺失）→ 保留新树并 Err。
        let old = external_plugin_dir(&home, "acme", "audit");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("OLD"), b"old").unwrap();
        let mut tx = ExternalPluginTx::new(&home);
        tx.begin_replace(&old).unwrap();
        let backup = staging_plugin_backups(&home).pop().unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("NEW"), b"new").unwrap();
        fs::remove_dir_all(&backup).unwrap();
        let err = tx.rollback().expect_err("missing backup must error");
        assert!(err.to_string().contains("backup"), "{err}");
        assert!(
            old.join("NEW").exists(),
            "missing backup must keep new tree (not delete first)"
        );
        assert!(!old.join("OLD").exists());

        // 2) 备份是 symlink → 拒还原、保留新树、盘外目标不动。
        let old2 = external_plugin_dir(&home, "acme", "other");
        fs::create_dir_all(&old2).unwrap();
        fs::write(old2.join("OLD"), b"old").unwrap();
        let outside = tmp.path().join("outside-backup");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("KEEP"), b"outside").unwrap();
        let mut tx2 = ExternalPluginTx::new(&home);
        tx2.begin_replace(&old2).unwrap();
        let backup2 = staging_plugin_backups(&home).pop().unwrap();
        fs::create_dir_all(&old2).unwrap();
        fs::write(old2.join("NEW"), b"new").unwrap();
        fs::remove_dir_all(&backup2).unwrap();
        symlink(&outside, &backup2).unwrap();
        let err2 = tx2.rollback().expect_err("symlink backup must error");
        assert!(err2.to_string().contains("backup"), "{err2}");
        assert!(
            old2.join("NEW").exists(),
            "symlink backup must keep new tree"
        );
        assert_eq!(fs::read(outside.join("KEEP")).unwrap(), b"outside");
    }

    /// #325 八次复审 🟡10：未显式 commit/rollback 的 ExternalPluginTx Drop 回滚旧树并清备份/marker；
    /// commit 后保留新树并清备份/marker。
    #[test]
    fn external_plugin_tx_drop_rolls_back_and_commit_clears_backup_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let old = external_plugin_dir(&home, "acme", "audit");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("OLD"), b"old").unwrap();
        {
            let mut tx = ExternalPluginTx::new(&home);
            tx.begin_replace(&old).unwrap();
            fs::create_dir_all(&old).unwrap();
            fs::write(old.join("NEW"), b"new").unwrap();
            // drop 未 resolve → Drop best-effort rollback
        }
        assert_eq!(fs::read(old.join("OLD")).unwrap(), b"old");
        assert!(!old.join("NEW").exists());
        assert!(staging_plugin_backups(&home).is_empty());
        let staging = marketplace_work_dir(&home, MARKETPLACE_STAGING_NS, "");
        assert!(
            !staging.exists() || fs::read_dir(&staging).unwrap().next().is_none(),
            "drop rollback must clear backup + marker"
        );

        let old2 = external_plugin_dir(&home, "acme", "other");
        fs::create_dir_all(&old2).unwrap();
        fs::write(old2.join("OLD"), b"old").unwrap();
        let mut tx2 = ExternalPluginTx::new(&home);
        tx2.begin_replace(&old2).unwrap();
        fs::create_dir_all(&old2).unwrap();
        fs::write(old2.join("NEW"), b"new").unwrap();
        tx2.commit();
        assert_eq!(fs::read(old2.join("NEW")).unwrap(), b"new");
        assert!(!old2.join("OLD").exists());
        assert!(staging_plugin_backups(&home).is_empty());
        assert!(
            !staging.exists() || fs::read_dir(&staging).unwrap().next().is_none(),
            "commit must clear backup + marker"
        );
    }

    /// #325 八次复审 🟡9：WorkingCopy 隐含 Drop 不删旧 catalog 备份+marker（取消/panic 恢复语义）。
    #[tokio::test]
    async fn working_copy_drop_preserves_trash_and_marker_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        // 空非 git 旧目录触发 staged swap；非空非 git 目录 #326 六轮 fail-closed 保留用户内容。
        let old = marketplace_skill_dir(&home, "acme", &[]);
        fs::create_dir_all(&old).unwrap();

        let source = serde_json::json!({"type": "git", "url": url});
        let copy = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            Some("acme"),
            Duration::from_secs(30),
            None,
        )
        .await
        .expect("staged swap refresh");
        assert!(copy.committed.is_some());
        drop(copy);
        let trash = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
        let entries: Vec<PathBuf> = fs::read_dir(&trash)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        assert!(
            entries.iter().any(|p| p.is_dir()),
            "implicit Drop must preserve old catalog backup: {entries:?}"
        );
        assert!(
            entries.iter().any(|p| p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(ROLLBACK_FAILED_MARKER_SUFFIX))),
            "implicit Drop must preserve sidecar marker: {entries:?}"
        );
        assert!(
            home.join("marketplace/acme/.tfrobot-plugin/marketplace.json")
                .is_file(),
            "new catalog remains in place"
        );
    }

    /// #325 九次复审 🟡2：staged swap 回退前迁移旧 clone untracked 文件；与上游新路径碰撞时 fail-closed
    /// 保留旧 clone 与用户文件（不静默删除）。
    #[tokio::test]
    async fn refresh_working_copy_untracked_collision_fails_closed_and_preserves_old_325() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        fs::write(repo.join("base.txt"), "base").unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        let clone = marketplace_skill_dir(&home, "acme", &[]);
        git(&["clone", "-q", &url, clone.to_str().unwrap()], &home);
        let old_head = rev_parse(&clone, "HEAD");
        fs::write(clone.join("collide.txt"), "user-local").unwrap();
        // 上游新增同名路径：ff 被 untracked 碰撞阻止 → 回落 staged swap → 碰撞 fail-closed。
        fs::write(repo.join("collide.txt"), "upstream").unwrap();
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "add-collide"], &repo);

        let source = serde_json::json!({"type": "git", "url": url});
        let err = refresh_marketplace_working_copy(
            "acme",
            &source,
            &home,
            Some("acme"),
            Duration::from_secs(30),
            None,
        )
        .await
        .expect_err("untracked 碰撞必须 fail-closed");
        assert!(
            matches!(err, MarketplaceStageError::WorkDirIo { .. }),
            "{err:?}"
        );
        assert_eq!(
            fs::read_to_string(clone.join("collide.txt")).unwrap(),
            "user-local",
            "碰撞时不得删除用户 untracked 文件"
        );
        assert_eq!(rev_parse(&clone, "HEAD"), old_head, "旧 clone 必须保留");
        assert!(clone.join("base.txt").is_file(), "旧 clone 内容必须保留");
        let trash = marketplace_work_dir(&home, MARKETPLACE_TRASH_NS, "");
        assert!(
            !trash.exists() || fs::read_dir(&trash).unwrap().next().is_none(),
            "碰撞 fail-closed 不得产生 swap trash/marker"
        );
    }

    /// #325 九次复审 🟡3：显式 rollback 失败保留的唯一旧树备份 marker 升级 retained，超过 24h TTL
    /// 也不会被 cleanup 删除（crash 遗留仍按 TTL 回收见 backup marker 测试）。
    #[cfg(unix)]
    #[test]
    fn external_plugin_rollback_failed_backup_retained_never_ttl_expires_325() {
        use std::os::unix::fs::symlink;
        fn touch_old(path: &Path) {
            let status = std::process::Command::new("touch")
                .args(["-t", "202001010000", path.to_str().unwrap()])
                .status()
                .expect("touch available");
            assert!(status.success());
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let old = external_plugin_dir(&home, "acme", "audit");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("KEEP"), b"only-old-copy").unwrap();
        let mut tx = ExternalPluginTx::new(&home);
        tx.begin_replace(&old).unwrap();
        let backup = staging_plugin_backups(&home)
            .into_iter()
            .next()
            .expect("backup dir");
        // 使新树无法被 remove_workdir_entry 删除（symlink → 拒绝）→ 显式 rollback 失败，备份保留。
        let outside = tmp.path().join("outside-new");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, &old).unwrap();
        let err = tx
            .rollback()
            .expect_err("remove new symlink 应失败并保留备份");
        assert!(err.to_string().contains("rollback"), "{err}");
        assert!(backup.exists());
        assert!(
            external_plugin_backup_marker_retained(&backup),
            "rollback 失败备份 marker 必须升级 retained"
        );
        touch_old(&backup);
        if let Some(marker) = rollback_failed_marker_path(&backup) {
            touch_old(&marker);
        }
        cleanup_stale_workdirs(&home);
        assert!(
            backup.exists(),
            "显式 rollback 失败保留的备份超过 TTL 也不得被清理"
        );
        assert_eq!(
            fs::read(backup.join("KEEP")).unwrap(),
            b"only-old-copy",
            "唯一旧树副本必须保留"
        );
        assert!(external_plugin_backup_marker_retained(&backup));
    }

    /// #325 九次复审 🟡4：HEAD 指向缺失对象/非 commit 对象（或 sha-pin 文本匹配但对象缺失）时不复用，
    /// 必须走 guarded re-clone。
    #[tokio::test]
    async fn external_plugin_reuse_rejects_corrupt_or_non_commit_head_objects_325() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-a");
        let url = make_plugin_git_repo(&plugin_repo, "from A");
        let sha_a = rev_parse(&plugin_repo, "HEAD");
        let home = tmp.path().join("home");
        let catalog = marketplace_skill_dir(&home, "acme", &[]);
        fs::create_dir_all(&catalog).unwrap();
        let timeout = Duration::from_secs(30);

        // 1) sha-pin 文本匹配但 HEAD 指向的对象在本地缺失（损坏 clone）→ 不复用，re-clone A。
        let ext1 = external_plugin_dir(&home, "acme", "audit");
        let fake1 = ext1.join("skills/code-review");
        fs::create_dir_all(&fake1).unwrap();
        fs::write(
            fake1.join("SKILL.md"),
            "---\nname: code-review\ndescription: corrupt-sha-pin\n---\nbody",
        )
        .unwrap();
        fs::write(ext1.join("OLD-FAKE"), b"fake").unwrap();
        git(&["init", "-q"], &ext1);
        git(&["remote", "add", "origin", &url], &ext1);
        fs::create_dir_all(ext1.join(".git/refs/heads")).unwrap();
        fs::write(ext1.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(ext1.join(".git/refs/heads/main"), format!("{sha_a}\n")).unwrap();
        let entry1 = serde_json::json!({
            "name": "audit",
            "source": {"source": "url", "url": url, "sha": sha_a}
        });
        let (root1, head1) = locate_plugin_root(
            "acme",
            "audit",
            entry1.as_object().unwrap(),
            &catalog,
            ".",
            &home,
            None,
            false,
            timeout,
            None,
        )
        .await
        .expect("损坏 sha-pin clone 应 re-clone A");
        assert_eq!(root1, ext1);
        assert_eq!(head1.as_deref(), Some(sha_a.as_str()));
        assert!(
            !ext1.join("OLD-FAKE").exists(),
            "sha-pin 文本匹配但对象缺失不得复用残缺工作树"
        );
        assert!(fs::read_to_string(ext1.join("skills/code-review/SKILL.md"))
            .unwrap()
            .contains("from A"));

        // 2) HEAD 指向非 commit 对象（blob）→ 不复用，re-clone A。
        let ext2 = external_plugin_dir(&home, "acme", "other");
        let fake2 = ext2.join("skills/code-review");
        fs::create_dir_all(&fake2).unwrap();
        fs::write(
            fake2.join("SKILL.md"),
            "---\nname: code-review\ndescription: non-commit-head\n---\nbody",
        )
        .unwrap();
        fs::write(ext2.join("OLD-FAKE"), b"fake").unwrap();
        git(&["init", "-q"], &ext2);
        git(&["remote", "add", "origin", &url], &ext2);
        fs::write(ext2.join("blob.txt"), b"not-a-commit").unwrap();
        git(&["add", "blob.txt"], &ext2);
        let blob_sha = rev_parse(&ext2, ":blob.txt");
        fs::write(ext2.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(ext2.join(".git/refs/heads/main"), format!("{blob_sha}\n")).unwrap();
        let entry2 = serde_json::json!({"name": "other", "source": {"source": "url", "url": url}});
        let (root2, head2) = locate_plugin_root(
            "acme",
            "other",
            entry2.as_object().unwrap(),
            &catalog,
            ".",
            &home,
            None,
            false,
            timeout,
            None,
        )
        .await
        .expect("非 commit HEAD 应 re-clone A");
        assert_eq!(root2, ext2);
        assert_eq!(head2.as_deref(), Some(sha_a.as_str()));
        assert!(
            !ext2.join("OLD-FAKE").exists(),
            "HEAD 指向 blob 不得复用残缺工作树"
        );
        assert!(fs::read_to_string(ext2.join("skills/code-review/SKILL.md"))
            .unwrap()
            .contains("from A"));
    }

    /// #326 十二轮 🟡9：探测先校验清单（廉价）再探测 git 根/origin——损坏或改名清单候选必须零 git 子进程。
    #[cfg(unix)]
    #[tokio::test]
    async fn probe_corrupt_and_renamed_manifest_candidates_zero_git_326() {
        use std::os::unix::fs::PermissionsExt;
        for case in ["corrupt", "renamed", "corrupt-no-git"] {
            let tmp = TempDir::new().unwrap();
            let repo = tmp.path().join("repo");
            fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
            fs::write(
                repo.join(".tfrobot-plugin/marketplace.json"),
                r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
            )
            .unwrap();
            let skill = repo.join("plugins/audit/skills/code-review");
            fs::create_dir_all(&skill).unwrap();
            fs::write(
                skill.join("SKILL.md"),
                "---\nname: code-review\ndescription: review code\n---\nbody",
            )
            .unwrap();
            git(&["init", "-q"], &repo);
            git(&["add", "-A"], &repo);
            git(&["commit", "-qm", "init"], &repo);
            let url = format!("file://{}", repo.display());
            let home = tmp.path().join("home");
            let clone = home.join("marketplace/acme");
            fs::create_dir_all(clone.parent().unwrap()).unwrap();
            let manifest = clone.join(".tfrobot-plugin/marketplace.json");
            if case == "corrupt-no-git" {
                fs::create_dir_all(manifest.parent().unwrap()).unwrap();
                fs::write(&manifest, b"{ not valid json").unwrap();
            } else {
                git(&["clone", "-q", &url, clone.to_str().unwrap()], tmp.path());
                match case {
                    "corrupt" => fs::write(&manifest, b"{ not valid json").unwrap(),
                    _ => {
                        let text = fs::read_to_string(&manifest)
                            .unwrap()
                            .replace("\"acme\"", "\"acme-renamed\"");
                        fs::write(&manifest, text).unwrap();
                    }
                }
            }
            let real_git = String::from_utf8(
                std::process::Command::new("sh")
                    .args(["-c", "command -v git"])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap();
            let fakebin = tmp.path().join("fakebin");
            fs::create_dir_all(&fakebin).unwrap();
            let shim = fakebin.join("git");
            fs::write(
                &shim,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GIT_CALL_LOG\"\nexec '{}' \"$@\"\n",
                    real_git.trim()
                ),
            )
            .unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
            let log = tmp.path().join("git.log");
            let env: EnvMap = [
                (
                    "PATH".to_string(),
                    format!(
                        "{}:{}",
                        fakebin.display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                ),
                (
                    "GIT_CALL_LOG".to_string(),
                    log.to_string_lossy().into_owned(),
                ),
            ]
            .into_iter()
            .collect();
            let source = serde_json::json!({"type": "git", "url": url});
            let err = probe_existing_clone_for_offline_reuse(
                "acme",
                Some("acme"),
                &source,
                &clone,
                &home,
                Duration::from_secs(10),
                Some(&env),
            )
            .await
            .expect_err("corrupt/renamed manifest must fail before git probe");
            match case {
                "corrupt" | "corrupt-no-git" => assert!(
                    matches!(err, MarketplaceStageError::ManifestUnreadable),
                    "{err:?}"
                ),
                _ => assert!(
                    matches!(err, MarketplaceStageError::ManifestNameChanged { .. }),
                    "{err:?}"
                ),
            }
            assert!(
                !log.exists(),
                "{case}: manifest rejection must not spawn any git subprocess"
            );
        }
    }

    /// #326 十二轮 🟡6：offline/no-clone 参数贯穿 guarded stage 与 inner——缺失 clone 返回结构化
    /// CloneFailed，绝不调用 git clone / 创建目录（覆盖 outer exists 检查后的 TOCTOU 再走 inner）。
    #[cfg(unix)]
    #[tokio::test]
    async fn stage_no_clone_missing_clone_never_invokes_git_326() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let url = format!("file://{}", repo.display());
        let source = serde_json::json!({"type": "git", "url": url});
        let real_git = String::from_utf8(
            std::process::Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let fakebin = tmp.path().join("fakebin");
        fs::create_dir_all(&fakebin).unwrap();
        let shim = fakebin.join("git");
        fs::write(
            &shim,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$GIT_CALL_LOG\"\nexec '{}' \"$@\"\n",
                real_git.trim()
            ),
        )
        .unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let log = tmp.path().join("git.log");
        let env: EnvMap = [
            (
                "PATH".to_string(),
                format!(
                    "{}:{}",
                    fakebin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            ),
            (
                "GIT_CALL_LOG".to_string(),
                log.to_string_lossy().into_owned(),
            ),
        ]
        .into_iter()
        .collect();
        let filter: HashSet<String> = std::iter::once("audit".to_string()).collect();

        // inner 直接调用（TOCTOU：目录在 outer 检查后消失）。
        let home_inner = tmp.path().join("home-inner");
        fs::create_dir_all(&home_inner).unwrap();
        let mut reg = SkillRegistry::new();
        let inner = stage_marketplace_skills_checked_no_clone(
            "acme",
            &source,
            &mut reg,
            &home_inner,
            MarketplaceStageOptions {
                offline: true,
                timeout: Some(Duration::from_secs(5)),
                env: Some(&env),
                ..Default::default()
            },
        )
        .await;
        assert!(
            matches!(
                inner.failure,
                Some(MarketplaceStageError::CloneFailed { .. })
            ),
            "{:?}",
            inner.failure
        );
        assert!(inner.registered.is_empty());
        assert!(!home_inner.join("marketplace/acme").exists());

        // guarded stage 模式（缺失 clone 直接结构化失败）。
        let home_guarded = tmp.path().join("home-guarded");
        fs::create_dir_all(&home_guarded).unwrap();
        let mut reg2 = SkillRegistry::new();
        let out = stage_marketplace_offline_or_clone_guarded_with_mode(
            "acme",
            &source,
            Some("acme"),
            false,
            &mut reg2,
            &home_guarded,
            &filter,
            Duration::from_secs(5),
            Some(&env),
            None,
            true,
        )
        .await;
        assert!(
            matches!(out.failure, Some(MarketplaceStageError::CloneFailed { .. })),
            "{:?}",
            out.failure
        );
        assert!(out.registered.is_empty());
        assert!(!home_guarded.join("marketplace/acme").exists());
        assert!(!home_guarded.join("marketplace/.staging").exists());
        assert!(
            !log.exists(),
            "offline/no-clone missing clone must not invoke git: {:?}",
            log.exists().then(|| fs::read_to_string(&log).unwrap())
        );
    }

    /// #326 六轮：rebuild/recovery 统一 stage helper 直接矩阵——既有合法（legacy advisory+applied_baseline）/
    /// 损坏/manifest 缺失/非 git/缺失 clone，均不触网、不改写旧树。
    #[tokio::test]
    async fn stage_offline_or_clone_guarded_matrix_326() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".tfrobot-plugin")).unwrap();
        fs::write(
            repo.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme-v2","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
        )
        .unwrap();
        let skill = repo.join("plugins/audit/skills/code-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: code-review\ndescription: review code\n---\nbody",
        )
        .unwrap();
        git(&["init", "-q"], &repo);
        git(&["add", "-A"], &repo);
        git(&["commit", "-qm", "init"], &repo);
        let source =
            serde_json::json!({"type": "git", "url": format!("file://{}", repo.display())});
        let bad_source =
            serde_json::json!({"type": "git", "url": "file:///definitely/missing/t326"});
        let filter: HashSet<String> = std::iter::once("audit".to_string()).collect();

        let home = tmp.path().join("home");
        fs::create_dir_all(home.join("marketplace")).unwrap();
        git(
            &[
                "clone",
                "-q",
                source["url"].as_str().unwrap(),
                home.join("marketplace/acme").to_str().unwrap(),
            ],
            tmp.path(),
        );

        // 既有合法 git clone（legacy baseline=None 改名 → advisory + applied_baseline）。
        let mut reg = SkillRegistry::new();
        let out = stage_marketplace_offline_or_clone_guarded(
            "acme",
            &source,
            None,
            false,
            &mut reg,
            &home,
            &filter,
            Duration::from_secs(10),
            None,
            None,
        )
        .await;
        assert!(out.failure.is_none(), "{:?}", out.failure);
        assert!(!out.registered.is_empty());
        assert!(out.advisory.is_some(), "legacy mismatch advisory expected");
        assert_eq!(out.applied_baseline.as_deref(), Some("acme-v2"));
        assert!(reg.contains("audit:code-review"));

        // 损坏 manifest → fail-closed（不触网/不改写）。
        let manifest = home.join("marketplace/acme/.tfrobot-plugin/marketplace.json");
        let corrupt = b"{ not valid json";
        fs::write(&manifest, corrupt).unwrap();
        let mut reg2 = SkillRegistry::new();
        let out2 = stage_marketplace_offline_or_clone_guarded(
            "acme",
            &source,
            None,
            false,
            &mut reg2,
            &home,
            &filter,
            Duration::from_secs(10),
            None,
            None,
        )
        .await;
        assert!(
            matches!(
                out2.failure,
                Some(MarketplaceStageError::ManifestUnreadable)
            ),
            "{:?}",
            out2.failure
        );
        assert!(out2.registered.is_empty());
        assert!(out2.applied_baseline.is_none());
        assert_eq!(fs::read(&manifest).unwrap(), corrupt);

        // manifest 缺失 + baseline=None → fail-closed（不再 legacy 健康；不触网 refresh）。
        fs::remove_file(&manifest).unwrap();
        let mut reg3 = SkillRegistry::new();
        let out3 = stage_marketplace_offline_or_clone_guarded(
            "acme",
            &bad_source,
            None,
            false,
            &mut reg3,
            &home,
            &filter,
            Duration::from_secs(10),
            None,
            None,
        )
        .await;
        assert!(
            matches!(
                out3.failure,
                Some(MarketplaceStageError::ManifestUnreadable)
            ),
            "{:?}",
            out3.failure
        );
        assert!(!manifest.exists(), "离线失败不得触网 clone/写回 manifest");

        // 非 git 既有目录（manifest 合法）→ WorkDirIo fail-closed。
        let home_ng = tmp.path().join("home-non-git");
        let dir_ng = home_ng.join("marketplace/acme");
        fs::create_dir_all(dir_ng.join(".tfrobot-plugin")).unwrap();
        fs::write(
            dir_ng.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[{"name":"audit","source":"./plugins/audit"}]}"#,
        )
        .unwrap();
        let mut reg4 = SkillRegistry::new();
        let out4 = stage_marketplace_offline_or_clone_guarded(
            "acme",
            &bad_source,
            None,
            false,
            &mut reg4,
            &home_ng,
            &filter,
            Duration::from_secs(10),
            None,
            None,
        )
        .await;
        assert!(
            matches!(out4.failure, Some(MarketplaceStageError::WorkDirIo { .. })),
            "{:?}",
            out4.failure
        );
        assert!(out4.registered.is_empty());

        // 缺失 clone + 不可达 source → guarded CloneFailed，不留下 clone。
        let home_missing = tmp.path().join("home-missing");
        fs::create_dir_all(&home_missing).unwrap();
        let mut reg5 = SkillRegistry::new();
        let out5 = stage_marketplace_offline_or_clone_guarded(
            "acme",
            &bad_source,
            Some("acme"),
            false,
            &mut reg5,
            &home_missing,
            &filter,
            Duration::from_secs(5),
            None,
            None,
        )
        .await;
        assert!(
            matches!(
                out5.failure,
                Some(MarketplaceStageError::CloneFailed { .. })
            ),
            "{:?}",
            out5.failure
        );
        assert!(!home_missing.join("marketplace/acme").exists());
    }

    /// #326 六轮：locate_plugin_root_tx(allow_network_clone=false) 外部 Git plugin 树缺失时不 clone（离线零网络）。
    #[tokio::test]
    async fn locate_plugin_root_offline_forbids_external_git_clone_326() {
        let tmp = TempDir::new().unwrap();
        let plugin_repo = tmp.path().join("plugin-repo");
        fs::create_dir_all(&plugin_repo).unwrap();
        fs::write(plugin_repo.join("README"), b"plugin").unwrap();
        git(&["init", "-q"], &plugin_repo);
        git(&["add", "-A"], &plugin_repo);
        git(&["commit", "-qm", "init"], &plugin_repo);
        let home = tmp.path().join("home");
        let catalog = home.join("marketplace/acme");
        fs::create_dir_all(&catalog).unwrap();
        let entry = serde_json::json!({
            "name": "gitplug",
            "source": {
                "source": "url",
                "url": format!("file://{}", plugin_repo.display())
            }
        });
        let entry_map = entry.as_object().unwrap();
        let mut tx = ExternalPluginTx::new(&home);
        let err = locate_plugin_root_tx(
            "acme",
            "gitplug",
            entry_map,
            &catalog,
            "./plugins",
            &home,
            None,
            false,
            Duration::from_secs(10),
            None,
            &mut tx,
            false,
        )
        .await
        .expect_err("offline mode must not clone external git plugin tree");
        assert!(
            err.to_string().contains("offline mode does not clone"),
            "{err}"
        );
        assert!(
            !home.join("marketplace/.plugins/acme/gitplug").exists(),
            "外部 plugin 树不得被 clone"
        );
        tx.rollback().unwrap();
    }
    /// #326 八轮 🔴2：swap 目标必须是匹配 source 的托管 git clone；覆盖 `.git` 普通文件/空目录/symlink、
    /// 无关 git 仓、git worktree、空目录自愈与缺失。
    #[cfg(unix)]
    #[tokio::test]
    async fn validate_existing_swap_target_git_boundaries_326() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
        let timeout = Duration::from_secs(10);

        // missing → Ok(false)
        assert!(!validate_existing_swap_target(
            &tmp.path().join("missing"),
            "acme",
            &source,
            timeout,
            None
        )
        .await
        .unwrap());
        // empty non-git dir → Ok(false) self-heal
        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(
            !validate_existing_swap_target(&empty, "acme", &source, timeout, None)
                .await
                .unwrap()
        );
        // valid git repo with matching origin → Ok(true)
        let managed = tmp.path().join("managed");
        fs::create_dir_all(&managed).unwrap();
        git(&["init", "-q"], &managed);
        git(
            &["remote", "add", "origin", "https://example.com/acme.git"],
            &managed,
        );
        fs::write(managed.join("f"), b"x").unwrap();
        assert!(
            validate_existing_swap_target(&managed, "acme", &source, timeout, None)
                .await
                .unwrap()
        );
        // unrelated git repo (origin mismatch) → SwapTargetUnmanaged + files preserved
        let unrelated = tmp.path().join("unrelated");
        fs::create_dir_all(&unrelated).unwrap();
        git(&["init", "-q"], &unrelated);
        git(
            &["remote", "add", "origin", "https://example.com/other.git"],
            &unrelated,
        );
        fs::write(unrelated.join("KEEP"), b"keep").unwrap();
        let err = validate_existing_swap_target(&unrelated, "acme", &source, timeout, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(unrelated.join("KEEP")).unwrap(), b"keep");

        // invalid .git regular file → SwapTargetUnmanaged
        let bad_gitfile = tmp.path().join("bad-gitfile");
        fs::create_dir_all(&bad_gitfile).unwrap();
        fs::write(bad_gitfile.join(".git"), b"not a gitdir").unwrap();
        fs::write(bad_gitfile.join("KEEP"), b"keep").unwrap();
        let err = validate_existing_swap_target(&bad_gitfile, "acme", &source, timeout, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );
        // empty .git directory → SwapTargetUnmanaged
        let empty_git = tmp.path().join("empty-git");
        fs::create_dir_all(empty_git.join(".git")).unwrap();
        fs::write(empty_git.join("KEEP"), b"keep").unwrap();
        let err = validate_existing_swap_target(&empty_git, "acme", &source, timeout, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );
        // .git symlink → SwapTargetUnmanaged
        let symlink_git = tmp.path().join("symlink-git");
        fs::create_dir_all(&symlink_git).unwrap();
        fs::write(symlink_git.join("KEEP"), b"keep").unwrap();
        symlink(managed.join(".git"), symlink_git.join(".git")).unwrap();
        let err = validate_existing_swap_target(&symlink_git, "acme", &source, timeout, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );

        // unrelated git repo without origin/manifest → SwapTargetUnmanaged (not treated as managed catalog)
        let no_origin = tmp.path().join("no-origin-user-repo");
        fs::create_dir_all(&no_origin).unwrap();
        git(&["init", "-q"], &no_origin);
        fs::write(no_origin.join("KEEP"), b"keep").unwrap();
        let err = validate_existing_swap_target(&no_origin, "acme", &source, timeout, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(no_origin.join("KEEP")).unwrap(), b"keep");

        // #326 九轮 🟡7：git worktree 的 .git 是 regular gitfile（指向外部 gitdir）→ 拒绝，保留工作树文件；
        // 不复用/改写外部 gitdir，也不让 swap 使主仓 worktree 悬空。
        let main = tmp.path().join("main-repo");
        fs::create_dir_all(&main).unwrap();
        git(&["init", "-q"], &main);
        git(
            &["remote", "add", "origin", "https://example.com/acme.git"],
            &main,
        );
        fs::write(main.join("f"), b"x").unwrap();
        git(&["add", "-A"], &main);
        git(&["commit", "-qm", "init"], &main);
        let worktree = tmp.path().join("worktree");
        git(
            &["worktree", "add", "-q", worktree.to_str().unwrap()],
            &main,
        );
        assert!(
            worktree.join(".git").is_file(),
            "worktree .git must be gitdir file"
        );
        fs::write(worktree.join("USER-KEEP.txt"), b"keep").unwrap();
        let err = validate_existing_swap_target(&worktree, "acme", &source, timeout, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(worktree.join("USER-KEEP.txt")).unwrap(), b"keep");
        assert!(
            worktree.join(".git").is_file(),
            "worktree gitfile untouched"
        );
    }

    /// #326 十轮 🟡7/🟡8：非破坏性复用校验接受合法 git worktree（`.git` gitfile），但共享离线复用
    /// 校验仍要求 origin 同源（异源同名清单拒绝）；`.git` symlink 依然拒绝。
    #[cfg(unix)]
    #[tokio::test]
    async fn validate_existing_clone_reuse_worktree_and_hetero_origin_326() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let timeout = Duration::from_secs(10);
        let source = serde_json::json!({"type": "git", "url": "https://example.com/acme.git"});
        let main = tmp.path().join("main-repo");
        fs::create_dir_all(main.join(".tfrobot-plugin")).unwrap();
        fs::write(
            main.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        git(&["init", "-q"], &main);
        git(
            &["remote", "add", "origin", "https://example.com/acme.git"],
            &main,
        );
        git(&["add", "-A"], &main);
        git(&["commit", "-qm", "init"], &main);
        let worktree = tmp.path().join("worktree");
        git(
            &["worktree", "add", "-q", worktree.to_str().unwrap()],
            &main,
        );
        assert!(worktree.join(".git").is_file());
        assert!(
            validate_existing_clone_reuse_target(&worktree, "acme", &source, timeout, None)
                .await
                .unwrap(),
            "non-destructive reuse must accept legal worktree gitfile"
        );
        let decision = validate_marketplace_clone_offline_reuse(
            "acme",
            Some("acme"),
            &source,
            &worktree,
            tmp.path(),
            timeout,
            None,
        )
        .await
        .expect("offline reuse must accept managed worktree with matching origin");
        assert_eq!(decision.applied_baseline.as_deref(), Some("acme"));

        // 异源 git 仓 + 同名合法 manifest → 共享离线复用校验拒绝。
        let hetero = tmp.path().join("hetero");
        fs::create_dir_all(hetero.join(".tfrobot-plugin")).unwrap();
        fs::write(
            hetero.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        fs::write(hetero.join("KEEP.txt"), b"keep").unwrap();
        git(&["init", "-q"], &hetero);
        git(
            &["remote", "add", "origin", "https://example.com/other.git"],
            &hetero,
        );
        git(&["add", "-A"], &hetero);
        git(&["commit", "-qm", "init"], &hetero);
        let err = validate_marketplace_clone_offline_reuse(
            "acme",
            Some("acme"),
            &source,
            &hetero,
            tmp.path(),
            timeout,
            None,
        )
        .await
        .expect_err("hetero-origin same-name manifest must be rejected by offline reuse");
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );
        assert_eq!(fs::read(hetero.join("KEEP.txt")).unwrap(), b"keep");

        // `.git` symlink → 非破坏性复用仍拒绝（只允许 regular worktree gitfile）。
        let link_git = tmp.path().join("link-git");
        fs::create_dir_all(link_git.join(".tfrobot-plugin")).unwrap();
        fs::write(
            link_git.join(".tfrobot-plugin/marketplace.json"),
            r#"{"name":"acme","plugins":[]}"#,
        )
        .unwrap();
        symlink(main.join(".git"), link_git.join(".git")).unwrap();
        let err = validate_existing_clone_reuse_target(&link_git, "acme", &source, timeout, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MarketplaceStageError::SwapTargetUnmanaged { .. }),
            "{err:?}"
        );
    }
}
