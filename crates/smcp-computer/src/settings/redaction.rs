/*!
* 文件名: redaction.rs
* 作者: JQQ
* 创建日期: 2026/07/23
* 最后修改日期: 2026/07/23
* 版权: 2023 JQQ. All rights reserved.
* 依赖: url
* 描述: settings / Marketplace 公开边界共用的 URL 凭据脱敏。
*       Shared URL credential redaction for settings and Marketplace public boundaries.
*/

//! URL 凭据脱敏纯函数 / Pure URL credential-redaction helpers。
//!
//! URL 的 userinfo、query、fragment 都可能承载凭据。公开错误不得保存这些原始片段，因为派生
//! `Debug` / `Display` 会把枚举字段直接带入日志；配置导出则只替换已确认的 userinfo 面，保留其余 URL。

use percent_encoding::percent_decode_str;
use unicode_normalization::UnicodeNormalization;
use url::Url;

/// 无法安全呈现的 Git 来源占位符 / placeholder for a Git source that cannot be shown safely.
pub(crate) const REDACTED_GIT_SOURCE: &str = "<redacted-git-source>";

/// 控制字符 + Unicode 格式/行分隔符（bidi 覆写 / 零宽 / 行分隔）替换为空格，防 CLI/日志注入。
pub(crate) fn scrub_diagnostic_chars(text: &str) -> String {
    text.chars()
        .map(|c| if is_unsafe_display_char(c) { ' ' } else { c })
        .collect()
}

/// 终端展示不安全的字符：C0/C1 控制符（`char::is_control`）+ 常见 Unicode 格式/行分隔符。
fn is_unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

/// 若 `url` 的 authority 段含非空 userinfo，返回以 `replacement` 替换 userinfo 后的新串。
///
/// 只识别 `scheme://authority` 形态；authority 终止于首个 `/`、`?` 或 `#`。调用方决定替换哨兵，
/// 从而让配置导出保留显式 `${REDACTED}`，错误边界使用无凭据的安全形态。
pub(crate) fn url_with_redacted_userinfo(url: &str, replacement: &str) -> Option<String> {
    let after_scheme = url.find("://")? + 3;
    let authority_end = url[after_scheme..]
        .find(['/', '?', '#'])
        .map(|i| after_scheme + i)
        .unwrap_or(url.len());
    let at_rel = url[after_scheme..authority_end].rfind('@')?;
    let at = after_scheme + at_rel;
    if at <= after_scheme {
        return None;
    }
    let suffix_start = if replacement.is_empty() { at + 1 } else { at };
    Some(format!(
        "{}{}{}",
        &url[..after_scheme],
        replacement,
        &url[suffix_start..]
    ))
}

/// 把任意 Git URL 规整为可进入 CLI / 日志 / 公开错误的安全展示值。
///
/// 仅在 [`Url::parse`] 严格成功后保留 scheme/host/path；完整 userinfo、query、fragment 一律移除。
/// scp-like 或畸形输入无法可靠划分 authority，故完全隐藏。
pub(crate) fn git_url_for_display(raw: &str) -> String {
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

/// 非法 Git 来源的公开错误载荷与 CLI 展示共用同一严格安全边界。
pub(crate) fn git_source_for_error(raw: &str) -> String {
    git_url_for_display(raw)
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
/// 仅用于展示面（治理快照、marketplace CLI）；**错误与诊断边界必须继续使用**
/// [`git_url_for_display`]。本函数仅对 scp-like 分支做形状级 fail-closed，不依赖调用方预校验：
///
/// - ASCII scp-like `user@host:path` → `host:path`（丢弃 userinfo，剥除 query/fragment；
///   path 含 `@`/`:`/`%` 等嵌套 URL 或编码凭据形态时回退占位符）
/// - 其余输入委托 [`git_url_for_display`]（scheme URL 行为不变；opaque 形态由严格函数
///   fail-closed）
///
/// 账本（`known_marketplaces.json`）仍须视为不可信输入：本函数只保证不放大凭据与结构，
/// 不保证展示值可克隆或与存储值逐字一致。
pub(crate) fn known_git_source_for_display(raw: &str) -> String {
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

fn is_scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')
}

// ---------------------------------------------------------------------------
// 凭据形态归一链 / credential-shape decode chain（#314，镜像 python-sdk#313）
// ---------------------------------------------------------------------------

/// 归一链最大轮数；耗尽后仍残 `%` → fail-closed（无法证明无凭据）。
const MAX_CREDENTIAL_DECODE_ROUNDS: usize = 10;

/// 归一链：每轮 percent-decode → NFKC，直到不动点（上限 [`MAX_CREDENTIAL_DECODE_ROUNDS`] 轮）。
fn credential_decode_forms(text: &str) -> Vec<String> {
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
fn has_userinfo_shape(text: &str) -> bool {
    match text.find(':') {
        Some(colon) => text.rfind('@').is_some_and(|at| at > colon),
        None => false,
    }
}

/// scp-like 形态：按 `/`、`\` 分段，任一段匹配 `user@host:`。
fn has_scp_like_source(text: &str) -> bool {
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

fn has_credential_shape(text: &str) -> bool {
    has_userinfo_shape(text) || has_scp_like_source(text)
}

/// 任一解码形态命中谓词；轮数耗尽且末形态仍含 `%` → fail-closed。
fn decode_chain_any(text: &str, predicate: impl Fn(&str) -> bool) -> bool {
    let forms = credential_decode_forms(text);
    if forms.iter().any(|form| predicate(form)) {
        return true;
    }
    forms.len() > MAX_CREDENTIAL_DECODE_ROUNDS
        && forms.last().is_some_and(|form| form.contains('%'))
}

fn decode_chain_has_credential_shape(text: &str) -> bool {
    decode_chain_any(text, has_credential_shape)
}

fn decode_chain_has_userinfo(text: &str) -> bool {
    decode_chain_any(text, has_userinfo_shape)
}

fn decode_chain_has_scp_like(text: &str) -> bool {
    decode_chain_any(text, has_scp_like_source)
}

// ---------------------------------------------------------------------------
// settings reason 诊断回显漏斗 / settings reason diagnostic funnel（#314）
// ---------------------------------------------------------------------------

/// settings 校验 `reason` 的诊断回显漏斗。
///
/// 保留 reason 结构与措辞，只替换 value token：引号感知 token 化；每个 token 先判 Windows
/// drive/device 路径（干净盘符路径逐字可读），其余过散文漏斗并做 decode-chain 复核；命中即整 token
/// 替换为 [`REDACTED_GIT_SOURCE`]。控制/格式字符最终统一 scrub。幂等：`f(f(x)) == f(x)`。
pub(crate) fn sanitize_settings_reason(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len());
    let mut rest = reason;
    while let Some(first) = rest.chars().next() {
        if first.is_whitespace() {
            out.push(first);
            rest = &rest[first.len_utf8()..];
            continue;
        }
        let (token, tail) = split_reason_token(rest);
        out.push_str(&sanitize_reason_token(token));
        rest = tail;
    }
    scrub_diagnostic_chars(&out)
}

/// `source_path` 展示值：scrub + 凭据形态整值 fail-closed。
///
/// 路径按路径对待：该轴已知是路径，Windows drive/device 前缀**无条件**剥除（不做用户名
/// 歧义保护——`C:pw@host` 的 `C:` 是盘符而非用户名）；干净盘符/含 `@` 的普通路径逐字可读。
/// userinfo 形态（`alice:pw@host`）整值占位。**不**对 POSIX 路径段做 scp-like 判定——
/// `/tmp/user@host:443/x` 是合法路径，不能因 `@`/`:` 被整条遮蔽。路径轴 `?`/`#` 尾部
/// （query/fragment 可承载凭据）同样整值 fail-closed。
pub(crate) fn sanitize_source_path(path: &str) -> String {
    let scrubbed = scrub_diagnostic_chars(path);
    let candidate = strip_path_root_prefixes(&scrubbed);
    if path_like_has_query_tail(candidate) || decode_chain_has_userinfo(candidate) {
        REDACTED_GIT_SOURCE.to_string()
    } else {
        scrubbed
    }
}

/// source_path 轴的无歧义前缀剥离：`\\?\`/`\\.\` device 前缀 + `^[A-Za-z]:` 盘符。
fn strip_path_root_prefixes(path: &str) -> &str {
    let after_device = path
        .strip_prefix("\\\\?\\")
        .or_else(|| path.strip_prefix("\\\\.\\"))
        .unwrap_or(path);
    let bytes = after_device.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &after_device[2..]
    } else {
        after_device
    }
}

/// plugin id（`<plugin>@<marketplace>`）展示值：按首个 `@` 拆两段分别脱敏。
///
/// plugin 段对任意解码形态的 `:`/`@` fail-closed（无 host 的 `user:pass` 片段也属凭据）；
/// marketplace 段走名字漏斗。无 `@` 时整值走名字漏斗（与 python `redact_plugin_id_for_display` 同口径，
/// 保留可读 plugin 名）。
pub(crate) fn redact_plugin_id_for_display(pid: &str) -> String {
    match pid.split_once('@') {
        Some((plugin, marketplace)) => {
            let scrubbed = scrub_diagnostic_chars(plugin);
            let plugin_shown =
                if decode_chain_any(&scrubbed, |form| form.contains(':') || form.contains('@')) {
                    REDACTED_GIT_SOURCE.to_string()
                } else {
                    name_display_with_query_tail_guard(plugin)
                };
            format!(
                "{plugin_shown}@{}",
                name_display_with_query_tail_guard(marketplace)
            )
        }
        None => name_display_with_query_tail_guard(pid),
    }
}

/// 名字展示值 + `?`/`#` 尾部 fail-closed（手编 ledger 的 pid/名字可能带 query 形态凭据）。
///
/// 任一 decode 形态（percent-decode → NFKC）出现 `?`/`#` 即整值占位——覆盖裸尾、编码尾与全角尾
/// （仅查字面会漏 `%3F`/`%23`）。URL/scp-like 凭据剥离与编码凭据形态由
/// `untrusted_name_for_display` 负责；server 名单段另在 `server_name_for_display` 加 raw 复核。
/// 控制字符最终 scrub。
fn name_display_with_query_tail_guard(raw: &str) -> String {
    let shown = scrub_diagnostic_chars(&untrusted_name_for_display(raw));
    if decode_chain_any(raw, |form| form.contains(['?', '#'])) {
        REDACTED_GIT_SOURCE.to_string()
    } else {
        shown
    }
}

/// marketplace 名/URL 的展示值：保留 URL destination 可读（`untrusted_name_for_display` 剥离
/// userinfo），并加 `?`/`#` 尾守卫。**不做 raw 凭据整值复核**——URL 形态的 marketplace 声明
/// 依赖安全化后的 host/path 展示（#267/#314 口径；`marketplace_declaration_errors` 契约）。
pub(crate) fn marketplace_name_for_display(raw: &str) -> String {
    name_display_with_query_tail_guard(raw)
}

/// server 名单段的展示值（boot 批准提示等单段身份轴，#319）。
///
/// server 名是 mcp.json map key / bundled `<name>.json` 文件 stem，合法身份不含 query/fragment
/// 结构；任一 decode 形态出现 `?`/`#` 即整值 fail-closed。**raw 凭据复核**：scp-like 脱敏在
/// `@` 前有空白时可能吃掉 `@`，令 `shown` 只剩半截凭据——故对 scrub 后的 raw 再做一次凭据形态
/// 复核，命中整值占位。合法 kebab 逐字不变；幂等。
pub(crate) fn server_name_for_display(raw: &str) -> String {
    if decode_chain_has_credential_shape(&scrub_diagnostic_chars(raw)) {
        return REDACTED_GIT_SOURCE.to_string();
    }
    name_display_with_query_tail_guard(raw)
}

/// serde 错误消息 → reason 展示值（`{prefix}: {error}` 形态）。
///
/// serde 把不可信值裸放进反引号；值内嵌反引号会破坏 token 配对（编码凭据被拆成两段逃过
/// token 漏斗）。消息整体解码后呈凭据形态 → 输出不含原值的静态诊断（fail-closed）；
/// 否则走 reason 漏斗。
///
/// 取舍：静态前缀必带 `:`，故「消息任一解码形态出现 `@`」即视为 userinfo 形态整条静态化
/// （如 `invalid type: string "user@example.com"` 也会隐藏细节）。这是安全方向的有意
/// fail-closed；不含 `@` 的正常诊断逐字保留。
pub(crate) fn sanitize_serde_error_reason(prefix: &str, error: impl std::fmt::Display) -> String {
    let raw = format!("{prefix}: {error}");
    if decode_chain_has_credential_shape(&scrub_diagnostic_chars(&raw)) {
        return format!("{prefix}: malformed value (details redacted)");
    }
    sanitize_settings_reason(&raw)
}

/// 引号感知 token 切分：以引号（`"` / `'` / `` ` ``）开头的 token 吃到未转义闭引号；否则吃到空白。
///
/// 反引号覆盖 serde 错误消息中的值（`unknown variant \`...\``），防止含空白的凭据形态被拆成两半。
fn split_reason_token(rest: &str) -> (&str, &str) {
    let Some(first) = rest.chars().next() else {
        return ("", "");
    };
    if is_reason_quote(first) {
        let mut escaped = false;
        for (index, ch) in rest.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == first {
                let end = index + ch.len_utf8();
                return (&rest[..end], &rest[end..]);
            }
        }
        return (rest, "");
    }
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    (&rest[..end], &rest[end..])
}

fn sanitize_reason_token(span: &str) -> String {
    let (quote, core) = strip_outer_quote(span);
    // Windows 路径值按路径处理：先解 Debug 字面量（Rust `{path:?}` 形态）、剥 drive/device 前缀，
    // 再做凭据判定；干净路径保持原 span 逐字可读（镜像 python #329 C1 已定边界）。
    let unescaped = quote.and_then(|_| unescape_debug_literal(core));
    let path_candidate: Option<&str> = match &unescaped {
        Some(text) => Some(text.as_str()),
        None if quote.is_none() => Some(core),
        None => None,
    };
    if let Some(candidate) = path_candidate {
        if let Some(body) = windows_path_body(candidate) {
            // 路径轴：`?`/`#` 尾部可承载凭据（query/fragment），干净盘符路径也不得原样外显尾部。
            if path_like_has_query_tail(body)
                || decode_chain_has_scp_like(body)
                || decode_chain_has_userinfo(body)
            {
                return REDACTED_GIT_SOURCE.to_string();
            }
            return span.to_string();
        }
    }
    let shown = redact_git_urls_in_text(core);
    // 合法 URL 的 query/fragment 会被漏斗剥除；shown 仍残留字面 `?`/`#` 说明 token 内有未被
    // 清洗的尾部（如「合法 URL + 空白 + 后续 query 文本」），一律 fail-closed。非法 scheme
    // （`x?://...`）同样落此规则。
    if path_like_has_query_tail(core) && shown.contains(['?', '#']) {
        return REDACTED_GIT_SOURCE.to_string();
    }
    // 复核用解义后的原文：Debug 转义（`\u{3a}` 等）不得成为凭据形态的藏身处。
    let check_raw = unescaped.as_deref().unwrap_or(core);
    if reason_token_needs_redaction(&shown, check_raw) {
        return REDACTED_GIT_SOURCE.to_string();
    }
    match quote {
        Some(quote) => format!("{quote}{shown}{quote}"),
        None => shown,
    }
}

fn is_reason_quote(ch: char) -> bool {
    matches!(ch, '"' | '\'' | '`')
}

/// 去外层配对引号；未闭合/不配对时视为无引号。
fn strip_outer_quote(span: &str) -> (Option<char>, &str) {
    let mut chars = span.chars();
    let Some(quote) = chars.next() else {
        return (None, span);
    };
    if !is_reason_quote(quote) {
        return (None, span);
    }
    let core = &span[quote.len_utf8()..];
    let Some(last) = core.chars().next_back() else {
        return (None, span);
    };
    if last != quote {
        return (None, span);
    }
    (Some(quote), &core[..core.len() - quote.len_utf8()])
}

/// 解 Rust Debug 字符串字面量的常见转义；无法完整解析时返回 `None`（回退通用漏斗）。
fn unescape_debug_literal(core: &str) -> Option<String> {
    let mut out = String::with_capacity(core.len());
    let mut chars = core.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            '\'' => out.push('\''),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut hex = String::new();
                loop {
                    let next = chars.next()?;
                    if next == '}' {
                        break;
                    }
                    hex.push(next);
                }
                out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

/// Windows drive/device 路径值的 body（已剥前缀）；不是路径语言时返回 `None`。
fn windows_path_body(text: &str) -> Option<&str> {
    let after_device = text
        .strip_prefix("\\\\?\\")
        .or_else(|| text.strip_prefix("\\\\.\\"));
    let candidate = after_device.unwrap_or(text);
    let bytes = candidate.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if !has_drive {
        return after_device.map(|_| candidate);
    }
    if after_device.is_none() {
        // drive 前缀只有在首 `@` 前出现路径分隔符时才按路径对待（`x:pw@host` 是用户名，不是盘符）。
        let at = candidate.find('@').unwrap_or(candidate.len());
        let head = &candidate[..at];
        if !head.contains('/') && !head.contains('\\') {
            return None;
        }
    }
    Some(&candidate[2..])
}

/// 路径样文本（含 `/` 或 `\`）是否带 `?`/`#` 尾部（query/fragment 可承载凭据）。
fn path_like_has_query_tail(text: &str) -> bool {
    (text.contains('/') || text.contains('\\')) && text.contains(['?', '#'])
}

/// `shown` 中的 `://` 是否由合法 scheme 引导（与 [`redact_git_urls_in_text`] 的判定同口径）。
///
/// 非法 scheme（如 `x?://host`）会原样留在漏斗输出里；这类 token 必须按非 URL 处理，
/// 否则会绕过路径 `?`/`#` 尾部与 raw 复核。
fn url_scheme_marker(shown: &str) -> Option<usize> {
    let marker = shown.find("://")?;
    let mut start = marker;
    while start > 0 && is_scheme_byte(shown.as_bytes()[start - 1]) {
        start -= 1;
    }
    while start < marker && !shown.as_bytes()[start].is_ascii_alphabetic() {
        start += 1;
    }
    let scheme = &shown[start..marker];
    if scheme.is_empty() || !scheme.bytes().all(is_scheme_byte) {
        return None;
    }
    Some(marker)
}

/// reason token 的展示值是否需要 fail-closed。
fn reason_token_needs_redaction(shown: &str, raw: &str) -> bool {
    let Some(scheme_end) = url_scheme_marker(shown) else {
        // 原始 token 也参与判定：散文漏斗可能已局部替换（空白劈开的 userinfo `alice:my pw@corp`
        // 只剩 `pw@host`），只查 shown 会放过「密码含空格」形态。非法 scheme 的 `x?://...`
        // 同样落此分支，路径 `?`/`#` 尾部一并 fail-closed。
        return decode_chain_has_credential_shape(shown)
            || decode_chain_has_credential_shape(raw)
            || path_like_has_query_tail(raw);
    };
    let after = &shown[scheme_end + 3..];
    let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..authority_end];
    let rest = &after[authority_end..];
    if decode_chain_has_credential_shape(authority) || decode_chain_has_credential_shape(rest) {
        return true;
    }
    // 合法 bracket IPv6 authority：冒号是地址语法，不是 userinfo 信号（python #328 负对照）。
    let Some(authority_host) = authority_host_for_colon_check(authority) else {
        return false;
    };
    // authority 任一解码形态含 `:`（端口已剥）时，复核原始 token 的 authority 主体 + 完整 rest
    // （path/query/fragment）。展示漏斗可能已剥掉字面 userinfo/query；跨段凭据形态
    // （编码 `:` 在 authority、`@` 在 rest，如 `ssh://alice%3Ahunter2:22/x@example.com`）
    // 合并后 `:` 先于 `@` 即 fail-closed。
    let authority_has_colon = credential_decode_forms(authority_host)
        .iter()
        .any(|form| form.contains(':'));
    if !authority_has_colon {
        return false;
    }
    let raw_after = raw.find("://").map_or(raw, |index| &raw[index + 3..]);
    let raw_authority_end = raw_after.find(['/', '?', '#']).unwrap_or(raw_after.len());
    let raw_authority = &raw_after[..raw_authority_end];
    let raw_rest = &raw_after[raw_authority_end..];
    let merged = format!("{}{}", strip_numeric_port(raw_authority), raw_rest);
    decode_chain_has_credential_shape(&merged)
}

/// authority 去端口后的主体；合法 bracket IPv6 literal 返回 `None`（冒号豁免）。
fn authority_host_for_colon_check(authority: &str) -> Option<&str> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((literal, after)) = rest.split_once(']') else {
            return Some(authority);
        };
        // `%zone` 后缀不参与 IPv6 地址解析。
        let literal = literal.split('%').next().unwrap_or(literal);
        let valid_ipv6 = literal.parse::<std::net::Ipv6Addr>().is_ok();
        let port_ok = after.is_empty()
            || after.strip_prefix(':').is_some_and(|port| {
                !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
            });
        if valid_ipv6 && port_ok {
            return None;
        }
        return Some(authority);
    }
    Some(strip_numeric_port(authority))
}

/// 去掉 authority 末尾的纯数字端口（`host:8443` → `host`）。
fn strip_numeric_port(authority: &str) -> &str {
    match authority.rfind(':') {
        Some(index)
            if index + 1 < authority.len()
                && authority[index + 1..]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit()) =>
        {
            &authority[..index]
        }
        _ => authority,
    }
}

/// 脱敏散文中的完整 Git source token；用于 Git stderr、公开错误等上游诊断文本。
///
/// 任何 `scheme://` 形态都按不可信来源处理：受支持且可解析的 scheme 仅保留
/// scheme/host/path，畸形或不受支持的 scheme 完全隐藏。scp-like source 无法可靠拆分凭据，
/// 同样完全隐藏。
pub(crate) fn redact_git_urls_in_text(text: &str) -> String {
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

/// 未验证的 marketplace name/target 的公开展示边界。
///
/// 合法 kebab 名不含 URL 结构，调用本函数后逐字保持；恶意或畸形输入若嵌入 Git source，则按与公开错误
/// 相同的 fail-closed 规则脱敏。展示漏斗之后再做 decode-chain（percent-decode → NFKC）复核：
/// 裸编码/全角凭据形态（`alice%3Apw%40mp`、`ａｌｉｃｅ：ｐｗ＠ｍｐ`）同样整值 fail-closed（#314）。
pub(crate) fn untrusted_name_for_display(raw: &str) -> String {
    let shown = redact_git_urls_in_text(raw);
    if decode_chain_has_credential_shape(&shown) {
        REDACTED_GIT_SOURCE.to_string()
    } else {
        shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_complete_userinfo_and_preserves_destination() {
        assert_eq!(
            url_with_redacted_userinfo(
                "https://alice:s3cr3t@[::1]:8080/org/repo.git",
                "${REDACTED}"
            ),
            Some("https://${REDACTED}@[::1]:8080/org/repo.git".to_string())
        );
    }

    #[test]
    fn public_error_source_drops_credentials_query_and_fragment() {
        let got = git_url_for_display(
            "https://cnb:FAKE_TOKEN@example.com/org/repo.git?token=QUERY#token=FRAGMENT",
        );
        assert_eq!(got, "https://example.com/org/repo.git");
        for secret in ["cnb", "FAKE_TOKEN", "QUERY", "FRAGMENT"] {
            assert!(!got.contains(secret));
        }
    }

    /// #302 🔴：path 中百分号编码/字面凭据也必须 fail-closed（authority 剥离不覆盖 path）。
    #[test]
    fn path_embedded_credentials_are_fully_redacted() {
        for raw in [
            "https://example.com/team/alice%3APW_SECRET%40example.com/repo.git",
            "https://example.com/team/alice:PW_SECRET@example.com/repo.git",
            "file:///team/alice%3APW_SECRET%40example.com/repo.git",
        ] {
            let got = git_url_for_display(raw);
            assert_eq!(got, REDACTED_GIT_SOURCE, "{raw}");
            assert!(!got.contains("PW_SECRET"), "{raw}");
        }
        // 正常 path（无 `user:pass@host` 形态）不受影响。
        assert_eq!(
            git_url_for_display("https://example.com/team/repo.git"),
            "https://example.com/team/repo.git"
        );
    }

    #[test]
    fn known_source_display_restores_scp_like_host_and_path() {
        assert_eq!(
            known_git_source_for_display("git@example.com:org/repo.git"),
            "example.com:org/repo.git"
        );
        assert_eq!(
            known_git_source_for_display("git@example.com:org/repo.git?token=QUERY#FRAGMENT"),
            "example.com:org/repo.git"
        );
        let got = known_git_source_for_display("deploy-token@example.com:org/repo.git");
        assert_eq!(got, "example.com:org/repo.git");
        assert!(!got.contains("deploy-token"));
        assert_eq!(
            known_git_source_for_display("git@example.com:~/repo.git"),
            "example.com:~/repo.git"
        );
    }

    #[test]
    fn known_source_display_matches_strict_display_for_scheme_urls() {
        for source in [
            "ssh://git@example.com/org/repo.git",
            "https://cnb:FAKE_TOKEN@example.com/org/repo.git?token=QUERY#FRAGMENT",
            "git://host/path",
            "file:///abs/path/repo",
            "https://example.com/org/repo.git",
        ] {
            assert_eq!(
                known_git_source_for_display(source),
                git_url_for_display(source),
                "{source}"
            );
        }
    }

    #[test]
    fn known_source_display_fails_closed_for_untrusted_shapes() {
        for source in [
            "cnb:FAKE_TOKEN@example.com/org/repo.git",
            "cnb:FAKE_TOKEN@https://example.com/org/repo.git",
            "git@example.com:org/repo.git://nested",
            "git@example.com:https:/alice:PW_LEAK@example.com/repo.git",
            "git@example.com:user:pass@host/repo.git",
            "git@example.com:alice%3APW@example.com/repo.git",
            "git@example.com:org%2Frepo.git",
            "git@example.com://evil.example/repo.git",
            "ssh:alice:PW_LEAK@example.com",
            "git:alice:PW_LEAK@host/repo.git",
            "ssh:/alice:PW_LEAK@host",
            "ssh:///alice:PW_LEAK@host",
            "file:alice:PW_LEAK@host",
            "@example.com:org/repo.git",
            "git@:org/repo.git",
            "git@example.com:",
            "git@example.com:?token=X",
            "git@example.com:#frag",
            "用户@example.com:org/repo.git",
            "用户@例子.公司:org/repo.git",
            "alice@my_host: Permission denied (publickey).",
            "ftp://cnb:FAKE_TOKEN",
            "not a url",
            "",
        ] {
            let got = known_git_source_for_display(source);
            assert_eq!(got, REDACTED_GIT_SOURCE, "{source}");
            for secret in [
                "cnb",
                "FAKE_TOKEN",
                "nested",
                "PW_LEAK",
                "user",
                "pass",
                "alice",
                "evil.example",
                "用户",
                "my_host",
            ] {
                assert!(!got.contains(secret), "{got}");
            }
        }
    }

    #[test]
    fn strict_display_still_hides_scp_like_sources() {
        assert_eq!(
            git_url_for_display("git@example.com:org/repo.git"),
            REDACTED_GIT_SOURCE
        );
    }

    #[test]
    fn opaque_invalid_source_is_not_echoed() {
        for source in [
            "cnb:FAKE_TOKEN@example.com/org/repo.git",
            "cnb:FAKE_TOKEN@https://example.com/org/repo.git",
            "ftp://cnb:FAKE_TOKEN",
            "ssh:alice:PW_LEAK@example.com",
            "git:alice:PW_LEAK@host/repo.git",
            "ssh:alice%3APW_LEAK%40example.com",
            "ssh:opaque?token=QUERY_LEAK#FRAGMENT_LEAK",
            "ssh:/alice:PW_LEAK@host",
            "ssh:///alice:PW_LEAK@host",
            "file:alice:PW_LEAK@host",
            "file:/alice:PW_LEAK@host",
            "file:alice@host",
            // file URL 的 has_authority() 恒 true、username() 恒空：raw 含 `@` 是唯一防线。
            "file:////alice:PW_LEAK@host",
            // 锁定 fail-closed 取舍：合法路径含 `@` 也占位（与 #273 known 守卫同口径）。
            "file:///tmp/user@host/repo",
        ] {
            assert_eq!(git_url_for_display(source), REDACTED_GIT_SOURCE, "{source}");
        }
    }

    #[test]
    fn hierarchical_supported_schemes_still_strip_userinfo() {
        assert_eq!(
            git_url_for_display("ssh://alice:PW_LEAK@example.com/repo.git"),
            "ssh://example.com/repo.git"
        );
        assert_eq!(
            git_url_for_display("git://alice:PW_LEAK@host/repo.git"),
            "git://host/repo.git"
        );
        // file: host 可为空；合法 file 源不得被误杀。
        assert_eq!(git_url_for_display("file:///abs/path"), "file:///abs/path");
        assert_eq!(git_url_for_display("file://host/path"), "file://host/path");
    }

    #[test]
    fn redacts_git_url_embedded_in_diagnostic_text() {
        let got = redact_git_urls_in_text(
            "fatal: unable to access 'https://cnb:FAKE_TOKEN@example.com/repo.git?token=QUERY#FRAGMENT/': failed",
        );
        assert_eq!(
            got,
            "fatal: unable to access 'https://example.com/repo.git': failed"
        );
    }

    #[test]
    fn hides_unsupported_malformed_and_scp_like_sources_in_text() {
        for text in [
            "bad ftp://cnb:FAKE_TOKEN@example.com/repo.git source",
            "bad https://cnb:FAKE_TOKEN source",
            "bad git@example.com:org/repo.git source",
        ] {
            let got = redact_git_urls_in_text(text);
            assert!(got.contains(REDACTED_GIT_SOURCE), "{got}");
            for secret in ["cnb", "FAKE_TOKEN", "git@example.com"] {
                assert!(!got.contains(secret), "{got}");
            }
        }
    }

    #[test]
    fn finds_sources_after_arbitrary_prefixes_and_multiple_delimiters() {
        let got = redact_git_urls_in_text(
            "key=https://user:PW_ONE@example.com/a.git;\
             prefix:https://user:PW_TWO@example.com/b.git|\
             path/ssh://user:PW_THREE@example.com/c.git;\
             source=git@example.com:org/repo.git",
        );
        for secret in ["user", "PW_ONE", "PW_TWO", "PW_THREE", "git@example.com"] {
            assert!(!got.contains(secret), "{got}");
        }
        assert!(got.contains(REDACTED_GIT_SOURCE), "{got}");
    }

    #[test]
    fn nested_urls_and_unicode_scp_like_are_hidden_fail_closed() {
        for text in [
            "x=https://public.example/a=https://user2:PW_TWO@secret.example/repo.git",
            "key=用户@example.com:org/repo.git",
            "key=alice@my_host:org/repo.git",
            "key=用户@例子.公司:org/repo.git",
            "ssh: alice@my_host: Permission denied (publickey).",
            "ssh: 用户@例子.公司: Permission denied (publickey).",
            "ssh: alice@my_host's password:",
            "ssh: 用户@例子.公司's password:",
            "path=/tmp/x=https:/alice:PW_PATH@example.com/repo.git missing",
            "x=https://example.com/r.git?token=;QUERY_SECRET",
            "x=https://example.com/r.git?token=,COMMA_SECRET",
            "x=https://example.com/r.git?token=QUERY_QUOTE'LEAK_SECRET",
            "x=https://alice:PW_ONE'PW_TWO@example.com/repo.git",
        ] {
            let got = redact_git_urls_in_text(text);
            for secret in [
                "user2",
                "PW_TWO",
                "用户",
                "alice",
                "PW_PATH",
                "QUERY_SECRET",
                "COMMA_SECRET",
                "QUERY_QUOTE",
                "LEAK_SECRET",
                "PW_ONE",
                "PW_TWO",
            ] {
                assert!(!got.contains(secret), "{got}");
            }
        }
    }

    #[test]
    fn ordinary_marketplace_name_is_preserved_for_display() {
        assert_eq!(
            untrusted_name_for_display("lowercase-kebab"),
            "lowercase-kebab"
        );
    }

    /// 构造 N 层全量 percent-encoding（每一层把全部字节再编码一次）。
    fn percent_encode_layers(input: &str, layers: usize) -> String {
        let mut encoded = input.to_string();
        for _ in 0..layers {
            encoded = encoded.bytes().map(|byte| format!("%{byte:02X}")).collect();
        }
        encoded
    }

    /// #314：裸 percent-encoded / NFKC 全角凭据形态名字必须 fail-closed。
    ///
    /// 名字漏斗不能只认字面 `scheme://` / scp-like；先过展示漏斗，再对输出做
    /// decode-chain（percent-decode → NFKC）复核，任一形态呈 userinfo / scp-like 即整值占位。
    #[test]
    fn untrusted_name_for_display_fails_closed_on_encoded_credential_forms() {
        for raw in [
            "alice%3Apw%40mp",
            "alice%253Apw%2540mp",
            "alice%40corp:pw%40example.com",
            "ａｌｉｃｅ：ｐｗ＠ｍｐ",
            "alice％３Apw％４０mp",
            "https://alice%3Apw%40host/repo",
            "https%3A%2F%2Falice%3Apw%40host%2Frepo",
            "glpat-xxx%40host%3Apath",
            "x%3Apw%40host",
            "https://example.com/team/alice%3Ahunter2/x@example.com",
        ] {
            let got = untrusted_name_for_display(raw);
            assert_eq!(got, REDACTED_GIT_SOURCE, "{raw}");
            for needle in ["alice", "pw", "hunter2", "glpat", "%"] {
                assert!(!got.contains(needle), "{raw} -> {got}");
            }
        }
    }

    /// #314 负对照：干净名字（含合法 `@`、字面 `%`）逐字不变，防过度脱敏。
    #[test]
    fn untrusted_name_for_display_keeps_clean_names_readable() {
        for raw in [
            "lowercase-kebab",
            "acme",
            "figma.mcp",
            "repo@2.git",
            "alice@corp",
            "100%25done",
            "Bad_Name@mp",
            "alice@corp@mp",
        ] {
            assert_eq!(untrusted_name_for_display(raw), raw, "{raw}");
        }
    }

    /// #314：decode-chain 轮数耗尽且末形态仍含 `%` → fail-closed；9/10 层完整解码 → 命中形态。
    #[test]
    fn untrusted_name_for_display_fails_closed_after_decode_round_exhaustion() {
        for layers in [9, 10, 11] {
            let raw = percent_encode_layers("alice:pw@host", layers);
            assert_eq!(
                untrusted_name_for_display(&raw),
                REDACTED_GIT_SOURCE,
                "layers={layers}"
            );
        }
        // 干净多层百分号（无凭据形态）保持可读：`100%25done` 单层解码后无 `:`/`@`。
        assert_eq!(untrusted_name_for_display("100%2525done"), "100%2525done");
    }

    /// #314：URL path 中的凭据支持多层编码（沿用并强化 #302 单层语义）。
    #[test]
    fn deeply_encoded_path_credentials_are_fully_redacted() {
        for raw in [
            "https://example.com/team/alice%253APW_SECRET%2540example.com/repo.git",
            "https://example.com/team/alice%25253APW_SECRET%252540example.com/repo.git",
        ] {
            let got = git_url_for_display(raw);
            assert_eq!(got, REDACTED_GIT_SOURCE, "{raw}");
            assert!(!got.contains("PW_SECRET"), "{raw}");
        }
    }

    /// 名字漏斗幂等：已脱敏/已净化输出再过一次不变。
    #[test]
    fn untrusted_name_for_display_is_idempotent() {
        for raw in [
            "alice%3Apw%40mp",
            "ａｌｉｃｅ：ｐｗ＠ｍｐ",
            "lowercase-kebab",
            "<redacted-git-source>",
        ] {
            let once = untrusted_name_for_display(raw);
            assert_eq!(untrusted_name_for_display(&once), once, "{raw}");
        }
    }

    /// #319：server 名单段漏斗——干净 kebab / 合法 `@` / 字面 `%` 逐字不变。
    #[test]
    fn server_name_for_display_keeps_clean_names_verbatim() {
        for raw in [
            "audit-mcp",
            "clean-server",
            "figma.mcp",
            "repo@2.git",
            "alice@corp",
            "100%25done",
        ] {
            assert_eq!(server_name_for_display(raw), raw, "{raw}");
        }
    }

    /// #319：编码凭据（含多层 / NFKC / 混合）整值占位。
    #[test]
    fn server_name_for_display_fails_closed_on_encoded_credentials() {
        for raw in [
            "alice%3Apw%40host",
            "alice%253Apw%2540host",
            "ａｌｉｃｅ：ｐｗ＠ｍｐ",
            "alice%3Aｐｗ%40host",
            "x%3Apw%40host",
        ] {
            let got = server_name_for_display(raw);
            assert_eq!(got, REDACTED_GIT_SOURCE, "{raw}");
            for needle in ["alice", "pw", "%"] {
                assert!(!got.contains(needle), "{raw} -> {got}");
            }
        }
    }

    /// #319/F1：空白劈开的 userinfo（scp-like 脱敏会吃掉 `@`）必须整值占位，不能只掩后半。
    #[test]
    fn server_name_for_display_fails_closed_on_whitespace_split_credentials() {
        for raw in ["alice:my pw@host:22", "x:y z@a:b", "alice:my pw@[::1]:22"] {
            assert_eq!(server_name_for_display(raw), REDACTED_GIT_SOURCE, "{raw}");
        }
    }

    /// #319：裸 `?`/`#` 尾（含编码 / 全角）整值占位——server 名单段不应有 query/fragment 结构。
    #[test]
    fn server_name_for_display_fails_closed_on_query_and_fragment_tails() {
        for raw in [
            "serve?token=SECRET",
            "serve#frag=SECRET",
            "host/repo?token=SECRET",
            "host/repo%3Ftoken%3DSECRET",
            "serve%3Ftoken%3DSECRET",
            "serve%23frag%3DSECRET",
            "ｓｅｒｖｅ？ｆｒａｇ",
        ] {
            let got = server_name_for_display(raw);
            assert_eq!(got, REDACTED_GIT_SOURCE, "{raw}");
            for needle in ["SECRET", "token=", "frag", "?", "#"] {
                assert!(!got.contains(needle), "{raw} -> {got}");
            }
        }
    }

    /// #319：控制/格式字符 scrub（展示行不解析 markup，但控制字符仍须净化）。
    #[test]
    fn server_name_for_display_scrubs_control_chars() {
        let got = server_name_for_display("evil\u{1b}[31m");
        assert!(!got.contains('\u{1b}'), "{got:?}");
        assert!(got.contains("evil"), "{got:?}");
    }

    /// #319：幂等。
    #[test]
    fn server_name_for_display_is_idempotent() {
        for raw in [
            "alice%3Apw%40host",
            "serve?token=SECRET",
            "audit-mcp",
            REDACTED_GIT_SOURCE,
        ] {
            let once = server_name_for_display(raw);
            assert_eq!(server_name_for_display(&once), once, "{raw}");
        }
    }

    /// #319：无 `@` 的共享向量与 plugin-id 漏斗同口径（含编码 query 尾）。
    #[test]
    fn server_name_display_agrees_with_plugin_id_funnel_on_shared_vectors() {
        for raw in [
            "audit-mcp",
            "alice%3Apw%40host",
            "host/repo?token=SECRET",
            "host/repo%3Ftoken%3DSECRET",
        ] {
            assert_eq!(
                server_name_for_display(raw),
                redact_plugin_id_for_display(raw),
                "{raw}"
            );
        }
    }

    /// #314：reason 漏斗只替换凭据形态 value token，结构/措辞/分隔空白保留。
    #[test]
    fn sanitize_settings_reason_redacts_credential_tokens_only() {
        let cases = [
            (
                "invalid path: POSIX path must be absolute: \"/team/alice%3Apw%40host/x\"",
                "invalid path: POSIX path must be absolute: <redacted-git-source>",
            ),
            (
                "bad name: ａｌｉｃｅ：ｐｗ＠ｍｐ",
                "bad name: <redacted-git-source>",
            ),
            (
                "key alice%3Apw%40mp rejected",
                "key <redacted-git-source> rejected",
            ),
            (
                "cross: https://example.com/team/alice%3Ahunter2/x@example.com",
                "cross: <redacted-git-source>",
            ),
            (
                "split: \"alice:my pw@corp\"",
                "split: <redacted-git-source>",
            ),
            // Debug 转义形态不得成为凭据藏身处（复核用解义后的原文）。
            (
                r#"escaped: "alice\u{3a}pw\u{40}host""#,
                "escaped: <redacted-git-source>",
            ),
            // serde 消息用反引号包裹值；含空白的凭据必须整段命中，不得按空白劈开。
            (
                "unknown variant `alice:my pw@host`, expected one of `stdio`, `sse`",
                "unknown variant <redacted-git-source>, expected one of `stdio`, `sse`",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(sanitize_settings_reason(input), expected, "{input}");
        }
    }

    /// #314 负对照：干净诊断逐字不变（含盘符/device 路径、合法 `@`、字面 `%`、双空格）。
    #[test]
    fn sanitize_settings_reason_keeps_clean_diagnostics() {
        for clean in [
            "invalid path: POSIX path must be absolute: \"relative/path\"",
            "policy-only field not allowed outside the policy scope (filtered)",
            "key must be '<plugin>@<marketplace>' (strict kebab)",
            "100%25done and repo@2.git are fine",
            "two  spaces stay",
        ] {
            assert_eq!(sanitize_settings_reason(clean), clean, "{clean}");
        }
        // 干净 Windows 盘符/device 路径（Debug 引号形态）保持逐字可读。
        for path in [r"C:\repos\alice@corp\x", r"\\?\C:\repos\alice@corp\x"] {
            let reason = format!("invalid path: {:?}", path);
            assert_eq!(sanitize_settings_reason(&reason), reason, "{path}");
        }
        // 同一路径形态一旦编码凭据 → fail-closed。
        let dirty = format!("invalid path: {:?}", r"C:\repos\alice%3Apw%40host\x");
        let got = sanitize_settings_reason(&dirty);
        assert!(
            got.contains("<redacted-git-source>") && !got.contains('%') && !got.contains("alice"),
            "{got}"
        );
    }

    /// reason 漏斗幂等（叠加脱敏：validate 出口 → CLI 展示层 → 恢复报告 DTO）。
    #[test]
    fn sanitize_settings_reason_is_idempotent() {
        let samples = vec![
            "invalid path: POSIX path must be absolute: \"relative/path\"".to_string(),
            format!(
                "invalid path: Windows path must be drive-absolute: {:?}",
                r"C:\repos\alice@corp\x"
            ),
            format!("invalid path: {:?}", r"C:\repos\alice%3Apw%40host\x"),
            "key alice%3Apw%40mp rejected".to_string(),
            "flag: alice:my pw@corp".to_string(),
            "unknown <redacted-git-source> stays".to_string(),
        ];
        for sample in samples {
            let once = sanitize_settings_reason(&sample);
            assert_eq!(sanitize_settings_reason(&once), once, "{sample}");
        }
    }

    /// #314：路径样 token 的 `?`/`#` 尾部（query/fragment 可承载凭据）fail-closed。
    #[test]
    fn sanitize_settings_reason_redacts_path_query_tails() {
        for reason in [
            format!("invalid path: {:?}", r"C:\repos\alice?token=SECRET"),
            "invalid path: /repo/alice?token=SECRET".to_string(),
            "invalid path: /repo/alice#frag=SECRET".to_string(),
            // 非法 scheme 的 `://` token 同样按非 URL 处理，query 尾不得漏出。
            "bad: x?://host?token=SECRET".to_string(),
            "bad: x?://alice%3Apw?x=%40host".to_string(),
            // 合法 URL + 空白 + 后续 query 文本（同一引号 token）：残留 `?` 即 fail-closed。
            "name: \"https://ok.example foo?token=SECRET\"".to_string(),
        ] {
            let got = sanitize_settings_reason(&reason);
            assert!(
                !got.contains("SECRET")
                    && !got.contains('%')
                    && !got.contains('?')
                    && !got.contains('#'),
                "{reason} -> {got}"
            );
            assert!(got.contains("<redacted-git-source>"), "{got}");
        }
        // 非路径样文本里的普通问号不误伤。
        let plain = "is this allowed? yes";
        assert_eq!(sanitize_settings_reason(plain), plain);
    }

    /// serde 消息反引号分隔符注入：值内嵌反引号破坏 token 配对时整条消息 fail-closed。
    #[test]
    fn sanitize_serde_error_reason_fails_closed_on_backtick_injection() {
        let got = sanitize_serde_error_reason(
            "invalid MCP server config",
            "unknown variant `alice%3Asec`%40host`, expected one of `stdio`",
        );
        assert!(got.contains("details redacted"), "{got}");
        assert!(!got.contains('%') && !got.contains("alice"), "{got}");
        // 合法 URL + 空白 + 后续 query 文本：整消息无 `@`，reason 漏斗按反引号 token 脱敏。
        let tail = sanitize_serde_error_reason(
            "invalid input definition",
            "unknown variant `https://ok.example foo?token=SECRET`, expected one of `PromptString`",
        );
        assert!(
            !tail.contains("SECRET")
                && !tail.contains('?')
                && tail.contains("<redacted-git-source>"),
            "{tail}"
        );
        // 取舍：含 `@` 的 serde 值整条静态化（安全方向 fail-closed，见函数文档）。
        let benign_at = sanitize_serde_error_reason(
            "invalid MCP server config",
            "invalid type: string \"user@example.com\", expected u64",
        );
        assert!(benign_at.contains("details redacted"), "{benign_at}");
        assert_eq!(
            sanitize_serde_error_reason("invalid MCP server config", "missing field `command`"),
            "invalid MCP server config: missing field `command`"
        );
    }

    /// 架构师审查 🔴：URL 跨段凭据（编码 `:` 在 authority、`@` 在 rest）必须 fail-closed。
    #[test]
    fn reason_url_cross_segment_credentials_fail_closed() {
        for raw in [
            "ssh://alice%3Ahunter2:22/x@example.com",
            // path 不含 `@` 的判别形态：凭据跨 authority（编码 `:`）与 query/fragment（`@`）。
            "ssh://alice%3Ahunter2:22/repo?redir=a%40b",
            "ssh://alice%3Ahunter2:22/repo#frag@a",
            "ssh://alice%3Ahunter2/x@example.com",
            "git://alice%3Ahunter2:22/x@example.com",
            "https://alice%3Ahunter2:443/x@example.com",
            "https://example.com/team/alice%3Ahunter2/x@example.com",
        ] {
            let reason = format!("bad: {raw}");
            let got = sanitize_settings_reason(&reason);
            assert!(
                !got.contains("hunter2") && !got.contains('%'),
                "{raw} -> {got}"
            );
        }
        // fake IPv6：bracket 内非合法地址 → 不豁免，跨段形态 fail-closed。
        let fake = sanitize_settings_reason("bad: 1://[dead:cafe]/x@y");
        assert!(!fake.contains("dead") && !fake.contains("x@y"), "{fake}");
        // python #328 负对照：字面 userinfo + IPv6 + 端口 + query `@` → 保留 host/path。
        let got = sanitize_settings_reason("bad: https://bob:t0ken@[::1]:8443/repo?x=a@b");
        assert_eq!(got, "bad: https://[::1]:8443/repo");
        // 非 IPv6 字面 userinfo + 端口负对照：userinfo 已剥，host:port/path 保持可读。
        let got = sanitize_settings_reason("bad: https://deploy:t0ken@example.com:8443/team/x");
        assert_eq!(got, "bad: https://example.com:8443/team/x");
    }

    /// plugin id 展示：按首个 `@` 拆两段，plugin 段对 `:`/`@` 形态 fail-closed，marketplace 段走名字漏斗。
    #[test]
    fn redact_plugin_id_for_display_splits_and_redacts() {
        assert_eq!(redact_plugin_id_for_display("figma@acme"), "figma@acme");
        assert_eq!(
            redact_plugin_id_for_display("figma@alice%3Apw%40mp"),
            "figma@<redacted-git-source>"
        );
        assert_eq!(
            redact_plugin_id_for_display("alice%3Apw@acme"),
            "<redacted-git-source>@acme"
        );
        assert_eq!(
            redact_plugin_id_for_display("alice%3Apw%40host@acme"),
            "<redacted-git-source>@acme"
        );
        // 无字面 `@` 的手编 ledger pid + 路径 query 尾：no-@ 分支同样 fail-closed。
        assert_eq!(
            redact_plugin_id_for_display("host/repo?token=SECRET"),
            "<redacted-git-source>"
        );
        assert_eq!(
            redact_plugin_id_for_display("figma@host/repo?token=SECRET"),
            "figma@<redacted-git-source>"
        );
        // #319：编码 query/fragment 尾（仅查字面会漏）在 no-@ / marketplace / plugin 段均 fail-closed。
        for raw in [
            "host/repo%3Ftoken=SECRET",
            "figma@host/repo%3Ftoken%3DSECRET",
            "host/repo%3Ftoken%3DSECRET@acme",
        ] {
            let got = redact_plugin_id_for_display(raw);
            assert!(got.contains("<redacted-git-source>"), "{raw} -> {got}");
            for needle in ["%3F", "token", "SECRET"] {
                assert!(!got.contains(needle), "{raw} -> {got}");
            }
        }
        assert_eq!(redact_plugin_id_for_display("local-plugin"), "local-plugin");
    }

    /// #314：`source_path` 展示值——干净 POSIX/盘符/device 路径逐字可读，凭据形态整值占位。
    #[test]
    fn sanitize_source_path_keeps_clean_paths_and_fails_closed_on_credentials() {
        for clean in [
            "/tmp/settings.json",
            "/tmp/alice@corp/settings.json",
            // 普通 POSIX 路径中的 `@...:` 不是 userinfo，不得整条遮蔽。
            "/tmp/user@host:443/settings.json",
            r"C:\repos\alice@corp\settings.json",
            r"\\?\C:\repos\alice@corp\settings.json",
            // source_path 轴已知是路径：drive-relative 的 `C:` 无条件剥除，`@` 不应触发占位。
            "C:pw@host",
        ] {
            assert_eq!(sanitize_source_path(clean), clean, "{clean}");
        }
        for dirty in [
            "/tmp/alice:pw@host/settings.json",
            // query/fragment 尾可承载凭据 → 整值 fail-closed。
            "/tmp/settings.json?token=SECRET",
            r"C:\repos\alice%3Apw%40host\x",
        ] {
            assert_eq!(sanitize_source_path(dirty), REDACTED_GIT_SOURCE, "{dirty}");
        }
    }
}
