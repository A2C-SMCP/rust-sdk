//! 共享路径边界守卫（#325）。叶子模块：**不**依赖 `staging` / `manifest`，供二者与 governance 复用。
//!
//! 统一支持 lexical 与 canonical 两种 root 形态：macOS `/var`→`/private/var`（或 symlink home 祖先）
//! 下 ledger 存 canonical `installLocation` / `installPath`，而调用方传入的 home 可能是 lexical；
//! 路径先按 lexical root 匹配，否则对 root canonicalize 后按 canonical 路径前缀走，逐段 `lstat`
//! 仍拒 symlink/非目录，最终 canonicalize 对齐。

use std::path::{Component, Path, PathBuf};

/// 路径遍历守卫的错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathWalkError {
    /// 词法越界 / 相对 / `..` / `.` / root 自身。
    OutsideRoot,
    /// root 不存在但调用方不允许缺失，或 root 存在却不是目录/悬空 symlink。
    RootUnresolvable,
    /// 已存在路径段为 symlink。
    SymlinkComponent,
    /// 路径段为非目录（中间段必为目录；叶子是否允许普通文件由调用方指定）。
    NonDirectoryComponent,
    /// `symlink_metadata` 非 NotFound 错误。
    StatFailed,
    /// 既有前缀/全路径 canonicalize 与 `real_root/相对` 不一致。
    CanonicalizeMismatch,
}

impl std::fmt::Display for PathWalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OutsideRoot => "outside root or non-normal path",
            Self::RootUnresolvable => "root unresolvable or not a directory",
            Self::SymlinkComponent => "symlink component",
            Self::NonDirectoryComponent => "non-directory component",
            Self::StatFailed => "stat failed",
            Self::CanonicalizeMismatch => "canonicalize mismatch",
        })
    }
}

fn parse_segments(rel: &Path) -> Result<Vec<std::ffi::OsString>, PathWalkError> {
    let mut segments: Vec<std::ffi::OsString> = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => segments.push(seg.to_os_string()),
            _ => return Err(PathWalkError::OutsideRoot),
        }
    }
    if segments.is_empty() {
        return Err(PathWalkError::OutsideRoot);
    }
    Ok(segments)
}

fn walk_under_root(
    path: &Path,
    root_form: &Path,
    segments: &[std::ffi::OsString],
    allow_missing_root: bool,
    allow_leaf_file: bool,
) -> Result<(), PathWalkError> {
    let real_root = match std::fs::canonicalize(root_form) {
        Ok(real) => {
            match std::fs::metadata(root_form) {
                Ok(meta) if meta.is_dir() => {}
                _ => return Err(PathWalkError::RootUnresolvable),
            }
            real
        }
        Err(_) => {
            // root 不存在（尚未创建）才允许继续；存在但不可解析（悬空 symlink/权限）→ fail-closed。
            if !allow_missing_root {
                return Err(PathWalkError::RootUnresolvable);
            }
            match std::fs::symlink_metadata(root_form) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(PathWalkError::RootUnresolvable),
            }
            let mut cur = root_form.to_path_buf();
            for seg in segments {
                cur.push(seg);
                match std::fs::symlink_metadata(&cur) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return Err(PathWalkError::OutsideRoot),
                }
            }
            return Ok(());
        }
    };
    let mut current = root_form.to_path_buf();
    let mut existing_rel = PathBuf::new();
    for (idx, seg) in segments.iter().enumerate() {
        current.push(seg);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PathWalkError::SymlinkComponent);
                }
                let is_last = idx + 1 == segments.len();
                let leaf_file_allowed = is_last && allow_leaf_file && meta.file_type().is_file();
                if meta.is_dir() || leaf_file_allowed {
                    existing_rel.push(seg);
                } else {
                    return Err(PathWalkError::NonDirectoryComponent);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if existing_rel.as_os_str().is_empty() {
                    return Ok(());
                }
                let expected = real_root.join(&existing_rel);
                return match std::fs::canonicalize(root_form.join(&existing_rel)) {
                    Ok(actual) if actual == expected => Ok(()),
                    _ => Err(PathWalkError::CanonicalizeMismatch),
                };
            }
            Err(_) => return Err(PathWalkError::StatFailed),
        }
    }
    let rel_path: PathBuf = segments.iter().collect();
    match std::fs::canonicalize(path) {
        Ok(real) if real == real_root.join(rel_path) => Ok(()),
        _ => Err(PathWalkError::CanonicalizeMismatch),
    }
}

/// 逐段验证 `path` 是 `root` 下的安全路径（共享实现）。
///
/// 规则：
/// - 先尝试 lexical `path.strip_prefix(root)`；仅允许 `Normal` 路径段（拒 `..`/`.`/根/前缀/相对）；
/// - 若 lexical 不匹配，则对 `root` canonicalize 后尝试 canonical 前缀（覆盖 ledger 存 canonical
///   `/private/var/...` 而 home 为 lexical `/var/...` 等场景）；逐段 `lstat` 仍拒 symlink；
/// - `root` 解析（允许 `root` 自身/祖先为 symlink，如 `/tmp` → `/private/tmp`）后必须是目录；缺失 root
///   仅在 `allow_missing_root=true` 且所有后续段也缺失时允许；
/// - 从 `root` 起逐段 `symlink_metadata`：已存在段一律不得为 symlink；中间段必须是目录；叶子已存在时
///   默认也必须是目录（`allow_leaf_file=true` 允许普通文件；symlink 永远拒绝）；
/// - 任一段缺失时，最深已存在祖先的 `canonicalize` 必须等于 `real_root.join(已存在相对前缀)`；
/// - 所有段均存在时，`canonicalize(path) == real_root.join(rel)`。
pub(crate) fn path_walk_within_root(
    path: &Path,
    root: &Path,
    allow_missing_root: bool,
    allow_leaf_file: bool,
) -> Result<(), PathWalkError> {
    if let Ok(rel) = path.strip_prefix(root) {
        let segments = parse_segments(rel)?;
        return walk_under_root(path, root, &segments, allow_missing_root, allow_leaf_file);
    }
    // lexical 不匹配：按 canonical root 前缀再试（root 必须可解析为真实目录）。
    let Ok(real_root) = std::fs::canonicalize(root) else {
        return Err(PathWalkError::OutsideRoot);
    };
    if !std::fs::metadata(&real_root).is_ok_and(|m| m.is_dir()) {
        return Err(PathWalkError::RootUnresolvable);
    }
    let Ok(rel) = path.strip_prefix(&real_root) else {
        return Err(PathWalkError::OutsideRoot);
    };
    let segments = parse_segments(rel)?;
    walk_under_root(path, &real_root, &segments, false, allow_leaf_file)
}

/// 目录用途守卫：`dir` 必须在 `root` 内、允许缺失叶子但**已存在叶子必须是目录**、拒任何 symlink 组件。
pub(crate) fn dir_resolves_within(dir: &Path, root: &Path) -> bool {
    path_walk_within_root(dir, root, true, false).is_ok()
}
