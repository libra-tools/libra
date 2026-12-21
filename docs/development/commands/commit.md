# `libra commit` 开发设计

## Change genealogy (CH-04)

`commit` records its result through the ChangeRevisionBuilder sidecar. The
normal path creates a new stable Change ID; `--amend` keeps the logical Change
ID and records an `amend` predecessor edge. Change IDs are never written into
Git commit headers. AI causal metadata references the stable operation ID and
Change ID through the redacted `ai_operation_link` projection, not the commit
OID.

## 命令实现目标

CX-23 的 `agent.commit_trailer` 默认关闭。配置不可读时关闭关联并给出警告，
避免阻断其它配置仍有效的普通提交；可读取的无效值拒绝提交。
显式 true 时，`commit-msg` hook
完成后冻结当前 repo/worktree 的已提交 checkpoint 会话（最多 64），在签名前
去重注入 `Libra-Agent-Session` trailer，ref 成功后在同一 SQLite 事务内重验会话作用域与 workspace lease，再写本地
DAO 关联。amend 从被替换提交继承仍授权的会话链接。
`--no-agent-trailer` 省略本次自动 trailer 但保留关联；dry-run 无关联写。
CX-27 对无 trailer 提交在 `with_reflog` 的 writer transaction 内先校验 tombstone、
scope 和 lease，再追加 checksummed prepared intent 到
`.libra/agent-commit-links.v1` 并执行 `sync_data`（Unix 首次创建另同步目录；
Windows 采用 write-through 原子移动持久化首次目录项），
最后才移动 ref。ref 失败可留下 prepared intent；ref 成功后 DAO 失败告警并
保留 intent，成功则在写锁内追加 linked stage。日志上限 10 MiB，拒绝
symlink；坏尾只保留完整校验记录，校验和有效但 schema/version 未知时拒绝
截断或覆盖。擦除先提交 tombstone，再持相同写锁压缩
journal 并同步目录；失败报告 partial，重试擦除可清理。CX-20 的只读 doctor
以 `--commit-link-page` 每页检查最多 100 个从当前 worktree HEAD 可达的提交；显式 `doctor --repair`
重验当前 scope、lease、tombstone 和 committed checkpoint 后补关联；
`session show --commit-page` 每页反查最多 64 个关联。空证据也标 unknown，
不把当前日志当已自动恢复。损坏或无法回收的满日志只有显式
`doctor --repair --reset-commit-link-journal` 才原子清空；它会丢弃其中剩余
无 trailer 的本地恢复证据，不删除 checkpoint。Cloud refs-only metadata
不备份本地关联或 journal。

`libra commit` 的目标是把索引快照记录为新提交，并处理消息来源、作者/提交者、vault 签名、`.libra/hooks` commit 生命周期、结构化输出和兼容拒绝。P1-10 支持 `pre-commit`、`prepare-commit-msg`、`commit-msg`、`post-rewrite` 与 `post-commit`；Git hooks bridge（`.git/hooks` / `core.hooksPath`）仍按 [`_compatibility.md` D3](_compatibility.md#d3git-hooks-bridge-作为核心特性) 拒绝。常用 Git commit 表面已经覆盖：消息/模板/复用、amend、auto-stage、author/date/env、cleanup、dry-run/porcelain、trailers、编辑器、verbose diff 与稳定错误码。编辑器模板默认含注释化 status；`commit.status=false` 可关闭，`--status`/`--no-status` 显式覆盖，且仅在 cleanup 会剥离注释时注入。`commit.cleanup`/`commit.verbose` 提供既有 local→global 默认；`commit.gpgSign` 提供签名默认值，显式 `-S`/`--gpg-sign` 强制 vault 签名，`--no-gpg-sign` 强制跳过，最后一个 CLI 签名标志生效。

## 对比 Git 与兼容性

- 兼容级别：`partial`。

- 当前矩阵承诺常用 Git commit 子集已支持；`commit.status` 按严格 local→global→system 级联读取，未设置默认 true，`--status`/`--no-status` last-wins 并短路覆盖。`--date`、Git 身份/日期环境变量、cleanup、dry-run/porcelain、fixup/squash、消息复用、trailers、reset-author、编辑器/verbose、template 与 vault 签名配置也已补齐。新增语义必须同步矩阵、用户文档和测试。
- `--amend` 作者归属与 Git 对齐：默认**保留**被修订提交的原作者（name/email/authored date）；`--author <AUTHOR>` 只替换姓名/邮箱并保留原 author 日期与时区，只有显式 `--date`、`--reset-author` 或 `-C/-c` 来源作者才会改写对应 author 字段；committer 始终取当前身份。此前 `--amend` 会静默把作者改成当前身份、使 `--reset-author` 沦为空操作，已修正（见 `src/command/commit.rs` amend 分支）。
- `--amend --no-edit` 的 clean amend 行为与 Git 对齐：即使 tree、父列表、作者和消息都未变化，也必须生成替换提交并刷新 committer date，避免脚本看到成功摘要但 `HEAD` 未改变。实现点是 `refresh_noop_amend_committer_timestamp`：当新提交除 committer timestamp 外会复用父提交内容，且新 timestamp 不大于父提交时，将 committer timestamp 推进到父提交之后。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/commit.rs`。参数/子命令类型包括：`CommitArgs`；输出、错误或状态类型包括：`CommitError`、`CommitOutput`；主要执行函数包括：`run_commit`、`execute`、`execute_safe`。
- 源码意图：源码模块注释说明该命令会收集暂存变更、构建 tree/commit 对象、校验提交消息和签名，并更新 HEAD/refs。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；核心领域逻辑集中在 `run_commit`；索引路径会加载、比较、刷新或保存 `.libra/index`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/commit.rs"]
    B --> C["参数模型<br/>CommitArgs"]
    C --> D["执行路径<br/>run_commit / execute / execute_safe"]
    D --> E["底层对象<br/>IndexEntry / Index / .libra/index / Blob"]
    D --> F["输出与错误<br/>CommitError / CommitOutput"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`IndexEntry`（索引条目，承载路径、mode、object id 和 stat 元数据）；`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`TreeItem` / `TreeItemMode`（tree 中的路径项和 mode）；`Tree`（由索引或对象遍历生成的目录树对象）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`ReflogContext` / `with_reflog`（SQLite reflog 写入和动作记录）；`ClientStorage`（本地/分层对象存储读写入口）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。P0-09 起，commit 在计算 staged changes 和写 tree/commit 前调用 `tree_plumbing::validate_index_objects`，缺失或类型不匹配的 blob/tree index 对象返回 `LBR-REPO-002`，且不得移动 `HEAD`。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。
- external conclusion of a stopped sequence item by commit（#477 HF-29，ADR-HF-03 第 2、4、5 条）：非 `--dry-run` 的 `commit` 在 HEAD 更新成功后复用 HF-01 的 `conclude_stopped_cherry_pick` / `conclude_stopped_revert`。快照取自写入之前，因此提交完成后才开始的序列不会被收尾。待办为空时清除状态，否则写入 `stop_concluded`。收尾失败不回滚提交，只追加 warning（exit 0）。`--dry-run` / `--porcelain` 不读不写序列状态。
- commit 结束进行中的 merge（#477 HF-27，ADR-HF-21）：非 `--dry-run` 的 `commit` 在 merge 进行中时父提交为 HEAD 加 `MergeState` 记录的对方提交（`merge::merge_commit_parents`），消息默认取 `merge::merge_commit_message`（冲突态附 `# Conflicts:` 段；`--no-edit` 用 `CleanupMode::Verbatim` 保留注释，编辑器模式剥离；`-m`/`-F` 覆盖）。HEAD 更新后经 `merge::conclude_merge_after_commit` 清除 `merge-state.json` 再应用持有的 autostash。merge 进行中 `--amend` 映射 `CommitError::AmendDuringMerge`（128 / `LBR-REPO-003`）。`--dry-run` 设 `dry_run_preview`，不打印伪 hash、不写状态。`merge --squash` 写入 `.libra/SQUASH_MSG`，随后 `commit` 单父预填该消息并在成功后 `clear_squash_message`。部分提交保持 129。
- NothingToCommit 分型（#477 HF-05，ADR-HF-06）：空暂存区按 `status::changes_to_be_staged_split_safe` 分成三种拒绝——干净工作树 `nothing to commit, working tree clean`；仅未跟踪 `nothing added to commit but untracked files present (use "libra add" to track)`；有未暂存已跟踪改动 `no changes added to commit (use "libra add" and/or "libra commit -a")`（未暂存优先于仅未跟踪）。`-s` 不改变拒绝。从未跟踪过文件仍是 `NothingToCommitNoTracked`。**#497（v0.27.x）：** 空消息检查按 Git `message_is_empty`：仅空行与 `Signed-off-by:` trailer 视为空；`--cleanup=verbatim` 下仅真正空缓冲区视为空。空索引只有在「相对 `HEAD` 也无要提交的变更」时才被判为 `NothingToCommitNoTracked`（`create/copy files`）；删除最后一个被跟踪文件使索引变空，但 `changes_to_be_committed_safe` 仍返回删除型 `deleted` 变更，因此 `commit -a` / `add -A && commit` 会真正提交删除，不再误报 `nothing to commit`。判定顺序改为先计算相对 `HEAD` 的暂存变更再分类（见 `src/command/commit.rs` 的 `tracked_entries.is_empty() && staged_changes.is_empty()` 门）。消息清理后先判空消息（纯注释 `-t` 模板 → `EmptyMessage`），再判模板未编辑（`TemplateUnedited`）。退出码 128 / `LBR-REPO-003` 与 JSON `error_code` 不变。
- 提交摘要（#776 CS-18a）：author 的姓名或邮箱与 committer 不同时，人类输出在 `[branch hash] subject` 后、文件统计前打印 ` Author: Name <email>`；`--json`/`--quiet` 不输出，JSON 不新增字段。
- `--signoff` 去重（#765 CS-12）：仅当消息最后一个 trailer 行已是当前提交者的 `Signed-off-by` 时不追加；否则经 `append_signoff` 加入现有 trailer 块，保持无多余空行。A 组 63/65，两项失败为既有 cloud 队列与 merge 冲突退出码测试。
- `--reset-author` 校验（#779 CS-18b）：仅允许与 `-C`/`-c`/`--amend` 或活动 cherry-pick 联用；与 `--author` 同用以 `LBR-CLI-002` 拒绝。cherry-pick 冲突状态下 `commit`（含 `--no-edit`）预填 `current_oid` 的消息，使 `--reset-author --no-edit` 可收尾。
- 提交摘要日期（#771 CS-18c）：`--date` 或 `-C`/`-c`/`--amend` 复用作者且未传 `--reset-author` 时，打印 ` Date: Sat Jan 2 03:04:05 2010 +0530`（作者时区，不转 UTC）；普通提交与 `--reset-author` 不打印。cherry-pick 冲突续提的日期行按 `DEFER-CS-07` 保持差异。
- `--allow-empty-message`（#477 HF-06，ADR-HF-07）：在空消息检查与模板未编辑检查之前短路，两者都绕过；不隐含 `--allow-empty`。`persist_and_run_commit_msg_hook` 对空文件同样放行，但 hook 自身仍可拒绝。
- Hook 边界：共享 `internal::repo_hooks` 解析 canonical 名称、复制到私有执行位置并经 required workspace-write/禁网 sandbox 运行。hook 子进程清空调用方环境，仅保留进程/locale allowlist 与 Libra hook/temp 变量，避免把 API token 等 secret 交给仓库代码。`.libra` 默认只读，仅 `prepare-commit-msg`/`commit-msg` 可写 worktree 私有 `COMMIT_EDITMSG`；blocking hook 在对象/ref 更新前失败，`post-commit`/`post-rewrite` 在成功后 advisory 运行。quiet/JSON/machine 不重放 hook 输出。

## 实现历史

- 2026-07-14（plan-20260708 P1-10）：commit hook 顺序收敛为 `pre-commit` → `prepare-commit-msg` → editor/trailers → `commit-msg` → object/ref update → `post-commit` → amend `post-rewrite`；`--no-verify` 跳过全部仓库 hook，`--disable-pre` 只跳过首项。消息 hook 通过原子 `.libra/COMMIT_EDITMSG` round-trip 修改消息；post hooks 失败不回滚已完成提交。回归 target：`compat_libra_hooks_lifecycle`。
- 2026-07-12（plan-20260708 P1-05）：`run_commit` 在 auto-stage、hook、对象与 ref 写入前解析 `commit.status`；严格 local→global→system 级联，未设置默认 true，Git 布尔解析，`--status`/`--no-status` 短路覆盖。无效值 `LBR-CLI-002`、读取失败 `LBR-IO-001`。回归 target：`compat_config_defaults_semantics`。
- 2026-07-10（plan-20260708 P1-05b）：`run_commit` 在 auto-stage、hook、对象与 ref 写入前严格读取 `commit.gpgSign`。`true` 强制使用仓库 vault key 签名，`false` 禁用签名，未配置时继承 `vault.signing`；`--no-gpg-sign` 优先级最高。无效值 `LBR-CLI-002`、读取失败 `LBR-IO-001`。回归 target：`compat_config_history_defaults`。

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2025-10-02 `e45fc0f7`（`feat: add option -F/--file for commit command (#10)`）：基础实现节点：add option -F/--file for commit command (#10)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-07 `d399c043`（`feat: support show-ref dereference and commit trailers`）：功能演进：support show-ref dereference and commit trailers；该节点扩展了当前命令可用的参数或行为。
- 2026-06-05 `d68e5d66`（`feat(commit): support autosquash and dry-run porcelain modes`）：功能演进：support autosquash and dry-run porcelain modes；当前 `CommitArgs` 含 `--dry-run` 与 `--porcelain`（would-be-committed 状态的 porcelain v1 机器输出，隐含 dry-run，复用 `status::output_porcelain`）；autosquash 也在实现中。
- 2026-06-07 `f2c67a80`（`fix(commit): close compatibility plan gaps`）：实现修正：close compatibility plan gaps；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-06-19（PR-15）：实现 `-e/--edit` 与 `-v/--verbose`。新增共享编辑器模块 `src/command/editor.rs`（`resolve_editor` 返回 Option，解析序 `$GIT_EDITOR`→`core.editor`→`$VISUAL`→`$EDITOR`；`edit_message` 接收已解析 editor 串 + `abort_on_failure`），cherry-pick 复用其启动逻辑（保留自身 precedence）。`resolve_commit_message` 重构为 `resolve_final_message(args, output, parent_ids)`：拼装 base（fixup/squash/-C/-c/-m/-F），`needs_editor = edit || reedit || (无 base && !no_edit)`，显式 editor 即使非 TTY 也运行、`vi` 兜底需 TTY；`-v` 经 `build_verbose_template` 注入 staged diff（`diff::staged_diff_text`，`DiffError` 升 `pub(crate)`）并强制 `Scissors` cleanup。`cleanup_commit_message` 的 `Scissors` 谓词扩展为接受可选 `#` 前缀。CLI：`message`/`file` 改为可选、`no_edit` 去掉 `requires=amend`/`conflicts message`、`edit` 与 `no_edit` 互斥。新增 `CommitError::EditorFailed`（复用 `IoReadFailed`/128）。`-t/--template`、`commit.cleanup`/`commit.verbose` 配置仍延后（对应孤儿测试已 `#[ignore]`）。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`CSN-04`/`GIC-02`）：落地 `i18n.commitEncoding` 原始字节提交与 `encoding` 头、以及全量级联 `trailer.*` 配置。

## 当前状态

- 签名默认（`CS-02`/`CS-02a`）：新仓库默认不写入 `vault.signing`，因此默认不签名；优先级为「最后出现的 CLI 签名标志（`-S[<keyid>]`/`--gpg-sign[=<keyid>]` 强制签名、`--no-gpg-sign` 强制跳过）> `commit.gpgSign=true|false`（local→global→system 严格级联）> 显式 `vault.signing` > 默认不签名」。
- 签名决策显式化与 fail-closed（#631，`I631-02`，ADR-SIG-01/02）：`vault_sign_commit_with_key` 不再折叠 `vault.signing` 读取错误或用字面 `"true"` 比较，而是统一走 `history_config::vault_signing_enabled()` 与 `libra_core::internal::config::parse_git_config_bool`（删除 `commit.rs` 重复实现）；配置读取失败映射 `LBR-IO-001`（附 `check vault configuration with 'libra config --list'` 提示），非法布尔映射 `LBR-CLI-002`，缺少 unseal key 映射 `LBR-AUTH-001`；签名失败时阻止 commit 对象落库与 HEAD 移动（允许已持久化 tree 残留）。测试 seam `LIBRA_TEST_VAULT_SIGNING_CONFIG_ERROR`（受 `LIBRA_TEST` 守卫）与 `VAULT_SIGNING_CONFIG_ERROR_OVERRIDE` `task_local!` 用于确定性注入配置读失败。另当 `gpg.format=ssh` 时经 `ssh-keygen -Y sign -n git` 在自动清理临时目录内签名（供 `rebase` SA-08g 共用）。
- 无时区本地签名日期（#673，`I673-01`，ADR-DATE-01/02）：`parse_signature_date` 新增 `%Y-%m-%d %H:%M:%S` / `%Y-%m-%d %H:%M` 分支，经 `chrono::Local.from_local_datetime` 按本地时区解析并写入 `+HHMM` 偏移；`Ambiguous` 确定性取最早瞬间，`None`（DST gap）返回 `CommitError::InvalidDate`（`LBR-CLI-002`，detail `local time does not exist`），错误提示包含 `'YYYY-MM-DD HH:MM[:SS]'`；不改动 `log::date_parser::parse_date`。
- `-S[<keyid>]` 解析、分离守卫与 keyid 选钥（#787, #1006，CS-01 / CS-01a）：`CommitArgs::gpg_sign` 保持 `require_equals = true` 防止裸 `-S <path>` 吞参（`<path>` 保留给位置 `paths`），并由 `rewrite_commit_gpg_sign_args` / `CommitArgs::try_parse_from` 将贴合 `-S<keyid>`（含 `-S"ssh-ed25519 ..."` 与堆叠 `-aS<keyid>`）规范化为 `-S=<keyid>`；`vault::pgp_sign_with_key` 在仓库现有两把签名密钥（vault 生成密钥与 ADR-VG-12 导入密钥）之间按完整 fingerprint 或 16 位 long key id（大小写不敏感）选钥，未知 keyid 以 `LBR-AUTH-001` fail-closed 拒绝，不回退默认密钥。
- `scissors` 清理与 cut-line（#982，CS-14a）：打开编辑器时 `append_status_section` 与 `build_verbose_template` 使用 `core.commentChar` 插入 `<commentChar> ------------------------ >8 ------------------------` cut-line，`truncate_at_scissors_with_comment_char` 按 `core.commentChar` 截断 cut-line 及以下内容并保留上方注释行；不打开编辑器时（`-F`、`--no-edit` 含 `MERGE_MSG`/`SQUASH_MSG`）退化为 `whitespace` 并保留 cut-line 及以下内容。
- `--amend` 复制 notes（#777，CS-19 / CS-19c / CS-19b / CS-19a）：`notes::prepare_amend_notes_rewrite`（第一阶段，推进 HEAD 前）按 `notes.rewrite.amend`（默认 `true`）、`notes.rewriteMode`（仅支持默认 `concatenate`，非默认值输出 `notes.rewriteMode '<mode>' is not supported; notes not rewritten` 并放弃整个复制阶段）与多值/glob `notes.rewriteRef`（经 `read_cascaded_config_values_strict` 与 `glob_match_notes_ref` 展开，`refs/notes/` 之外输出 `Refusing to rewrite notes in <ref> (outside of refs/notes/)`）记录全部匹配 `notes_ref` 的完整基线；amend 提交与 operation-log 落盘并释放工作区租约后，由 `middleware::register_post_operation_phase` 调度 `notes::execute_amend_notes_rewrite_phase2`（第二阶段），严格按 `ScopeLease::acquire_repository_then_worktree_nonblocking`（repository 先于 worktree）非阻塞取锁、持锁比较基线，锁竞争或基线漂移时输出 `warning: notes rewrite skipped` 并放弃复制，不影响 `HEAD` 与 amend operation-log 条目。
- `--amend` 后索引一致性（#779，CS-20）：`run_commit_with_index` 在 `pre-commit` hook 执行后重新加载并校验 live index，确保 `--amend`（含 `-a --reset-author --amend --no-edit`）完成后索引与新 `HEAD` 一致，紧接的 `switch`/`checkout` 不会被误阻，而冲突路径上的真实未暂存改动仍按 `LBR-CONFLICT-002` 拒绝。
- `prepare-commit-msg` 参数与消息源优先级（#767 / #778，CS-22a）：`prepare_commit_msg_hook_args` 对齐 Git `builtin/commit.c:800-908`：`-m`/`-F`/`--fixup`/`--squash` → `message`（优先于 `--amend`），`-t`/`commit.template` → `template`，`-C`/`-c` → `commit <oid>`，无显式消息/模板的 `--amend` → `commit HEAD`（字面 `HEAD` 而非父 OID），合并提交 → `merge`。
- 编辑器内嵌套 `libra commit` 重入令牌、等待终止与状态/op-log 隔离（#784，ADR-CS-04，CS-23 / CS-23a / CS-23b）：`lease.rs` 实现 `commit-editor-reentry.lock` 线性化状态机、`commit-editor-reentry.json` 原子守卫文件、跨外层 SIGKILL 存续的 `commit-editor-nested.lock` 排他锁及 Linux `pidfd_open`/`pidfd_send_signal` + `/proc/<pid>/stat` 不可复用进程身份校验与受控进程树终止；`commit.rs` 仅经 `editor::edit_message_with_options` 注入 `LIBRA_INTERNAL_COMMIT_EDITOR_REENTRY_TOKEN`，编辑器退出后调用 `finish_after_editor` 撤销或带界等待（默认 30s，`LIBRA_TEST=1` 时读 `LIBRA_TEST_COMMIT_NESTED_WAIT_MS`），随后经只读 `EditorRepoStateSnapshot` 检测 refs/index/已跟踪工作区变化，有变更则以 `LBR-CONFLICT-002` 中止；外层在 `middleware.rs` 持租完成 `persist_failed_operation`，保留嵌套提交与独立 op-log 条目且外层 before/after 不吸收嵌套 ref 变化。
- 消息清理与 `core.commentChar`（#794，CS-14）：未指定 `--cleanup` 与 `commit.cleanup` 时默认为 `CleanupMode::Default`（使用编辑器时等同 `strip`，否则等同 `whitespace`）；`stripspace` 统一去除行尾空白与首尾空行并合并连续空行为一行，`whitespace` 保留全部注释行，`strip` 按 `core.commentChar`（local→global→system 级联读取，默认 `#`；`auto` 暂未排期）删除注释行而非替换为空行，编辑器模板中的 status/verbose 注释前缀同步使用该注释字符。
- `commit -F` 原始 NUL 拒绝（#1273，I1273-01 / TC-0756）：`read_message_file_arg` 在 16 MiB 有界读取之后、`i18n.commitEncoding` 解码或 UTF-8 fallback 之前检查 `raw_bytes.contains(&0)`；文件与 stdin 任一字节为 NUL 即以 exit 128 / `LBR-CLI-002` 和 `a NUL byte in commit log message not allowed` 返回。该点位于 tree/commit 对象持久化及 HEAD/index/ref 更新之前，因此失败不得留下任何新对象，且 resolved HEAD、`.libra/HEAD`、`.libra/index` 与 `show-ref` 必须逐字节不变。无 NUL 输入继续沿用 CSN-04 编码与 warning 规则；通用 cleanup、editor/template 读取及 `commit-tree` 不经过此新增守卫。回归：`commit_test::commit_file_message_rejects_nul_without_state_changes`。
- 提交后自动维护派生与测试隔离（#759，ADR-CS-03，`CS-25a`/`CS-25i`/`CS-25e`/`CS-25b`）：非预览 `commit::execute_safe` 在提交成功且未被 `LIBRA_NO_AUTO_MAINTENANCE=1` 或非空 `NEXTEST_RUN_ID` 抑制时，通过 per-invocation `tokio::task_local!` 槽位登记 `AutoMaintenanceRequest { quiet }`（预览模式 `--dry-run`/`--porcelain`/`--short`/`--long` 及失败路径不登记）；`src/cli.rs` 在 `run_with_operation` 释放 `ScopeLease` 且 `maintenance_lock.take()` 释放共享 `MaintenanceLock` 后，经 `read_cascaded_config_value_strict` 判定启用条件（`maintenance.auto` 优先；未设时 `gc.auto` 未设或 `> 0`）与分离参数（`maintenance.autoDetach` > `gc.autoDetach` > 默认 `--detach`），透传 `--git-dir`/`--work-tree`/`--bare`/`-c` 上下文并经 `utils::trace2::run_traced_git_child` 以 `Stdio::null()` 派生 `libra maintenance run --auto (--quiet|--no-quiet) (--detach|--no-detach)`（trace argv 固定为 `["git","maintenance","run","--auto",...]`，对齐 Git `t7900`）。默认 `--detach` 下 `commit` 仅等待启动器子进程返回而非后台维护进程；子进程非零退出或派生失败（trace2 写 `child_exit` `code: -1`）均不传播至 `commit`。测试钩子 `LIBRA_TEST_MAINTENANCE_SPAWN_PROGRAM`（及 `maintenance.rs` 的 `LIBRA_TEST_MAINTENANCE_FORCE_FAIL`/`LIBRA_TEST_MAINTENANCE_PAUSE_FILE`）仅在 `LIBRA_TEST=1` 时生效。公共测试 harness（`tests/command/mod.rs::base_libra_command` 与 `tests/helpers/config_repair.rs`）默认注入 `LIBRA_NO_AUTO_MAINTENANCE=1` 以隔离诊断用 `cargo test`（并记入 `.env.test.example`）。回归：`commit_test::{commit_auto_maintenance_trace2,commit_auto_maintenance_detach_and_spawn_failure,commit_auto_maintenance_autodetach_fallback,commit_auto_maintenance_isolation,commit_auto_maintenance_isolation_harness_without_nextest}`。

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/commit.md`。
- Synopsis：`libra commit [OPTIONS] (-m <MESSAGE> | -F <FILE> | -C <COMMIT> | -c <COMMIT> | --fixup <COMMIT> | --squash <COMMIT> | --amend --no-edit)`。
- 公开参数/子命令包括：`-m, --message <MESSAGE>`、`-F, --file <FILE>`、`--amend`、`--no-edit`、`--conventional`、`-a, --all`、`-s, --signoff`、`--author <AUTHOR>`、`--date <DATE>`、`--allow-empty`、`--disable-pre`（只跳过 `.libra/hooks/pre-commit[.sh|.ps1]`）、`--no-verify`（跳过全部 `.libra/hooks` 生命周期及消息校验；不启用 `.git/hooks` bridge）、`--cleanup <MODE>`、`--dry-run`、`--fixup <COMMIT>`、`--squash <COMMIT>`、`-C/--reuse-message <COMMIT>`、`-c/--reedit-message <COMMIT>`、`--trailer <TRAILER>`、`--reset-author`、`-e/--edit`、`-v/--verbose`、`-t/--template <FILE>`（初始模板，回落 `commit.template` 配置）、`--porcelain`、`--status`/`--no-status`（last-wins 切换；`--status` 把工作树 status 以注释行注入编辑器模板）、`--no-gpg-sign`（抑制本次提交的 vault GPG 签名：在 `run_commit` 的 amend 与普通提交两条路径中，`args.no_gpg_sign` 为真时跳过 `vault_sign_commit`（`gpg_sig = None`），覆盖 `vault.signing=true` 与 `commit.gpgSign=true` 配置；与 `-S[<keyid>]`/`--gpg-sign[=<keyid>]` 联用时最后一个标志生效）等。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵说明 | common Git commit surface plus `--cleanup`, `--dry-run`, `--fixup`, `--squash`, `-C/-c`, `--trailer`, and `--reset-author` supported | 按当前兼容矩阵保留；实现状态变化时同步 `_compatibility.md` 和测试证据。 |
| ✅ 已实现 | `--porcelain` 机器输出 | 输出 would-be-committed 状态的 porcelain v1（复用 `status::output_porcelain` + 折叠 untracked 目录），替代人类摘要；与 Git 一致 **隐含 `--dry-run`**（不创建提交）；`-a` 在 task-local 临时 index 中预览自动暂存，live index 从不替换，临时 blob/LFS/tree 也不持久化；`--json` 模式下惰性。带集成测试（`test_commit_porcelain_outputs_status_format`、`test_commit_all_porcelain_shows_autostaged_as_staged`）。 |
| ✅ 已实现 | `commit.status` / `--status` / `--no-status` | 编辑器模板默认含 status；仅当编辑器会打开且 cleanup 会剥离注释时，`commit.status` 才按严格 local→global→system 级联读取 Git 布尔值，显式 CLI last-wins 且短路覆盖；适用路径中的无效/读取失败在 auto-stage 前返回 `LBR-CLI-002`/`LBR-IO-001`，`-m`、dry-run/porcelain、JSON 与非剥离 cleanup 绕过该键。显式 `--status` + 不可读 store 的回归点名下游 `status.showUntrackedFiles` 且排除 `commit.status`，证明短路边界。启用模板 status 时，`status.*` 先解析一次，auto-stage 后、hook 前以同一 resolved args 采集；配置/采集/渲染错误保留原 `CliError`，不再静默省略。`--dry-run -a` 经 `path::with_index_override` 把整个预览绑定到 task-local 隔离临时 index，live index 从不替换且临时对象不持久化；非 verbose regular blob 用 64 KiB 缓冲流式哈希且不保留载荷。verbose 在读取前统一预算 staged diff 变化两侧的 HEAD、已暂存与 auto-stage blob（未变化对象不计费）：单对象 32 MiB、总计费 64 MiB、最多 4096 对象；auto-stage 在读载荷前先做 provisional 字节/对象预留，再按 hash 去重结算。scratch 位于所有 linked worktree 共用的公共仓库存储 `.libra/tmp/commit-preview`，并发预留总上限 256 MiB，每次最多扫描 256 个 run、清理 32 个超过 24 小时且未持锁的旧 run。HEAD/已暂存对象预检超限固定 exit 128、`LBR-IO-001`、可操作提示、live index/对象库不变；auto-stage cache 与 scratch reserve 写侧失败保持 `LBR-IO-002`；无法有界本地预检的对象（remote-only 或 pack 缺现成 index）在加载前 fail-closed，且预览不重建 pack index。loose 预检常量内存流式校验声明边界与压缩流 EOF；pack/delta 预检完整验证并计费 base/instruction/result 链、限制深度且拒绝非法指令/u64 溢出；批量只枚举 pack 一次、每个现有 index 只打开一次，并保持一次 storage-runtime 往返。auto-stage regular/LFS 读取、LFS 备份、预览缓存与对象持久化均为 `Result`，按读/写返回 `LBR-IO-001`/`LBR-IO-002`，不再经 `BlobExt` panic。真实 `-a` 的 LFS 路径流式写临时快照，从同一字节流计算 OID/size，再原子替换同 OID 的旧备份；`--sync-data` 下持久创建祖先、fsync 临时文件、同步 staging 与目标目录，Windows 因无可靠目录 fsync 等价物而使用 write-through replace。后续采集失败沿用 auto-stage-on-abort 保留语义。真实 persist 失败回归固定 exit 128、`LBR-IO-002`、目标 OID、无 panic 与 live index 不变。dry-run/porcelain 一律跳过 hook、editor、rerere 与 `post_commit` automation；status 注释仅在 `Strip\|Default` cleanup 下注入。回归：`compat_config_defaults_semantics` 与 `default_includes_status_and_no_status_omits_it`。 |
| ✅ 已实现 | `commit.cleanup`/`commit.verbose` 配置默认（CLI flag 未给时回退到 local→global 配置，flag 优先；`parse_cleanup_mode` + `parse_git_config_bool`）。带集成测试 `test_commit_honors_cleanup_and_verbose_config`（verbatim 保留 `#` 注释、verbose=true 在 `-m` 提交时把 staged diff 打到 stderr）。 | 与 git 一致；经真实 git 对照。 |
| ✅ 已实现 | `-t/--template <FILE>` 初始模板 | `CommitArgs.template`（短 `-t`）。仅当无显式消息源（`-m`/`-F`/`-C`/`-c`/`--fixup`/`--squash`，即 `base.is_none()`）时经 `resolve_commit_template` 读取：`-t` 文件优先，否则回落 `commit.template` 配置（文件路径，`~/` 展开为 `$HOME`）；读失败→`CommitError::TemplateRead`（`IoReadFailed`）。模板作为 `initial` 缓冲，优先于 amend 父消息。`--no-edit` 时直接用作消息；否则 seed 编辑器，**若编辑后（cleanup 归一）等于 cleanup(template) 且非空则中止**（`CommitError::TemplateUnedited`；`--cleanup=verbatim` 例外，非空未改动模板逐字节提交）；清理后为空（纯注释模板）报 `EmptyMessage`（ADR-HF-06 K5/K6）。`--no-edit` 不触发未编辑检查。有显式消息源时 `-t` 不读取也不报错（`-m` 胜，与 git 一致）。带集成测试（`template_t_flag_loads_initial_content`/`template_seeds_editor_and_edited_message_is_committed`/`template_left_unedited_aborts`/`test_comment_only_template_reports_empty_message`）。 |
| ✅ 已实现 | P0-08 身份/日期保真 | `create_commit_signatures` 分离 author/committer 身份；非 `user.useConfigOnly` 下 Git env 覆盖 config，`LIBRA_COMMITTER_*` 为后备；`--date` 与 `GIT_AUTHOR_DATE` 设置 author date，`GIT_COMMITTER_DATE` 设置 committer date，raw `<unix> <tz>` 保留时区；`-C/-c` 复用来源提交 message 与 author metadata；`--reset-author` amend 时重置到当前 author 身份/日期。带 compat 测试 `compat_commit_identity_date`。 |
| ✅ 已实现 | P0-09 index 对象完整性预检 | `commit` 在加载/刷新 index 后立即调用 `tree_plumbing::validate_index_objects`，确保普通/可执行/symlink 条目指向 blob、tree-mode 条目指向 tree；缺失或错类型返回 `LBR-REPO-002` 并保持 `HEAD` 不变。带 compat 测试 `compat_write_tree_missing_object`。 |
| ✅ 已实现 | `commit -a` 刷新 I/O 失败 fail-closed（issues/660 I660-27） | `src/command/commit.rs` 新增 `CommitError::RefreshIo`（`LBR-IO-001`，退出码 128，不新增 `StableErrorCode`）与单遍无跟随句柄刷新 `refresh_unchanged_tracked_beneath_filtered_for_commit`（委托 `refresh::refresh_unchanged_tracked_beneath`，并支持 `LIBRA_TEST` + `LIBRA_TEST_RESET_FAIL_STAT_REFRESH` 故障注入接缝），在保存索引前遇到非 `NotFound` stat/读取 I/O 错误时 fail-closed：输出仓库相对路径（不泄露绝对路径）与 `index is not updated`（索引未更新）、非零退出且保持磁盘 `.libra/index` 字节不变。回归：`commit_test::commit_refresh_io_error_{reports_path,says_index_not_updated,nonzero_exit,preserves_index}`。 |

P1-05e R14 补强：verbose preview 的实际对象读取显式调用 local-only
`get_with_limit`，不依赖 storage 私有 runtime/`spawn_blocking` 无法继承的
task-local 状态。loose 与非 delta pack 会在 payload 解码前检查声明长度；
remote-only 对象继续 fail-closed。对应 lower-level 回归先固定“超限声明必须
在解码前被拒绝”，再验证 bounded load 不读取超限 payload。

P1-05e R15 补强：变化对象总数在 `object_sizes` 前整批预检，4,097 个
HEAD/staged 对象不会触发 loose/pack sizing；超限 delta instruction 声明在访问
base 前立即失败；`status.showStash=true` 的 stash log 读取/解析错误以
`LBR-IO-001` 在 hook/editor/ref 写入前传播。三条回归均先红后绿。

P1-05e R16 补强：stash ref 存在性检查改为 `Result`，只把 `NotFound` 视为
无 stash，元数据错误和损坏日志在普通与 cached status 中均以 `LBR-IO-001`
传播；活动 preview run 的 reservation 元数据缺失/不可读时配额扫描
fail-closed；公开矩阵统一为“常量内存有界本地预检”。完整 config target
94/94、stash/autostash 56/56 与默认范围 clippy 均通过。

P1-05e R17 补强：已有但非普通文件的 `refs/stash` 不再被当作无 stash，
普通 commit-status 与 fresh cached-status 都在输出/副作用前返回 `LBR-IO-001`；
bounded pack read 新增只遍历既有 index 的读取路径，不再调用会为无关 pack
重建 index 的普通 `get_from_pack`。配置 target 94/94、storage local 11/11。

P1-05e R18 补强：stash ref 检查改用 `symlink_metadata`，符号链接即使指向
普通文件也按非普通 ref 以 `LBR-IO-001` fail-closed；pack 批量 sizing 贯穿
preview 剩余聚合预算，首个越界对象完成保守定长后立即停止，不再解压/校验
后续对象。普通 commit-status、fresh cached-status 与 pack probe 回归均先红后绿。

P1-05e R19 补强：storage sizing 与 preview cache 共享每对象最少 4 KiB
计费函数，避免 tiny packed objects 在 cache 已越界后仍继续探测；新增回归贯穿
ClientStorage、tiered、本地 alternate 与 pack，并证明 4,095-byte 剩余预算在
首个 10-byte packed blob 后立即失败。cached-status 的 symlink 场景局部
`cfg(unix)`，损坏日志与目录 ref 的跨平台覆盖保留。

P1-05e R20 补强：`commit -a` 在 LFS 判断或普通文件读取前用
`symlink_metadata` 识别 tracked symlink，包含 dangling link；真实提交、verbose
与 non-verbose preview 都只使用 link-target bytes 并保持 mode `120000`，命中
LFS attribute 的 symlink 也不会被当成目标文件内容。Unix 回归均先红后绿。

P1-05e R21 补强：bounded packed-object 读取改走专用 uncached 递归解码，
不读取/填充 200 MiB 全局 `PACK_OBJ_CACHE`；delta/base/instruction/result 的共存
仍由 size preflight 的 peak 计费，最终 payload 从 `CacheObject` 直接 move，避免
返回侧完整克隆。OFS_DELTA 回归固定 delta/base cache key 均保持不存在。

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

## Issue #477 notes

commit reads the in-progress merge state for parents and message
NothingToCommit 按工作树状态分型
--allow-empty-message 同时绕过空消息与模板未编辑检查

## 显式换行比较（#1062）

`commit -a` 自动暂存已跟踪文件时使用显式 `text`/`eol` clean 比较。单纯 CRLF/LF 表示差异不会产生内容修改，也不会使本应为空的提交得以创建。真实编辑通过与 `add` 相同的转换暂存。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

调用现有共享状态入口并消费 `worktree_conversion` 的显式策略；保留原始快照/物化 API，未将其它命令的 raw blob 读取批量改成 clean。属性版本变化及读取失败不得复用旧的 clean 结论。回归位于既有 `command_test` 对应模块的 `i1062_` 用例（am 为 `worktree_isolation_test`）。


**`clone --separate-git-dir` 指针布局（2026-11-20，CL-28）：** `.libra` 为 `gitdir:` 指针文件时，`src/cli.rs::command_preflight` 在分发前以 `LBR-UNSUPPORTED-001` 默认拒绝本命令，因此不会写错目录；放行名单与逐变体判定见 `docs/development/commands/_compatibility.md` 的「指针布局：命令放行清单」。

commit rejects -m with fixup amend or reword and unknown prefixes.

Operation snapshots treat tracked paths with a symlink leading component as absent instead of following the link; a final symlink is hashed from its target bytes.

- 2026-12-01（CS-15 / #757）：在 `src/command/commit.rs` 实现 `<pathspec>...` 与 `-o`/`--only` 隔离索引部分提交（`run_commit_partial_only` + `populate_partial_index_from_tree`，复用 `PathspecSet::from_workdir` 与 `path::with_index_override`）：以 `HEAD` 树 + 所选路径工作区内容构造临时索引并仅在提交成功后把所选路径写回主索引，保留未选路径的暂存内容与元数据；hook/提交失败时主索引与 `HEAD` 不变。回归：`commit_test::commit_partial_pathspec_only`、`commit_test::commit_partial_pathspec_scaling`。
- 2026-12-04（CS-03, CS-04, CS-05, CS-06, CS-08, CS-10, CS-11, CS-15h, CS-15d, CS-15f, CS-15a）：
  - `gpg.format` 严格区分大小写（`CS-03` / #781）：仅触发签名时经 `-c` → local → global → system 严格级联惰性读取，精确匹配 `openpgp`/`ssh`/`x509`（`x509` → `LBR-UNSUPPORTED-001`，非法大小写/未知值 → `LBR-CLI-002` `invalid value for 'gpg.format': '<value>'`，`ssh` 走 SSH 签名绝不回退 vault PGP）。
  - `--amend`（`CS-04` / #770）：始终丢弃原提交的 `gpgsig` 头，仅在本次签名策略启用时重签；`--amend --no-edit --date=<DATE>` 按 t7501 仅替换 author 时间戳与时区。
  - 重复 `-m` 与 `--fixup`/`--squash`（`CS-05`/`CS-06` / #772, #764, #791）：保留 `#[arg(skip)] pub message: Option<String>` 兼容外部调用方并新增 `#[arg(id = "message", short = 'm', long = "message", action = ArgAction::Append)] pub messages: Vec<String>` 按空行分段拼接；`-m` 与 `-F`/`-C`/`-c` 互斥（`LBR-CLI-002`）；支持 `--fixup <c> -m ...` 与 `--squash <c>` 搭配 `-F`/`-m`/`-C`/`-c`（`-C`/`-c` 与 `--squash` 原参数串相等时仅加 `squash! ` 前缀，否则写 `squash! <subject>\n\n`），裸 `--squash` 与 `-c` 在可用编辑器下打开并回写编辑正文；`--squash` 与 `--fixup` 互斥。
  - `--long` 预览与只读分类（`CS-08` / #774）：新增 `CommitArgs::long`（隐含 `--dry-run`，与 `--short`/`--porcelain` last-wins），`src/cli.rs` 将 `--short`/`--long` 纳入 `MutationClass::ReadOnly`（零 operation-log 写入），且所有 preview 模式跳过 `prepare-commit-msg` 及 `.libra/COMMIT_EDITMSG` 写入。
  - `-v` / `--amend -v` 模板与 scissors 截断（`CS-10` / #760, #761）：`verbose_diff_text` 为 `--amend -v` 构造对 `HEAD^`（或根提交空树）的 unified diff；`truncate_at_scissors_with_comment_char` 按精确字节偏移截断，`--cleanup=verbatim -v` 逐字节保留 scissors 线上方正文，非 verbatim 模式经 `stripspace` 清理且无多余尾部空行。
  - `-F` 字节读取与 UTF-8 一致化（`CS-11` / #762, #763）：对文件路径（`-F <FILE>`）与标准输入（`-F -`）统一执行有界读取（16 MiB 上限），`ensure_commit_message_utf8` 按 Git `commit.c:1630-1679` 将非法 UTF-8 字节与 Unicode non-characters（`U+xxFFFE`/`U+xxFFFF`、`U+FDD0..=U+FDEF`）逐字节按 Latin-1 映射并向 stderr 输出 `Warning: commit message did not conform to UTF-8.`（`--json`/`--quiet` 下仍输出）。
  - 部分提交收口（`CS-15h`/`CS-15d`/`CS-15f`/`CS-15a` / #757, #786）：统一 `run_commit_partial` 支持 `Only` 与 `Include`（`-i`/`--include`），支持工作区已删除跟踪文件、零写入预览模式（`--dry-run`/`--porcelain`/`--short`/`--long`）、未匹配/未跟踪 pathspec 报 `LBR-CLI-003`、合并中报 `cannot do a partial commit during a merge.`（`LBR-REPO-003`）、无路径 `--only` 拒绝及 `--only --allow-empty`/`--amend --only` 例外、`-i` 无路径及 `-i -o`/`-i -a` 互斥。主索引所选路径更新在 `persist_commit_and_conclude_stopped` 中持有 `IndexTxLock` 于 `HEAD` 推进之前经 `index_tx::publish_with_resolve_undo_locked` 发布，若主索引发布失败则中止且不推进 `HEAD`（若原子替换后写 epoch 失败则回滚主索引），若 `HEAD` 推进失败则在持锁状态下回滚主索引到发布前状态，避免推进 `HEAD` 后报错或重试产生重复提交。
- 2026-12-04（`REL-CS-07`: `CS-03a`/`CS-03j`/`CS-03d` 与 `REL-CS-01`: `CS-03b`/`CS-03c`/`CS-03h`/`CS-03i`/`CS-03k`/`CS-03e`，#783 / #787）：
  - 外部 OpenPGP 签名与失败判据（`CS-03a`/`CS-03j`）：`vault_sign_commit_with_key` 在 `gpg.format` 未设或为 `openpgp` 时调用 `config::resolve_gpg_program()`；命中 `Some(prog)` 时以有界并发子进程（`run_signing_subprocess`，防管道死锁与 4 MiB 输出上限）执行 `<prog> --status-fd=2 -bsau <key>`（键优先级 `-S<keyid>` > `user.signingkey` > committer `Name <email>`），要求退出码 0、stderr 含行首独立 `[GNUPG:] SIG_CREATED ` 行且 stdout 为非空有效 UTF-8 `-----BEGIN PGP SIGNATURE-----`…`-----END PGP SIGNATURE-----` 块，任一不满足报 `CommitError::VaultSign`（`LBR-AUTH-001`，附带外部程序 stderr）；未配置 `gpg.program` 时保持 vault PGP 签名。
  - 外部 OpenPGP 验签与信任解析（`CS-03d`）：`CommitSignatureStatus::Good { trust: SignatureTrustLevel }` 携带信任级别（vault PGP 为 `Ultimate`）；`extract_commit_signature_and_payload` 按提交头行边界剥离 `gpgsig`/`gpgsig-sha256` 并保留其余扩展头与消息空白；`verify_external_gpg_signature` 在 `TMPDIR` 私有 `0o700` 目录写入 `0o600` 临时签名文件执行 `<prog> --keyid-format=long --status-fd=1 --verify <sigfile> -`，`parse_gpg_verify_status` 要求退出码 0 与唯一 `GOODSIG` 并解析 `TRUST_*`，成功/失败路径均清理 `TMPDIR`。
  - SSH 签名、fail-closed 诊断与验签（`CS-03b`/`CS-03c`/`CS-03h`/`CS-03i`/`CS-03k`/`CS-03e`）：`ssh_sign_commit_payload` 经 `gpg.ssh.program`（默认 `ssh-keygen`，展开 `~/`）以 `-Y sign -n git` 生成 `-----BEGIN SSH SIGNATURE-----`，支持 `key::<pub>`、`ssh-...`（`SSH_AUTH_SOCK` 缺失直接以含 `ssh-agent` 的 `LBR-AUTH-001` 拒绝）与 `user.signingkey` 私钥文件（缺钥以含 `user.signingkey` 的 `LBR-AUTH-001` 拒绝），非零退出即使生成 `.sig` 亦拒绝并清理 `TMPDIR`，读取 `.sig` 采用 `O_NONBLOCK | O_NOFOLLOW` + `fstat().is_file()` + 1 MiB 上限；`verify_ssh_commit_signature` 按签名头分派，未配置 `gpg.ssh.allowedSignersFile` 时直接 fail-closed，按 committer 时间本地时区 `%Y%m%d%H%M%S` 向 `find-principals`/`check-novalidate`/`verify` 传递 `-Overify-time`，支持多 principal（含 OpenSSH 10 多行不同 `namespaces` 回退有界读取）与 `gpg.ssh.revocationFile`（存在时传 `-r`，缺失时发出 `ssh signing revocation file configured but not found: <path>` 警告并继续）。回归：`commit_test::{commit_gpg_program_sign,commit_gpg_program_sign_failures,commit_ssh_signing_generation,commit_ssh_signing_fail_closed,commit_gpg_format_strict_values}`、`command::commit::tests::{verify_commit_signature_uses_gpg_program,verify_commit_signature_ssh_cases,verify_commit_signature_ssh_verify_time,verify_commit_signature_ssh_revocation,verify_commit_signature_ssh_multi_principal}`。
- 2026-12-05（`CS-15b`, `CS-15c`, `CS-15g`, `CS-15e`, `CS-09`, `CS-09b`, `CS-09a`, `CS-09c`, `CS-07`, `CS-07a`, `CS-16`, `CS-17`, `CS-17a`, `CS-24`）：
  - `commit -p/--patch` 与 `--interactive`（`CS-15b`/`CS-09`/`CS-09b`/`CS-09a`/`CS-09c`）：从 `src/cli.rs::DECLINED_INTERACTIVE_FLAGS` 移除 `commit`（`-i` 保持 `--include`）；在 `src/command/add.rs` 抽取共享 `run_commit_patch_staging` 与 `run_commit_interactive_staging`（`1: status`、`2: update`、`3: revert`、`4: add untracked`、`5: patch`、`6: diff` 单次选择、`7: quit`、`8: help`，不跨 `.await` 持有 `StdinLock`，EOF 立即退出）；`src/command/commit.rs` 在隔离临时索引上运行并仅在提交推进 `HEAD` 前经 `PartialLiveIndexSync` + `index_tx` 发布 stage-0 净变更，无选择/EOF/编辑器中止不修改主索引与 `HEAD`。回归：`commit_test::{commit_patch_hunk_selection,commit_interactive_cli_guards,commit_interactive_mode_exclusivity,commit_interactive_piped_staging,commit_interactive_abort_without_staging}`、`compat_declined_interactive_flags`。
  - `--pathspec-from-file` / `--pathspec-file-nul`（`CS-15c`/`CS-15g`/`CS-15e`）：在 `crates/libra-core/src/utils/pathspec/mod.rs` 新增 `parse_pathspec_file` 与 `PathspecFileError`（复用 `decode_c_quoted`），`add` 与 `commit` 共享解析；`commit` 以 16 MiB 有界流式读取文件或 `-`（stdin），补齐 Git 选项互斥与引号错误诊断并合入部分提交分发链路。回归：`libra-core::utils::pathspec::tests::parse_pathspec_file_forms`、`commit_test::{commit_pathspec_from_file_mode_dispatch,commit_pathspec_from_file_validation}`。
  - `--fixup=amend:/reword:`（`CS-07`/`CS-07a`）：解析 `FixupKind::{Plain, Amend, Reword}`；`amend:`/`reword:` 生成 `amend! <subject>`（外层已含 `amend! ` 时仅拼 `%b`）、默认开编辑器且隐含 `--allow-empty`；`reword:` 隐含无路径 `--only` 并按 Git 顺序检查 `-m`/`-F`、合并态、位置路径、`--pathspec-from-file`、`--patch/--interactive/--all/--include/--only` 冲突。回归：`commit_autosquash_test::{commit_fixup_amend_and_reword,commit_fixup_reword_conflicts}`。
  - `:(optional)` 模板前缀（`CS-16`）：`resolve_commit_template` 剥离 `-t`/`--template` 与 `commit.template` 的 `:(optional)` 前缀后再展开 `~/`，`NotFound` 时静默返回 `Ok(None)`。回归：`commit_editor_test::commit_optional_template_prefix`。
  - `--date` approxidate 与无时区 ISO/DST（`CS-17`/`CS-17a`）：在 `crates/libra-core/src/utils/approxidate.rs` 新增独立 `parse_commit_date`（不修改 `parse_expiry_date` 与 `date_parser.rs`），支持 t7501 `<noon|midnight> the <ordinal> of <month>[,] anno domini <YYYY>` 与 `YYYY-MM-DD[ T]HH:MM:SS`（通过 `chrono::Local::from_local_datetime` 确定性处理 DST 跳变顺延与回拨首次出现时刻，与全新进程 Git `date.c` 一致且无 `libc::mktime` 跨调用状态缓存），且仅在 `source == "--date"` 时接入以保留 `I673-01` 的 `GIT_COMMITTER_DATE` DST 空洞 fail-closed 契约。回归：`libra-core::utils::approxidate::tests::commit_date_t7501_and_naive_iso_grammar`、`commit_test::{commit_date_approxidate,commit_date_local_iso_and_dst}`、`config_test::{expiry_date_accepted_set_unchanged,expiry_date_dst_inputs_unchanged}`。
  - `GIT_TRACE2_EVENT` 最小事件子系统（`CS-24`）：新增 `src/utils/trace2.rs` 并在 `src/cli.rs::parse_async_scoped` 统一写入 `version`/`start`/`cmd_name`/`exit` 生命周期事件，提供 `Trace2Session::run_child`/`run_git_child` 写配对 `child_start`/`child_exit`（未设零 I/O，目标不可写静默禁用）。回归：`utils::trace2::tests::*`、`commit_test::trace2_event_emission`。

- 2026-12-06（Wave AC `CSN-06` / `CSN-10`）：① `CSN-06` 落地沙箱化 `core.hooksPath` → `.libra/hooks` → `.git/hooks` 级联（空 `core.hooksPath` 禁用）、`GIT_EDITOR` 透传、原子 `$1` 暂存与 Git 对齐的 `--no-verify`（仍运行 `prepare-commit-msg`，`LIBRA_NO_HOOKS=1` 跳过全部）；② `CSN-10` 提取共享 `verify_commit_signature_detailed` / `extract_unsigned_commit_payload` 服务新命令 `verify-commit` 与 `log`/`show --show-signature`。

- 2026-12-06（Wave AD `DFP-04` / `SAA-05`）：① `DFP-04`（`#785`）在 `commit` 提交后摘要中排除 `rewrite` 行以对齐 `t7524`；② `SAA-05`（`#728`）在冲突 `revert` 后执行 `commit -a` 时使用 `MERGE_MSG` 默认 revert 消息。
- 2026-12-06（Wave AE `CSN-05`/`07`/`08`/`11`/`12`）：对齐 `template_untouched` + `Signed-off-by`（`rest_is_empty`，`TC-0993`）、`--date` `@<unix> <+HHMM>` 与 approxidate（`TC-2288`，关闭 `DEFER-CS-06`）、`--dry-run -p`/交互预览（`TC-0917`，关闭 `REL-CS-02`）、空正文 `amend!` 拒止（`TC-0966`/`0967`）以及 `-t` + `prepare-commit-msg` 钩子与默认 cleanup 未改编辑器检查（`TC-1001`）。
## Wave AF（2026-12-07，`CSN-09` / `CSN-13`）

- `CSN-09`（`#778`）：打通 `commit-msg` 钩子（含 `core.hooksPath`、消息改写、`--no-verify` 及双后端配置容错/fail-closed 边界）。
- `CSN-13`（`#982`）：对齐 0 列 scissors、无 `-e` 显式 `-F --cleanup=scissors` 与 `MERGE_MSG`/`SQUASH_MSG` 4 行 scissors 截断块。
