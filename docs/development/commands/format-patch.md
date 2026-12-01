# `libra format-patch` 开发设计

## 命令实现目标

`libra format-patch` 将提交导出为 mbox 格式的邮件补丁文件。该命令解析 `A..B` 修订范围（空左右侧均默认 `HEAD`，单修订号按 `<spec>..HEAD` 处理），对范围内的每个非合并提交生成一个补丁文件（文件名后缀由 `--suffix` 决定，默认 `.patch`；`--numbered-files` 下改用纯序号并忽略后缀）。除 `--numbered-files` 外，文件名始终带补零序号前缀，不受 `-n`/`-N` 影响。每个文件按 RFC 2822 标准生成 mbox 信封（`From ` 行）、邮件头（`From:`、`Date:`、`Subject:`、`Message-ID` 等）和邮件体（提交正文 + `---` 分隔 + diffstat + unified diff）。输出通过 `-o` 写入目录或通过 `--stdout` 输出到标准输出。

## 对比 Git 与兼容性

- 兼容级别：`partial`。核心补丁导出能力已公开，支持 15+ 参数（含 `--suffix <sfx>`，默认 `.patch`；`--zero-commit`；`--signature`/`--no-signature`；`--signature-file <file>`；`--encode-email-headers`/`--no-encode-email-headers`），merge 提交默认跳过。收件人头 `--to`/`--cc`（可重复，按 git 折叠续行，置于 MIME 头之后，cover letter 同样输出）与 `--no-to`/`--no-cc`（抑制——Libra 无 `format.to`/`format.cc` 配置可重置）已实现。`--from [<ident>]`（改写 `From:` 头为给定身份，无值时用 committer 配置身份；与提交作者不同则将原作者保留为 in-body `From:` 供 `git am` 还原）已实现。`--notes[=<ref>]`（在 `---` 之后、diffstat 之前附加 notes，复用 notes 子系统）已实现。`--attach` / `--inline`（将补丁包成 `multipart/mixed` MIME：log+diffstat 为 `text/plain` part，diff 为 `text/x-patch` part，`Content-Disposition` 分别为 `attachment`/`inline`；boundary 取工具版本，二者互斥）已实现。`--base=<commit>`（记录 `base-commit:` 尾注 + 介于 base 与系列之间各提交的 `prerequisite-patch-id:`，供 `git am --base`）已实现：尾注挂在最后一个补丁上，或在 `--cover-letter` 时挂在 cover letter 上；base 必须是系列的祖先（否则 `base commit should be the ancestor of revision list`，退出 128）；patch-id 复用 git 的 stable 算法（逐行去空白、跳过 `index` 行、忽略 hunk 行号、按文件 SHA 后用逐字节进位加法合并，即 git `flush_one_hunk`，非 XOR），对 text diff 与 `git patch-id --stable` 字节一致（含多文件）；前置补丁跳过 merge 提交；**binary 文件前置补丁不保证字节一致**（见缺口表说明）。`--base=auto`（依赖上游推断 base）暂以用法错误（退出 129）拒绝。未实现的 Git 选项包括 `--interdiff`、`--range-diff`（`--force` 非 Git format-patch 标志）。

### P2-03 邮件输出可靠性闭环

- Revision：`-1 [REV]` 精确导出一个 commit；`--root [REV]` 从指定 tip 遍历至 root。范围解析为零个提交时退出 0，不生成 patch；启用 `--json` 时返回空的 `patches` 列表。仓库没有 commit 或 revision 无法解析时仍报错。`--ignore-if-in-upstream` 用 default stable patch-id 仅对上游可达集合差 `b..a`（自排除侧可达、自包含侧不可达）计算并过滤，全部命中时成功输出空 series。排除侧遍历错误不再被静默吞掉。
- Diff：`log::generate_diff_with_options` 为 format-patch 提供 `--histogram`、真实 `--full-index`、`-U<n>`/`--unified=<n>` 上下文行数及 `--src-prefix`/`--dst-prefix`；`--minimal` 明确复用本就无 deadline、保证 shortest edit script 的 Myers backend。Histogram 通过 `diff::rewrite_unified_diff_histogram` 复用共享 hunk renderer。
- Config：`format.subjectPrefix`、`format.signOff`、`format.outputDirectory`、`format.suffix`、`format.notes` 使用严格 local→global→system cascade，显式 CLI 值短路无关坏默认；`format.notes` 支持多值级联（`true` 启用默认 ref、`false`/空串清空此前累积值、其余值按写入顺序追加 ref）；`--no-signoff` 覆盖 config，`--stdout` 与 `--output` 不读取 output-directory 默认。Signoff identity 同样严格读取 cascaded `user.name`/`user.email`，不吞 config 错误。
- Mail/thread：外部 `--in-reply-to` 与本系列生成的 Message-ID 分离；cover letter 先回复外部 parent，各 patch 再回复 cover，避免重复 Message-ID 与双尖括号。MIME attachment boundary/closing delimiter 已由真实 `git am` 消费测试固定。
- 输出：整套邮件先完整渲染，再创建任何文件；单文件通过 temp+rename atomic write，`--output=<file>` 经 `StreamingAtomicFile` 原子写入单个文件（先校验父目录存在、不自动建父目录、不读取 `format.outputDirectory`、stdout/stderr 为空、`--json` 中所有 `data.patches[].path` 为 `<file>`，失败时清理临时文件且保留原目标，debug 构建在 `LIBRA_TEST=1` 下支持 `LIBRA_TEST_FORMAT_PATCH_FAIL_BEFORE_REPLACE=1` 故障注入点），stdout 复用统一 BrokenPipe policy。`--stdout` 与 `-o`/`--output-directory`、`--stdout` 与 `--output`、`--output` 与 `-o`/`--output-directory` 任意顺序同用均以 `LBR-CLI-002`（退出 129）在任何打开/截断之前拒绝且不写文件；`--stdout` 的 stderr 保持为空（不打印 `<stdout>`）。签名块遵循 Git `print_signature`（文本后按需补换行再加一个尾随空行），`--stdout`/`--output` 仅在相邻补丁邮件之间插入一个分隔空行（封面信与最后一封邮件之后不额外插入；`FPG-54`）。
- 互操作：`compat_format_patch_mail_roundtrip` 的 8 个 L1 场景覆盖 Libra format-patch→Git am（含 `-N` 文件名 glob）、Git format-patch→Libra am、config/CLI precedence、cover/thread、MIME、root/algorithm/full-index/prefix、upstream patch-id suppression。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::FormatPatch` 公开顶层 CLI，`src/command/mod.rs` 导出 `format_patch` 模块；CLI 层在 `src/cli.rs` 把解析后的参数交给 `command::format_patch::execute_safe`，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/format_patch.rs`。参数类型为 `FormatPatchArgs`；错误类型为 `FormatPatchError`（`thiserror::Error` derive），映射到 `CliError` 的 `NotInRepo`、`CliInvalidTarget`、`IoWriteFailed` 等稳定错误码；主要执行函数为 `execute_safe`、`resolve_range_commits`、`format_patch_body`、`format_cover_letter`、`write_patch_file`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；核心流程解析修订范围 → 遍历提交图 → 生成 diff → 格式化 mbox → 写入文件或 stdout。

- 流程图：

```mermaid
flowchart TD
    A["入口与分发<br/>Commands::FormatPatch"] --> B["源码分层<br/>src/command/format_patch.rs"]
    B --> C["参数模型<br/>FormatPatchArgs"]
    C --> D["执行路径<br/>execute_safe"]
    D --> E1["resolve_range_commits<br/>BFS 遍历 + 排除集合"]
    D --> E2["format_patch_body<br/>RFC 2822 mbox 格式化"]
    D --> E3["format_cover_letter<br/>封面信模板"]
    E1 --> F["底层对象<br/>Commit / Tree / Blob"]
    E2 --> F
    E2 --> G["复用<br/>log::generate_diff<br/>log::compute_commit_stat"]
    D --> H["输出与错误<br/>CliResult / PatchRecord"]
    H --> I["副作用边界<br/>只写补丁文件/stdout"]
```

- 底层操作对象：`Commit`（通过 `log::get_reachable_commits` 加载，读取 `id`、`tree_id`、`parent_commit_ids`、`author`、`committer`、`message`）；`Tree` / `Blob`（由 `log::generate_diff` 和 `log::compute_commit_stat` 内部加载）。
- 输出与错误契约：`execute_safe` 支持 `--json` 输出结构化 `PatchRecord[]`；空范围在 JSON 中返回空的 `patches` 列表；`--cover-letter` 写出封面（文件名为 `0000-cover-letter` + 后缀，后缀默认 `.patch` 由 `--suffix` 决定；`--numbered-files` 下为纯 `0`）时，该文件以 `number = 0` 的记录出现在 `PatchRecord[]` 中；`--quiet` 抑制文件路径打印；`--no-pager` 跳过分页器；失败通过 `CliError` / `CliResult` 传播，携带稳定错误码：`RepoNotFound`（`LBR-REPO-001`）、`CliInvalidTarget`（`LBR-CLI-003`，revision 无法解析或仓库没有指向 commit 的 `HEAD`；空范围不报错）、`IoWriteFailed`（`LBR-IO-002`，文件写入失败）。新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：该命令不应修改索引、对象库、refs/HEAD 或 reflog；唯一写入面是补丁文件（后缀默认 `.patch`，可由 `--suffix` 改变；`--numbered-files` 下为纯序号无后缀）或 stdout。

## 实现历史

- 2026-06-20 `3b43f2ca`（`feat(format-patch): add core implementation`）：初始实现，包含 FormatPatchArgs、范围解析、mbox 格式化、CLI 接入。
- 2026-06-20 `cd7696d4`（`docs(format-patch): add user documentation and compatibility entry`）：用户文档和兼容矩阵。
- 2026-06-20 `66e7a339`（`test(format-patch): add integration tests and compat surface guard`）：20 个集成测试和表面守卫。
- 2026-06-20 `945acee8`（`fix(format-patch): fix commit ordering, double-load, and cover letter reroll`）：修复提交排序、重复加载和封面信版本号。
- 2026-06-20 `1c2fd7b1`（`fix(format-patch): handle empty left side in ..B range and --start-number 0`）：修复空 `..` 侧默认值和编号 0 冲突。
- 2026-06-21 `e7e6c07b`（`fix(format-patch): default empty .. sides to HEAD for Git compatibility`）：空左右侧统一默认 `HEAD`。
- 2026-06-21 `574a6588`（`fix(format-patch): always number filenames and use UTF-8 safe slug truncation`）：文件名始终含序号，slug 截断 UTF-8 安全。

## 当前状态

- 公开状态：已公开；模块状态：`src/command/mod.rs` 导出 `format_patch`，`src/cli.rs::Commands::FormatPatch` 负责 CLI 接入。
- 用户文档：`docs/commands/format-patch.md`。
- Synopsis：`libra format-patch [OPTIONS] [revision-range]`。
- 文件名与主题计数：`-n`/`-N` 不改变文件名；`-N` 抑制 commit patch 与 cover-letter Subject 的 `[PATCH n/m]` 计数，`--cover-letter` 默认保留 `[PATCH 0/N]`。计数宽度按显示的最终编号确定，并包含 `--start-number`，例如从 9 开始的两项为 `09/10`，十项系列的 cover letter 为 `00/10`。普通文件名始终带补零序号前缀；`--numbered-files` 仍使用裸序号。依赖旧版 `-N` 无前缀文件名的脚本需自行重命名。
- 主题前缀由 `composed_subject_prefix` 统一组合：`--rfc` 默认前置 `RFC`，`--rfc=<text>` 用文本替代；文本以 `-` 开头时去掉该 `-` 并后置为 `PATCH <text>`；空 `--rfc=` 与空 `--subject-prefix=` 分别取消标记/方括号；重复 `--rfc` 以最后一个为准；cover letter 与补丁共用同一标签。
- 公开参数包括：`[revision-range]`、`-1`、`--root`、`-o, --output-directory <DIR>`、`--output <FILE>`、`--stdout`、`-n, --numbered`、`-N, --no-numbered`、`--start-number <N>`、`--subject-prefix <PREFIX>`、`--cover-letter`、`--thread` / `--no-thread`、`--in-reply-to <MESSAGE_ID>`、`--to <ADDRESS>`、`--cc <ADDRESS>`、`--no-to`、`--no-cc`、`--from [<IDENT>]`、`-v, --reroll-count <N>`、`-s, --signoff`、`--no-signoff`、`--full-index`、`-U<n>`/`--unified=<n>`、`--diff-filter=<FILTER>`、`--full-diff`（无 pathspec 时 no-op）、`--minimal`、`--histogram`、`--ignore-if-in-upstream`、`--src-prefix`、`--dst-prefix`、`--no-stat`、`--keep-subject`、`--suffix <SFX>`、`--zero-commit`、`--signature <SIGNATURE>`、`--no-signature`、`--signature-file <FILE>`、`--encode-email-headers` / `--no-encode-email-headers`、`--numbered-files`、`--notes [<REF>]`、`--attach`、`--inline`。`--signature-file` 在 `execute_safe` 早期读文件并填入 `signature` 槽（与 `--signature` 互斥，trim 尾换行）；`--encode-email-headers` 经 `encode_email_header` 对含非 ASCII 的 `From` 名称与 `Subject` 做整值 RFC 2047 Q 编码（`=?UTF-8?q?...?=`），纯 ASCII 或未开启时原样输出。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | `--attach` / `--inline`（MIME 附件/内联模式） | 已公开：`format_patch_body` 在 `--attach`/`--inline` 下输出 `multipart/mixed`——`Content-Type` 头改为 `multipart/mixed; boundary="------------libra <ver>"`，正文为 “This is a multi-part message in MIME format.” + `text/plain`（log+`---`+notes+diffstat）part + `text/x-patch`（diff，`name=`/`filename=` 取补丁文件名）part + 关闭 boundary；`--attach` 用 `Content-Disposition: attachment`，`--inline` 用 `inline`，二者 clap `conflicts_with` 互斥（违反报 `LBR-CLI-002`/退出 129）。与 git `format-patch --attach` 结构字节对齐（boundary 取版本而非 git 版本串）。带集成测试 `attach_wraps_patch_in_mime_multipart`、`inline_uses_inline_content_disposition`、`attach_and_inline_are_mutually_exclusive`、`no_attach_stays_plain_text`。`--no-attach` 为默认行为，未单列。 |
| ✅ 已实现 | `--suffix <sfx>`（文件名后缀，默认 `.patch`） | 已公开：通过 `patch_filename` 的 `suffix` 参数与 cover-letter 列表统一使用；默认 `.patch` 保持原行为。带集成测试（`suffix_changes_patch_filename_extension`）。 |
| ✅ 已实现 | `--signature <sig>` / `--no-signature`（自定义/省略签名） | 已公开：`push_signature` 统一两处页脚（补丁正文 + cover letter）——`--no-signature` 完全省略 `-- ` 页脚；`--signature <s>` 设置文本；默认仍为 libra 版本号。带集成测试（`signature_controls_patch_footer`）。 |
| ✅ 已实现 | `--signature-file <file>`（从文件读取签名） | 已公开：`execute_safe` 早期读文件内容（trim 尾换行）填入 `signature` 槽，与 `--signature` 互斥，`--no-signature` 仍优先；读失败报 `LBR-IO-001`。带集成测试（`signature_file_sets_the_footer`）。 |
| ✅ 已实现 | `--to` / `--cc` / `--no-to` / `--no-cc`（邮件收件人/抄送头） | 已公开：`--to`/`--cc` 可重复，`resolve_recipients` 应用 `--no-to`/`--no-cc`（Libra 无 `format.to`/`format.cc` 配置，故直接抑制对应头），`fold_addresses` 按 git 以 `,`+4 空格续行折叠多地址，`push_recipient_headers` 在 MIME 头之后注入 `To:`/`Cc:`（每个补丁与 cover letter 都注入，与 git 头序一致）。值仅经 `sanitize_header_value`（剥离控制符防头注入），**不做 RFC2047 编码**——git 即便在 `--encode-email-headers` 下也原样输出收件人地址，已字节级差分验证。带集成测试（`recipient_headers_to_and_cc`，含头序、折叠、抑制、cover letter 与非 ASCII 原样用例）。 |
| ✅ 已实现 | `--from [<ident>]`（覆盖 `From:` 头，作者移入 in-body `From:`） | 已公开：`from: Option<Option<String>>`（`num_args=0..=1`+`require_equals`）。`resolve_from_identity` 解析 `--from=<ident>`（`parse_from_ident` 拆 `Name <email>`）或 `--from` 无值（`resolve_signoff_identity` 取 committer 配置身份）。`format_patch_body` 用该身份生成 `From:` 头（按 `--encode-email-headers` 编码），若 name/email 与提交作者不同，则在头/正文分隔空行后注入 in-body `From: <原作者>`（仅 sanitize，不编码，供 `git am` 还原）。cover letter 的 `From:` 同样用该身份。已与 git 字节级差分验证（differ→in-body、no-arg→committer、same→无 in-body）。带集成测试（`from_header_rewrites_author`）。 |
| ✅ 已实现 | `--base <commit>`（记录基础提交，供 `git am --base` 使用） | 已公开：`build_base_block` 解析 base（拒绝 `--base=auto`，退出 129），校验 base 是系列祖先（`reach(series_parent)` 含 base，否则 `base commit should be the ancestor of revision list` 退出 128），把 `reach(series_parent) \ reach(base)` 按 oldest-first 作为前置补丁，逐个经 `git_patch_id_for_commit`（git stable patch-id：`log::generate_diff` 输出逐行 `strip_whitespace`、跳过 `index` 行、`scan_hunk_header` 仅取行数忽略行号、按文件 `patch_id_digest`(SHA1/SHA256 依 `commit.id.kind()`) 后用逐字节进位加法合并（git `flush_one_hunk`，非 XOR）；与 `git patch-id --stable` 及 `prerequisite-patch-id` 字节一致，含多文件提交）算出 `prerequisite-patch-id`。前置补丁集合按 git 语义跳过 merge 提交（`parent_commit_ids.len() <= 1`）。**已知限制**：text diff 与 `git patch-id --stable` 字节一致；**binary 文件前置补丁**不保证字节一致——Libra 的 diff 渲染器输出裸 `Binary files differ`（git 为 `Binary files a/X and b/X differ`），且 git format-patch 计算 binary 前置 id 走内部路径、与其自身 `git patch-id` 输出都不同（实测 `git diff-tree -p|git patch-id` 与 `format-patch --base` 前置 id 对同一 binary 提交不一致）。邮件补丁系列中的 binary blob 罕见，text 用例（真实场景）已精确。尾注块（空行 + `base-commit:` + 各 `prerequisite-patch-id:`）在签名 `-- ` 之前注入：无 cover letter 时挂最后一个补丁，有 `--cover-letter` 时挂 cover letter。带集成测试 `base_records_base_commit_and_prerequisite_patch_ids`、`base_direct_parent_has_no_prerequisites`、`base_on_non_ancestor_fails`、`base_auto_is_rejected`、`base_with_cover_letter_lands_on_cover`。`--base=auto`（依赖上游推断）暂以用法错误退出 129 拒绝。 |
| 部分实现 | `--interdiff <prev>` / `--range-diff <prev>`（补丁间差异/范围差异） | `--interdiff` 已在 FPG-19/FPG-34 实现渲染并在 FP-10 补齐封面信三态前置条件诊断；`--range-diff` 已解析、执行封面信前置条件诊断，前置条件满足后以 `LBR-UNSUPPORTED-001` 拒绝（输出未实现）。 |
| ✅ 已实现 | `--notes[=<ref>]`（在补丁中附加 notes） | 已公开：`notes: Option<Option<String>>`（`num_args=0..=1`+`require_equals`）。`render_notes_block` 在 `---` 分隔符之后、diffstat 之前，按 git 字节级格式注入：空行 + `Notes:`（默认 ref `refs/notes/commits`）或 `Notes (<short>):`（其他 ref，剥离 `refs/notes/` 前缀）头，note 每行缩进 4 空格（空行亦缩进，与 git 一致，先 trim 尾换行），再补一空行。复用 `internal::notes::{normalize_notes_ref, show}`；无 note（`NotFound`）则整块省略，与 git 一致。带集成测试（`notes_appends_block_after_separator`、`notes_custom_ref_uses_parenthesized_header`）。`--no-notes` 为默认行为，未单列。 |
| ✅ 已实现 | `--encode-email-headers` / `--no-encode-email-headers`（QP 编码非 ASCII 邮件头） | 已公开：`encode_email_header` 对含非 ASCII 的 `From` 名称与 `Subject` 做 RFC 2047 Q 编码（拆分为 ≤75 字符的多个 encoded-word，不跨多字节字符），纯 ASCII 或未开启时原样。默认关闭（Libra 无 `format.encodeEmailHeaders` 配置；git 由该配置决定，未设置时亦关闭）。带集成测试（`encode_email_headers_q_encodes_nonascii_subject`）。 |
| 非 Git flag | `--force`（强制覆盖已有文件） | `--force` 并非 Git format-patch 标志（git 默认即静默覆盖），故不实现；保留此行仅作澄清。 |
| ✅ 已实现 | `--zero-commit`（每个补丁的 `From <hash>` 信封行输出全零 hash） | 已公开：`format_patch_body` 按 `commit.id` 的十六进制长度生成全零串，仅替换信封行（其余补丁内容不变），与 `git format-patch` 一致。带集成测试（`zero_commit_zeroes_the_envelope_hash`）。 |
| ✅ 已实现 | `--numbered-files`（纯序号文件名，不含 slug/后缀） | 已公开：`patch_filename` 在该模式下直接返回 `patch_num.to_string()`（cover letter 为 `0`），忽略 `--suffix`，与 `git format-patch` 一致。带集成测试（`numbered_files_uses_bare_sequence_numbers`）。 |
| 行为差异 | 合并提交默认跳过，无可选 `--diff-merges` 参数 | 当前实现直接在范围解析时过滤掉所有多父提交。 |
| 兼容矩阵 | `COMPATIBILITY.md` 已登记该命令。 | 已纳入用户可见兼容矩阵和矩阵守卫。 |
| CLI 接入 | `src/cli.rs::Commands::FormatPatch` 已公开。 | 已接入 CLI；后续扩展参数时同步文档、矩阵和测试。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。
- 若决定发布该命令，最小闭环是：CLI 变体、`src/command/mod.rs` 导出、dispatch、用户文档、兼容矩阵和测试。

## Blake3 仓库

当 `core.objectformat` 为 `blake3` 时，`--base` 的 prerequisite-patch-id 使用 BLAKE3 摘要（64 位十六进制），而不是 SHA-1 仓所用的 Git stable patch-id 组合器。

### `-k` 的 CLI 冲突检查（FP-03）

在配置填充 `subject_prefix` 前检查显式参数：`-k` 与 `-n`、非空 `--rfc`、显式 `--subject-prefix`（包括空值）互斥，以 `fatal` + `LBR-CLI-002` 退出 129（Git 为 128），且在创建目录、写补丁或 stdout 之前失败。配置 `format.subjectPrefix` 不冲突；`--rfc=` 和 `--rfc --no-rfc` 可与 `-k` 并用。测试 `fp03_*` 分别验证消息、稳定码、退出码、空 stdout、完整文件快照、JSON 与 machine 输出，并核对测试集合。

- 2026-11-23（FP-05 / #529）：补丁正文与 diffstat 改由 `libra diff` 引擎生成（`diff_engine_patch_parts`，经 clap 构造 `DiffArgs` 调 `run_diff_for_service`；根提交保留旧生成器）；默认按 `diff.renames` 检测重命名；`run_diff_for_service` 现在与 CLI 一样应用 `--src-prefix`/`--dst-prefix`。回归：`pure_rename_is_detected_by_default`、`stat_block_matches_libra_diff_stat`、`partial_rename_is_detected_by_default`、`diff_renames_false_disables_detection`、`rename_patch_applies_with_git_am`、`rename_patch_applies_with_libra_am`，以及既有 `format_patch_test` 114/114 与 mail roundtrip 13/13。

- 2026-11-23（FP-06/FP-07 / #529）：新增 `-M[<n>]`/`--find-renames[=<n>]`/`--no-renames`（后者胜出；裸 `-M` 不吞修订参数，`-M<n>` 由 `cli.rs` 预处理为 `--find-renames=<n>`；非法阈值 `fatal: invalid argument to find-renames: '<v>'`，`LBR-CLI-002`/129）与 `--numstat`（提取 `render::format_numstat_output` 供 `diff`/`format-patch` 共用；替换 stat 块并省略 `---`，`-p` 不抑制）。回归：`fp06_*` 14 门、`numstat_*`/`no_stat_with_numstat_keeps_numstat` 5 门。

- 2026-11-25（FPG-22 / #904）：新增 `-U<n>`/`--unified=<n>`：`FormatPatchArgs.unified` 经 `CommitDiffOptions.context_lines` 与 `DiffArgs --unified=<n>` 透传到共享 diff 渲染引擎；默认仍为 3，`CommitDiffOptions::default()` 的 histogram/full_index/prefix 字段不变。回归：`format_patch_test::unified_context_lines`（`-U1`/`--unified=5` 与 Git 黄金 diff 段逐字、两两不同）与 `commit_diff_options_tests::defaults_keep_three_context_lines_and_prefixes`；`format_patch_test` 134/134。

- 2026-11-25（FPG-61 / #904）：新增可见 `--full-diff`：`FormatPatchArgs.full_diff` 仅被接受；由于 Libra `format-patch` 不接受 `-- <path>` pathspec，无 pathspec 时输出与不带该 flag 逐字节相同（Git 同语义）。回归：`format_patch_test::full_diff_accepted_without_pathspec`、`compat_format_patch_flag_surface`（help 必列 `--full-diff`）、`format_patch_test` 135/135、`compat_format_patch_mail_roundtrip`。

- 2026-11-25（FPG-42 / #897）：`format_cover_letter` 仅在系列任一提交的原始对象缓冲（headers+message）含非 ASCII 字节时输出 MIME 头，对齐 Git `make_cover_letter`；全 ASCII 系列不再输出 MIME 头。回归：`format_patch_test::cover_letter_mime_on_demand`（AC1 ASCII、AC2 仅第 2 提交 committer 为 `Cömmitter`）；`format_patch_test` 136/136、`compat_format_patch_mail_roundtrip` 14/14。

- 2026-11-25（FPG-16 / #893）：普通补丁与封面信首行 mbox `From <oid> <date>` 的时间戳统一为 Git 固定 `Mon Sep 17 00:00:00 2001`；补丁使用该提交完整 oid，封面信使用系列末个提交 oid，`--zero-commit` 时按哈希长度补零；补丁 `Date:` 仍取作者时间。回归：`format_patch_test::mbox_envelope_fixed_2001_timestamp`（AC1–AC4：固定信封、zero-commit、封面信、`libra am` 拆分应用）、`compat_format_patch_mail_roundtrip::fixed_envelope_mbox_applies_with_git_am`（AC5）；`format_patch_test` 138/138、`compat_format_patch_mail_roundtrip` 15/15。

- 2026-11-25（FPG-27 / #904）：新增 `--diff-filter=<FILTER>`：父提交路径经 `DiffArgs --diff-filter=<FILTER>` 与 `CommitDiffOptions.diff_filter` 透传到共享 diff 引擎，同时过滤补丁与 diffstat；非法字母由共享引擎以 `LBR-CLI-002` 拒绝且无 stdout；默认 `CommitDiffOptions::default().diff_filter` 为空，log/show/stash 行为不变。回归：`format_patch_test::diff_filter`（AC1–AC3）、`log::tests::commit_diff_options_default_has_no_diff_filter`（AC4）；`format_patch_test` 139/139、`compat_format_patch_mail_roundtrip`/`compat_format_patch_flag_surface` 全绿。

- 2026-11-25（FPG-10 / #889）：`--from=<ident>` 改为严格校验：必须含成对 `<`/`>`（`Name <>` 空邮箱合法），否则 `invalid ident line: <input>` + `LBR-CLI-002`；校验在 revision 解析与空系列判定之前，因此 `--from=foo HEAD..HEAD` 同样失败；裸 `--from` 改用执行时（`GIT_COMMITTER_*` 感知的）提交者身份，而非 `format.from`。回归：`format_patch_test::from_invalid_ident_rejected`（AC1–AC6）；`format_patch_test` 140/140、`compat_format_patch_mail_roundtrip` 15/15。

- 2026-11-25（FPG-31 / #915）：`resolve_format_config` 读取 `format.from`：`true` → 裸 `--from`（执行时提交者身份），`false`/空 → 不改写，其它值 → 作为 ident 行；配置值仅在没有命令行 `--from` 时生效，非法值在配置解析后按 `FPG-10` 的 ident 校验以 `invalid ident line` + `LBR-CLI-002` 拒绝。回归：`format_patch_test::format_from_and_no_from`（AC1–AC4，true/false 与 Git 黄金 `From:` 逐字、ident 原样、非法值稳定码）；`format_patch_test` 141/141、`compat_format_patch_mail_roundtrip` 15/15。

- 2026-11-25（FPG-46 / #915）：新增 `--no-from`（clap `overrides_with`）与 `--from` 互为最后者胜出；`--no-from` 使 `resolve_format_config` 跳过 `format.from`，且与显式 `--from` 一样使配置的非法 ident 值不再校验（`--no-from`/`--from` 覆盖后成功）。回归：`format_patch_test::from_and_no_from_override_config`（AC1–AC7：`--no-from` 对齐 Git 黄金、CLI 覆盖、双向 last-wins、非法配置被覆盖）；`format_patch_test` 142/142、`compat_format_patch_mail_roundtrip` 15/15。

- 2026-11-25（FPG-11 / #890）：实现 `--relative[=<path>]` 与 `diff.relative`（含 `--no-relative` 反向覆盖）。`<path>` 相对仓库根解析；父提交路径通过共享 diff 引擎的 `--relative` 处理（`run_diff_for_service` 现在也执行 relative 前缀剥离），根提交路径在 `CommitDiffOptions.relative` 中过滤并重写。同时修正两处输出字节：diffstat 与 unified diff 之间补空行、`--stdout` 仅在非最后补丁后追加分隔空行，与 Git 逐字一致。移除 `--relative` 的 `Unsupported` 分支与旧测试断言，flag 面新增 `--relative`/`--no-relative`/`--no-from`。回归：`format_patch_test::diff_relative_filters_paths`（AC1–AC6，AC1/AC4/AC5 与 Git 逐字、AC2/AC3/AC6 与 AC1 逐字节）；`format_patch_test` 143/143、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-48 / #890 边界）：`--relative=<prefix>` 的前缀在仓库内不存在时输出空补丁正文；前缀逃逸仓库（`../outside` 或绝对路径）同样按 Git 输出空正文，且不调用 diff 引擎、不写任何文件、不在 stdout/stderr 暴露仓库外绝对路径（内部 `RELATIVE_OUTSIDE` 哨兵）。`---` 分隔符改为仅在确有 notes/diffstat/diff（且非 `--numstat`）时输出。回归：`format_patch_test::relative_outside_and_missing_prefix`（AC1/AC2 与 Git 空正文一致、AC3 仓库外哨兵文件与 mtime 不变、AC4 两个输出流无仓库外绝对路径）；`format_patch_test` 144/144、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-12 / #900、#909）：读取 `format.coverLetter`（`true`/`false`/`auto`，`auto` 在 `commits.len() > 1` 时生成封面信）；新增 `--no-cover-letter` 与 `--cover-letter` 双向 last-wins，命令行覆盖配置；`--commit-list-format` 隐含封面信，但被 `--no-cover-letter` 抑制；`commit-list-format=shortlog` 按 Git 默认识别为作者分组 shortlog（此前被误当作 pretty-format 字面量）。回归：`format_patch_test::format_cover_letter_auto_config`（AC1–AC8，含 modern `[1/1]`、shortlog 列表段与 Git 黄金逐字）；`format_patch_test` 145/145、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-58 / #905）：封面信正文模板对齐 Git `prepare_cover_text`——`*** SUBJECT HERE ***` 仅保留在 `Subject:` 头（`Subject: [PATCH 0/N] *** SUBJECT HERE ***`），正文直接以 `*** BLURB HERE ***` 开头，不再重复标题占位符。回归：`format_patch_test::cover_letter_body_template_matches_git`（AC1 正文以 BLURB 开头且无标题占位符、AC2 Subject 行逐字）；`format_patch_test` 146/146、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-13 / #905）：封面信在 commit list 之后输出系列 diffstat——由唯一边界提交（最旧补丁的父提交）到末个补丁，经共享 `libra diff --stat` 渲染器；`--no-stat`/`-p` 仅影响补丁、封面信仍输出；系列自根提交起（无边界）或边界不唯一时省略；`--root` 与显式有界范围同用时仍输出；diffstat 与签名/`--base` 之间补空行。回归：`format_patch_test::cover_letter_includes_diffstat`（AC1–AC7，含 Git 黄金逐字、重命名系列 stat 与 `libra diff --stat` 逐字节、root/签名/root+范围）；`format_patch_test` 147/147、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-39 / #904 第 1/3/4 项）：核实 `-M`/`--find-renames`/`--no-renames` 双向 last-wins；封面信系列 diffstat 现继承补丁的重命名选项（`--no-renames`/`--find-renames=<score>`），`--no-renames --cover-letter` 正常写出封面信与补丁、diff 段与 Git 禁用重命名一致（hunk 头差异按 `DEFER-FP-01` 忽略；重命名 summary 行按 `DEFER-FPG-03` 不在本卡范围）。回归：`format_patch_test::rename_options_and_cover_inherit`（AC1–AC7，含 `-M` 恢复 rename、`--no-renames` 删除+新增、盘上文件集合与补丁 diff、封面信路径集 `{file => foo}` / `{file, foo}`）；`format_patch_test` 148/148（含 14 个 `fp06_*` 门）、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-62 / #904 第 2 项）：核实 `-o d` 下 `d/0000-cover-letter.patch` 被目录占用时，封面信先于补丁写出且原子写失败，命令以 `LBR-IO-002`/128 退出、stdout 为空，`d/` 不留下任何补丁或临时文件（既有实现已满足，无代码改动）。回归：`format_patch_test::cover_letter_write_failure_leaves_no_partial_output`（AC1 稳定码与路径短语、AC2 全量目录快照前后相同）；`format_patch_test` 149/149、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-63 / #916 前置）：线程头 `Message-ID:`/`In-Reply-To:`/`References:` 从 `Subject:` 之后移到 mbox 信封行之后、`From:` 之前（补丁与封面信一致），与 Git `log_write_email_headers` 头序对齐；仅改位置，未改 Message-ID 取值（由 `FPG-28` 承接）。回归：`format_patch_test::thread_headers_follow_envelope`（AC1 逐封与 Git 头字段名序列逐字一致，含封面外部父邮件与补丁回复头）；`format_patch_test` 150/150、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-28 / #916 第 1 项）：`push_threading_headers` 的 Message-ID 改为系列 ID + 固定 8 位补丁序号（`-p%08d`），封面信仍为 `-cover`，使同系列任意两封的 ID 互不为子串；无封面信时后继补丁的 `In-Reply-To` 指向首补丁的实际 ID（而非裸系列 ID），有封面信时全部指向封面信。仅改取值生成，不改变 `--thread` 默认值（`FPG-23`/`FPG-47`）与 deep 链式结构（`FPG-35`）。回归：`format_patch_test::message_id_no_substring`（AC1 3 封、AC2 12 封两两无子串、AC3 补丁 In-Reply-To 等于封面信 ID、AC4 归一化父索引结构与 Git 一致）；`format_patch_test` 151/151、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-35 / #916）：`--thread` 改为可选值 `shallow`/`deep`（`require_equals`，裸 `--thread` 即 shallow，故 `--thread main` 不会吞掉修订参数）；deep 模式逐封回复前一封，`References` 保持线程根（外部父/封面/首补丁）；`--no-thread --in-reply-to` 为每封邮件添加外部父 `In-Reply-To`/`References` 而不生成 Message-ID。回归：`format_patch_test::thread_shallow_and_deep`（AC1–AC7 归一化线程结构与 Git 逐封一致，外部 ID 保留）；`format_patch_test` 152/152、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-23 / #917 第 1 项）：`--thread` 默认改为关闭（与 Git 一致），无 `--thread`/`--no-thread` 时三补丁系列不输出任何线程头；单独 `--in-reply-to=<id>` 仍为每封邮件添加外部父 `In-Reply-To`/`References`，不生成 Message-ID。`format.thread` 取值（含 false/空值关闭）由 `FPG-47` 承接。回归：`format_patch_test::format_thread_default_off`（AC1 三补丁无头且与 Git 一致、AC2 外部父邮件逐封保留且与 Git 一致）；`format_patch_test` 153/153、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-47 / #917 第 2、3 项）：读取 `format.thread`——`deep`（不区分大小写）为 deep，`shallow`/`true` 为 shallow，`false`/空值关闭；严格单值级联实现本地覆盖全局、同层后写者生效；命令行 `--thread`/`--no-thread` 完全覆盖配置。回归：`format_patch_test::format_thread_config_values`（AC1–AC6，含 true/Shallow/deep、全局 deep+本地 false/空值、同层 `--add deep` 后 `false`，均与 Git 归一化结构一致）；`format_patch_test` 154/154、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-50 / #917 第 4 项、#916 第 2 项）：命令行线程选项按 argv 顺序覆盖 `format.thread`：裸 `--thread`=shallow、`--thread=<style>` 按样式、`--no-thread` 关闭；clap 双向 `overrides_with` 使后出现者覆盖先出现者，且任一 CLI 选项存在时跳过配置。回归：`format_patch_test::thread_cli_overrides_config`（AC1–AC6：deep 配置+裸 `--thread`→shallow、deep+`--no-thread`→无头、shallow+`--thread=deep`、deep+`--thread=shallow`、`--thread=deep --no-thread`→无头、`--no-thread --thread=deep`→deep，均与 Git 归一化结构一致）；`format_patch_test` 155/155、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-14 / #899）：`--commit-list-format` 支持 `%(count)`/`%(total)` 原子（`%(count)` 按总数位宽补零、自 1 起、不受 `--start-number` 影响）与 `log:` 前缀（去前缀后渲染）；识别顺序为 `log:` → `shortlog`/`modern` → 其余必须含 `%`，否则以 `'<fmt>' is not a valid format string` + `LBR-CLI-002` 拒绝（`log:` 后的字面量接受）。`format.commitListFormat`/`full` 仍由 `FPG-49` 承接。回归：`format_patch_test::commit_list_format_git_atoms`（AC1–AC7，含 count/total/组合、log:、非法字面量、10 补丁补零、start-number）；`format_patch_test` 156/156、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-59 / #893 第 3 项）：补丁 `Date:` 头改为作者时间与作者时区（RFC 2822，如 `Thu, 7 Apr 2005 15:13:13 +0800`），不再用提交者时间/UTC；封面信 `Date:` 仍为当前时间。`libra am` 与 `git am` 均保留作者时间与偏移。回归：`format_patch_test::patch_date_uses_author_time_and_zone`（AC1 Date 行与 Git 逐字、AC2 libra am 后 `%at %ai`、AC3 git am 后同样）；`format_patch_test` 157/157、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-64 / #894 第 4 项）：base 区块（`base-commit:`/`prerequisite-patch-id:`）改为只放在第一封邮件——有封面信时在封面信，否则在第一封补丁（Git `print_bases` 只输出一次），不再放在最后一封。回归：`format_patch_test::base_block_rides_on_first_mail`（AC1 无封面时首补丁含区块、次补丁为空；AC2 封面含区块、两补丁为空；按邮件与 Git 黄金逐封比较，独立夹具的 base OID 归一化）；`format_patch_test` 158/158、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-49 / #899 第 3/4 项、#900 第 4 项、#909 第 4 项）：读取 `format.commitListFormat` 作为封面信列表默认格式（命令行 `--commit-list-format` 优先）；仅命令行格式选项隐含封面信，配置不隐含；`full` 按 Git 基线以 `'full' is not a valid format string` + `LBR-CLI-002` 拒绝；`--no-cover-letter` 与 CLI 格式同用成功且不写封面信。回归：`format_patch_test::commit_list_format_config_and_full`（AC1–AC7，含配置 log/atoms、modern、shortlog、CLI 覆盖、配置不隐含封面、no-cover-letter 组合，列表段与 Git 逐字）；`format_patch_test` 159/159、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-15 / #892）：位置参数改为 `Vec<String>`，支持多个修订与 `^<rev>` 排除；单个裸修订仍按 `<rev>..HEAD`，`--root`/`-1`/`-<n>` 保留 newest-first 截断语义；多修订/范围按 Git 修订集合取并集并减去所有排除 tip 的祖先，按拓扑（父先于子）并以提交时间打破平局排序。另为实现 AC4 与 Git 的默认 `format.numbered=auto` 对齐，多补丁系列与带封面信的单补丁默认输出 `[PATCH n/m]`（`-N` 仍可关闭；`format.numbered` 配置/CLI 覆盖仍由 `FPG-01`/`FPG-32` 承接）。回归：`format_patch_test::revision_range_caret_exclusion`（AC1–AC7，含 `^main rebuild-1`、显式范围等价、两个正向修订、内部 `^r1`、单修订与 `a~n..b`）；`format_patch_test` 160/160、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-17 / #894 命令行部分）：实现 `--base=auto`——读取当前分支上游跟踪 ref，对每个正向修订求与上游的 merge base，归约后要求唯一；不一致/歧义/非祖先/base 在修订列表内分别报 `could not find exact merge base`/`base commit should be the ancestor of revision list`/`base commit shouldn't be in revision list`（`LBR-CLI-003`/128）；无上游报 `failed to get upstream`。显式 `--base=<commit>` 与 base 区块位于首封邮件（`FPG-64`）不变。`format.useAutoBase` 仍由 `FPG-43` 承接。回归：`format_patch_test::base_auto_cli`（AC1/AC2 与同源 Git 夹具逐字、AC3 无上游、AC4 criss-cross、AC6 whole-list 祖先、AC7 base 在列表内；AC5 由既有 `base_records_base_commit_and_prerequisite_patch_ids` 保持）；`base_auto_is_rejected` 迁移为新契约；`format_patch_test` 161/161、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-43 / #894 配置部分）：读取 `format.useAutoBase`——`true` 等价 `--base=auto`，`false` 关闭，`whenAble` 在自动基线失败（无上游/歧义/非祖先/在列表内）时静默省略 base 区块；`--no-base` 与显式 `--base` 覆盖配置；本地层覆盖全局层。回归：`format_patch_test::format_use_auto_base`（AC1/AC6 base 区块与同源 Git 逐字，AC2 无上游 true 失败，AC3/AC4 whenAble 静默且 stderr 无额外诊断，AC5 --no-base，AC7 本地 false 覆盖全局 true）；`format_patch_test` 162/162、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-24 / #891、#892 第 4 项）：封面信正文读取 `branch.<name>.description` 替换 `*** BLURB HERE ***`；无修订/单一裸修订取当前分支（`Head`），带范围/`^<rev>`/多修订时取唯一正向修订对应的分支（`Branch::find_branch_result`），多条正向时省略；空描述回退占位符。封面信默认 `From:` 仍由 `FPG-60` 承接，`--cover-from-description` 由 `FPG-25` 承接。回归：`format_patch_test::cover_letter_branch_description`（AC1 当前 topic 描述、AC2 `^main rebuild-1` 选 rebuild 描述且不含 side、AC3 无修订 `-2` 用当前分支，均与 Git 描述段逐字）；`format_patch_test` 163/163、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-60 / #891 默认 `From:`）：未传 `--from`/`format.from` 时封面信 `From:` 改用执行时提交者身份（`create_committer_signature`，`GIT_COMMITTER_*` 优先，其次 `user.name`/`user.email`），不再输出空 `From: `；补丁邮件 `From:` 仍为作者。回归：`format_patch_test::cover_letter_default_from_identity`（AC1 环境身份覆盖、AC2 配置身份且与全部提交作者不同）；`format_patch_test` 164/164、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-25 / #906 CLI 部分）：新增 `--cover-from-description=<default|none|message|subject|auto>`（空格/= 形式均可）；`message`/`default` 全描述入正文，`none` 保留占位符，`subject` 首段空格拼接入标题、余下段落入正文，`auto` 仅在格式化首段字节数 ≤100 时用 subject；非法值无论是否启用封面信均以 `invalid cover from description mode` + `LBR-CLI-002` 拒绝。flap 面加入新 flag。回归：`format_patch_test::cover_from_description`（AC1–AC8，含 Git 三模式逐字、default=message、空格形式、100/120 字节边界、无封面非法值）；`format_patch_test` 165/165、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-33 / #906 配置部分）：严格级联读取 `format.coverFromDescription`，与 CLI 同取值集；配置回调阶段即校验，非法值即使 CLI 合法/无封面信也以 `invalid cover from description mode` + `LBR-CLI-003` 拒绝；合法配置作为默认模式，CLI `--cover-from-description` 覆盖。回归：`format_patch_test::format_cover_from_description_config`（AC1–AC8：subject/default/auto/none/message 与 CLI 逐字节、auto 阈值走 subject、CLI none 覆盖配置 subject、无封面非法配置、合法 CLI 不掩盖非法配置）；`format_patch_test` 166/166、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-18 / #895）：`--attach`/`--inline` 升级为可选值（`require_equals`）：`--attach=<BOUNDARY>`/`--inline=<BOUNDARY>` 生成 `------------<BOUNDARY>` 的 multipart，无值沿用 `------------libra <version>`；空格形式按 Git 作为修订参数（`--attach HEAD~1`）。`--base` trailer 仍在附件部分内、终止分隔行之前；封面信保持非 multipart。`format.attach`/`--no-attach` 由 `FPG-38` 承接。回归：`format_patch_test::attach_custom_boundary`（AC1–AC7，含 boundary、inline disposition、base 与终止行、封面非 multipart、空格修订）；`format_patch_test` 167/167、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-38 / #912）：读取 `format.attach`——非空值（含字面 `true`）作为 boundary，空值关闭 multipart；严格级联使本地空值覆盖全局值；新增 `--no-attach` 覆盖配置及 `--attach`/`--inline`。无值配置形式仍未排期。回归：`format_patch_test::format_attach_config`（AC1 true 字面 boundary、AC2 自定义 boundary、AC3 空值关闭、AC4 全局有值+本地空值、AC5 --no-attach）；`format_patch_test` 168/168、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过（含新 flag）。

- 2026-11-25（FPG-19 / #898 多补丁部分）：新增 `--interdiff=<REV>`（空格形式亦可），在封面信 diffstat 之后输出 `Interdiff against v<n-1>:`（无 `-v` 为 `Interdiff:`）及 `<REV>` 树与末个补丁树的统一 diff；多补丁系列未显式关闭封面信时隐含封面信；非法 revision 以 `LBR-CLI-003` 拒绝。flag 面加入 `--interdiff`。单补单位置仍由 `FPG-34` 承接。回归：`format_patch_test::interdiff_multi_patch_cover_letter`（AC1–AC5 封面 diffstat 后段与同源 Git 逐字、AC6 非法 revision）；`format_patch_test` 169/169、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过（含新 flag）。

- 2026-11-25（FPG-34 / #898 单补丁部分）：单补丁无封面信时 `--interdiff` 区块置于补丁 diff 之后、签名 `-- ` 之前：先空行，再标题（`Interdiff:` 或整数 `-v` 的 `Interdiff against v<n-1>:`），diff 每行缩进两空格；有封面信时只出现在封面信、补丁不重复。单补丁不再隐含封面信（仅多补丁隐含）。回归：`format_patch_test::interdiff_single_patch_placement`（AC1–AC5：补丁 diff 段与同源 Git 逐字、--no-cover-letter、config false、封面区块、补丁无重复）；`format_patch_test` 170/170、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-20 / #901 第 1、3、4 项）：`--reroll-count` 为输出文件名加 `v<val>-` 前缀（含封面信 `v4-0000-cover-letter.patch`），与 `Subject:` 的 `[PATCH v4 n/m]` 版本一致；文件输出同样携带完整 interdiff 区块。回归：`format_patch_test::reroll_filename_prefix`（AC1–AC6：v4 文件名、封面/补丁 Subject 版本、文件输出 interdiff 与同源 Git 逐字）；`format_patch_test` 171/171、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-45 / #901 第 2 项）：非 `--stdout`/`--json`/全局 `--quiet` 时把生成文件路径逐行写到 stdout（此前写 stderr）：绝对 `-o` 打印绝对路径、相对 `-o` 打印相对 cwd 路径、无 `-o` 只打印文件名；`--quiet`/`--json` 抑制。回归：`format_patch_test::generated_paths_on_stdout`（AC1–AC6：相对/绝对/裸文件名、stderr 无路径、quiet、JSON-only）；`format_patch_test` 172/172、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-26 / #903 第 1–3 项）：`reroll_count` 改为字符串，按 Git 清洗文件名前缀（字母数字保留、连续点为一个点、其它连续字符为一个 `-`、去掉尾部点/横线后追加 `-`），故 `4.4`→`v4.4-`、`4rev2`→`v4rev2-`、`4---..././../--1/.2//`→`v4-.-.-.-1-.2-` 且始终写输出目录；`Subject:` 原样字符串与 interdiff 标题由 `FPG-52` 承接。回归：`format_patch_test::reroll_non_integer`（AC1–AC3：4.4 封面集合、4rev2、异常值文件名集合与 Git 逐项相等）；`format_patch_test` 173/173、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-52 / #903 第 2、4 项）：核实 `Subject:` 使用命令行 reroll 原样字符串（不清洗/不补零），非整数版本的 interdiff 标题为通用 `Interdiff:`（不递减）；文件名前缀仍按 FPG-26 清洗。回归：`format_patch_test::reroll_non_integer_subjects`（AC1 异常值原样 Subject、AC2 v4rev2、AC3 v2.2 Interdiff、AC4–AC6 v4.4 封面/两补丁 Subject）；`format_patch_test` 174/174、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-21 / #908）：文件名 slug 改为 Git `format_sanitized_subject`：保留大小写，仅保留 ASCII 字母数字与 `.`/`_`，连续点压缩、其它连续字符转单个 `-`，去掉首尾分隔与尾部 `.`/`-`，非 ASCII 丢弃；长度上限仍为既有实现（`FPG-40` 承接）。回归：`format_patch_test::filename_git_sanitized_slug`（AC1–AC5：Side changes #1、Mixed CASE、ALL CAPS、README..md/v1.2_x、café，均与同源 Git 文件名逐字）；`format_patch_test` 175/175、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-25（FPG-40 / #910）：移除 slug 的 52 字符硬截断，改为整文件名默认 64 字节预算（含编号、slug、后缀与 `vN-` 前缀）；`--filename-max-length` 与 `format.filenameMaxLength` 按 Git 规则截断整个文件名，显式 flag 优先。回归：`format_patch_test::filename_max_length_git_parity`（AC1–AC8：100/default/64/15/25/35 与 Git 文件名逐字、配置 40 等于 CLI、`-v4` 前缀计入预算）；`format_patch_test` 176/176、`compat_format_patch_mail_roundtrip` 15/15、`compat_format_patch_flag_surface` 通过。

- 2026-11-30（FP-08 / #529）：新增 `--output=<file>` 单文件输出，将与 `--stdout` 相同的字节流经 `StreamingAtomicFile` 原子写入目标文件（先校验父目录存在、不自动创建父目录、绕过 `format.outputDirectory`、相对 cwd 解析、stdout/stderr 为空、`--json` 的 `data.patches[].path` 均为 `<file>`），与 `--stdout`、`-o`/`--output-directory` 双向互斥（`LBR-CLI-002`/129，先于打开/截断），目标父目录缺失或目标为目录时以 `LBR-IO-002`/128 拒绝并清理临时文件；debug+`LIBRA_TEST=1` 支持 `LIBRA_TEST_FORMAT_PATCH_FAIL_BEFORE_REPLACE=1` 故障注入点。回归：`fp08_*` 84 门与 `fp08_gate_set`（84/84）通过、`compat_format_patch_flag_surface` 纳入 `--output`。

- 2026-11-30（FPG-03 / #882）：`resolve_range_commits` 中 `--ignore-if-in-upstream` 改为仅对上游可达集合差 `b..a`（`exclude_reachable \ include_reachable`）计算 patch-id，避免 merge base 之前加入又撤销的提交误删 topic 重新引入的变更。回归：`format_patch_test::ignore_if_in_upstream_tag_t4014_4`（AC1 t4014#4 带 tag `v2..v1`、AC3 撤销后重新引入与上游重复对照 Git 黄金 `Subject:` 序列、AC4 无 tag 全唯一范围）与 `compat_format_patch_mail_roundtrip::ignore_if_in_upstream_suppresses_patch_equivalent_commits`（AC2）。

- 2026-11-30（FP-10 / #529）：完善封面信三态（`Unspecified` / `Enabled` / `Disabled`）及 `--interdiff` / `--range-diff` 前置条件诊断：显式禁用（`--no-cover-letter` 或 `format.coverLetter=false/no/off/0`）叠加多补丁 `--interdiff`/`--range-diff` 在任何写入前以 `LBR-CLI-002`/129 拒绝（`--interdiff requires --cover-letter or single patch` / `--range-diff requires --cover-letter or single patch`）；新增 `--range-diff=<REV>` 解析，前置条件满足时以 `LBR-UNSUPPORTED-001`/128 + `#898` 提示拒绝；保留 `FPG-19`/`FPG-34` 已交付的 `--interdiff` 实际渲染。回归：`fp10_*`（39 门，含 7 成功门、21 U 型拒绝门、8 `--range-diff` X 型拒绝门、3 `--interdiff` 实际渲染成功门）与 `compat_format_patch_flag_surface`（新增 `--no-cover-letter`/`--range-diff`）。

- 2026-11-30（FP-11 / #529、#881）：在 `format_patch.rs` 新增私有 `resolve_committer_identity` 替换 `resolve_signoff_identity`，供裸 `--from`、cover letter 默认 `From:` 与 `--signoff` 共用（ADR-FP-07）：姓名按 `GIT_COMMITTER_NAME`（为空即报 `empty ident name (for <email>) not allowed`）→ `user.name`，邮箱按 `GIT_COMMITTER_EMAIL`（为空输出 `<>`）→ `user.email` → 非 `user.useConfigOnly` 下的 `EMAIL`（`useConfigOnly=true` 时报 `no email was given and auto-detection is disabled`），忽略 `GIT_AUTHOR_*`，不做系统身份自动探测；三类失败均按 F 型映射为 `CliError::fatal` + `LBR-CLI-003`（无 hint）。回归：`fp11_*` 29 门（8 成功 + 21 F 型拒绝）与 `fp11_gate_set`（29/29）及 `zero_hits "fn resolve_signoff_identity"`。

- 2026-11-30（FPG-04 / #883）：在 `crates/libra-core/src/internal/config.rs` 新增 `read_cascaded_config_values_strict`（按 `system → global → local`、同层保留写入顺序返回多值键；系统层读失败跳过，全局/本地层严格报错并带键名）；`format_patch.rs` 读取多值 `format.headers` 插入每封邮件头区，同名 `To:`/`Cc:` 按 Git 折叠为逗号加 4 空格续行，统一移除 CR/LF 及控制字符防头注入并保留普通连续空格（有意差异于 Git 原样输出）。回归：`internal::config::tests::{cascaded_values_strict_preserves_layer_order,cascaded_values_strict_reports_read_failure}` 与 `format_patch_test::format_headers_and_add_header`。
- 2026-12-01（FPG-01 / #896 默认编号）：核实并锁定默认 `format.numbered=auto` 编号语义：未传 `-n`/`-N` 时多补丁系列（`total > 1`）与带 `--cover-letter` 的单补丁自动输出 `[PATCH n/m]`，单补丁与 `--start-number 3 -1` 保持 `[PATCH]`，`-N` 关闭编号。回归：`format_patch_test::default_numbering_auto`（AC1–AC5）。
- 2026-12-01（FPG-44 / #883 第 6/6b/7 项）：在 `FormatPatchArgs` 新增有序扁平参数 `HeaderCliArgs`（`--add-header` / `--no-add-header` / `--to` / `--no-to` / `--cc` / `--no-cc`），按命令行出现位置重放：`--no-add-header` 清空此前累积的 `format.headers`、`--add-header`、`--to`、`--cc`，其后重新添加生效；`format.headers` 与 `--add-header`/`--cc` 的 `Cc:` 按 Git 合并折叠；值经 `strip_header_control_chars` 防 CRLF 注入。回归：`format_patch_test::add_header_and_no_add_header`（AC1–AC8）及 `compat_format_patch_flag_surface`（新增 `--add-header`/`--no-add-header`）。
- 2026-12-01（FPG-05 / #884 命令行部分）：在 `FormatPatchArgs` 新增有序扁平参数 `NotesCliArgs`（可重复 `--notes[=<REF>]` 与 `--no-notes`），按命令行出现顺序求值：`--no-notes` 清空此前累积 ref，重复 `--notes=<ref>` 按首次出现顺序去重并依序渲染多个 notes 区块。回归：`format_patch_test::no_notes_and_ordering`（AC1–AC5）及 `compat_format_patch_flag_surface`（新增 `--notes`/`--no-notes`）。
- 2026-12-01（FPG-32 / FPG-56 / #896 配置部分）：`resolve_format_config` 经 `read_format_config_values("format.numbered")` 按 Git 顺序（`system → global → local`，同层保留写入顺序）逐条处理全部 `format.numbered` 配置值（`true`/`false`/`auto` 及 Git 布尔别名）：`auto` 置 `auto_number` 不清除先前 `true`，布尔值置 `numbered` 并令 `auto_number = auto_number && numbered`；非法值先于 CLI 覆盖校验并以 `LBR-CLI-003` 拒绝；CLI `-n`/`-N` 覆盖合法配置，`-k` 复位仅由配置置位的编号；`false` 同时关闭封面信触发的编号。回归：`format_patch_test::format_numbered_config`（FPG-32 AC1–AC8）与 `format_patch_test::format_numbered_config_layers`（FPG-56 AC1–AC8）。
- 2026-12-01（FPG-02 / #881 身份成功路径切片）：核实 `resolve_committer_identity`（`529 FP-11` ADR-FP-07）对 `GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL` 优先于 `user.name`/`user.email`、未开启 `user.useConfigOnly` 时回退 `EMAIL`、空 `GIT_COMMITTER_EMAIL=""` 输出 `<>` 不回退配置、以及 `user.useConfigOnly=true` 下 `GIT_COMMITTER_EMAIL` 仍优先生效的 6 项成功路径契约。回归：`format_patch_test::signoff_git_committer_env_precedence`（AC1–AC6）。
- 2026-12-01（FPG-37 / FPG-57 / #883、#914）：在 `crates/libra-core/src/internal/config.rs` 新增多键级联读取 `read_cascaded_config_entries_strict`（`system → global → local`，同层按自增 id 保留跨键写入顺序）；`format_patch.rs` 统一读取 `format.headers`、`format.to`、`format.cc`（`format.headers` 按 Git `add_header` 不区分大小写匹配 `to: `/`cc: ` 并按 `strip_header_control_chars` 清洗；`format.to`/`format.cc`/`--to`/`--cc` 按 `sanitize_header_value` 清洗防 CRLF 注入），与命令行 `--add-header`/`--no-add-header`/`--to`/`--no-to`/`--cc`/`--no-cc` 共享统一累积列表并按出现顺序求值，非收件人附加头先于折叠后的 `To:`/`Cc:` 输出至每封补丁与封面信。回归：`internal::config::tests::{cascaded_entries_strict_preserves_multi_key_write_and_layer_order,cascaded_entries_strict_reports_read_failure}`、`format_patch_test::format_to_cc_and_no_to_ordering`（FPG-37 AC1–AC8）、`format_patch_test::recipient_lists_unify_like_git`（FPG-57 AC1–AC8）。
- 2026-12-01（FPG-36 / FPG-41 / #884）：`resolve_format_config` 通过 `read_format_config_values("format.notes")` 按 `system → global → local` 级联顺序把 `format.notes` 事件前置到 `NotesCliArgs.events` 之前，与命令行 `--notes[=<REF>]`/`--no-notes` 共用 `resolve_notes_refs` 顺序求值：`format.notes` 真值启用默认 ref、假值/空串或命令行 `--no-notes` 清空此前累积 ref、其余值及后续 `--notes[=<REF>]` 合并追加（默认 ref 置首、具名 ref 保持首次出现顺序并去重）。回归：`format_patch_test::format_notes_config`（FPG-36 AC1–AC5）与 `format_patch_test::format_notes_cli_interaction`（FPG-41 AC1–AC8）。
- 2026-12-01（FPG-06 / #885）：`push_signature` 默认签名改带产品前缀 `libra <version>`（与 `libra --version` 首行 / `libra -V` 一致）；`resolve_format_config` 经严格级联读取 `format.signature`（空串禁用签名页脚，CLI `--signature`/`--signature-file`/`--no-signature` 覆盖配置）；`--signature-file` 改为原样保留文件内容（移除 `trim_end_matches('\n')`，与 Git `print_signature` 一致）。回归：`format_patch_test::format_signature_config_and_prefix`（AC1–AC7）与修订后的 `signature_controls_patch_footer`。

format-patch signoff identity failures exit LBR-CLI-003.
