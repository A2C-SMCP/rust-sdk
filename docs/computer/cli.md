<!--
文件名: cli.md
作者: JQQ
创建日期: 2025/12/17
最后修改日期: 2025/12/17
版权: 2023 JQQ. All rights reserved.
依赖: None
描述: smcp-computer（Computer/CLI）命令行使用说明
-->

# smcp-computer（Computer/CLI）命令行使用说明（基础功能）

本文档基于当前仓库 `crates/smcp-computer/src/cli/*` 源码整理，用于说明如何在命令行启动 `smcp-computer`，并介绍基础功能使用方法。

---

## 1. 安装/启动方式

### 1.1 从源码运行（推荐开发态）

`smcp-computer` 二进制需要开启 `cli` feature（否则会提示 *CLI feature is not enabled*）。

在仓库根目录执行：

```bash
cargo run -p smcp-computer --features cli -- run
```

也可以省略 `run`（CLI 会默认执行 `run`）：

```bash
cargo run -p smcp-computer --features cli
```

### 1.2 构建二进制

```bash
cargo build -p smcp-computer --features cli
```

产物一般在：

- `target/debug/smcp-computer`
- 或 `target/release/smcp-computer`（加 `--release`）

---
## 2. 全局参数（启动参数）

`smcp-computer` 支持以下参数（均为 `--long` 形式）：

- `--ui <plain|tui>`
  - UI 模式（默认值见下方“UI 模式优先级”）
  - `plain`：纯文本交互（兼容现有行为）
  - `tui`：全屏 TUI（后续改造完成后生效）
- `--auto-connect <bool>`
  - 是否自动连接（默认 `true`）
- `--auto-reconnect <bool>`
  - 是否自动重连（默认 `true`）
- `--office-rejoin-budget <SECS>`
  - 传输层自动重连后，自动回房撞 `4101`（本 role 席位被占）时的有界退避总预算（秒）
  - 缺省用 SDK 默认 `60`（覆盖 socket.io 默认最长回收窗口 45s 并留余量）；`0` = 单次尝试
  - 仅作用于自动回放；显式 `socket join` 失败仍立即返回错误
- `--url <string>`
  - Socket.IO 服务器 URL（可选），例如 `http://localhost:3000`
- `--namespace <string>`
  - Socket.IO 命名空间（默认：`/smcp`）
- `--auth <string>`
  - 认证参数（可选），格式：`key:value,foo:bar`
- `--headers <string>`
  - 请求头参数（可选），格式：`key:value,foo:bar`
- `--no-color`
  - 关闭彩色输出

### 2.1 UI 模式优先级

`smcp-computer` 的 UI 模式支持“启动默认 + 子命令覆盖”，用于灰度发布与降级。

生效优先级（从高到低）：

- 子命令显式指定的 `--ui <plain|tui>`（例如 `run --ui plain`）
- 启动参数 `--ui <plain|tui>`（例如 `smcp-computer --ui tui ...`）
- 环境变量 `A2C_RUST_UI`（值为 `plain` 或 `tui`）
- 程序内置默认值（当前以实现为准；建议改造期默认 `plain`）

示例：

```bash
# 中文: 设置启动默认 UI 为 tui（未来 TUI 上线后常用）
# English: Set the default UI to tui
cargo run -p smcp-computer --features cli -- --ui tui

# 中文: 全局默认 tui，但 run 子命令强制 plain（用于单命令降级）
# English: Global default tui, but override to plain for the run command
cargo run -p smcp-computer --features cli -- --ui tui run --ui plain

# 中文: 通过环境变量指定默认 UI
# English: Use env var to set default UI
A2C_RUST_UI=plain cargo run -p smcp-computer --features cli
```

示例：

```bash
cargo run -p smcp-computer --features cli -- \
  --url http://localhost:3000 \
  --namespace /smcp \
  --auth token:xxx,uid:123 \
  --headers x-env:dev \
  --auto-connect true \
  --auto-reconnect true
```

---

## 3. 子命令：run

### 3.1 进入持续运行 + 交互模式（REPL）

启动后会进入交互式提示符：

- 提示符：`a2c> `
- 输入 `help` 查看命令列表
- `quit` / `exit` 退出
- `Ctrl-D` 退出（EOF）

### 3.2 run 的可选参数

- `-c, --config <path>`
  - 启动时从文件加载 MCP Servers 配置（以及可选 inputs）
- `-i, --inputs <path>`
  - 启动时从文件加载 inputs 定义

示例：

```bash
cargo run -p smcp-computer --features cli -- run \
  --url http://localhost:3000 \
  -c ./config.json \
  -i ./inputs.json
```

---

## 4. 交互模式基础命令（REPL）

进入 REPL 后，核心就是三件事：

- 连接 Socket.IO（可选）
- 加载/管理 MCP servers 配置
- 启动 MCP clients、查看工具、调试工具调用

下面按常用流程介绍。

---

## 5. 推荐的“最小可用”操作流程

### 5.1 查看当前状态

```text
a2c> status
```

会输出：

- Socket.IO 是否已连接、URL、namespace、是否加入 office
- MCP Manager 是否初始化
- Active servers 数量，**每行打印 `- <name> [bundle_id=<id>]: <status>`**——`bundle_id` 是 `start`/`stop`/
  `server rm` 的消歧目标（协议 §身份：同名 server 须以 `bundle_id` 精确寻址）
- 可用工具数量（Available Tools）

### 5.2 连接 Socket.IO（可选）

如果你启动时没有传 `--url`，可以在 REPL 里连接：

```text
a2c> socket connect http://localhost:3000
```

也可以不带 URL：它会尝试用启动参数里的 `--url`；如果也没有，则回退到 `http://localhost:3000`。

加入房间（office）：

```text
a2c> socket join <office_id> <computer_name>
```

`computer_name` 是实际入房身份。例如 `socket join office-a alice` 成功后，房内名字就是
`alice`。同名重复加入幂等，同名换房由服务端处理；与当前连接名字不同则自动退旧房、断开、
以新名重连并加入目标房。重连复用最近一次成功连接的 URL、namespace、auth 和 headers，
包括交互式 `socket connect <url>` 覆盖的地址。

只有收到成功 ACK 才显示“已加入房间”。退房失败会告警并尝试断开；断开失败即停止改名。
重连失败会恢复原名字，此时需重新 `socket connect`；重连成功但入房被拒则保留新连接和新名字，
可换房重试（再次换名仍会重新连接）。ACK 超时表示入房结果未确认，不能据此断言服务端没有入房。

库集成若自行构造 `CommandHandler`，改名时必须独占 Computer 的命名句柄：仍持有
`Computer::clone()` 的调用方会在退房前收到错误，释放克隆后可重试。普通 REPL 不受此限制。

离开房间：

```text
a2c> socket leave
```

### 5.3 加载/添加 MCP Servers 配置（初始化 MCP Manager 的关键）

你可以用 `server add` 直接传 JSON，或从文件读（`@file.json`）。下面以 Playwright MCP 为例，演示在 A2C-SMCP 中添加一个 MCP Server，并继续验证工具可以正常注册。

Playwright MCP 官方配置（供对照）：

```json
{"name":"playwright","command":"npx","args":["@playwright/mcp@latest"]}
```

A2C-SMCP 配置示例（`type=stdio` + `server_parameters` + 可选 `default_tool_meta`/`vrl`）：

```json
{
  "name": "playwright",
  "type": "stdio",
  "disabled": false,
  "forbidden_tools": [],
  "tool_meta": {},
  "default_tool_meta": {
    "tags": ["browser"],
    "auto_apply": true
  },
  "connect_timeout_secs": 60,
  "server_parameters": {
    "command": "npx",
    "args": ["@playwright/mcp@latest"],
    "env": null,
    "cwd": null,
    "encoding": "utf-8",
    "encoding_error_handler": "strict"
  },
  "vrl": "# 中文: 只对 browser_navigate 和 browser_navigate_back 工具进行转换\n# English: Only transform for browser_navigate and browser_navigate_back tools\nif .tool_name == \\\"browser_navigate\\\" || .tool_name == \\\"browser_navigate_back\\\" {\n    # 中文: 提取URL，browser_navigate_back 可能没有url参数\n    # English: Extract URL, browser_navigate_back may not have url parameter\n    url = if exists(.parameters.url) {\n        .parameters.url\n    } else {\n        \\\"[BROWSER_BACK_OPERATION]\\\"\n    }\n\n    # 中文: 提取内容 / English: Extract content\n    content = if length!(.content) > 0 {\n        .content[0].text\n    } else {\n        \\\"\\\"\n    }\n\n    # 中文: 使用重新赋值方式，只保留需要的字段\n    # English: Use reassignment to keep only needed fields\n    . = {\n        \\\"url\\\": url,\n        \\\"content\\\": content\n    }\n}"
}
```

`connect_timeout_secs` 是 STDIO MCP Server 初始化握手超时，单位为秒，必须为正整数；省略时使用 SDK 默认值 30 秒。
该配置只影响进程启动阶段的 `initialize` 握手，不影响后续工具调用超时。

方式 A：以命令行文本形式添加（注意 `vrl` 中引号与换行需要转义）

```text
a2c> server add {"name":"playwright","type":"stdio","disabled":false,"forbidden_tools":[],"tool_meta":{},"default_tool_meta":{"tags":["browser"],"auto_apply":true},"server_parameters":{"command":"npx","args":["@playwright/mcp@latest"],"env":null,"cwd":null,"encoding":"utf-8","encoding_error_handler":"strict"},"vrl":"# 中文: 只对 browser_navigate 和 browser_navigate_back 工具进行转换\n# English: Only transform for browser_navigate and browser_navigate_back tools\nif .tool_name == \\\"browser_navigate\\\" || .tool_name == \\\"browser_navigate_back\\\" {\n    # 中文: 提取URL，browser_navigate_back 可能没有url参数\n    # English: Extract URL, browser_navigate_back may not have url parameter\n    url = if exists(.parameters.url) {\n        .parameters.url\n    } else {\n        \\\"[BROWSER_BACK_OPERATION]\\\"\n    }\n\n    # 中文: 提取内容 / English: Extract content\n    content = if length!(.content) > 0 {\n        .content[0].text\n    } else {\n        \\\"\\\"\n    }\n\n    # 中文: 使用重新赋值方式，只保留需要的字段\n    # English: Use reassignment to keep only needed fields\n    . = {\n        \\\"url\\\": url,\n        \\\"content\\\": content\n    }\n}"}
```

方式 B：将上述 JSON 保存为文件后，以文件形式添加

```text
a2c> server add @path_to_json
```

另一组示例工具（iterm-mcp）：

```json
{
  "name": "iterm-mcp",
  "type": "stdio",
  "disabled": false,
  "forbidden_tools": [],
  "tool_meta": {},
  "default_tool_meta": null,
  "vrl": null,
  "server_parameters": {
    "command": "npx",
    "args": ["-y", "iterm-mcp"],
    "env": null,
    "cwd": null,
    "encoding": "utf-8",
    "encoding_error_handler": "strict"
  }
}
```

文本形式添加：

```text
a2c> server add {"name":"iterm-mcp","type":"stdio","disabled":false,"forbidden_tools":[],"tool_meta":{},"default_tool_meta":null,"vrl":null,"server_parameters":{"command":"npx","args":["-y","iterm-mcp"],"env":null,"cwd":null,"encoding":"utf-8","encoding_error_handler":"strict"}}
```

移除服务器：

```text
a2c> server rm <target>
```

`target` = 唯一 `name` 或 `bundle_id`（协议 §身份：`name` 允许碰撞、非身份键——同名多 server 时须用
`bundle_id` 消歧，可经 `status` 查看每行的 `[bundle_id=...]`）。

#141 起 `target` 的解析严格按协议 §5.1，且**双端（Rust / Python）逐字一致**：

1. 先按 **display name** 反查，唯一命中 → 其 bundle_id；
2. 多命中 → 列出候选（bundle_id + name + 归属）报错，要求改用 bundle_id 重试（**禁**字典序最小任选）；
3. 0 命中且 token 是**合法且已注册**的 bundle_id → 按 bundle_id 执行；
4. 其余 → `❌ 未找到服务器 '<token>'`。

即**拼错的名字会报错**，不会静默成功——「语法合法 ≠ 存在」（bundle_id 字符集是 `[A-Za-z0-9_-]`，多数拼写
错误仍是合法字面量，故必须查「是否已注册」而不只是「语法是否合法」）。查找空间 = 运行期活跃集 ∪ 声明面，
故已落盘但未挂载的声明（如卡在审批门外的 pending server）也能按名寻址。

回执如实：确有声明被删或实例被停摘才报「已移除」；否则报 `ℹ️ …未做任何操作`。`stop`/`restart` 同理
（`stop` 对已注册但未挂载的 server 打 `ℹ️ …尚未挂载，无需停止`）。

查看当前 MCP 配置（servers + inputs）：

```text
a2c> mcp
```

### 5.4 启动/停止 MCP clients

启动某一个：

```text
a2c> start <name>
```

启动全部：

```text
a2c> start all
```

停止某一个：

```text
a2c> stop <name>
```

停止全部：

```text
a2c> stop all
```

启动后查看工具列表：

```text
a2c> tools
```

---

## 6. Inputs（输入变量）管理

这部分用于“渲染配置占位符 / 工具参数模板”等场景（CLI 提供了 `render` 来验证）。

### 6.1 从文件加载 inputs

注意：REPL 的 `inputs load` 要求参数形如 `@file.json`（带 `@`）。

```text
a2c> inputs load @./inputs.json
```

### 6.2 增删改查 inputs 定义

- 添加：

```text
a2c> inputs add @./one_input.json
```

- 更新：

```text
a2c> inputs update @./one_input.json
```

- 删除：

```text
a2c> inputs rm <id>
```

- 获取定义：

```text
a2c> inputs get <id>
```

- 列出所有 inputs 定义：

```text
a2c> inputs list
```

---

## 7. 调试：工具调用 / 渲染

### 7.1 tc：用 Socket.IO 一致 JSON 结构调试工具

帮助中提供：

```text
a2c> tc <json|@file>
```

具体 JSON 结构以系统的 tool-call 协议为准；CLI 本身会把 JSON 参数交给执行层。

### 7.2 render：测试渲染（占位符解析）

```text
a2c> render @./some_config.json
```

它会用当前缓存的 input values 去解析占位符（如果缺少 input，会提示 InputNotFound）。

---

## 8. 历史记录与桌面（占位）

### 8.1 历史记录

```text
a2c> history
a2c> history 20
```

显示最近 N 条工具调用记录（成功/失败/错误信息）。

### 8.2 desktop（当前是占位实现）

```text
a2c> desktop
a2c> desktop 10
a2c> desktop 10 test://uri
```

目前会返回占位 JSON（`windows: []`）。

---

## 9. 配置更新通知（Socket.IO）

当你希望通知服务端“配置更新了”，可以：

```text
a2c> notify update
```

---

## 10. 常见问题排查（FAQ）

### 10.1 启动后提示 CLI feature 未开启

原因：`smcp-computer` 的 `[[bin]]` 要求 `required-features = ["cli"]`。

解决：运行/构建时加 `--features cli`。

### 10.2 tools 显示为空 / tc 提示 MCP 管理器未初始化

原因：你还没有添加 server 配置并启动 client。

解决顺序：

1. `server add ...`
2. `start <name>` 或 `start all`
3. `tools` / `status` 再确认

### 10.3 Socket.IO 连接失败

- 确认 URL（协议/端口）可访问
- 需要鉴权时，正确传 `--auth key:value` 或在 `socket connect` 后按系统流程处理
- 必要时打开更详细日志（如果项目接入了 `tracing`/`RUST_LOG`，可用环境变量控制）

### 10.4 重装报 `plugin root not found after source resolution`

在 0.2.2–0.5.0（0.5.1 之前的全部版本）上卸载过「相对 source」插件时，marketplace catalog 内的插件
子树可能已被旧版卸载删除，`marketplace refresh` 无法可靠自愈（`git pull` 通常保留本地删除）。先确认
该插件路径在 **marketplace 上游仓库**确实存在（本地 clone 即被破坏 repo；上游 manifest 失真也会报
同一错误），再按 [旧版本 → 0.5.1 升级迁移](./marketplace-0.5.1-migration.md) 恢复：

1. `marketplace info <name>` + `plugin list --available` 记下源 URL、注册名、autoUpdate 与各插件的 scope/projectPath/version（`remove` 后 URL 查不到；含 token 的 URL 从自己的记录取；`plugin list` 默认隐藏 installed-disabled）。**真正受损的插件已被旧版卸载移除账本/安装意图，可能查不到——从其原安装命令/历史取，取不到按默认 user/当前版本恢复**
2. `marketplace remove <name>`（默认级联卸载该 marketplace 下**所有**已安装插件并撤销 trust；**不要**加 `--keep-plugins`）
3. `marketplace add <git-url> --trust`（重新 clone 并重新授予 trust；**注册名取清单顶层 `name`，`--name` 仅作期望名校验、不再改名**，清单名与旧名不同会导致旧 `<plugin>@<old-name>` 引用失效——见 [Marketplace 身份模型](./marketplace-identity.md)；原来开过 auto-update 的加 `--auto-update`）
4. 逐一按原 scope `plugin install <plugin>@<name> --scope <scope>`——缺省 user；多 scope 每个 scope 各装一次；project/local 须在原项目目录执行（cwd 即 projectPath）；`--version` 仅恢复账本字段、不锁定内容。此前启用过的再 `plugin enable <plugin>@<name>`

### 10.5 `plugin install --version` 语义（账本-only）

`plugin install <plugin>@<mp> --version <V>` **只写入账本** `installed_plugins.json` 派生记录的 `version`
字段（经 `plugin info <plugin>@<mp> --json` 的 `records[*].version` 可见；`plugin install --json` 保持既有
`{installed, scope, bundledMcpServers}` 形状、不含 `version` 字段），**不锁定、不切换、不改变**
marketplace/plugin 源内容：materialize 始终使用当前 catalog/plugin 源。需要固定内容时，请在 marketplace
源仓库侧固定 commit/ref（或 plugin source 显式使用 `sha`）。CLI 当前没有内容锁定参数；这是 v0.5.1 起既有
契约，本版本在 CLI `--help` 与文档中显式化。

## 11. Marketplace 注册名迁移（#289）

0.5.1 之前注册的 marketplace 可能保留了旧注册名（URL 派生名 / `--name` 别名）。用
`marketplace migrate` 迁移到清单顶层 `name`（默认 dry-run）：

```text
marketplace migrate                                   # 只列出计划，零写入
marketplace migrate --apply                           # 执行（离线；先停所有 Computer）
marketplace migrate --apply --update-declarations     # 同时改 user 的 extraKnownMarketplaces
marketplace migrate --resume                          # 中断后幂等续做
marketplace migrate --rollback <timestamp>            # 按备份回滚
```

- 退出码：`0` 成功/无操作；`1` 冲突或命令级错误；`3` 部分完成（unresolved/blocked/keyring 不可用/
  project-local 启用项将失活或 trust/blocked 旧名失效）。
- `--json` 输出 `dryRun` / `written` / `status` / `items` / `conflicts` / `manualReferences` /
  `backup` / `corrupt`；apply 报告另含 `warnings`，rollback 报告含 `restored` / `notes` / `warnings`。
- project/local/policy/flag 的引用只报告；`extraKnownMarketplaces` 仅 `--update-declarations` 改
  **user** scope。REPL 内只允许 dry-run（`--apply` / `--resume` / `--rollback` 请在 shell 执行）。
- 完整说明见 [存量 Marketplace 注册名迁移](marketplace-name-migration.md)。

## 12. `skill list/info` 可见性与首次读取迁移（#326）

- 非交互 `skill list` / `skill info` 仅展示 `installedPlugins` 安装意图 ∧ 合并 settings
  `enabledPlugins[id] == true` 的 plugin 技能（与 boot 活跃集 / REPL 一致）；未安装/未启用/仅 add 的
  marketplace 技能不进入 registry，也不触发该 marketplace 的 clone（不触网）。
- settings 五层合并生效：`--settings flag.json` 与 project/local `.tfrobot/settings*.json`（按 cwd 锚定）
  可覆盖 user 层；畸形 settings 输出 stderr 诊断（退出码不变、不崩溃）。
- `skill list/info` 是查询命令，但首次读取 pre-v0.3.0 legacy home（只有账本、无 intent）会触发**一次性
  幂等迁移**：回填 `installed_plugins_intent.json` 并对 absent 的 `enabledPlugins` 写 `true`（空账本
  也会落空 intent 标记）。
- 迁移失败（如只读 home 锁不可得）仅输出**一次**迁移失败告警、不崩溃；这是**降级**而非半迁移：
  - 不写空 intent 标记（损坏 legacy 账本也不会被 loose 改名 `.corrupt-*.bak`），下次读取会**重试**；
  - 失败期间没有权威 intent，已装集合视为空（`skill list/plugin list` 暂不展示 legacy 插件）；
  - 修复账本或恢复可写后再次读取即可成功迁移并恢复展示。
  - 迁移前 strict preflight 失败（corrupt known/intent/ledger）不是迁移尝试失败：收集三文件全部
    strict 错误合并为一条 `governance state strict read failed` 诊断列出所有损坏文件名（不与下方
    known/intent strict loader 同文件告警重复），不误报为 migration failed；多文件同时损坏仍单条；
    preflight 失败时只读 rebuild 跳过 marketplace staging（损坏账本下缺失 catalog clone 也不触网/不写盘），
    仅加载用户 skills drop-in。
- 所有 `plugin` 子命令（list/info/install/enable/disable/uninstall/gc）与 REPL plugin 命令在任何
  loose 账本读取之前先做 strict 预读：损坏 legacy `installed_plugins.json` / `installed_plugins_intent.json`
  / `known_marketplaces.json` 统一用户错退出（exit 1），文件逐字节不变、不产生 `.corrupt-*.bak`、不写空
  intent 标记；修复对应文件后重试即可迁移/读取。
- boot/recovery 同样 strict 读取 intent/known/ledger（账本 strict_gc 允许手编非标准 pid key，但畸形记录
  值仍整文件 fail-closed、不逐 key 跳过）：损坏不改名、不空写；strict 读失败按 **file 去重**记入恢复报告
  独立字段 `store_read_failures`（不向 `failed_marketplaces`/`failed_rematerialize` 注入哨兵，CLI 单独
  告警且同 file 仅一行；reason 经 token 级脱敏保留 malformed record 正常诊断），并记独立
  `GovernanceStateReadFailed` / `ReadGovernanceState` Governance `Degraded` 诊断（不再误标为账本重物化失败；
  多文件同时损坏聚合成单条诊断 message 列出全部文件，boot 迁移前 strict preflight 失败同样走该独立码）。
  rematerialize 前置收集三文件 strict 读失败后直接返回、不逐 pid 归因；运行期 `PluginInstallError::Store`
  仅读损坏归 `store_read_failures`（lock 旁车路径映射回数据文件），写/锁失败归 `failed_rematerialize` 并
  继续后续 pid；boot 迁移失败、recovery/known strict 失败与账本重建（resolve 严格读 known）均不触发
  loose 改名/空写，损坏文件保留供修复后下次启动重试。boot preflight 失败只阻断迁移/legacy cleanup 自身写入；
  若 `installed_plugins_intent.json` 已存在，仍运行 fail-closed 只读 reconcile（例如 valid intent + corrupt
  ledger 仍可恢复既有 clone skills，同时 ledger 读失败进入 `store_read_failures` 与 Degraded 诊断）；该模式
  下缺失 clone（含探测后目录消失的 TOCTOU）由 guarded stage 返回结构化失败、直接记 `failed_marketplaces`
  并跳过，不触网 clone、不创建任何目录/不写盘；离线恢复中逐 plugin 失败（如缺失外部 Git 树）不计入
  `restored_plugins`，归入 `failed_rematerialize` 诊断。
- 只读配置快照 `resolve_snapshot` 与治理快照 `resolve_governance_snapshot`（含 `Computer::list_*`）同样 strict
  读取 known/intent/ledger：配置快照的 bundled server 投影与治理快照投影/诊断均复用同一次 strict 读取的
  account/错误（known/intent/ledger 各读一次，不双读文件，同一快照投影与诊断严格同源）：
  损坏不触发 loose `.corrupt-*` 改名/备份，降级空投影并把文件名/原因写入 `diagnostics`（治理快照 ledger
  损坏且 intent 有已装项时该项为 `Degraded`）。strict intent loader 容忍迁移保留的 local-only（no-`@`）id，
  快照/治理投影按旧 loose 口径过滤，只输出合法 `<plugin>@<marketplace>`（不产生 ghost plugin/`marketplace:""`）。
- 运行期 settings policy seam（#324）：`Computer::with_policy_settings(map)` 构造期注入实例 policy 视图（测试/宿主
  可信输入；注入后**完整替代** ambient OS/MDM/remote policy——非空 partial map 也不与 ambient 合并，未列出的
  ambient 规则全部失效；空 map = 显式无 policy；未注入保持按实例 env 现解析；只覆盖 settings 五层中的 policy
  层）。policy-scope `managed-mcp.json`（MCP 定义层）由独立 `Computer::with_managed_mcp_path(path)` 覆盖
  （与 flag 路径同款构造期归一：`~` 展开、相对绝对化、空路径/`~user` fail-closed 并经
  `normalized_managed_mcp_path()` / `managed_mcp_path_error()` 暴露——归一失败的显式 override 在实例内部解析
  中禁用 policy managed-mcp 层，不回退平台默认路径；未注入时仍由 `resolve_mcp_config` 平台路径解析）。
  实例 config 快照（`instance_config_context`）、governance/ownership、CLI 候选声明面
  （`declared_mcp_servers`）、`landingRoot`/`readRoots`/`path_access_policy`、reconcile/pending 与 marketplace
  引用守卫共用同一 `effective_policy_settings` 来源；`landingRoot`/`readRoots`/instance settings/引用守卫共用
  `resolve_settings_with_policy` 五层配方，config 快照经 `ConfigContext`/`load_config` 传入同一 policy 视图
  （不再各自拼装 `resolve_policy_settings + resolve_settings`）；启动批准框（`run_mcp_approval`）同样取实例
  `config_dir`/`config_env`/归一 flag 路径/effective policy/归一 managed-mcp 路径（不再读进程 cwd/env 或写死
  `managed_mcp_path: None`）。`reconcile_governance(declared=Some)` 的受信层 overlay 按字段区分语义：注入
  policy seam（`with_policy_settings`，含 empty/partial）时 caller `declared` 自带的 policy-only
  `allowedMcpServers`/`deniedMcpServers` 先被剥离（实例 effective policy 唯一权威，不保留 caller 过期名单）；
  未注入 seam 时保持既有 caller policy-only 行为（#169 兼容）；flag 覆盖 `enabledPlugins` / `extraKnownMarketplaces` /
  `disabledMcpjsonServers` / `enabledMcpjsonServers` / `enableAllProjectMcpServers`，policy 整层最高优先——
  policy-only 名单**整体替换**（空数组也清空 caller），其余共享字段按 `merge_read` 合并（对象深合并、共享数组
  低前拼接去重，高优先级不得丢弃下层 `disabledMcpjsonServers` 等禁用项；标量/类型变化高覆盖）。flag/policy-blind
  caller 不能绕过安全层或清空下层禁用；per-call `AddMarketplaceParams.policy_settings` 仍被实例视图覆盖
  （宿主不得用不可信输入绕过守卫）。
- 公开 `marketplace add/refresh/remove` 与 `plugin install/enable/disable/uninstall`（含原生 lifecycle / Computer
  路径）入口先做 known/intent/ledger 三文件 strict preflight，内部 RMW 使用 strict 写变体并记录器 strict 化：
  任一损坏 fail-closed、零写入、字节不变、无 `.corrupt-*` 备份；`marketplace refresh` 返回 `Failed` +
  `governance_state_unreadable` 诊断。`add` 遇到 corrupt known 时不得回退空 known 过滤源冲突。
- CLI `marketplace set` 在 RMW 锁前先做 strict 预检（corrupt known 返回结构化错误而非 unknown，且不创建
  `.lock` 旁车）；`marketplace remove` strict 读失败传播错误并保留 confirm 前校验时序；`marketplace info`
  遇 corrupt known 返回 strict 读失败（而非 unknown），`marketplace list` 严格降级为空并告警；banner/Tab
  补全/展示读统一 strict 降级（损坏显示空并告警，不触发 `.corrupt-*` 改名）。公开
  `plugin_enable_with_paths`/`plugin_disable`/`plugin_list`/`plugin_info` 直接调用同样 strict 读
  ledger/intent（错误结构化、不改名）。CLI marketplace dispatch 与公共 `rebuild_registry`/`Computer::boot_up`
  在一次性迁移前先 strict preflight 三治理文件：corrupt known + legacy home 时跳过迁移，不落空
  intent/enabledPlugins，文件集合/字节不变。
- `plugin install --refresh` 遇既有目录无法证明（`SwapTargetUnmanaged`）或真路径守卫失败（`WorkDirIo`）必须
  硬失败上抛，不得降级继续 ensure 从异源目录物化；但旧 clone untracked 文件保全碰撞/复制失败仅是 refresh 未提交
  （旧 catalog 完整保留），按可恢复 I/O 降级继续使用旧 catalog（不扩宽 `WorkDirIo` 的守卫语义）。
- `marketplace add` 在 clone 上游前先解析目标名（显式 `--name`，否则查 known 中同 source 全部条目并按名
  字典序逐个探测，缺失/空目录继续下一个；仅无同源 known 条目时按名字典序确定性扫描 `<home>/marketplace/*`
  且清单名与目录名一致），再探测本地可非破坏性复用的同源健康 clone：命中即零 clone 复用，已知目录同源健康
  clone 豁免引用守卫（恢复既有绑定而非换源）；结果以 `MarketplaceAddOutcome.reused_existing` 显式区分。
  探测先做廉价清单校验再做 git 根+origin 身份（清单损坏/改名候选零 git 子进程）；目标本地终态错误
  （清单改名/缺失/非法/不可读、路径守卫 `WorkDirIo`、`SwapTargetUnmanaged`）直接上抛为退出码 1 的
  validation 错误，不回退 clone 误报网络错，也不以 git-only 幂等成功掩盖损坏清单；幂等 add 的健康门与
  复用路径同用清单/baseline-aware 探测。复用保留本地提交/未跟踪用户文件、不 swap 覆盖；清单可读但改名
  返回 `ManifestNameChanged`。
- `marketplace add` 的 trust 持久化在 add 提交前经内部提交钩子完成（先落 trust；trust 写失败则中止 add，
  known/registry/.plugins 三个治理面与外部树零净变更，临时 staging clone 由 Drop 清理并移除空 `.staging`
  父目录；不承诺零网络 clone）；`record_trust` 返回锁内是否实际插入，提交成功后 add 自身失败仅撤销本次
  独占新增的 trust（已存在/并发已写入的 trust 保留）；撤销失败告警写 stderr，不污染 `--json` 的 stdout。
  幂等 add 与复用校验接受合法 git worktree regular gitfile（只读/物化不改写外部 gitdir）；但 swap/fetch 原地
  改写路径仍要求 `.git` 为真实目录，普通 gitfile/worktree 保守拒绝。
- REPL 的 settings/marketplace/plugin 命令与公开 `Computer` 的 add/refresh/remove/install/uninstall API
  默认使用本实例 `config_env`（显式 `options.env` 仍优先）；reconcile 在 known strict 读失败时保留既有
  源冲突记录，不在 name-conflict strict 读失败时吞掉 SKILL 源冲突诊断。
- `plugin install` / `plugin enable` 的目标 marketplace catalog 缺失或已有目录的离线清单/baseline/git 根
  校验不合法时，经 guarded `refresh_marketplace_clone` 修复/物化（可能触网 clone/fetch、受 git 超时约束）：
  baseline 清单改名、路径 symlink/逃逸、未添加 marketplace 或离线 clone 失败均 fail-closed、错误可见、
  零账本/known 写入；已有合法 clone 离线复用不触网。
- 离线复用既有 catalog 统一要求清单/baseline 合法且为 **git 仓库根 + origin 与注册 source 同源**（非破坏性
  复用允许合法 worktree gitfile，拒绝 `.git` symlink；身份探测合并为单次 git 根 + origin）：manifest 文件缺失无论 legacy 与否均视为不可复用
  （ensure 走 guarded staged-swap 自愈或 fail-closed）；异源 git 仓即使携带同名合法清单也拒绝。既有 clone
  不合法在 rebuild/recovery/reconcile/ensure/离线 materialize 中 fail-closed（不触网/不改写旧树），避免
  phase1.5/phase2 半恢复。既有目录要被 staged swap 替换时必须证明是**匹配请求 source 的托管 git clone**
  （`rev-parse --show-toplevel` 等于目录且 `.git` 为真实目录、非 symlink/gitfile、origin 与请求 source 同源）：
  空非 git 目录可自愈替换；非 git 非空目录、`.git` symlink/普通 gitfile（含 worktree 外部 gitdir）、无效/空
  `.git` 目录、origin 不匹配或缺失的仓库一律 fail-closed 保留旧目录与用户文件，返回可区分的
  `SwapTargetUnmanaged`（refresh 诊断 `workdir_unmanaged`）。幂等/复用 `marketplace add` 早返回前同样校验
  目录健康（清单/baseline-aware 探测；空目录自愈、损坏/改名/非 git 非空/无关仓 fail-closed；合法 worktree
  可复用），候选探测已证明托管同源+清单名匹配后直接复用不重复 root/origin/manifest 读取。
- legacy（`manifestNameBaseline` 缺失）注册在 ensure/离线复用中遇到清单改名按统一 advisory 记录 WARN，
  日志/rebuild diagnostics 携带 `advisory` + `applied_baseline`，**不隐式持久化 baseline**（需要钉住请显式
  `marketplace refresh` 或 `install --refresh`）。
- 账本重建（boot recovery 的 `materialize_plugin_record` / `rematerialize_missing_ledger_records`）严格离线：
  只复用既有 catalog 与外部 plugin 树并做离线清单/baseline + git 根 + origin 同源校验；缺失/损坏/非 git/异源
  树 fail-fast 记入 failed_rematerialize（损坏 known strict 读失败不写账本/不改名），**不 clone/fetch、不触网、不阻塞启动**。
- `marketplace migrate --resume` 的手动引用/合成条目重建同样 strict 读取 ledger/known（损坏按 `StateCorrupt`
  失败、不触发 loose `.corrupt-*` 改名备份、不基于空账本生成报告）。
  rebuild/recovery 离线复用既有 clone 时，缺失/不可用的外部 Git plugin 树同样不 clone（逐 plugin 降级）。
