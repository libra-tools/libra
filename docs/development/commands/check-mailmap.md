# check-mailmap 命令开发设计

## 命令实现目标

`libra check-mailmap` 通过工作树 `.mailmap` 解析 `Name <email>` 联系人并打印规范形式。GGT-13 互操作池的第一个、最自包含的命令；纯解析+查询，不写对象。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：`check-mailmap <contact>...` / `--stdin`、`--json`/`--machine`；按 Git 优先级读取 `.mailmap` → `mailmap.blob`（裸仓库未显式配置时默认 `HEAD:.mailmap`）→ `mailmap.file`；显式配置 `mailmap.blob` 解析/非 blob/超限/存储错误与配置读取错误均 fail-closed（退出 128）。四种 `.mailmap` 行形式；`(name,email)` 规则优先于 email-only；注释/空行忽略；姓名与 email 按 ASCII 大小写不敏感比较。
- 未公开（延后）：接入 `log`/`blame` 作者显示（acceptance「先只做解析查询，再接入 log/blame」—— 后者为后续）。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::CheckMailmap` → `command::check_mailmap::execute_safe`。
- 源码分层：`src/command/check_mailmap.rs`：`CheckMailmapArgs`（`stdin`/`contacts`）、`MailmapEntry`（`new_name`/`new_email`/`old_name?`/`old_email`）、`load_mailmap_for_repo`（供 `check-mailmap` 与 `cat-file --use-mailmap` 共用，支持 `.mailmap` + `mailmap.blob` + `mailmap.file` 与显式错误传播）、`load_mailmap_from`（供 `shortlog` 同步调用）、`append_mailmap_blob`、`append_mailmap_file`、`parse_mailmap_line`/`resolve`/`parse_contact`/`format_contact`。
- 解析 `.mailmap` 行：按第一/第二个 `<...>` 取 new/old email；first email 前为 new_name，first `>` 与 second `<` 之间为 old_name（可空）；单 email 时 old_email=new_email（按该 email 键控）。
- 解析：`(in_name,in_email)` → 先找 `old_name==Some(in_name) && old_email==in_email`，再找 `old_name==None && old_email==in_email`（email 大小写不敏感）；命中则 name=new_name(非空否则 in_name)、email=new_email；否则原样。
- 输入：check-mailmap --stdin resolves positional contacts before stdin lines；bare email contacts are resolved from arguments and standard input。With --stdin, empty input and no positional contacts exits 0 without output. 仅在未给位置参数且未使用 `--stdin` 时以 `no contacts specified` 退出 128。`parse_contact` 按 ADR-I1042-02 遵循 Git 规则：含 `<` 且其后有 `>` 时取首个 `<` 前去尾空白为名、首个 `<` 到其后首个 `>` 间原样文本为 email；否则名为空、整段原样文本为 email（不 trim），stdin 按 `\n` 切分且空行输出 `<>`，不拒绝任何联系人。
- 底层操作对象：只读工作树 `.mailmap`、对象库 `mailmap.blob`（及裸仓库默认 `HEAD:.mailmap`，受 4 MiB 上限约束）与 `mailmap.file`，并严格传播配置/对象解析/非 blob/读取错误。无对象库/refs/网络写入。

## 实现历史

- 2026-12-07（Wave AF Codex R1）：`check-mailmap` 切换为共用 `load_mailmap_for_repo`，完整支持 `.mailmap` < `mailmap.blob` < `mailmap.file` 优先级与裸仓库隐式 `HEAD:.mailmap`；严格传播 `mailmap.blob`/`mailmap.file` 配置读取错误以及显式 `mailmap.blob` 的解析/非 blob/超限/存储错误（退出 128），并同步 EN/zh-CN/dev/website 文档。
- 2026-12-01（I1042-01 / I1042-02 / #1042）：`--stdin` 模式保留位置参数并优先于 stdin 行输出，带 `--stdin` 空输入退出 0；`parse_contact` 按 ADR-I1042-02 对齐 Git 规则，支持裸 email、空行输出 `<>`、email 不 trim 且不拒绝任何 contact。回归：`check_mailmap_test::check_mailmap_issue1042_*`（12 项）及既有全部用例。
- 2026-06-30（GGT-13 / 1，`grit-gap.md` 阶段 6）：互操作池首个命令；独立 PR。

## 当前状态

- 公开状态：已公开（`Commands::CheckMailmap`）。
- 测试：`tests/command/check_mailmap_test.rs`（解析 commit-email、未匹配格式化、`--stdin`、位置参数+`--stdin`、裸 email 与 Git 规则边界、`mailmap.blob` 优先级与显式无效/非 blob fail-closed、裸仓库默认 `HEAD:.mailmap` 静默回退、`--json`、无参数无 `--stdin` 退出 128、非仓库 128）+ `check_mailmap.rs` 单测（commit-email 映射、name+email 优先、未匹配、注释跳过）。
- 用户文档：`docs/commands/check-mailmap.md`（EN + zh-CN）及 website 同步页。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 集成 | 接入 `log`/`blame` 作者显示 | 延后；当前已接入 `check-mailmap`、`cat-file --use-mailmap` 与 `shortlog`。 |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 接入 log/blame 时复用 `resolve`，不得另写一套 mailmap 解析。
