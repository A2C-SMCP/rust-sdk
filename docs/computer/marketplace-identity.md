# Marketplace 身份模型（#272）：清单名、URL 派生名与期望名

> 协议依据：`a2c-smcp-protocol` `runtime-contract.md` §5.14 / `conformance-tests.md` §5。
> 相关：#272（本实现）、#289（存量迁移）、#294（reconcile 换源拒绝）、#267（refresh 改名 / 声明式
> re-add / flag-policy 引用层收口）。

## 1. 三种名称，别再混用

| 名称 | 来源 | 用途 | 现状 |
|------|------|------|------|
| **清单名（manifest name）** | `marketplace.json` 顶层 `name` | **唯一注册键**；`<plugin>@<name>` 与 `A2CSkillRef.source = marketplace:<name>` 都用它 | **新注册唯一权威** |
| **URL 派生名** | git URL 末段（去 `.git`、折叠为 kebab） | 仅存量兼容：0.5.1 之前注册的历史记录保留旧名 | legacy，不再用于新注册 |
| **期望名（`--name`）** | CLI 参数 / `AddMarketplaceParams.name` | **只做校验**：必须与清单名一致，否则报错 | 不覆盖、不派生 |

清单名必须是**严格 kebab-case**（`[a-z0-9-]`，1–64，不以 `-` 始末、无连续 `--`）。缺失或非法时
`marketplace add` **失败**，不会回退到 URL 派生名。

## 2. add 的行为

```text
marketplace add <git-url> [--name <expected>] [--trust] [--auto-update] [--no-clone]
```

1. 归一并校验 URL（`owner/repo` 简写展开为 GitHub URL）。
2. clone 到 `<home>/marketplace/.staging/<id>`，读取 `.tfrobot-plugin/marketplace.json` 顶层 `name`。
3. 若给了 `--name`：必须等于清单名，否则 `expected marketplace name ... does not match manifest name ...`。
4. **唯一性判定（注册提交点）**：
   - **同名同源** → 幂等成功：`marketplace "x" already registered (same source)`，不产生第二个注册。
   - **同名不同源** → 拒绝：`marketplace name conflict: "x" is already registered from a different source`。
     不替换、不自动加后缀；先 `marketplace remove` 旧源。
   - **同源已用旧名注册** → 拒绝：`this source is already registered as marketplace "old-name"`。
   - **同源无法判定**（如 `ssh://` 与 `https://` 等价写法）→ fail-closed 拒绝。
   - **remove 后残留 `<plugin>@<name>` 引用** → 拒绝，直到这些引用被显式移除。
5. 原子换入 `<home>/marketplace/<name>`，注册 SKILL，**成功后**才写入 `trustedMarketplaces`。
   任一步失败：账本 / 目录 / trust 零残留。

## 3. refresh 的行为

所有 refresh 入口共用同一「来料清单预校验」：先在**不改变工作树**的前提下 fetch 并读取来料清单
（`git show <validated-sha>:.tfrobot-plugin/marketplace.json`，ff 也绑定该 sha），再提交。

| 入口 | 触发 |
|------|------|
| CLI `marketplace refresh [all\|<name>]` | 显式 |
| `reconcile()` | `autoUpdate: true`、显式 `refresh: true`，或 clone 缺失时的重克隆 |
| `install_plugin{refresh: true}` | 公开 SDK API（CLI `plugin install` 固定 `refresh: false`） |

规则（#272 / #267）：

- 清单名与基线一致 → 正常更新（CLI `updated` / `unchanged`；reconcile 归 `updated`；install 继续）。
- **清单名变化 / 缺失 / 非法** → 提交前拒绝：旧注册、旧内容与旧能力保持不变，**不进入 degraded**，
  既有 `<plugin>@<old-name>` 引用不被静默重写。CLI 报 `rejected` + 诊断；reconcile 归 `failed` 并输出
  `reason=marketplace_manifest_name_changed` / `_name_missing` / `_name_invalid`；install 返回
  `PluginInstallError::Staging` 并输出同一 `reason` 日志（发生在任何物化之前）。
- **清单路径不安全**（`.tfrobot-plugin` 或 `marketplace.json` 为 symlink / 逃逸）→ 提交前拒绝、旧内容
  保留；CLI 的行状态为 `failed` + 诊断 `manifest_path_unsafe`（独立于 `rejected` / `unchanged`）；
  reconcile 归 `failed`（reason `marketplace_manifest_unreadable`）；install 返回 `Staging`（零变更）。
- **清单结构非法**（`plugins` 缺失或非数组）→ 提交前拒绝、旧内容保留；CLI 的行状态为 `rejected` + 诊断
  `manifest_structure_invalid`；reconcile 归 `failed`（reason `marketplace_manifest_unreadable`）；install
  返回 `Staging`（零变更）。
- **清单存在但内容损坏 / 不可读**（非路径/结构错误）→ 同样在提交前拒绝、旧内容保留；CLI 的行状态为
  `unchanged` + 诊断 `manifest_unreadable`（不是 `rejected`）；reconcile 归 `failed`
  （`_manifest_unreadable`）；install 返回 `Staging`。

> API 说明（v0.5.3）：`RefreshDiagnosticCode` 已标记 `#[non_exhaustive]`，并新增
> `ManifestPathUnsafe`（`manifest_path_unsafe`）/ `ManifestStructureInvalid`（`manifest_structure_invalid`）；
> 下游穷举 `match` 需保留通配分支。
- legacy（无 `manifestNameBaseline`）首次成功 refresh → 记录基线（来料清单名）并保留旧名，给 advisory；
  之后再次改名才拒绝。**三个入口都会钉基线**（CLI/reconcile 经 recorder，install 预校验路径显式回写）。
- 工作树清单同样受校验，但**本地不合法不等于永久失败**：上游来料合法时经 staged swap 强制替换工作树
  （自愈）；来料也不合法才拒绝；fetch 失败 + 本地不合法则 fail-closed 拒绝（不得让脏工作树进入物化）。
  same-commit 复用的 baseline 以**来料/HEAD** 裁决，不用本地脏工作树裁决。
- 网络 / I-O 失败：CLI 维持逐行降级；reconcile 归 `failed`（可重试、已降级，clone 仍在也不归 `updated`）；
  install 保留旧 catalog 继续安装（不应用未校验内容）。

## 4. 常见冲突示例

| 场景 | 结果 |
|------|------|
| 仓库 `team/plugins.git`，清单名 `team-tools` | 注册名为 `team-tools`（不是 `plugins`） |
| `marketplace add <url> --name other-name` | 失败：期望名与清单名不一致 |
| 两个不同仓库的清单都叫 `team-tools` | 第二个失败（同名不同源） |
| 同一仓库重复 add | 幂等成功，无第二份注册 |
| 同一仓库换个写法（ssh vs https）再 add | fail-closed 拒绝（无法证明同源） |
| 上游把清单 name 改成 `team-tools-v2` 后 `marketplace refresh` | `rejected`，旧名与旧内容保留 |
| 上游把 `.tfrobot-plugin` 换成 symlink 后 `marketplace refresh` | `failed` + `manifest_path_unsafe`，旧名与旧内容保留 |
| 上游把 `plugins` 改成非数组后 `marketplace refresh` | `rejected` + `manifest_structure_invalid`，旧名与旧内容保留 |
| 上游改名后 reconcile 的 `autoUpdate` / clone 缺失重克隆 | 归 `failed` + `reason=marketplace_manifest_name_changed`，旧内容/能力保留 |
| 上游改名后 `install_plugin{refresh:true}` | `Staging` 错误，零变更（不改 catalog / 外部 plugin clone / registry / 账本） |
| legacy 注册（旧名 `plugins`）首次任意 refresh | 记录基线 `team-tools`，仍以 `plugins` 注册 |
| `marketplace remove <name> --keep-plugins` 后同名**普通** re-add | 被拒：仍存在 `<plugin>@<name>` 引用（协议 §5.14 的 remove/re-add 守卫）。先逐插件 `plugin uninstall` 清除引用，或用默认（级联）`remove` |
| `remove --keep-plugins` 后 settings 仍声明同名 marketplace，下一次 `reconcile` | 归 `failed` + `reason=marketplace_dangling_references`：`installedPlugins` 安装意图仍指向该名，不 clone / 不注册 / 不写账本。清除引用后自动恢复 |
| 仅 `enabledPlugins` 残留（安装意图为空）| reconcile 放行（首次声明式安装的合法期望态）；显式 `marketplace add` 仍由完整引用守卫拦截 |
| 账本丢失但 catalog 仍在，`--no-clone` 同源回填 | 允许：以 catalog 的 `origin` 证明同源，恢复的是既有绑定而非换源（`--keep-plugins` 残留引用不阻断这条恢复路径） |

## 5. 存量迁移

升级后建议对 legacy 源执行一次 **`marketplace refresh`** 建立基线（辅助后续检测；`reconcile` 与
`install{refresh:true}` 的首次成功 refresh 也会钉基线，但显式 refresh 最直观）。**真正的改名迁移**
（把旧 URL 派生名统一为清单名、重写引用）用 `marketplace migrate`（默认 dry-run，`--apply` 写入；
#289）：

```text
marketplace migrate                  # dry-run：列出旧名 -> 清单名、冲突与手动项
marketplace migrate --apply          # 迁移（离线；先停所有 Computer / python 实例）
marketplace migrate --apply --update-declarations   # 同时改 user 的 extraKnownMarketplaces
marketplace migrate --resume          # 中断后幂等续做
marketplace migrate --rollback <ts>   # 按备份回滚
```

它会改写安装/启用意图、trust / blocked、secret 键与派生账本/catalog 目录；project/local 只报告。
不要把 `remove` + `add` 当作无损迁移——旧 `<plugin>@<old-name>` 引用会失效。详见
[存量 Marketplace 注册名迁移](marketplace-name-migration.md)。
