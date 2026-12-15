/*!
* 文件名: mod.rs
* 作者: JQQ
* 创建日期: 2026/06/04
* 最后修改日期: 2026/06/04
* 版权: 2023 JQQ. All rights reserved.
* 依赖: handle
* 描述: Computer 侧通用二进制传输（blob）模块。
*       Computer-side generic binary transfer (blob) module.
*/

//! Computer 侧通用二进制传输（blob）。
//!
//! 对标 Python 治理层资产 `a2c_smcp/computer/blob/`（0.2.1）。含 [`handle`]（无状态句柄编解码，BLB-01
//! #62）、[`resolver`]（解析器接口 + SKILL 解析器 + 惰性切片，BLB-02 #64）、[`thresholds`]（SKILL/blob
//! 通道阈值，BLB-02 #64）、[`toolspool`]（tool_call 二进制内容寻址暂存 + 惰性切片解析器，BLB-03 #66）、
//! [`upload`]（`client:put_blob` 上行写入的有界上传会话，v0.4.0 #195）、[`path_resolver`]（按路径读取：
//! `readRoots` 三形态围栏（配置 / realpath / 磁盘 canonical）+ 九步 resolve 管线 + path 句柄拉取期复核，v0.5.0 protocol#65）。

pub mod handle;
pub mod path_resolver;
pub mod resolver;
pub mod thresholds;
pub mod toolspool;
pub mod upload;

pub use handle::{
    decode_blob_handle, encode_skill_handle, encode_toolspool_handle, BlobHandleError,
    BlobTooLargeError, DecodedHandle, PathHandlePayload, SkillHandlePayload,
    ToolspoolHandlePayload, HANDLE_KIND_SKILL, HANDLE_KIND_TOOLSPOOL, HANDLE_VERSION,
};
pub use path_resolver::{
    build_protected_paths, build_read_roots, lexical_fence, path_within_root, realpath_fence,
    resolve_for_pull, resolve_path, resolve_read_roots, resolve_read_roots_and_landing_root,
    PathAccessPolicy, PathPullResult, PathResolveError, ProtectedPaths, ReadRoot, ResolveReason,
    ResolvedPath,
};
pub(crate) use path_resolver::{
    resolve_read_roots_and_landing_root_with_policy, resolve_read_roots_with_policy,
};
pub use resolver::{BlobResolver, BlobSlicer, ResolvedBlob, SkillBlobResolver, SkillRootLookup};
pub use thresholds::{
    default_thresholds, BlobThresholds, DEFAULT_CHUNK_MAX_BYTES, DEFAULT_INLINE_BUDGET,
    DEFAULT_TOO_LARGE_CAP, DEFAULT_UPLOAD_IDLE_TIMEOUT_SECONDS, DEFAULT_UPLOAD_MAX_BYTES,
    DEFAULT_UPLOAD_MAX_CONCURRENT, ENV_CHUNK_MAX_BYTES, ENV_INLINE_BUDGET, ENV_TOO_LARGE_CAP,
    ENV_UPLOAD_IDLE_TIMEOUT, ENV_UPLOAD_MAX_BYTES, ENV_UPLOAD_MAX_CONCURRENT,
};
pub use toolspool::{
    BlobStat, ToolspoolBlobResolver, ToolspoolBlobStore, ToolspoolStoreError, BLOBSPOOL_DIRNAME,
};
pub use upload::{sanitize_name_hint, BlobUploadStore, PART_DIR_NAME};
