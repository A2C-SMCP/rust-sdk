//! Git URL 解析 / 展示脱敏单一权威 / Git URL parsing & display redaction (single source of truth).
//!
//! 背景 / Why：scp-like（`user@host:path`）与 Git URL 的合法性判定、展示脱敏、散文脱敏此前在
//! `settings/schema.rs`、`settings/lifecycle.rs`、`skills/staging.rs`、`settings/redaction.rs`、
//! `skills/sources.rs` 各有独立实现（正则 / 字符集 / 边界各不相同），一处收紧其余处可能漏改
//! （#327，父 #267）。本模块收敛为唯一词法与展示口径，对称 Python 参考实现
//! `a2c_smcp/utils/git_url.py`（**非协议**，SDK 自治；协议只要求同名不同源无法确定时 fail-closed，
//! 见 `runtime-contract.md` §5.14）。
//!
//! 模式 / Modes：
//! - [`is_valid_git_url`] —— 合法性（scp-like 宽松词法或受支持 scheme；hostless scheme 拒绝）。
//! - [`parse_scp_like`] —— scp-like 词法解析（单一正则；供校验、命名派生、SSH→HTTPS 重写共用）。
//! - [`git_url_for_display`] —— 错误 / 诊断 / 日志的**严格 fail-closed** 展示（scp-like 与无法
//!   安全解析的形态一律 [`REDACTED_GIT_SOURCE`] 占位符）。
//! - [`known_git_source_for_display`] —— 已校验 source 的**展示面**（scp-like → `host:path`，
//!   去 userinfo / query / fragment；畸形或凭据形态仍占位符）。
//! - [`redact_git_urls_in_text`] —— 对散文（git stderr / 异常消息 / 诊断）做 URL token 级脱敏。
//! - [`ssh_url_to_https`] —— `ssh://` 与 scp-like → `https://` 回退候选（同源回退校验用）。
//! - 凭据形态判据（[`has_userinfo_shape`] / [`has_scp_like_source`] / [`has_credential_shape`] /
//!   [`decode_chain_any`]）——供 settings 名字 / 原因诊断漏斗逐 token 复核。

use std::sync::LazyLock;

use percent_encoding::percent_decode_str;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use url::Url;

/// 无法安全呈现时的统一占位符 / placeholder for a Git source that cannot be shown safely.
pub const REDACTED_GIT_SOURCE: &str = "<redacted-git-source>";

/// scp-like `user@host:path` 的**单一词法正则**（宽松词法，`\w` Unicode 感知）。
///
/// 与 Python `_SCP_ARG_RE` / 既有校验正则同口径；user / host 字符集与展示白名单
/// （[`scp_like_source_for_display`]）刻意不同：校验宽松、展示严格。
static GIT_SCP_LIKE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([\w.+-]+)@([\w.-]+):(.+)$").unwrap());

/// git url：URL scheme（ssh/git/http/https/file）。
static GIT_URL_SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:ssh|git|https?|file)://.+$").unwrap());

/// ssh scheme URL → https 回退（`ssh://[user@]host[:port]/path`）。
static SSH_SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ssh://(?:[^@/]+@)?([^/:]+)(?::\d+)?/(.+)$").unwrap());

/// scp-like `user@host:path` 的解析视图 / Parsed view of an scp-like Git source.
///
/// 宽松词法（[`parse_scp_like`]）；**不**保证可 clone 或可安全展示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScpLike<'a> {
    /// userinfo 段（展示时作为凭据剥离，不得回显）/ userinfo segment (never shown).
    pub user: &'a str,
    /// 主机段（不含端口；scp-like 语法无端口位）/ host segment.
    pub host: &'a str,
    /// 路径段（原样，含可能的 `?`/`#` 尾部）/ path segment as written.
    pub path: &'a str,
}

/// 解析 scp-like `user@host:path`（单一词法权威）/ Parse an scp-like `user@host:path`.
///
/// 仅匹配词法形态（`^[\w.+-]+@[\w.-]+:(.+)$`，`.` 不匹配换行）；是否合法见 [`is_valid_git_url`]。
pub fn parse_scp_like(raw: &str) -> Option<ScpLike<'_>> {
    let caps = GIT_SCP_LIKE_RE.captures(raw)?;
    Some(ScpLike {
        user: caps.get(1)?.as_str(),
        host: caps.get(2)?.as_str(),
        path: caps.get(3)?.as_str(),
    })
}

/// 是否含 Git URL / scp-like / scheme 标记（`://`、`@`、`:`）——`owner/repo` 两段简写糖的排除判据。
///
/// 与 `skills/sources.rs::is_repo_shorthand` 既有一致：任一标记出现即不按两段简写展开。
pub fn has_git_url_markers(s: &str) -> bool {
    s.contains("://") || s.contains('@') || s.contains(':')
}

/// git url 形态是否合规（scp-like 或 ssh/git/http(s)/file scheme）/ Whether a git url is well-formed.
///
/// #285：ssh/git/http(s) 必须带**非空 host**（拒绝 `ssh:///…`、`ssh:/…`）；`file:///abs` 例外
/// 保持合法。该收紧是公开行为变更：hostless URL 不再被接受为 Git 源（防凭据被派生进名称）。
pub fn is_valid_git_url(url: &str) -> bool {
    if url.trim().is_empty() {
        return false;
    }
    if GIT_URL_SCHEME_RE.is_match(url) {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        return parsed.scheme() == "file" || parsed.host_str().is_some();
    }
    parse_scp_like(url).is_some()
}

/// 受支持 scheme 的层级 Git URL 的**末段非空 path**（命名派生用）/ last non-empty path segment.
///
/// 仅接受 `ssh|git|http|https|file` 且 [`Url::parse`] 成功；hostless 等合法性判定仍由
/// [`is_valid_git_url`] 负责（本函数只提取 path 词法，供 `default_marketplace_name` 等共用）。
pub fn git_url_last_path_segment(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "ssh" | "git" | "http" | "https" | "file") {
        return None;
    }
    parsed
        .path_segments()?
        .rfind(|part| !part.is_empty())
        .map(str::to_string)
}

/// SSH URL（`ssh://[user@]host[:port]/path` 或 scp-like）→ `https://` 回退候选 / Rewrite ssh to https.
///
/// 非 ssh 形态（含 `https://` / `file://`）→ `None`。用于 SSH 失败后 HTTPS 回退的 origin 同源校验
/// （`git_clone_with_fallback` 失败回退后把 origin 写成 HTTPS；账本/请求仍是 SSH 时应视为同源）。
pub fn ssh_url_to_https(url: &str) -> Option<String> {
    let u = url.trim();
    if let Some(c) = SSH_SCHEME_RE.captures(u) {
        return Some(format!("https://{}/{}", &c[1], &c[2]));
    }
    parse_scp_like(u).map(|scp| format!("https://{}/{}", scp.host, scp.path))
}

// ---------------------------------------------------------------------------
// 展示面 / display surfaces
// ---------------------------------------------------------------------------

/// 把任意 Git URL 规整为可进入 CLI / 日志 / 公开错误的安全展示值。
///
/// 仅在 [`Url::parse`] 严格成功后保留 scheme/host/path；完整 userinfo、query、fragment 一律移除。
/// scp-like 或畸形输入无法可靠划分 authority，故完全隐藏。
pub fn git_url_for_display(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw.trim()) else {
        return REDACTED_GIT_SOURCE.to_string();
    };
    if !matches!(parsed.scheme(), "ssh" | "git" | "http" | "https" | "file") {
        return REDACTED_GIT_SOURCE.to_string();
    }
    // 展示值只接受带 authority 且 host 非空的层级 URL：缺 `//`（`ssh:/alice:PW@host`）或
    // 空 authority（`ssh:///alice:PW@host`）会把 userinfo 落进 path、`username()` 为空，
    // 原样序列化会回显凭据（含 `%40` 编码与 query/fragment 残差）。file: 的 host 可为空
    // （`file:///abs` 合法），但 raw 含 `@` 时无法与 userinfo 形态稳定区分 → fail-closed。
    if parsed.scheme() == "file" {
        if raw.contains('@') {
            return REDACTED_GIT_SOURCE.to_string();
        }
    } else if !parsed.has_authority() || parsed.host_str().is_none() {
        return REDACTED_GIT_SOURCE.to_string();
    }

    // #302 🔴：凭据也可能被百分号编码进 **path**（`/team/alice%3APW%40example.com/repo.git`），
    // authority 剥离不会碰到它。path 任一段解码后呈 `user:pass@host` 形态 → fail-closed 整段占位。
    if path_has_credential_like_text(&parsed) {
        return REDACTED_GIT_SOURCE.to_string();
    }

    if !parsed.username().is_empty() && parsed.set_username("").is_err() {
        return REDACTED_GIT_SOURCE.to_string();
    }
    if parsed.password().is_some() && parsed.set_password(None).is_err() {
        return REDACTED_GIT_SOURCE.to_string();
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.to_string()
}

/// URL path 任一段是否呈凭据样文本（任一 percent-decode → NFKC 形态同时含 `:` 与 `@`，
/// 如 `alice:PW@host`；轮数耗尽仍残 `%` 亦 fail-closed）。
fn path_has_credential_like_text(parsed: &Url) -> bool {
    parsed.path_segments().is_some_and(|mut segments| {
        segments.any(|segment| {
            decode_chain_any(segment, |form| form.contains(':') && form.contains('@'))
        })
    })
}

/// 展示面的 Git 来源归一值 / display-normalized Git source for presentation surfaces.
///
/// 适用范围：**结构化 source** 的展示与冲突诊断（治理快照、marketplace CLI、marketplace 源冲突
/// 报告 / 日志字段）以及已校验 source 的命名派生守卫。**不可信散文**（git stderr / 异常消息）与
/// 无法确认是结构化的自由文本必须继续使用 [`git_url_for_display`] / [`redact_git_urls_in_text`]。
/// 本函数仅对 scp-like 分支做形状级 fail-closed，不依赖调用方预校验：
///
/// - ASCII scp-like `user@host:path` → `host:path`（丢弃 userinfo，剥除 query/fragment；
///   path 含 `@`/`:`/`%` 等嵌套 URL 或编码凭据形态时回退占位符）
/// - 其余输入委托 [`git_url_for_display`]（scheme URL 行为不变；opaque 形态由严格函数
///   fail-closed）
///
/// 账本（`known_marketplaces.json`）仍须视为不可信输入：本函数只保证不放大凭据与结构，
/// 不保证展示值可克隆或与存储值逐字一致。
pub fn known_git_source_for_display(raw: &str) -> String {
    scp_like_source_for_display(raw).unwrap_or_else(|| git_url_for_display(raw))
}

/// scp-like `user@host:path` 的展示值：丢弃 userinfo，剥除 query/fragment。
///
/// 仅当 user/host 为 ASCII 且 path 非空、为 ASCII graphic、不含 `@`/`:`/`%`、不以 `//`
/// 开头（防止嵌套 URL、编码凭据与伪 host 歧义）时返回 `Some`；其余形态交回
/// [`git_url_for_display`]。
fn scp_like_source_for_display(raw: &str) -> Option<String> {
    let (user, rest) = raw.split_once('@')?;
    if user.is_empty()
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        return None;
    }
    let (host, path) = rest.split_once(':')?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or_default();
    if path.is_empty()
        || path.contains(['@', ':', '%'])
        || path.starts_with("//")
        || !path.bytes().all(|b| b.is_ascii_graphic())
    {
        return None;
    }
    Some(format!("{host}:{path}"))
}

fn source_end_boundary(ch: char) -> bool {
    ch.is_whitespace()
}

fn wrapper_suffix_boundary(ch: char) -> bool {
    matches!(
        ch,
        '\'' | '"' | '`' | ':' | ';' | ',' | '.' | '!' | '?' | ')' | ']' | '}'
    )
}

/// 若 scheme 前紧邻引号包装符，只把**最后一个**且其后全为外层标点的同类引号视为闭合符。
///
/// URL userinfo/query 自身允许单引号；按第一个引号截断会泄露后半凭据。无法证明是外层闭合符时，
/// 整个非空白 token 都留给 URL sanitizer fail-closed 处理。
fn split_outer_wrapper<'a>(prefix: &str, candidate: &'a str) -> (&'a str, &'a str) {
    let Some(wrapper) = prefix
        .chars()
        .next_back()
        .filter(|ch| matches!(ch, '\'' | '"' | '`'))
    else {
        return (candidate, "");
    };
    let Some((close, _)) = candidate.char_indices().rev().find(|(index, ch)| {
        *ch == wrapper && candidate[*index..].chars().all(wrapper_suffix_boundary)
    }) else {
        return (candidate, "");
    };
    (&candidate[..close], &candidate[close..])
}

fn redact_scp_like_sources(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let start = rest[..at].rfind(source_end_boundary).map_or(0, |index| {
            index + rest[index..].chars().next().map_or(0, char::len_utf8)
        });

        let token_end = rest[at + 1..]
            .find(source_end_boundary)
            .map_or(rest.len(), |index| at + 1 + index);
        let userinfo = &rest[start..at];
        let destination = &rest[at + 1..token_end];
        let colon_rel = destination.find(':');
        let ssh_possessive = destination.contains("'s");
        if start == at
            || destination.is_empty()
            || colon_rel == Some(0)
            || (colon_rel.is_none() && !userinfo.contains(':') && !ssh_possessive)
        {
            let consumed = at + 1;
            out.push_str(&rest[..consumed]);
            rest = &rest[consumed..];
            continue;
        }

        let path_end = token_end;
        if start < at {
            out.push_str(&rest[..start]);
            out.push_str(REDACTED_GIT_SOURCE);
            rest = &rest[path_end..];
        } else {
            let consumed = at + 1;
            out.push_str(&rest[..consumed]);
            rest = &rest[consumed..];
        }
    }
    out.push_str(rest);
    out
}

/// scheme 字符集判定（`[A-Za-z0-9+.-]`）；散文 / 原因漏斗的 scheme 扫描共用单一词法。
pub fn is_scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
}

/// 脱敏散文中的完整 Git source token；用于 Git stderr、公开错误等上游诊断文本。
///
/// 任何 `scheme://` 形态都按不可信来源处理：受支持且可解析的 scheme 仅保留
/// scheme/host/path，畸形或不受支持的 scheme 完全隐藏。scp-like source 无法可靠拆分凭据，
/// 同样完全隐藏。
pub fn redact_git_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(marker) = rest.find("://") {
        let mut scheme_start = marker;
        while scheme_start > 0 && is_scheme_byte(rest.as_bytes()[scheme_start - 1]) {
            scheme_start -= 1;
        }
        while scheme_start < marker && !rest.as_bytes()[scheme_start].is_ascii_alphabetic() {
            scheme_start += 1;
        }
        let scheme = &rest[scheme_start..marker];
        if scheme.is_empty() || !scheme.bytes().all(is_scheme_byte) {
            let consumed = marker + 3;
            out.push_str(&rest[..consumed]);
            rest = &rest[consumed..];
            continue;
        }

        out.push_str(&rest[..scheme_start]);
        let token = &rest[scheme_start..];
        let end = token.find(source_end_boundary).unwrap_or(token.len());
        let candidate = &token[..end];
        let (candidate, wrapper_suffix) = split_outer_wrapper(&rest[..scheme_start], candidate);
        let first_marker_end = marker - scheme_start + 3;
        if candidate[first_marker_end..].contains("://") {
            out.push_str(REDACTED_GIT_SOURCE);
        } else {
            out.push_str(&git_url_for_display(candidate));
        }
        out.push_str(wrapper_suffix);
        rest = &token[end..];
    }
    out.push_str(rest);
    redact_scp_like_sources(&out)
}

// ---------------------------------------------------------------------------
// 凭据形态判据 / credential-shape predicates（#314；镜像 python git_url.py）
// ---------------------------------------------------------------------------

/// 归一链最大轮数；耗尽后仍残 `%` → fail-closed（无法证明无凭据）。
const MAX_CREDENTIAL_DECODE_ROUNDS: usize = 10;

/// 归一链：每轮 percent-decode → NFKC，直到不动点（上限 `MAX_CREDENTIAL_DECODE_ROUNDS` 轮）。
pub fn credential_decode_forms(text: &str) -> Vec<String> {
    let mut forms = Vec::with_capacity(2);
    forms.push(text.to_string());
    let mut current = text.to_string();
    for _ in 0..MAX_CREDENTIAL_DECODE_ROUNDS {
        let decoded = percent_decode_str(&current).decode_utf8_lossy();
        let normalized: String = decoded.as_ref().nfkc().collect();
        if normalized == current {
            break;
        }
        current = normalized;
        forms.push(current.clone());
    }
    forms
}

/// userinfo 形态：最后一个 `@` 出现在首个 `:` 之后（`alice:pw@host`）。
///
/// 名字/token 轴口径：不剥 Windows 盘符前缀——单字母用户名（`x:pw@host`）不能被误当盘符。
pub fn has_userinfo_shape(text: &str) -> bool {
    match text.find(':') {
        Some(colon) => text.rfind('@').is_some_and(|at| at > colon),
        None => false,
    }
}

/// scp-like 形态：按 `/`、`\` 分段，任一段匹配 `user@host:`。
pub fn has_scp_like_source(text: &str) -> bool {
    text.split(['/', '\\']).any(|segment| {
        let Some((user, rest)) = segment.split_once('@') else {
            return false;
        };
        if user.is_empty()
            || user
                .chars()
                .any(|ch| ch.is_whitespace() || matches!(ch, '/' | '\\' | '@' | ':'))
        {
            return false;
        }
        let Some((host, _)) = rest.split_once(':') else {
            return false;
        };
        !host.is_empty()
            && host
                .chars()
                .all(|ch| !ch.is_whitespace() && !matches!(ch, '/' | '\\' | '@' | ':'))
    })
}

/// 文本是否呈凭据形态：userinfo（`user:secret@host`）**或** scp-like（`user@host:path`）。
pub fn has_credential_shape(text: &str) -> bool {
    has_userinfo_shape(text) || has_scp_like_source(text)
}

/// 任一解码形态命中谓词；轮数耗尽且末形态仍含 `%` → fail-closed。
pub fn decode_chain_any(text: &str, predicate: impl Fn(&str) -> bool) -> bool {
    let forms = credential_decode_forms(text);
    if forms.iter().any(|form| predicate(form)) {
        return true;
    }
    forms.len() > MAX_CREDENTIAL_DECODE_ROUNDS
        && forms.last().is_some_and(|form| form.contains('%'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scp_like_parse_splits_user_host_and_path() {
        let scp = parse_scp_like("git@github.com:team/skills.git").expect("scp-like");
        assert_eq!(scp.user, "git");
        assert_eq!(scp.host, "github.com");
        assert_eq!(scp.path, "team/skills.git");

        // path 可含 `:` 与 `@`（宽松词法只认第一个 host 后的 `:`）。
        let scp = parse_scp_like("deploy@host:a:b@c").expect("scp-like");
        assert_eq!(scp.user, "deploy");
        assert_eq!(scp.host, "host");
        assert_eq!(scp.path, "a:b@c");

        // 非法 / 不完整形态。
        for raw in [
            "",
            "git@github.com:",
            "@host:path",
            "git@:path",
            "git@host/path",
            "git@host",
            "ssh://host/repo",
            "git@host:\npath",
        ] {
            assert!(parse_scp_like(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn has_git_url_markers_matches_legacy_shorthand_exclusion() {
        assert!(has_git_url_markers("https://example.com/o/r"));
        assert!(has_git_url_markers("git@host:o/r"));
        assert!(has_git_url_markers("ssh:/foo"));
        assert!(has_git_url_markers("owner/repo@v1"));
        assert!(has_git_url_markers("host:repo"));
        assert!(!has_git_url_markers("owner/repo"));
    }

    #[test]
    fn is_valid_git_url_accepts_scp_like_and_hosted_schemes_only() {
        let cases = [
            ("git@github.com:team/skills.git", true),
            ("https://github.com/team/skills.git", true),
            ("http://example.com/x.git", true),
            ("ssh://git@host:22/team/skills.git", true),
            ("git://host/path", true),
            ("ssh://host/repo.git", true),
            ("file:///abs/path/repo", true),
            ("file://host/path", true),
            // #285：hostless（空 authority）不是合法 Git 源；file:///abs 例外保持合法。
            ("ssh:///alice:PW_LEAK@example.com", false),
            ("ssh:/alice:PW_LEAK@example.com", false),
            ("git:///alice:PW_LEAK@example.com", false),
            ("ssh://", false),
            ("ssh://user:pw@/repo", false),
            ("ssh://host:notaport/repo", false),
            ("ssh://[::1]/repo.git", true),
            ("ssh://[::1]:22/repo.git", true),
            ("https:///hostless", true), // WHATWG 归一为 host=hostless
            ("ssh://host:", true),       // WHATWG 归一为 ssh://host
            ("http:///", false),
            ("file:/abs/repo", false), // 缺 `://`
            ("not a url", false),
            ("ftp://host/x", false),
            ("", false),
            ("   ", false),
        ];
        for (url, ok) in cases {
            assert_eq!(is_valid_git_url(url), ok, "git url: {url:?}");
        }
    }

    #[test]
    fn ssh_url_to_https_rewrites_scheme_and_scp_like() {
        assert_eq!(
            ssh_url_to_https("ssh://git@github.com:22/owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(
            ssh_url_to_https("git@github.com:owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(ssh_url_to_https("https://github.com/owner/repo.git"), None);
        assert_eq!(ssh_url_to_https("file:///tmp/repo"), None);
    }

    #[test]
    fn last_path_segment_requires_supported_scheme() {
        assert_eq!(
            git_url_last_path_segment("ssh://host/org/repo.git").as_deref(),
            Some("repo.git")
        );
        assert_eq!(
            git_url_last_path_segment("file:///abs/path/repo").as_deref(),
            Some("repo")
        );
        assert_eq!(git_url_last_path_segment("ftp://host/x"), None);
        assert_eq!(git_url_last_path_segment("git@host:org/repo"), None);
    }

    /// 展示模式契约：严格模式对 scp-like fail-closed；known 模式恢复 `host:path`（去 userinfo）。
    #[test]
    fn display_modes_for_scp_like_and_credentials() {
        assert_eq!(
            git_url_for_display("git@example.com:org/repo.git"),
            REDACTED_GIT_SOURCE
        );
        assert_eq!(
            known_git_source_for_display("deploy-token@example.com:org/repo.git"),
            "example.com:org/repo.git"
        );
        assert_eq!(
            known_git_source_for_display("git@example.com:org/repo.git?token=QUERY#FRAGMENT"),
            "example.com:org/repo.git"
        );
        // 凭据形态 / 非 ASCII / 嵌套 URL → known 模式也 fail-closed。
        for raw in [
            "git@example.com:org/alice:pw@host/repo.git",
            "git@example.com:org/%3A%40/repo.git",
            "git@example.com://host/path",
            "gît@example.com:org/repo.git",
        ] {
            assert_eq!(
                known_git_source_for_display(raw),
                REDACTED_GIT_SOURCE,
                "{raw}"
            );
        }
        // 严格模式 scheme URL：保留 scheme/host/path，去 userinfo / query / fragment。
        assert_eq!(
            git_url_for_display(
                "https://cnb:FAKE_TOKEN@example.com/org/repo.git?token=QUERY#token=FRAGMENT"
            ),
            "https://example.com/org/repo.git"
        );
    }

    #[test]
    fn credential_shape_predicates_cover_encoded_and_scp_forms() {
        assert!(has_userinfo_shape("alice:pw@host"));
        assert!(!has_userinfo_shape("a:b/c"));
        assert!(has_scp_like_source("x/user@host:path"));
        assert!(!has_scp_like_source("user@host/path"));
        assert!(has_credential_shape("alice:pw@host"));
        assert!(has_credential_shape("user@host:path"));
        // decode-chain：全角 / 编码形态同样命中。
        assert!(decode_chain_any(
            "ａｌｉｃｅ：ｐｗ＠ｈｏｓｔ",
            has_credential_shape
        ));
        assert!(decode_chain_any("alice%3Apw%40host", has_credential_shape));
        assert!(!decode_chain_any("clean-name", has_credential_shape));
    }

    #[test]
    fn redact_git_urls_in_text_hides_scheme_and_scp_tokens() {
        let text = "clone git@example.com:org/repo.git failed; see https://u:pw@example.com/r.git";
        let redacted = redact_git_urls_in_text(text);
        assert!(!redacted.contains("pw"), "{redacted}");
        assert!(!redacted.contains("git@example.com"), "{redacted}");
        assert!(redacted.contains("https://example.com/r.git"), "{redacted}");
        assert!(redacted.contains(REDACTED_GIT_SOURCE), "{redacted}");
    }
}
