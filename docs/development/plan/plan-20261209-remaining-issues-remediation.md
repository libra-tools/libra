# Remaining Open Issues & CI Closeout Remediation Plan（2026-12-09）

> **计划日期**：2026-12-09；**基线**：`main@f74c8c8f`（基于 `6887ad8` + competitor audit `f74c8c8f`，`v0.30.806`，后续不可变滚前至 `v0.30.807`，承接 `plan-20261205-open-issues-closeout.md` **203/203** 全清后的最后 4 个留置 Open Issues 深度核验结果）。
> **覆盖留置 Open Issues（4 个）**：`#550`、`#686`、`#1052`、`#983`（另含动态 CI / 发布修复卡 `R261209-07`、`R261209-08`、`R261209-09`、`R261209-10`、`R261209-11`、`R261209-12`、`R261209-13`、`R261209-14`、`R261209-15`、`R261209-16`、`R261209-17`、`R261209-18`、`R261209-19` 与 `R261209-20`）。
> **明确不支持政策（用户确认，2026-12-09）**：`fetch-pack` 与顶层 `prune` 保持“确定不支持”（维持 `docs/development/gap/grit-gap.md` 与 `issues/481.md` `DEFER-04` 决策，不纳入本计划实现范围）。
> **执行与关单策略**：全部新任务卡持续在本地开发、双后端（SQLite + pure-Redb）验证、文档与网站同步、Codex `VERDICT: PASS` 审核；待全部任务卡完成（含远端 CI 暴露问题的本地修复）后执行最终提交推送，待 GitHub Actions（`Check, Build and Test` + `CodeQL Advanced` + `CodeQL - Code Quality`）100% 全绿并发布 Release（含 `PM-24` 全部 5 条字面声明且 `Build and Release to R2` 全绿）后，严格按“正文 + 全部评论均有已完成任务卡”标准调用 `gh issue close` 关闭已完结 Issue，未满足条件者保持开启。

## 任务卡总表（20 张）

| 卡片 | 关联 Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | --- | --- | --- | --- | --- | --- |
| `R261209-01` | `#550` | `P1` | `implementation` | - | `done / locally-accepted` | `init`: 贯通 `--ref-format=files\|reftable` 与 `GIT_DEFAULT_REF_FORMAT` 至 `--ref-storage-format`，并收口 `snapshot.rs` `DEFER-IN-03` Windows 重解析点加固 |
| `R261209-02` | `#686` | `P1` | `implementation` | - | `done / locally-accepted` | 部分克隆服务端 `uploadpack.allowfilter` / `uploadpackfilter.*` 策略、`promisor.quiet` 与 `fetch --unshallow --filter` |
| `R261209-03` | `#1052`, `#686` | `P1` | `implementation` | - | `done / locally-accepted` | 新增顶层命令 `libra name-rev`（含非单调时间戳与 `commit-graph`，覆盖 `#1052` 10 TC + `#686` 评论 #72–#73） |
| `R261209-04` | `#1052` | `P1` | `implementation` | - | `done / locally-accepted` | 新增顶层命令 `libra mktag`（`TC-2931` + 评论 #1 `TC-3025`）与 `libra checkout-index`（`TC-2586`） |
| `R261209-05` | `#1052` | `P2` | `implementation` | - | `done / locally-accepted` | 新增顶层命令 `libra merge-tree`（`DEFER-01`）、`libra range-diff` 与 `libra show-branch`，并登记 `fetch-pack`/`prune` 明确不支持政策 |
| `R261209-06` | `#983` | `P1` | `benchmark_or_analysis` | - | `done / locally-accepted` | Memory 评测框架独立隔离 `uv`+`pytest`+`Harbor` 真实运行时 Milestone-1 验证与外部凭据/预算边界核验 |
| `R261209-07` | CI (`6887ad8`) | `P0` | `ci_fix` | - | `done / locally-accepted` | 定位并本地修复 `6887ad8` GitHub Actions 与双后端全量暴露的全部失败项，随 R1–R11 审校通过推送至 `c14dd09b` |
| `R261209-08` | CI (`c14dd09`) | `P0` | `ci_fix` | `R261209-07` | `done / locally-accepted` | 修复 GitHub Actions Rust 1.100/1.101 `compat-clippy` 阻塞（`snapshot.rs` `needless_bool` 与 `grep/argv.rs` 区间模式）并推送至 `52cdf202` |
| `R261209-09` | CI (`52cdf202`) | `P0` | `ci_fix` | `R261209-08` | `done / locally-accepted` | 修复 `compat-offline-core-1/3` 仅剩 2 项并发负载超时（`doctor` replay `2s` 预算与 `managed_cloud_restore` `3s`/`2s` 轮询）并推动 `6e2f26ba` 回归验证通过 |
| `R261209-10` | CI (`6e2f26ba`) | `P0` | `ci_fix` | `R261209-09` | `done / locally-accepted` | 修复 `RetryBudgetHandle` 累计休眠预算、只读 `lfs`/前置 `push` 校验与失败路径 stderr 污染、测试环境变量隔离，并升级 CI 为 6 分片推动 `2149b8da` 首片通过 3789/3791 |
| `R261209-11` | CI (`2149b8da`) | `P0` | `ci_fix` | `R261209-10` | `done / locally-accepted` | 放宽 `ls_remote::pkt_line_boundary_tests` 并发磁盘初始化超时预算并补齐直连测试 seeded repair marker 同步对账，推动 `37599334` 首片通过 3790/3791 |
| `R261209-12` | CI (`37599334`) | `P0` | `ci_fix` | `R261209-11` | `done / locally-accepted` | 补齐 `agent_push_test::seed_checkpoint_commit` 及全部直连测试夹具 repair marker 同步对账并加固高负载抖动上限，推动 `04c7ef48` 首片通过 3790/3791 |
| `R261209-13` | CI (`04c7ef48`) | `P0` | `ci_fix` | `R261209-12` | `done / locally-accepted` | 隔离 `agent_roster_test::pi_supported_enable_disable_and_bare_skip` 宿主机 `PATH` 中的 `pi` 可执行文件，推动 `a5f4aeac` 首片 `1/6` 全绿 |
| `R261209-14` | CI (`a5f4aeac`) | `P0` | `ci_fix` | `R261209-13` | `done / locally-accepted` | 修复 `2/6` 暴露的 `info/attributes` 隔离、非稀疏 FF `skip_worktree` 与 `--cleanup=scissors` 回归，完成全 12 分片 SQLite + pure-Redb 本地全量对齐扫清并收口发布关单 |
| `R261209-15` | CI (`21d8ff3a`) | `P0` | `ci_fix` | `R261209-14` | `done / locally-accepted` | 同步回放 `operation` 快照/视图的 `object-index` 批量标记、类型化锁竞争分类并锚定 `live_pipeline` 终端宽限测试截止时间，消除双运行器高负载竞态与超时 |
| `R261209-16` | CI (`d1b28c5a`) | `P0` | `ci_fix` | `R261209-15` | `done / locally-accepted` | 保留持久化修复标记后将 `flush_object_index_batch_replayed` 非忙碌写拒绝归入调用失败计数而非中止前台命令，并跨 `spawn_blocking` 透传活跃 `IndexWorkScope` 与 `RetryBudgetHandle` |
| `R261209-17` | CI (`6159cc4b`) | `P0` | `ci_fix` | `R261209-16` | `done / locally-accepted` | 放宽饱和运行器下的 `init_conversion` / `lease_tests` / `ignore_tests` 测试看门狗与 `#[cfg(test)]` 子代理未指定截止时间、同步收敛测试 `busy_timeout` 至 60s/30s，并将 `SubagentCaptureDeadline` / `SubagentDiscoveryDeadline` / `TracesMarkerDeadlineExceeded` 纳入 `capture::drain::is_retryable` |
| `R261209-18` | CI (`477ac29d`) | `P0` | `ci_fix` | `R261209-17` | `done / locally-accepted` | 隔离 `http_test` `413` 提前拒绝专用辅助 `send_raw_http_early_reject` 与全路径 HTTP 响应帧校验、放宽就绪/预检屏障等待至 `60s`，并将 `live_checkpoint::tests::deliver` 测试超时由 `5s` 调整至 `60s` |
| `R261209-19` | CI (`12a19b74b`) | `P0` | `ci_fix` | `R261209-18` | `done / remote-ci-passed` | 预解析 `compute_move_tags_zebra_indent` 缩进分组与逆序索引、限定双引擎回放距离并固化工作量/墙钟门禁；推送 `4a81e54eed` 后 `Check, Build and Test` 15/15 与 CodeQL 全绿，`v0.30.806` Windows 构建失败转 `R261209-20` 滚前 |
| `R261209-20` | Release (`49247218580`) | `P0` | `ci_fix` | `R261209-19` | `in-progress / local-precheck-passed` | 修复 `util.rs` Windows `windows_resolve_gitdir_pointer_beneath` `read_file_beneath_bounded` 编译阻断与测试覆盖、`config_store.rs` 非 Unix `role` 告警与既有 Redb Windows 测试编译错误，在 `.github/workflows/release.yml` 接入构建前真实 Windows 节点双后端 NTFS 单测门禁，并不可变滚前 `v0.30.807` 通过本地/工作流守卫全检（待 Codex R44 与远端发布关单） |

---

## 任务卡明细

### [R261209-01] Issue #550: `init --ref-format=files|reftable` 贯通与 `DEFER-IN-03` Windows 重解析点加固

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **未覆盖问题范围**：
  - `#550` 正文 & 评论 #1（`TC-1708`, `TC-1709`）：`--ref-format=files overrides GIT_DEFAULT_REF_FORMAT` 与 `--ref-format= overrides GIT_DEFAULT_REF_FORMAT` 目前在 `src/command/init.rs:2457` 对 `files`/`reftable` 仍报错，而 `--ref-storage-format=files|reftable` 已在 `CFP-13`（`#750`）落地。
  - `issues/550.md` `DEFER-IN-03`：`crates/libra-core/src/internal/operation/snapshot.rs` 尚需显式 Windows 重解析点（junction/mount point/symlink）防跟随处理，避免跨平台 TOCTOU 越界读取。
- **目标文件**：
  - `src/command/init.rs`
  - `crates/libra-core/src/internal/operation/snapshot.rs`
  - `tests/command/init_test.rs`
  - `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}init.md`, `docs/development/commands/init.md`, `docs/development/commands/_compatibility.md`, `docs/development/plan/issues/550.md`
- **实施与验收标准（SQLite + pure-Redb）**：
  - [x] AC1: `libra init --ref-format=files`、`--ref-format=reftable`、`GIT_DEFAULT_REF_FORMAT=files|reftable` 与空值覆盖 `--ref-format=` 均正确映射至对应的 ref storage format（`extensions.refstorage` + `core.repositoryformatversion=1`），同时保持 `--ref-format=strict|filesystem` 向后兼容，非法值继续退出 129；`TC-1708`/`TC-1709` 双后端通过。
  - [x] AC2: `crates/libra-core/src/internal/operation/snapshot.rs` 在 `#[cfg(windows)]` 路径对重解析点使用 `FILE_FLAG_OPEN_REPARSE_POINT` / `beneath` 防跟随读取并附带单元/回归测试，关闭 `DEFER-IN-03`。
  - [x] AC3: SQLite 与 pure-Redb 双后端全绿，文档与 `issues/550.md` 同步更新。
- **验证回执**：
  - Step 1 完成双后端（`--features storage-sqlite` 与 `--features storage-redb`）实现与全套单测/集成回归；Step 2 复核 `libra::command_test command::init_test::r261209_01_init_ref_format_files_reftable_precedence_conflicts_and_reinit` 与 `libra-core internal::operation::snapshot::tests::defer_in03_*`（4 项：`defer_in03_dangling_reparse_and_index_reparse_fail_safely`、`defer_in03_directory_link_or_junction_never_descends_into_outside_target`、`defer_in03_raced_or_symlink_rejection_and_stat_short_circuit_guard`、`defer_in03_tracked_leading_reparse_or_symlink_is_rejected_without_escape`）在 SQLite 后端全部通过，且 `init.md`/`zh-CN/init.md`/`COMPATIBILITY.md`/`_compatibility.md`/`issues/550.md` 已同步。

---

### [R261209-02] Issue #686: 部分克隆服务端 `uploadpack.allowfilter` / `uploadpackfilter.*`、`promisor.quiet` 与 `fetch --unshallow --filter`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **未覆盖问题范围**：
  - `#686` 评论 #17–#20（`TC-0582..0585` / `t5616#26..29`）：服务端 `upload-pack` 读取仓库配置 `uploadpack.allowfilter`、`uploadpackfilter.allow`、`uploadpackfilter.<filter>.allow`（如 `blob:none`、`blob:limit`、`tree`、`combine`、`sparse:oid`、`object:type`）与 `uploadpackfilter.tree.maxDepth`，对禁用过滤器拒绝/报错（含 `combine` 组合检查与 fallback 规则），并在 `LocalClient` 本地克隆/拉取路径同步强制执行。
  - `#686` 评论 #48–#49（`TC-0717`, `TC-0718` / `t0410#36..37`）：支持 `promisor.quiet=true|false` 配置项（通过级联配置读取，兼容 `-c promisor.quiet=...`），`true` 时抑制懒拉取 `Receiving objects` 进度，`false`/未设在终端显示进度。
  - `#686` 评论 #40（`TC-0691` / `t0410#2`）：支持 `fetch --unshallow --filter=<spec>` 将浅克隆安全转换为部分克隆（配置 promisor remote + `core.repositoryformatversion=1` + `extensions.partialclone` + 清理浅边界）。
- **目标文件**：
  - `src/command/upload_pack.rs`
  - `src/internal/protocol/local_client.rs`
  - `src/command/fetch.rs`
  - `src/command/clone.rs`
  - `tests/command/clone_test.rs`, `tests/command/fetch_test.rs`, `tests/command/upload_pack_test.rs`
  - `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{clone,fetch,upload-pack}.md`, `docs/development/commands/{clone,fetch,upload-pack}.md`
- **实施与验收标准（SQLite + pure-Redb）**：
  - [x] AC1: `upload-pack` 与本地 `clone`/`fetch --filter=...` 严格遵循 `uploadpack.allowfilter`、`uploadpackfilter.allow`、`uploadpackfilter.<type>.allow`（覆盖 `blob:none`/`blob:limit`/`tree`/`combine`/`object:type`/`sparse:oid`）与 `uploadpackfilter.tree.maxDepth`，禁用或超限时返回 Git 对齐诊断并退出非零。
  - [x] AC2: `promisor.quiet=true` 抑制懒拉取 `Receiving objects` stderr 输出，`promisor.quiet=false` 在 PTY/显式进度下正常输出（`TC-0717`/`TC-0718`）。
  - [x] AC3: `fetch --unshallow --filter=blob:none` 成功将浅克隆转换为部分克隆并写入 promisor 配置，SQLite 与 pure-Redb 双后端全绿。
- **验证回执**：
  - Step 1 完成双后端（`upload_pack_filter_policy_{sqlite,redb}`、`test_local_clone_filter_policy_{sqlite,redb,git_source}`、`test_promisor_quiet_pty_{sqlite,redb}`、`test_promisor_quiet_cli_override_pty_e2e`、`test_fetch_unshallow_filter_and_extensions_{sqlite,redb}`、`test_promisor_quiet_cli_override_in_lazy_fetch_and_unshallow_lazy_fetch_{sqlite,redb}`、`test_fetch_unshallow_filter_followed_by_cli_cat_file_e2e`）验收；Step 2 在 SQLite 复核全部 8 项 SQLite/通用用例通过并完成文档与 `COMPATIBILITY.md` 同步。

---

### [R261209-03] Issues #1052 & #686: 新增顶层命令 `libra name-rev`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **未覆盖问题范围**：
  - `#1052` 正文 10 TC（`TC-3441`, `TC-3523..3524`, `TC-3528..3534` / `t6120-describe.sh`）与 `#686` 评论 #72–#73（`TC-1038` 非单调时间戳、`TC-1039` `core.commitGraph=true`）。
- **目标文件**：
  - `src/command/name_rev.rs`（新建）
  - `src/command/mod.rs`, `src/cli.rs`（协调者 Join-Pass 接入）
  - `tests/command/name_rev_test.rs`（新建）, `tests/compat/matrix_alignment.rs`（将探针命令由 `name-rev` 切换为已确认不支持的 `fetch-pack`）
  - `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}name-rev.md`, `docs/development/commands/name-rev.md`, `plan-20260923-coverage.tsv`
- **实施与验收标准（SQLite + pure-Redb）**：
  - [x] AC1: 支持 `--name-only`、`--tags`、`--refs=<pattern>`、`--exclude=<pattern>`（可重复、wildmatch）、`--all`、`--stdin` / `--annotate-stdin`、`--undefined` / `--no-undefined`、`--always`、`--peel-tag` 及 `<commit-ish>...`；正确计算最短/最优距离与 `~N`/`^M` 路径，默认优先 `tags/` 与 `heads/`/`remotes/` 规范前缀。
  - [x] AC2: 正确处理非单调提交时间戳（基于拓扑/世代号与广度优先代价，不被倒退时间戳剪枝漏标，`TC-1038`）及 `core.commitGraph=true` 配合 `libra commit-graph write` 的生成号加速与兼容读取（`TC-1039`）。
  - [x] AC3: SQLite + pure-Redb 双后端全绿，`--json`/`--machine` 与错误码契约对齐，补全台账与中英/开发文档同步。
- **验证回执**：
  - Step 1 完成 SQLite + pure-Redb 双后端实现与验证；Step 2 复核 `tests/command/name_rev_test.rs` 全套 13 项测试在 SQLite 全部通过，中英用户/开发文档、`COMPATIBILITY.md`、`docs/development/commands/README.md` 与 `plan-20260923-coverage.tsv` 已同步并通过 `compat_*` 守卫。

---

### [R261209-04] Issue #1052: 新增顶层命令 `libra mktag` 与 `libra checkout-index`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **未覆盖问题范围**：
  - `#1052` 正文 `mktag`（`TC-2931`）+ 评论 #1 `TC-3025`（`t6050-replace.sh#20`）。
  - `#1052` 正文 `checkout-index`（`TC-2586`）。
- **目标文件**：
  - `src/command/mktag.rs`（新建）
  - `src/command/checkout_index.rs`（新建）
  - `src/command/mod.rs`, `src/cli.rs`（协调者 Join-Pass 接入）
  - `tests/command/mktag_test.rs`, `tests/command/checkout_index_test.rs`（新建）
  - `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{mktag,checkout-index}.md`, `docs/development/commands/{mktag,checkout-index}.md`, `plan-20260923-coverage.tsv`
- **实施与验收标准（SQLite + pure-Redb）**：
  - [x] AC1: `libra mktag [--strict | --no-strict]` 从 stdin 读取原始 tag 对象文本（有界 16 MiB），严格模式校验 `object <oid>`（对象存在且类型匹配 `type`）、`type <type>`、`tag <name>`、`tagger <ident>`（含 `fsck` 格式检查），`--no-strict` 允许非严格对象创建（支撑 `t6050-replace.sh#20`），写入对象库并在 stdout 输出新 tag OID。
  - [x] AC2: `libra checkout-index` 支持 `-a`/`--all`、`-f`/`--force`、`-n`/`--no-create`、`-u`/`--index`、`-q`/`--quiet`、`--prefix=<dir>`、`--stage=1|2|3|all`、`--temp`、`--stdin`、`-z`、`--ignore-skip-worktree-bits` 与 `<file>...`，复用 `beneath` 安全防越界写入（拒绝符号链接父目录穿透与路径穿越）并支持冲突阶段输出。
  - [x] AC3: SQLite + pure-Redb 双后端全绿，文档与补全台账同步。
- **验证回执**：
  - Step 1 完成 SQLite + pure-Redb 双后端实现与验收；Step 2 复核 `tests/command/mktag_test.rs`（6/6）与 `tests/command/checkout_index_test.rs`（6/6）在 SQLite 全部通过，中英/开发文档、`COMPATIBILITY.md` 与 `plan-20260923-coverage.tsv` 已同步。

---

### [R261209-05] Issue #1052: 新增顶层命令 `libra merge-tree`、`libra range-diff` 与 `libra show-branch`（并登记 `fetch-pack`/`prune` 明确不支持政策）

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: 无
- **未覆盖问题范围**：
  - `#1052` TSV 额外未实现候选：`merge-tree`（同时关闭 `plan-20260903.md` `DEFER-01` & `DEFER-I1052-12`）、`range-diff`（`DEFER-I1052-13`）、`show-branch`（`DEFER-I1052-11`）。
  - 依据用户 2026-12-09 明确指示，在 `issues/1052.md` 与 `COMPATIBILITY.md` 正式确认 `fetch-pack` 与顶层 `prune` 维持“明确不支持”（非实现目标）。
- **目标文件**：
  - `src/command/merge_tree.rs`（新建）
  - `src/command/range_diff.rs`（新建）
  - `src/command/show_branch.rs`（新建）
  - `src/command/mod.rs`, `src/cli.rs`（协调者 Join-Pass 接入）
  - `tests/command/merge_tree_test.rs`, `tests/command/range_diff_test.rs`, `tests/command/show_branch_test.rs`（新建）
  - `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{merge-tree,range-diff,show-branch,prune}.md`, `docs/development/commands/{merge-tree,range-diff,show-branch}.md`, `docs/development/plan/issues/1052.md`, `plan-20260923-coverage.tsv`
- **实施与验收标准（SQLite + pure-Redb）**：
  - [x] AC1: `libra merge-tree` 支持 `--write-tree`（默认新模式，纯内存三方合并写树不碰工作树与索引，返回顶层 tree OID；冲突时退出 1 并输出冲突文件与消息，支持 `--name-only`、`--messages`/`--no-messages`、`--allow-unrelated-histories`、`--merge-base=<commit>`、`-z`、`--stdin`）及 `--trivial-merge` 传统 3-arg `<base> <b1> <b2>` 模式。
  - [x] AC2: `libra range-diff` 支持 `<range1> <range2>`、`<rev1>...<rev2>`、`<base> <rev1> <rev2>` 三种调用形式，支持 `--creation-factor=<percent>`、`--no-dual-color`/`--color`/`--no-color`、`--left-only`、`--right-only`、`--notes`/`--no-notes`，基于规范化 patch 对比与二分匹配/贪心代价输出 Git 格式对比表与 diff-of-diffs。
  - [x] AC3: `libra show-branch` 支持默认分支矩阵、`--all`、`--remotes`、`--list`、`--topo-order`、`--date-order`、`--sparse`、`--more=<n>`、`--no-name`、`--sha1-name`、`--current`、`--merge-base`、`--independent`、`--reflog[=<n>[,<base>]]` 与 `<rev>...`，正确输出 `!`/`*`/`+`/`-` 拓扑矩阵。
  - [x] AC4: 更新 `issues/1052.md` 关闭 `DEFER-I1052-02/07/08/11/12/13`，明文登记 `fetch-pack` 与顶层 `prune` 为用户确认不支持；SQLite + pure-Redb 双后端全绿，文档与补全台账同步。
- **验证回执**：
  - Step 1 完成 SQLite + pure-Redb 双后端实现与验证；Step 2 复核 `tests/command/merge_tree_test.rs`（4/4）、`tests/command/range_diff_test.rs`（4/4）与 `tests/command/show_branch_test.rs`（4/4）在 SQLite 全部通过，`issues/1052.md`、`COMPATIBILITY.md`、`docs/commands/{,zh-CN/}{merge-tree,range-diff,show-branch,prune}.md` 与 `plan-20260923-coverage.tsv`（2,773 行）已同步并通过 `compat_*` 守卫。

---

### [R261209-06] Issue #983: Memory 评测框架独立隔离 `uv`+`pytest`+`Harbor` 运行时 Milestone-1 核验

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P1` | **Kind**: `benchmark_or_analysis` | **Depends on**: 无
- **未覆盖问题范围**：
  - 核查本机是否可通过隔离 `uv venv` 安装 `pytest` 与固定版本 `Harbor@f6cf2e2e86a102a9d2980ce8888f4bda251aa998` 并实际执行 `benchmark/memory/adapter/tests/` 及 `model_requests=0` Milestone-1 验证。
  - 若外部私有 SWE-rebench 任务包或付费 LLM API 预算在本机仍未提供，按 `plan-20261103.md` 原则严格 fail-closed 登记 `not-run` 与真实阻断原因，**绝不伪造数据，且保持 `#983` OPEN**。
- **验收标准**：
  - [x] AC1: 在独立临时 `uv venv` 中运行 `pytest benchmark/memory/adapter/tests/` 与 Milestone-1 `model_requests=0` 验证，将真实 UTC 回执、包 SHA-256 与可复现结果内联更新至 `docs/development/plan/plan-20261103.md` 与 `plan-status.md`，运行后清理全部临时环境与容器。
  - [x] AC2: 如真实 4-arm LLM pilot 仍受外部私有任务包与模型预算阻塞，明确标记 `#983` 保持 OPEN，并在最终报告中单列外部凭据/预算解除前置。
- **验证回执**：
  - 已于 2026-12-08 16:20–16:22 UTC 在隔离 `/tmp/libra-bm-verify-venv` 实测完成并内联写入 `docs/development/plan/plan-20261103.md:697-730`：`pytest==9.2.0` + `harbor==0.25.0`（`@f6cf2e2e86a102a9d2980ce8888f4bda251aa998`）执行 `benchmark/memory/adapter/tests/` 退出 `0`（6 passed，1 `[redb]` 因默认 `storage-sqlite` 二进制跳过），`recovery_probe.py run-controls`（`verdict="go"`, `capabilities_passed="7/7"`, `model_requests=0`）与 `reconcile`（`verdict="go"`, `discrepancies=[]`）均退出 `0`；`evaluate_four_arm_pilot(BudgetPolicy())` 在外部私有任务包与 LLM API 预算缺失时严格 fail-closed 返回 `not-run`（`fabricated_quality_numbers=false`），Issue `#983` 保持 OPEN，临时环境已全部清理。

---

### [R261209-07] CI (`6887ad8`): 远端 GitHub Actions 与双后端全量失败项本地收集与修复

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: 无
- **目标范围**：
  - 跟踪并抓取 `main@6887ad8` 上 `Check, Build and Test`（`48102432959`，`Compat Offline Core 1/3` 6 小时超时及早期失败）与 `CodeQL Advanced`（`48102432940`）全部失败项，及本地双后端全量门禁暴露的问题（`storage::`、`compat_serial_registry`、4 组合 `clippy -D warnings`）与 Codex R1–R3 审查发现。
  - 在本地彻底定位根因、补齐双后端回归测试并 100% 本地通过，随后与其他卡一同经 Codex R7 终审后单次推送验证全绿。
- **验收标准**：
  - [x] AC1: `6887ad8` 及双后端全量守卫暴露的每一项失败均已定位并在本地修复且附带回归测试：
    1. **60s SQLite 自死锁与 CI 6h 超时**：`src/command/branch.rs` 将 `should_write_branch_reflog` 移至 SQLite 写事务与 Redb 写配置打开前，消除每次 `libra branch` 自死锁（`local_mirror_fetch` 1251s → 52s，`column_git_parity_16_branches` 938s → 6.4–7.4s）。
    2. **索引原子发布守卫**：`src/command/submodule.rs`、`src/utils/index_tx.rs`、`src/command/cherry_pick.rs`、`src/command/checkout_index.rs` 全量经由 `index_tx` 发布/加锁辅助函数，`production_index_publish_census` 与 `-u` 并发安全测试通过。
    3. **子模块 gitlink 合并与 RP-01 / reflog / i18n / GUI**：`src/command/merge/workdir.rs` 跳过 `160000` gitlink 未跟踪目录误报；`src/command/rev_parse.rs` 兼容 RP-01 单修订错误映射；`crates/libra-core/src/internal/reflog.rs` 修复 `find_recent` 排序与 Clippy 借用；`crates/libra-core/src/utils/i18n.rs` 修复 `RawCommit` header 空行 lookahead；`crates/libra-gui/src/data/session_detail.rs` 显式关闭只读 SQLite 连接。
    4. **跨 UTC 零点时区与测试漂移**：`crates/libra-core/src/internal/log/formatter.rs` + `src/command/revert.rs` 尊重作者时区；`tests/command/{log_test,rev_list_test,index_pack_keep_test,fetch_test}.rs` 对齐 `\x1b[m`、相对时间裕量、`--no-checkout` 与 `--stdin`。
    5. **Pi 后台 spool 回放**：`crates/libra-ai/src/capture/{live_pipeline,drain}.rs` 保障 ≥30s 回放预算与超时可重试分类（`agent_lifecycle_event_test` 26/26，`libra-ai` 73/73 通过）。
    6. **双后端 `storage::`（213/213）与守卫**：`crates/libra-core/src/internal/maintenance_lock.rs` + `crates/libra-core/src/utils/shared_perm.rs`（加锁后改权、`ManifestNotFinalized` 豁免、`sqlite_master` `config_kv` 表类型检查与 `shared_until` 截止时间传递）、`src/storage/migrate.rs`（Linux `/proc/self/smaps` 排除只读 `.text`/`.rodata` 可执行文件映射对齐 64 MiB 堆预算）、`crates/libra-core/src/storage/config_store.rs`（单调测试收据版本）及 `tests/SERIAL_REGISTRY.tsv`（补齐 8 条 `fetch_test` 串行用例）。
    7. **Codex R1–R8 修复与 Clippy**：`ConfigStore::apply_batch` CAS/`RestoreIfEq` 与回滚失败传播、`src/command/fetch.rs`（批量过滤器前置拒绝、`LazyObjectProbe` 存储检查错误传播、`unnecessary_unwrap`、`ensure_tag_plan_targets_commit` 剥离返回、与 pull 专属 `defer_checked_out_branch` 当前工作树分支安全延迟整合）、`src/command/pull.rs`（匿名路径/URL/本地 `.` 无目标上游保持 `FETCH_HEAD`-only、`pre-rebase` 传递 fetched OID、显式 `<src>:<dst>` 解析与解析后源标签展示、checked-out `<dst>` 安全整合）、`src/command/name_rev.rs`（`commit-graph` 上限与损坏对象错误传播）、`src/command/checkout_index.rs`（非空目录拒绝与 `-f` 符号链接替换）、`src/command/merge_tree.rs`（`-X [no-]renormalize`/`merge.renormalize`、`merge.directoryRenames`、`StorageRenameSource` 错误传播、`--stdin` 1,024 记录与 `--json` 按实际分配 `.capacity()` 计入的 32 MiB 批处理堆留存上限与非 JSON 流式输出）、`src/command/range_diff.rs`（8 MiB/64 MiB 补丁、32 MiB 变更 blob、64 父提交与 16 MiB/32 MiB 父提交有界元数据读取、纯内存虚拟 `--remerge-diff` 零写盘）、`src/command/submodule.rs`（`needless_borrow`）。
    8. **匿名/显式 `pull` 回归与文档全量同步**：`tests/command/pull_test.rs`（恢复 `test_pull_repository_path_merges`，更新 `pl01_anonymous_rebase_hook_arg` 为 fetched commit OID + 空 `refs/remotes/*` 断言，并新增 `pull_explicit_branch_src_dst_refspec_{merges,rebases}`、`pull_explicit_checked_out_branch_dst_*` 与 `pull_explicit_full_tag_refspec_*`）、`docs/commands/{,zh-CN/}pull.md`/`docs/development/commands/pull.md`/`COMPATIBILITY.md` 及 `libra-backend` `pull.en.md` 同步（含移除过时的 `remote=.` 拒绝声明与补充 checked-out `<src>:<dst>` 说明），并清理根目录遗留零字节文件 `GitIndexLockGuard`。
  - [x] AC2: 全部 7 张卡经 R6–R11 终审通过（`VERDICT: PASS`, `P0: 0, P1: 0, P2: 0`）后已签名推送至 `main@c14dd09b`（`libra-backend@24f83f8b`），远端 `CodeQL - Code Quality`（`48239611313`）、`compat-rustfmt`、`compat-redundancy` 与 `security-codeql-actions` 通过；`compat-clippy` 于 CI Rust 1.100 暴露 `snapshot.rs:1306`，转入 `R261209-08` 收口。
- **验证回执**：
  - `main@c14dd09b` 推送后 `48239612099` 中 `compat-rustfmt`/`compat-redundancy` 与 `48239611313`（`CodeQL - Code Quality`）通过，仅 `compat-clippy` 因 CI Runner Rust 1.100 新增 lint 失败；余下远端全绿验证移交 `R261209-08`。

---

### [R261209-08] CI (`c14dd09`): Rust 1.100/1.101 `compat-clippy` lint 修复与远端全绿收口

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-07`
- **触发问题**：
  - `main@c14dd09b` 触发 `Check, Build and Test`（`48239612099`）中 `compat-clippy` 在 Runner Rust 1.100 上报 `crates/libra-core/src/internal/operation/snapshot.rs:1306:5` `clippy::needless_bool`。
  - 本地以 `cargo +nightly clippy --all-targets --all-features`（Clippy 0.1.101）全量扫描另检出 `src/command/grep/argv.rs:452`（`matches!(ch, 'A' | 'B' | 'C')` 可写为 `'A'..='C'`）。
- **修复内容**：
  - `crates/libra-core/src/internal/operation/snapshot.rs`：重整 `is_symlink_or_reparse_metadata` 的 `#[cfg(windows)]` / `#[cfg(not(windows))]` 布尔表达式，消除早退 `if ... { return true; } ... false` 引发的 `clippy::needless_bool`。
  - `src/command/grep/argv.rs`：将 `matches!(ch, 'A' | 'B' | 'C')` 改为 `'A'..='C'`。
- **验收标准**：
  - [x] AC1: 本地同时通过 `cargo +nightly fmt --all -- --check`、`cargo +nightly clippy --all-targets --all-features -- -D warnings`（Clippy 0.1.101）、`cargo clippy --workspace --all-targets --all-features -- -D warnings`、`libra-core` `snapshot::tests::defer_in03_` 与 `grep::argv::` 单测，并重编 SQLite `libra`。
  - [x] AC2: 推送 `main@52cdf202` 后远端 `CodeQL Advanced`（`48242272281`）、`CodeQL - Code Quality`（`48242272169`）、`compat-rustfmt`、`compat-redundancy` 与 `compat-clippy`（Rust 1.100）全绿；`compat-offline-core-1/3`（`48242272698` / Job `148095588883`）在 4h15m 内完整跑完（彻底消除 6h 超时）且 `7470 passed, 2 failed`，余下 2 项并发负载超时交由 `R261209-09` 收口。
- **验证回执**：
  - 本地双版本 Clippy（stable 1.99.1 与 nightly 1.102/Clippy 0.1.101）均零错误零告警通过；`main@52cdf202` 已验证静态/CodeQL 全绿且 `compat-offline-core-1/3` 消除 6h 超时（7470/7472 通过），仅余 2 项 CI 负载预算超时转 `R261209-09`。

---

### [R261209-09] CI (`52cdf202`): 修复 `compat-offline-core-1/3` 仅剩 2 项并发负载超时并收口远端全绿与发布关单

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-08`
- **触发问题（`48242272698` / Job `148095588883`）**：
  - `libra::agent_hook_crash_test terminal_native_replay_is_complete_and_idempotent`（3 次均败）：`src/command/agent/doctor.rs:4406` 的 `ARTIFACT_REPLAY_BUDGET` 仅 `2s`，在 CI 8 并发负载下 `agent doctor --repair` 耗时 3–4 秒触发 `DeadlineExceeded -> RetryLater`。
  - `libra::managed_cloud_restore p1_2_codex_lease_release_survives_mid_release_cancel_and_retries_transient_503`（`tests/managed_cloud_restore.rs:7235`）：`for _ in 0..300`（3s）等待 restore task 进入 `release_active()` 在 CI 负载下提前超时（`sr13b` 同类取消用例及 `session_start_hint_launches_source_free_capture_recovery_worker` 亦存在短轮询风险）。
- **修复内容**：
  - `src/command/agent/doctor.rs`：将 `ARTIFACT_REPLAY_BUDGET` 由 `2s` 调整为 `30s`（对齐同文件 `store::open` / `artifact_deadline` 及 `ai_root_tests` 的 `30s` 预算，保留 `doctor.rs:711` Codex 对账 `2s` 契约不变），并新增 `artifact_replay_budget_defaults_to_30s_and_honors_test_override` 单元测试。
  - `tests/helpers/managed_storage_https_server.rs` & `tests/managed_cloud_restore.rs`：在 `ServerState` 新增 `stalled_chunk_prefix_flushed` 计数并于 `Stalled200` 确认 header+prefix flush 均成功后、`delay_ms` 睡眠之前递增；`sr13b` 与 `p1_2_codex_lease_release_survives_mid_release_cancel_and_retries_transient_503` 将前后轮询上限由 `200`/`300`（2s/3s）拓宽至 `3000`（30s）、故障注入延迟调整为 `5000ms`（低于 10s 客户端超时），并在 `task.abort()` 前后强断言 `!task.is_finished()` 与 `JoinError::is_cancelled()`，确保真实发生中途取消。
  - `tests/agent_hook_crash_test.rs`：将 `session_start_hint_launches_source_free_capture_recovery_worker` 的 `released_deadline` 由 `10s` 拓宽至 `45s`、3 处后端隔离等待轮询由 `80`（4s）拓宽至 `900`（45s），以覆盖 `30s` worker 批处理预算及调度裕量，同时严格保留 `L2230` 父进程 `< 2s` 返回契约不动。
- **验收标准**：
  - [x] AC1: 本地通过 `cargo +nightly fmt --all -- --check`、`cargo +nightly clippy --all-targets --all-features -- -D warnings`、`cargo clippy --workspace --all-targets --all-features -- -D warnings`、双后端（SQLite + pure-Redb）`doctor` 单测与 `agent_hook_crash_test` / `managed_cloud_restore` / `agent_doctor_repair_test`、重编 SQLite `libra`，以及 Codex 只读审校 `VERDICT: PASS`。
  - [x] AC2: 推送 `main@6e2f26ba` 验证两项 `R261209-09` 原超时用例均通过（`terminal_native_replay_is_complete_and_idempotent` 15.5s PASS、`session_start_hint_launches_source_free_capture_recovery_worker` 63.1s PASS）；并发自托管竞争下暴露的其余项与 360m 切分移交 `R261209-10` 收口。
- **验证回执**：
  - 本地门禁全绿且 Codex R14 只读终审 `P0: 0, P1: 0, P2: 0`（`VERDICT: PASS`）；远端 `6e2f26ba`（`CodeQL Advanced` `48296490980` 与 `CodeQL - Code Quality` `48296491405` 全绿，`compat-offline-core-1/3` `48296491132` 验证原 2 项 `R261209-09` 修复已通过），并发负载暴露问题与 6 分片改造转 `R261209-10` 闭环。

---

### [R261209-10] CI (`6e2f26ba`): 修复 `RetryBudgetHandle`、只读 LFS / 前置 Push 校验与错误路径警告、测试隔离及 6 分片 CI 全绿关单

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-09`
- **触发问题（`48296491132` / Job `148281806792`）**：
  - `libra::command_test command::add_test::add_replays_object_index_markers_in_batches`（`TRY 3 FAIL`, `left: 7, right: 0`）：`RetryBudgetHandle` 以整次命令共享的挂钟 `OnceLock<Instant>` 截止时间计时；前序 snapshot 期间若遇一次瞬态锁启动 2s 计时，200 文件正常前台耗时（~15s）结束后，尾批 7 个对象的 `remaining` 已归零，首次遇锁即放弃。
  - `libra::command_test command::lfs_test::test_lfs_locks_cli_forbidden_returns_auth_permission_denied`（`TRY 3 FAIL`，及同源 `test_lfs_locks_on_detached_head_emits_single_error_envelope` / `command::push_test::ps02_three_way__msg`）：
    1. `Commands::Lfs` 未对只读查询（`locks` / `ls-files` / 无参 `track`）判定为 `MutationClass::ReadOnly`，且 `Commands::Push` 在进入中央操作边界前未先做纯参数校验，导致只读或 exit-129 拒收分支仍写入 6 个预快照对象；
    2. `src/cli.rs` 在返回 `command_result?` 错误信封前先执行 `background_index_guard.finish()` 并在测试继承 CI `LIBRA_D1_*`/`LIBRA_STORAGE_*` 密钥（且未设 `LIBRA_NO_AUTO_MAINTENANCE=1`）时直接向 stderr 打出 `warning: ...`，抢在 `fatal:` / `--json` 错误信封之前破坏解析；
    3. 并发双 Runner 争用下 3 分片每片 7,472 用例触达 360 分钟上限（`4891/7472` 时被取消）。
- **修复内容**：
  - `crates/libra-core/src/utils/client_storage.rs`：将 `RetryBudgetHandle` 改为基于 `Arc<AtomicU64>`（`spent_us`）累计真实 `tokio::time::sleep` 退避耗时（微秒精度，饱和累加至 `budget_us`，保留 `2_000ms` 默认值与 `0..=60_000ms` 钳制）；新增 `RetryBudgetHandle::same_budget_as`、`collect_consumer_batch_from_rx` 消费者合批按预算句柄隔离、以及 `apply_queued_index_update_batch` / `retry_object_index_msgs_by_budget`（经 `ObjectIndexBatchRunner` 保持 `Send`）按预算分组独立重试与退标（互不饿死/短路）；同步更新全部 3 处重试循环并新增单元测试 `object_index_retry_budget_counts_retry_sleep_not_unrelated_foreground_time`、`object_index_consumer_batching_splits_distinct_retry_budgets` 与 `object_index_mixed_retry_budget_batch_does_not_starve_fresh_handle`。
  - `src/command/lfs.rs`、`src/command/push.rs`、`src/cli.rs`：
    1. 新增 `lfs::lfs_is_read_only_query` 并在 `operation_class_for_command` 中将只读 `lfs locks` / `ls-files` / 无参 `track` 归为 `MutationClass::ReadOnly`（保持 `command_blocked_by_reset_recovery` 与 `command_scope` 不变）；
    2. 抽取 `push::validate_cli_args` 并在 `validate_and_rewrite_cli_args` 中对改写后的参数先执行 `validate_push_args`、`--signed=<val>` 解析与统一的 `validate_refspec_syntax`（同时在 `validate_local_refspecs` 复用，严格校验 `Update` / `Delete` / `Wildcard` / `Exclude` 纯语法与负 refspec 禁 `:` / 多 `*` 限制；保留 `execute_safe` 对 `remote.<name>.push` 展开后的 `validate_push_args` 校验），于 `cli.rs` 进入 `run_with_operation` 前拒收所有 exit-129 非法参数与畸形 refspec（零预快照、零操作日志写入）；
    3. `BackgroundIndexDrainGuard::finish(command_failed)` 仍完整 `await` 后台队列排空（不遗留孤儿写入线程），但当命令本身已失败时通过 `emit_failed_command_background_index_drain_diagnostics` 跳过云端配置探测与 stderr post-envelope `warning:`（改记 `tracing::warn!`），保障错误信封完整；补充 `operation_class_for_command_lfs_matrix`、`failed_command_drain_suppresses_stderr_warning_and_logs_tracing`、`test_validate_refspec_syntax_covers_update_wildcard_exclude` 单测及覆盖 `--mirror --tags` / 畸形 `Update` / `Wildcard` / `Exclude` refspec / `--signed=bogus` 的 `push_mirror_tags_cli_rejection_writes_no_snapshot_or_operation_log` 集成回归测试。
  - `tests/command/lfs_test.rs` & `tests/command/push_test.rs`：子进程夹具统一清除 9 个 `LIBRA_D1_*` / `LIBRA_STORAGE_*` 环境变量（含 `LIBRA_STORAGE_BACKEND`）并注入 `LIBRA_NO_AUTO_MAINTENANCE=1`，避免离线 L1 测试泄漏 CI 云端密钥、后端覆写或拉起后台 maintenance 争抢锁。
  - `.github/workflows/base.yml`：将 `compat-offline-core` 与 `compat-redb-queue` 两条串行链由 `1/3..3/3` 无损升级为 `1/6..6/6` 串行分片（15 个 Job），单分片负载减半并保留全部 `storage::backend::tests::`、`doctest`、`otlp`、`keyring`、`upgrade`、`stress` 与双后端发行检验步骤。
- **验收标准**：
  - [x] AC1: 本地通过 `cargo +nightly fmt --all -- --check`、stable + nightly 双版本 Clippy（`-D warnings`）、SQLite + pure-Redb 双后端受影响单测与 `command_test` 回归、工作流守卫测试、`base.yml` YAML 语法与 15-Job 链路校验、重编 SQLite `libra`，以及 Codex 只读终审 `VERDICT: PASS`。
  - [x] AC2: 签名提交推送 `main@2149b8da` 后，`CodeQL Advanced`（`48393303975`）、`CodeQL - Code Quality`（`48393302491`）、`compat-rustfmt`、`compat-clippy` 与 `compat-redundancy` 全部全绿；`compat-offline-core-1/6`（`48393304074` / Job `148633327275`）在约 4h57m 完整跑完（即使与 PR `#1113` 并发争用近 4h 仍彻底消除 360m 超时，全部 `R261209-10` 修复项均通过，`3,789/3,791 passed`），仅余 2 项并发高负载用例交 `R261209-11` 收口。
- **验证回执**：
  - 本地门禁与 Codex R18 只读终审 `P0: 0 · P1: 0 · P2: 0`（`VERDICT: PASS`）；远端 `2149b8da` 验证 6 分片消除 360m 阻塞且 `add_replays_object_index_markers_in_batches` / `lfs_test` / `ps02_three_way__msg` 全绿（`3,789/3,791`），剩余 2 项测试超限/seeded marker 问题转 `R261209-11` 闭环。

---

### [R261209-11] CI (`2149b8da`): 放宽 `pkt_line_boundary_tests` 负载超时并同步对账直连 seeded `object-index` 修复标记收口全绿关单

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-10`
- **触发问题（`48393304074` / Job `148633327275`，`/tmp/ci_48393304074_148633327275.log`）**：
  - `libra command::ls_remote::pkt_line_boundary_tests::pkt_line_matrix_parametrized_https_marker_maps_net_002`（`TRY 3 FAIL`, `clone bounded: Elapsed(())`）：本地 0.67s 通过，但在自托管 CI 并发高磁盘争用下，`clone::execute_safe` 初始化全新 SQLite 目标库超过测试函数内过紧的 `Duration::from_secs(45)`（及 `TestServer::stop` 的 `5s`）上限。
  - `libra::agent_clean_span_test clean_prune_span_carries_required_fields_without_raw_paths`（`TRY 3 FAIL`）及同类 `tests/command/agent_clean_test.rs::seed_checkpoint_commit`（`TRY 1 FAIL`）：两处测试绕过 CLI 前置边界直接调用 `HistoryManager` 写入 checkpoint 对象；高 SQLite 锁竞争下后台消费者耗尽 `2s` 退避预算后合法保留持久化 repair marker 并将 `PENDING_TASKS` 归零，`wait_for_background_tasks` 仅等待队列清空而未像 CLI 前置边界那样调用 `ClientStorage::repair_pending_object_index_updates` 回放残留标记，导致生产 fail-closed 栅栏拒绝清理。
- **修复内容**：
  - `src/command/ls_remote.rs`（仅限 `mod pkt_line_boundary_tests` 内部，保持生产 `UPLOAD_PACK_IDLE_TIMEOUT` 不变）：定义 `PKT_LINE_BOUNDARY_TEST_TIMEOUT = 300s` 与 `PKT_LINE_MOCK_STOP_TIMEOUT = 30s`，替换模块内全部 7 处 `45s` 与 `stop()` 的 `5s` 硬编码上限。
  - `tests/agent_clean_span_test.rs`：在 `ClientStorage::wait_for_background_tasks()` 之后、进入 `capture_spans(|| ...)` 之前调用 `ClientStorage::repair_pending_object_index_updates(&db_path)` 有界回放排空任何持久化 repair marker，避免污染 span 捕获且不削弱 `HistoryManager::prune_checkpoint_commits` 生产栅栏。
  - `tests/command/agent_clean_test.rs`（`seed_checkpoint_commit`）：将 `10s` `read_dir` 盲等改为先 `spawn_blocking(ClientStorage::wait_for_background_tasks)`、再有界调用 `ClientStorage::repair_pending_object_index_updates(&db_path)` 排空残留标记并断言 `object-index-repair` 目录清零。
- **验收标准**：
  - [x] AC1: 本地通过 `cargo +nightly fmt --all -- --check`、stable + nightly 双版本 Clippy（`-D warnings`）、SQLite + pure-Redb 双后端 `ls_remote::pkt_line_boundary_tests` / `agent_clean_span_test` / `agent_clean_test`、重编 `libra`，以及 Codex 只读终审 `VERDICT: PASS`。
  - [x] AC2: 签名提交推送 `main@37599334` 后，`CodeQL Advanced`（`48449482113`）、`CodeQL - Code Quality`（`48449481389`）、`compat-rustfmt`、`compat-clippy` 与 `compat-redundancy` 全部全绿；`compat-offline-core-1/6`（`48449482150` / Job `148826418888`）验证原两项 `R261209-11` 修复均已通过（`3,790/3,791 passed`），仅余 `agent_push_test::seed_checkpoint_commit` 未做同步对账的单一失败转 `R261209-12` 收口。
- **验证回执**：
  - `cargo +nightly fmt --all -- --check`、stable/nightly `clippy -D warnings` 与 `cargo build --bin libra` 均退出 0；SQLite（`pkt_line_boundary_tests` `28/28`、`agent_clean_span_test` `1/1`、`command::agent_clean_test::` `16/16`）与 pure-Redb+queue（`pkt_line_boundary_tests` `28/28`、`agent_clean_span_test` `1/1`）全绿；Codex R19 只读终审 `P0: 0 · P1: 0 · P2: 0`（`VERDICT: PASS`）；远端 `main@37599334` 验证 `R261209-11` 两项目标均通过（`3,790/3,791 passed`），余下直连测试对账遗漏与高负载抖动移交 `R261209-12` 闭环。

---

### [R261209-12] CI (`37599334`): 补齐 `agent_push_test` 与全部直连夹具同步对账并加固高负载测试上限收口全绿关单

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-11`
- **触发问题（`48449482150` / Job `148826418888`，`/tmp/ci_48449482150_148826418888.log`，`3,790 passed / 1 failed`）**：
  - 唯一硬失败（3/3 次）：`libra::command_test command::agent_push_test::agent_push_after_prune_requires_force_rewrite_and_lease_protects`（`tests/command/agent_push_test.rs:274`）：`seed_checkpoint_commit` 经 `HistoryManager` 直连库路径入队后台 `object-index` 写操作后，高并发 SQLite 锁竞争下 `2s` 重试预算耗尽合法保留持久化 repair marker，而 `wait_for_seeded_object_index` 保持只读就绪校验且 `seed_checkpoint_commit` 未像 CLI 前置边界与 `R261209-11`（`agent_clean_test.rs`）那样先调用 `ClientStorage::repair_pending_object_index_updates` 有界回放排空；同理排查出 6 处同类直连夹具（`tests/helpers/reasoning_artifact.rs`、`tests/cloud_storage_backup_test.rs`、`tests/command/agent_checkpoint_export_test.rs`、`tests/command/mega2_traces_live_test.rs`、`tests/agent_review_workflow_test.rs`、`tests/agent_investigate_workflow_test.rs`）在分区 `2/6..6/6` 亦存在相同隐患。
  - 2 项高负载测试级 `FLAKY 2/3` 抖动：`tests/agent_doctor_repair_test.rs:5454`（`opencode_config_path_type_is_visible`，13 组夹具共 13 次 `init` + 26 次 `doctor` 连续子进程在 CI 高负载下总耗时达 `264.41s`，单次调用偶发超过 `15s` 硬阈值）与 `tests/command/config_test/types.rs:254`（`test_type_expiry_date_matrix`，循环外单一 `now` 跨越 6 次子进程产生 4s 时钟偏移）。
- **修复内容（纯测试夹具加固，零生产代码改动）**：
  - `tests/command/agent_push_test.rs`：在 `seed_checkpoint_commit` 调用 `wait_for_seeded_object_index` 前先有界调用 `ClientStorage::wait_for_background_tasks_until(... + 60s)`，再有界（`0..100`）调用 `ClientStorage::repair_pending_object_index_updates(&db_path)` 排空残留 marker；保持 `wait_for_seeded_object_index` 只读不变（维护 `agent_push_seed_readiness_rejects_terminal_marker` 等单测契约）并将等待上限与 `agent_push_seed_drains_object_index_queue` 统一拓宽至 `60s`。
  - 同类直连夹具统一加固：`tests/helpers/reasoning_artifact.rs`、`tests/cloud_storage_backup_test.rs`、`tests/command/agent_checkpoint_export_test.rs`（新增 `drain_and_reconcile_seeded_object_index` 接入 `seed_checkpoint_with_secret`/`seed_og13_legacy_checkpoint`/`seed_temporary_gc_checkpoint`）、`tests/command/mega2_traces_live_test.rs`、`tests/agent_review_workflow_test.rs`（`findings_retention_manifest` 改用 `wait_for_background_tasks_until(60s)` + 有界对账，及 `fix_rg_scoped_03_infrastructure_error_clean` 有界对账；显式保留 `L1642` 已删库路径不动）与 `tests/agent_investigate_workflow_test.rs`（`findings_retention_manifest` 改用 `wait_for_background_tasks_until(60s)` + 有界对账）。
  - 测试稳定性阈值修复：`tests/agent_doctor_repair_test.rs` 将 `opencode_config_path_type_is_visible` 单次子进程超时由 `15s` 拓宽至 `90s`；`tests/command/config_test/types.rs` 将 `test_type_expiry_date_matrix` 改为每次 CLI 调用前后即时采样 `[before - delta - 2, after - delta + 2]`。
- **验收标准**：
  - [x] AC1: 本地通过 `cargo +nightly fmt --all -- --check`、stable + nightly 双版本 Clippy（`-D warnings`）、SQLite + pure-Redb+queue 双后端受影响测试（及 `--no-run` 全量特性编译）、重编 `libra`，以及 Codex 只读终审 `VERDICT: PASS`。
  - [x] AC2: 签名提交推送 `main@04c7ef48` 后，`CodeQL Advanced`（`48484646447`）、`Code Quality: Push on main`（`48484644585`）、`compat-rustfmt`、`compat-clippy` 与 `compat-redundancy` 全部全绿；`compat-offline-core-1/6`（`48484646360` / Job `148945408318`）中 `R261209-12` 全部修复项均一次通过（`3,790/3,791 passed`），仅余 `agent_roster_test::pi_supported_enable_disable_and_bare_skip` 因宿主机 `PATH` 安装了 `pi` 可执行文件导致预期跳过失败，转 `R261209-13` 收口。
- **验证回执**：
  - `cargo +nightly fmt --all -- --check`、stable/nightly `clippy -D warnings` 与 `cargo build --bin libra` 均退出 0；SQLite（`command::agent_push_test::` `8/8`、`command::agent_checkpoint_export_test::` `15/15`、`test_type_expiry_date_matrix` `1/1`、`opencode_config_path_type_is_visible` `1/1`、`agent_review_workflow_test` `findings_retention_manifest` `1/1` + `fix_rg_scoped_03_infrastructure_error_clean` `1/1`、`agent_investigate_workflow_test` `findings_retention_manifest` `1/1`、`cloud_storage_backup_test --all-features --no-run`）与 pure-Redb+queue（`command::agent_push_test::` `6/6`、`test_type_expiry_date_matrix` `1/1`、`opencode_config_path_type_is_visible` `1/1`、`agent_review_workflow_test` `findings_retention_manifest` `1/1`、`agent_investigate_workflow_test` `findings_retention_manifest` `1/1`）全绿；Codex R23 只读终审 `P0: 0 · P1: 0 · P2: 0`（`VERDICT: PASS`）；远端 `main@04c7ef48` 验证 `R261209-12` 全项通过（`3,790/3,791 passed`），唯一剩余宿主机 `PATH` 隔离问题交 `R261209-13` 闭环。

---

### [R261209-13] CI (`04c7ef48`): 隔离 `agent_roster_test::pi_supported_enable_disable_and_bare_skip` 宿主机 `PATH` 收口全绿关单

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-12`
- **触发问题（`48484646360` / Job `148945408318`，`/tmp/ci_48484646360_148945408318.log`，`3,790 passed / 1 failed`）**：
  - 唯一硬失败（3/3 次）：`libra::command_test command::agent_roster_test::pi_supported_enable_disable_and_bare_skip`（`tests/command/agent_roster_test.rs:275:5`）：`base_libra_command` 默认透传系统 `PATH="/usr/bin:/bin:/usr/sbin:/sbin"`；`Omarchy-Server` 自托管节点安装系统 `pi` 后，`L269`（`libra agent enable`）与 `L285`（`libra agent enable --agent pi`）调用 `pi_runtime_is_installed()` 命中宿主机 `pi` 并直接安装，而非跳过/拒绝；同理 `L323`（`libra agent doctor --json`）也未隔离假 `pi` 目录前的系统 `PATH`。
- **修复内容（纯测试 `PATH` 隔离，零生产代码改动）**：
  - `tests/command/agent_roster_test.rs`：放开 `use super::run_libra_command_with_env` 跨平台导入；在 `pi_supported_enable_disable_and_bare_skip` 中新建空临时目录 `empty-bin`，对 `L269` 裸 `agent enable` 与 `L285` 显式 `agent enable --agent pi` 显式注入 `&[("PATH", empty_path)]`，并对 `L323` `agent doctor --json` 注入包含前置假 `pi` 目录的 `&[("PATH", path.as_str())]`，彻底隔离宿主机 `/usr/bin` 等路径。
- **验收标准**：
  - [x] AC1: 本地通过 `cargo +nightly fmt --all -- --check`、stable + nightly 双版本 Clippy（`-D warnings`）、SQLite + pure-Redb+queue 双后端 `command::agent_roster_test::`、重编 `libra`，以及 Codex R24 只读终审 `VERDICT: PASS`。
  - [x] AC2: 签名提交推送 `main@a5f4aeac` 后，`CodeQL Advanced`（`48524442321`）、`Code Quality: Push on main`（`48524442143`）、`Cancel superseded main Actions`（`48524442197`）、`compat-rustfmt`、`compat-clippy`、`compat-redundancy` 与 `compat-offline-core-1/6`（Job `149080981598`）全部全绿；后续 `compat-offline-core-2/6` 首次曝光的 `info_exclude_scope_test::info_attributes_resolve_from_the_local_gitdir` 与 `index_flag_preservation_test::test_history_commands_preserve_skip_worktree_matrix` 回归已连同全 12 分片本地 CI 对齐扫尾一并并入 `R261209-14` 闭环。
- **验证回执**：
  - `cargo +nightly fmt --all -- --check`、stable/nightly `clippy -D warnings` 与 `cargo build --bin libra` 均退出 0；SQLite（`command::agent_roster_test::` `11/11`）与 pure-Redb+queue（`command::agent_roster_test::` `11/11`）双后端全绿；Codex R24 只读终审 `P0: 0 · P1: 0 · P2: 0`（`VERDICT: PASS`）；远端 `main@a5f4aeac` `compat-offline-core-1/6` 首片历史首次全绿，`2/6` 新暴露回归及全分片收口交由 `R261209-14` 完成。

---

### [R261209-14] CI (`a5f4aeac`): 修复属性隔离、非稀疏 FF `skip_worktree` 与剪刀清理边界并完成全 12 分片本地 CI 对齐扫尾

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-13`
- **触发问题（`48524442410` `compat-offline-core-2/6` 回归及本地全 12 分片 CI 对齐预检）**：
  - 远端 `compat-offline-core-2/6` 首次曝光 2 项确定性生产回归：`command::info_exclude_scope_test::info_attributes_resolve_from_the_local_gitdir`（`info/attributes` 解析混入公共存储并泄漏至 linked worktree）与 `command::index_flag_preservation_test::test_history_commands_preserve_skip_worktree_matrix`（`B3 ff merge` 丢失非稀疏路径手动设置的 `skip_worktree` 位）。
  - 为避免逐片排队耗时，在本地按 CI 完全一致的隔离环境完整跑通全 6 分片 SQLite + 全部扩展目标（`backend_lib`/`doctest`/`otlp`/`keyring`/`upgrade`）及全 6 分片 pure-Redb+queue + 全部 6 项收尾目标（`storage_concurrency_stress_test`/dual `storage::`/`libra-migrate`/migration guards/`keyring`），在 `2/6..6/6` 中进一步排查并清零 5 类陈旧/缺特性门控/环境脆弱测试问题。
- **修复内容（5 个生产文件 + 9 个测试文件）**：
  - `crates/libra-core/src/utils/attributes.rs` 与 `src/command/archive.rs`：新增 `active_attribute_workdir` 并导出 `repo_info_attributes_paths`，严格限定按当前 worktree 本地 gitdir（兼容双布局 `.libra`/`.git`、`--git-dir`/`GIT_DIR` 与裸仓库）解析 `info/attributes`，禁止 linked worktree 继承主仓库公共存储；统一识别 `util::has_explicit_work_tree_override()`（修复 `--work-tree` 下 `archive :(top)` 与属性根判定）；并在 `tests/command/archive_test.rs` 新增双布局与 `--git-dir --work-tree :(top)` 回归测试。
  - `src/command/merge.rs` 与 `crates/libra-core/src/utils/index_ext.rs`：在 `apply_fast_forward_merge` 与 `reset_index_and_workdir_to_tree` 无 sparse 规则分支调用 `preserve_skip_worktree_from`，同步重算 `entry.flags.extended = entry.flags.extended_word().is_some()`，并新增单元测试 `preserve_skip_worktree_from_sets_extended_and_roundtrips_through_disk` 与集成测试 `test_non_sparse_fast_forward_merge_preserves_skip_worktree_and_extended_flag` 验证内存与落盘重载后两标志位均完整保留。
  - `src/command/commit.rs`（配合还原未改动的 `tests/command/commit_test.rs` 与 `HEAD` 一致）：按 `#982`（`CSN-13`）与 `t7600#17`/Git 文档契约，将无编辑器时的显式 `--cleanup=scissors` 截断精确收窄至 `cleanup_is_explicit && args.file.is_some()`（保留非编辑器 `-m` 与纯配置 `commit.cleanup=scissors` 对 cut-line 下文及 `MERGE_MSG`/`SQUASH_MSG` 块的保留行为）。
  - 测试稳定性与纯 Redb+queue 特性门控补齐：`tests/command/diff_test.rs`（`test_diff_algorithms` 采用重复样板代码区分 Myers 与 Patience）；`tests/command/completions_test.rs`（`pwsh_available()` 校验退出码 0 以跳过未配置 `mise` shim）；`tests/command/reset_patch_test.rs`（`R4` 退出码对齐 `128` + `LBR-CLI-003`）；`tests/command/hash_object_test.rs`（验证部分写入失败保持主错误信封纯净、`marker.is_file()`、`cloud sync` fail-closed `LBR-IO-002` 与后续 `status --short` 修复清理）；`tests/command/rev_list_rl538_test.rs`（3 项 `*_sqlite` 测试）、`tests/command/read_tree_test.rs`（`rt03_sqlite` 与 `rt03_remote_s3_dry_run_zero_write`）及 `tests/repo_hook_policy_test.rs`（2 项 `bridge_commit_still_runs_*` 与桥接 helper/imports）补全 `#[cfg(feature = "storage-sqlite")]` 门控。
- **验收标准**：
  - [x] AC1: 完成本地全 6 分片 SQLite + 全 6 分片 pure-Redb+queue CI 对齐扫尾及修复后跨后端交叉复验，通过 `cargo +nightly fmt --all -- --check`、stable/nightly `clippy -D warnings`、`RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc`、`compat_matrix_alignment`、重编 `libra`，以及 Codex R27 只读终审 `VERDICT: PASS`。
  - [x] AC2: 签名提交推送 `main@21d8ff3a` 后，`CodeQL Advanced`（`48629443619`）、`CodeQL - Code Quality`（`48629442518`）、`Cancel superseded main Actions`（`48629443299`）、`compat-rustfmt`、`compat-clippy`、`compat-redundancy` 与 `compat-offline-core-1/6..3/6` 全部全绿（`R261209-14` 修复项验证通过）；`compat-offline-core-4/6`（`149729053395`）双运行器同宿资源竞争暴露的两处高负载竞态与超时根因已移交 `R261209-15` 彻底闭环。
- **验证回执**：
  - 本地全量 SQLite 对齐扫尾（`p1` `3791/3791`、`p6` `3634/3634`、`backend_lib` `1/1`、`doctest` `12/12` [3 ignored]、`otlp` `2/2`、`keyring` `1/1`、`upgrade` `40/40`，余下 5 类模块经修复后在隔离 CI 环境 `/tmp/local_ci_sqlite_5fixes.log` 验证 `93/93` 全绿）；
  - 本地全量 pure-Redb+queue 对齐扫尾（`p3` `3561/3561`、`p4` `3541/3541`、`redb_stress` `1/1`、`dual_storage_lib` `214/214`、`dual_libra_migrate` `2/2`、`dual_migration_guards` `3/3`、`redb_keyring` `1/1`、`dual_keyring` `1/1`，余下 7 项仅 SQLite 测试补齐特性门控后复验 `--no-deps` Redb `clippy -D warnings`、`repo_hook_policy_test` Redb `6/6` / SQLite `8/8`、`read_tree_test`/`rl538::rl07_` Redb `113/113` / 5 项 SQLite 门控 `5/5` 全绿）；
  - Codex R25/R26 反馈全部关闭后最终回归与静态门禁：`libra-core` `utils::(attributes|index_ext)` (`16/16`) 与 `utils::index_ext` (`8/8`)、SQLite 与 pure-Redb `command_test` 定向验证（R25 后 `38/38` + `38/38`，R26 后 `7/7` + `7/7`）、`cargo +nightly fmt --all -- --check`、stable/nightly `clippy -D warnings`、`cargo doc`、`compat_matrix_alignment` (`1/1`) 与 `cargo build --bin libra` 均退出 0；Codex R27 只读终审 `P0: 0 · P1: 0 · P2: 0`（`VERDICT: PASS`）；推送 `main@21d8ff3a` 后 `1/6..3/6` 与 `CodeQL`/静态门禁全绿，剩余 `4/6` 竞争根因交 `R261209-15` 收尾。

---

### [R261209-15] CI (`21d8ff3a`): 同步回放 `operation` 快照/视图 `object-index` 批量标记、类型化锁竞争分类并锚定 `live_pipeline` 终端宽限测试截止时间

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-14`
- **触发问题（`48629444901` / Job `149729053395`，`/tmp/ci_48629444901_149729053395.log`，`3,682 passed / 2 failed` + `19 flaky`）**：
  - 在 `Omarch-Server` / `Omarchy-Server` 同宿自托管节点与 PR `#1109`（`48707998217`）并发负载下，`compat-offline-core-4/6` 暴露 2 项 `3/3` 失败与 19 项后台索引残留 `FLAKY`：
    1. `command::index_flag_test::add_replays_object_index_markers_in_batches`（`left: 7, right: 0`）及 19 项 SQLite busy（`2/6` 残留 marker）：`operation::middleware` 在前置/后置快照及视图写入时按旧后台队列入队约 6–7 个对象索引更新，随即与后续连续 `synchronous=FULL` `operation_log` 事务争抢 SQLite 写锁并耗尽 `2s` 后台重试预算；Redb 场景下回放前若未释放只读 `git_store_opt` 句柄亦会阻断可写打开，且 `DatabaseError::DatabaseAlreadyOpen` 原被映射为 `BackendInternal` 而非瞬态锁竞争。
    2. `capture::live_pipeline::live_pipeline_tests::terminal_deadline_during_live_coverage_reservation_settles_pending`：`reserve_capture_catalog_until` 落盘 `synchronous=FULL` 后再固定相对睡眠 `1_100ms`，在慢盘负载（`T_setup >= 150ms`）下突破 `from_budget_millis(1_000) + HOOK_TERMINAL_SETTLEMENT_GRACE(250ms)`，导致无检查点终端结算在启动前即超时失败。
- **修复内容（11 个修改文件，生产预算/fsync/250ms 宽限常量保持不变）**：
  - `crates/libra-core/src/storage/error.rs`、`crates/libra-core/src/storage/opener.rs`、`crates/libra-core/src/storage/redb/mod.rs`、`crates/libra-gui/src/data/state.rs`：新增类型化 `StorageBackendError::DatabaseLocked { role, detail }` 与 `StorageBackendError::is_transient_lock_contention()`，将 Redb `DatabaseError::DatabaseAlreadyOpen` 统一映射为 `DatabaseLocked`（中性诊断文案 `"already open or held by another writer"`），并在 `libra-gui` 归类为 `SourceState::Busy`。
  - `crates/libra-core/src/utils/client_storage.rs`、`crates/libra-core/src/internal/operation/snapshot.rs`、`crates/libra-core/src/internal/operation/middleware.rs`：
    - 新增 `ClientStorage::end_object_index_batch_replayed` / `flush_object_index_batch_replayed`、类型化 `ObjectIndexRepairError`、共享页面读取辅助 `load_pending_object_index_page`、以及带预算退避的 `retry_sqlite_busy_with_budget`；在无进度（`outcome.repaired == 0`）或遇瞬态 SQLite/Redb/repair-lock 忙碌时立即终止页循环并保留 marker 待预检重放，非忙碌错误严格传播，页数受 `max_pages` 严格上界约束；Redb 修复分支显式使用 `ConfigStore::get` 后立即 `drop(config_store)` 再可写打开 `git_store`。
    - `WorkspaceSnapshotter::capture` 与 `operation::middleware` 前后置阶段改用 `ScopedObjectIndexBatch`（`Drop` 回滚/丢弃未提交批次）+ 同步页回放，并在前后置 `git_refs` 读取后立即 `drop(git_store_opt.take())` 释放 Redb 只读句柄；生产 `OBJECT_INDEX_RETRY_BUDGET_DEFAULT_MS = 2_000` 与 `STORAGE_CONFIG_BUSY_BUDGET = 5s` 保持不变。
    - 新增单测覆盖：多层嵌套 `end_object_index_batch_replayed`、非忙碌/畸形 marker 错误传播、SQLite 忙碌延迟、`DatabaseLocked`/零进度 locked shard 即时终止、Redb 独占锁 `DatabaseLocked` 延迟与释放后完整重放、`ObjectIndexRepairError` 分类及 `database_already_open_maps_to_typed_database_locked`。
  - `crates/libra-ai/src/coverage_gate.rs`、`crates/libra-ai/src/capture/live_pipeline.rs`、`crates/libra-ai/src/capture/live_checkpoint.rs`、`crates/libra-ai/src/capture/live_pipeline_tests.rs`：在 `#[cfg(test)]` 注入 deadline 锚定的 `with_live_reservation_turn_sleep_until` 与 `delay_live_coverage_after_reservation_past_deadline`，并为 3 个宽限毫秒级测试临时数据库设置 `PRAGMA synchronous = OFF` 消除慢盘 fsync 漂移；生产 `HOOK_TERMINAL_SETTLEMENT_GRACE = 250ms`、`COVERAGE_ABANDONMENT_RECOVERY_GRACE = 250ms` 与 `SqliteSynchronous::Full` 保持不变。
- **验收标准**：
  - [x] AC1: 本地通过 SQLite + pure-Redb + 双特性 `storage::` 定向全套单测/集成测试、`libra-gui`、`libra-ai`、`compat_agent_architecture_guard`、`compat_matrix_alignment`、`cargo +nightly fmt --all -- --check`、stable + nightly + Redb Clippy（`-D warnings`）、`cargo doc`、`cargo build --bin libra` 及 Codex R31 只读终审 `VERDICT: PASS`。
  - [x] AC2: 签名提交推送 `main@d1b28c5a` 后，`CodeQL - Code Quality`（`48800191481`）、`Cancel superseded main Actions`（`48800192962`）、`compat-rustfmt`、`compat-clippy` 与 `compat-redundancy` 全部通过；`compat-offline-core-1/6`（Job `150042747653`）暴露了“持久化标记成功后，SQLite 写拒绝触发器导致的回放失败误将 `Err` 向上抛为 `MarkerBatchFlush` / `LBR-IO-002`”语义回归（`commit_with_index_failure_warns_when_cloud_configured` 与 `commit_with_terminal_index_failure_is_repaired_without_recommitting`），已转 `R261209-16` 收口。
- **验证回执**：
  - `libra-core` SQLite `278/278`、pure-Redb `279/279`、双特性 `storage::` `215/215`、`libra-gui` `--lib` `134/134`、`libra-ai` SQLite `52/52`、`command_test` SQLite `108/108` 与 pure-Redb+queue `108/108`、`compat_agent_architecture_guard` `65/65`、`compat_matrix_alignment` `1/1` 全绿；
  - `cargo +nightly fmt --all -- --check`、`cargo clippy -p libra-core --no-default-features --features storage-redb --all-targets -- -D warnings`、`cargo clippy -p libra --no-deps --no-default-features --features storage-redb,storage-queue --lib --bins -- -D warnings`、workspace stable/nightly `clippy -D warnings`、`RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features` 与 `cargo build --bin libra` 均退出 0；R30 P2 文案修正后复验（`/tmp/r261209_15_r31_precheck.log`）通过 fmt、纯 Redb 定向 `7/7`、双特性 `storage::` `215/215`、Redb+全特性 Clippy 与编译检查；
  - Codex R31 只读终审（`codex_audit_r31.txt`）返回 `P0: 0 · P1: 0 · P2: 0`（`VERDICT: PASS`）；推送 `main@d1b28c5a` 后 `1/6` 暴露的后回放契约偏差由 `R261209-16` 修复闭环。

---

### [R261209-16] CI (`d1b28c5a`): 保留持久化修复标记后将同步回放非忙碌失败归入失败计数，并跨 `spawn_blocking` 透传 `IndexWorkScope` 与 `RetryBudgetHandle`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-15`
- **触发问题（`48800192961` / Job `150042747653`，`compat-offline-core-1/6` 3/3 失败）**：
  - `command::cloud_test::commit_with_index_failure_warns_when_cloud_configured`（`tests/command/cloud_test.rs:1007`，期望退出码 `9` + `LBR-WARN-001`，实际退出码 `128` + `LBR-IO-002`）与 `command::commit_test::commit_with_terminal_index_failure_is_repaired_without_recommitting`（`tests/command/commit_test.rs:2905` -> `tests/command/mod.rs:535`，期望本地提交完成，实际退出码 `128`）；同类 `cloud_test` 契约亦包含 `commit_with_index_failure_is_quiet_without_cloud_config`、`commit_index_failure_respects_zero_retry_budget` 与 `commit_index_failures_share_one_sleep_budget`。
  - 根因：按 Libra 既定契约（`src/cli.rs:5235-5298,8691-8737`、`src/command/add.rs`），**修复标记持久化**（`persist_index_repair_marker_batch`）失败必须 fail-closed 返回 `Err`（`LBR-IO-002` / `MarkerBatchFlush`），而**持久化成功之后**的 `object_index` 写库拒绝（如测试触发器 `test object-index write rejection`）不得中止前台 Git/operation 命令（`add`/`commit`/`snapshot`），必须将持久化的修复标记保留在磁盘上并计入当前调用 `background_index_failure_count`，使配置云环境退出 `9` 告警、未配置云环境静默成功、而 `libra cloud sync` 继续 fail-closed 拦截。此外，`load_pending_object_index_updates` 运行在 `tokio::task::spawn_blocking` 阻塞线程上，未继承 `tokio::task_local!` 中的 `ACTIVE_INDEX_WORK_SCOPE` 与 `RetryBudgetHandle`。
- **修复内容（`crates/libra-core/src/utils/client_storage.rs`）**：
  - `flush_object_index_batch_replayed`：继续对 `persist_index_repair_marker_batch(&msgs)` fail-closed 返回 `Err` 并保留返回的 `marker_paths`；有界页循环中不再将 `ObjectIndexRepairError::Permanent` 作为命令 `Err` 上抛，而是在 `!completed_all_pages` 时按 `marker_paths`（去重）检查尚未退休的标记（`symlink_metadata` 非 `NotFound`），对每条未修复记录调用一次 `record_index_update_failure(msg)`、按瞬态竞争/非忙碌错误记录结构化 `tracing::warn!` 并返回 `Ok(count)`。
  - `load_pending_object_index_page` / `load_pending_object_index_updates`：在进入 `tokio::task::spawn_blocking` 前先捕获活跃的 `current_index_work_scope()` 与 `active_or_fresh_retry_budget()` 并传入读取器，保证每个加载出的 `IndexUpdateMsg` 均准确共享调用级 `failure_counter`、`pending_counter` 与 `RetryBudgetHandle`。
  - 单测加固：`nested_end_object_index_batch_replayed_defers_until_outermost_and_retires_markers`（校验零失败计数）、`flush_object_index_batch_replayed_records_non_busy_replay_failures_without_aborting_command`（校验 `update_failure: true` 记 `+2` 且清障可完整重放、畸形 `broken.json` 共存时记 `+1` 且阻塞式 `repair_pending_object_index_updates` 仍 fail-closed）、以及包裹 `with_background_index_failure_scope` 的 SQLite busy（`+2`）、zero-progress locked shard（仅未修复锁分片 `+1`）与 Redb 独占锁 `DatabaseLocked`（`+2`）失败计数及恢复断言。
- **验收标准**：
  - [x] AC1: 本地通过 SQLite + pure-Redb+queue `libra-core` 与完整受影响 `command_test`（含全部 5 项 `cloud_test` / `commit_test` 写拒绝契约用例）、`compat_agent_architecture_guard`、`compat_matrix_alignment`、`cargo +nightly fmt --all -- --check`、Redb/全特性 stable + nightly Clippy（`-D warnings`）、`cargo doc`、`cargo build --bin libra`，以及 Codex R32 只读终审 `VERDICT: PASS`。
  - [x] AC2: 签名提交推送 `main@6159cc4b` 后，`Cancel superseded main Actions`（`48818434018`）、`CodeQL Advanced`（`48818434033`）、`CodeQL - Code Quality`（`48818433144`）、`compat-clippy`、`compat-rustfmt`、`compat-redundancy` 与首片 `compat-offline-core-1/6`（`150108216072`）全部通过（彻底消除 `object-index` 与云同步写拒绝回归）；`compat-offline-core-2/6`（`150263126405`）暴露的高负载饱和超时与 spool 重试分类问题已转 `R261209-17` 收口。
- **验证回执（`/tmp/r261209_16_precheck.log`）**：
  - `cargo +nightly fmt --all -- --check` PASS；`libra-core` SQLite `278/278`、pure-Redb `279/279` 全绿；
  - `command_test` 定向（`cloud_test` + `commit_with_terminal_index_failure_is_repaired_without_recommitting` + `hash_object_test` + `agent_clean_test` + `add`/`update_index_test`/`op_test`/`ps02`/`fp10`）：SQLite `676/676`、pure-Redb+queue `646/646` 全绿（其中 `commit_with_index_failure_warns_when_cloud_configured`、`commit_with_terminal_index_failure_is_repaired_without_recommitting`、`commit_with_index_failure_is_quiet_without_cloud_config`、`commit_index_failure_respects_zero_retry_budget` 与 `commit_index_failures_share_one_sleep_budget` 均通过）；
  - `compat_agent_architecture_guard` `65/65`、`compat_matrix_alignment` `1/1`、`cargo clippy -p libra-core --no-default-features --features storage-redb --all-targets -- -D warnings`、`cargo clippy -p libra --no-deps --no-default-features --features storage-redb,storage-queue --lib --bins -- -D warnings`、workspace stable/nightly `clippy -D warnings`、`RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features` 与 `cargo build --bin libra` 均退出 0；
  - Codex R32 只读终审（`codex_audit_r32.txt`）返回 `P0: 0 · P1: 0 · P2: 0`（`VERDICT: PASS`）；推送 `main@6159cc4b` 后 `1/6` 全绿，`2/6` 饱和超时项移交 `R261209-17` 闭环。

---

### [R261209-17] CI (`6159cc4b`): 放宽饱和运行器下的测试看门狗与测试未指定子代理预算、调高收敛测试 `busy_timeout`，并补全 spool 期限异常重试分类

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-16`
- **触发问题（`48818433944` / Job `150263126405`，`/tmp/ci_48818433944_150263126405.log`，`3,741 passed / 3 failed / 3 flaky`）**：
  - 在自托管运行器高并发负载下（`Omarch-Server` 并行 PR `#1109` 跑批），`compat-offline-core-2/6` 暴露 3 项 `3/3` 超时失败、3 项 `TRY 1 FAIL -> TRY 2 PASS` 抖动，及同构监督进程看门狗隐患（`ignore_tests.rs`）：
    1. `command::init_conversion_test::init_conversion_replaced_default_libraignore_restored_on_signal_rollback`（`tests/command/init_conversion_test.rs:1597`，`3/3` 于 `~20.1s` 超时）：命中硬编码 `wait_for_condition(20s)` / `wait_child_with_watchdog(20s)`（同类 `20s`/`30s` 限制亦存在于同文件 `m_fail_f7`、`m_fail_f8`、`m_crash_c7`，且测试专用暂停点 `init_conversion::wait_for_resume_file()` 上限仅 `60s`）。
    2. `libra-ai` `subagent_content::tests::subagent_content_prune_repoints_current_source_leaf`（`crates/libra-ai/src/subagent_content.rs:11761`，`3/3` 失败）：夹具调用 `capture_discovered_subagent_contents(..., None)` 时落入 `L7438` `Duration::from_secs(5)` 兼容兜底，饱和 I/O 下超过 `5s` 触发 `SubagentCaptureDeadline`。
    3. `libra-core` `internal::operation::middleware::lease_tests::linked_scope_operation_runs_while_main_scope_is_held`（`crates/libra-core/src/internal/operation/middleware/lease_tests.rs:98`，`ready=false` 于 `30–38.9s` 超时）：子进程执行 `Fixture::open(true)`（80 个 SQLite 迁移）超过 `30s` `startup_deadline`；同类监督测试 `crates/libra-core/src/internal/operation/snapshot/ignore_tests.rs` 亦使用 `30s` / `5s` 紧看门狗。
    4. `libra::db_migration_test` `branch_convergence::concurrent_config_branch_upgraders_claim_the_copy_and_barrier_once`（`TRY 1` `database is locked`）：`branch_convergence.rs` 使用默认 `5s` `connect(&url)` 而非并发迁移测试要求的 `connect_with_busy_timeout_secs(&url, 60)`。
    5. `libra-ai` `capture::live_checkpoint::tests::reasoning_partial_outcome_reaches_actual_live_handlers`（`TRY 1` `catalog_transaction` `SQLITE_BUSY`）：直连 `sea_orm::Database::connect`（默认 `5s`）未启用 `60s` `busy_timeout`。
    6. `libra::agent_subagent_content_test::claude_hook_captures_partial_subagent_content_once_as_unresolved`（`TRY 1` `capture spool drain: 1 queued capture event(s) ... moved to quarantine`）：生产 `capture::drain::is_retryable` 仅匹配 `"exceeded its deadline"` 与 `CaptureCatalogError::DeadlineExceeded` / `CheckpointStoreError::DeadlineExceeded`，遗漏 `capture_deadline_exhausted(error)`（`SubagentCaptureDeadline` 文案为 `"exceeded its command deadline"`）、`SubagentDiscoveryDeadline` 与 `TracesMarkerDeadlineExceeded`，导致瞬态超时误将合法排队事件永久隔离。
- **修复内容（9 个修改文件，生产预算常量与架构守卫严格保持不变）**：
  - `tests/command/init_conversion_test.rs` & `src/command/init_conversion.rs`：新增测试常量 `PAUSE_WAIT_TIMEOUT = 120s` 与 `CHILD_WATCHDOG_TIMEOUT = 120s` 覆盖 `m_fail_f7`/`m_fail_f8`/`m_crash_c7`/`replaced_default_libraignore_restored_on_signal_rollback`；将测试专用 failpoint `wait_for_resume_file()` 上限由 `60s` 调高至 `180s`。
  - `crates/libra-ai/src/subagent_content.rs`：新增 `UNSPECIFIED_SUBAGENT_CAPTURE_BUDGET`（`#[cfg(not(test))]` 严格保持 `5s`，`#[cfg(test)]` 为 `60s`）并在 `capture_discovered_subagent_contents_inner` `None` 分支复用；不改动 `safe_content_projection_until` 调用形态及生产截止时间契约。
  - `crates/libra-core/src/internal/operation/middleware/lease_tests.rs` & `crates/libra-core/src/internal/operation/snapshot/ignore_tests.rs`：将监督进程看门狗调宽为 `STARTUP_WATCHDOG_TIMEOUT = 120s` 与 `EXECUTION_WATCHDOG_TIMEOUT = 60s`。
  - `tests/db_migration/branch_convergence.rs` & `tests/db_migration_test.rs`：`concurrent_config_branch_upgraders_claim_the_copy_and_barrier_once` 关闭 setup 连接后以 `connect_with_busy_timeout_secs(&url, 60)` 打开 `left`/`right`（并移除无用 `connect` 导入）；将 `connect_with_busy_timeout` 默认超时从 `5s` 调整至与生产一致的 `30s`。
  - `crates/libra-ai/src/capture/live_checkpoint.rs`：在 `reasoning_partial_outcome_reaches_actual_live_handlers` 及同文件同类真实回调测试处改用 `establish_connection_with_busy_timeout(..., 60s)`。
  - `crates/libra-ai/src/capture/drain.rs`：`is_retryable()` 补充 `crate::subagent_content::capture_deadline_exhausted(error)`、`SubagentDiscoveryDeadline`、`TracesMarkerDeadlineExceeded` 及 `"exceeded its command deadline"` 模式，保留 `SPOOL_REPLAY_CAPTURE_BUDGET = 30s` 不变；并在 `capture_spool_treats_deadline_expiration_as_retryable` 新增上述 3 类期限异常及非重试永久错误的否定断言。
- **验收标准**：
  - [x] AC1: 本地通过 SQLite + Redb/Redb+queue 目标全套测试、`compat_agent_architecture_guard`（`65/65`）、`compat_matrix_alignment`（`32/32`）、`cargo +nightly fmt --all -- --check`、Redb/全特性 stable + nightly Clippy（`-D warnings`）、`cargo doc`、`cargo build --bin libra`，以及 Codex R33 只读终审（`P0: 0 · P1: 0 · P2: 0 · P3: 0`，`APPROVE`）。
  - [x] AC2: 签名提交推送 `main@477ac29d` 后，`Cancel superseded main Actions`（`48907774922`）、`CodeQL - Code Quality`（`48907774490`）、`CodeQL Advanced`（`48907774931`）、`compat-clippy`、`compat-redundancy`、`compat-rustfmt` 以及 `compat-offline-core-1/6` 至 `4/6` 全部通过（且 `2/6` 零失败、零抖动一次过）；`compat-offline-core-5/6`（`150675129332`，`3,656/3,658 passed, 0 flaky`）暴露的 2 项纯测试夹具失败已转 `R261209-18` 收口。
- **验证回执（`/tmp/r261209_17_precheck.log`、`/tmp/r261209_17_precheck2.log`）**：
  - SQLite 定向：`command::init_conversion_test::` `29/29`、`subagent_content::tests::subagent_content_prune_repoints_current_source_leaf` `1/1`、`LIBRA_RUN_CAPTURE_TESTS=1 capture::drain::tests::` `4/4`、`reasoning_partial_outcome_reaches_actual_live_handlers` `1/1`、`subagent_content::tests::` `59/59`、`lease_tests::` `13/13`、`ignore_tests::` `12/12`、`db_migration_test branch_convergence::` `7/7`、`db_migration_test concurrent_` `6/6`、`agent_subagent_content_test` `6/6`、`compat_agent_architecture_guard` `65/65`、`compat_matrix_alignment` `32/32` 全绿；
  - Redb / Redb+queue 定向：`libra-core --features storage-redb` `lease_tests::` `13/13` & `ignore_tests::` `12/12`、`LIBRA_RUN_CAPTURE_TESTS=1 libra-ai --features storage-redb` & `--features storage-redb,storage-queue` `capture::drain::tests::` 各 `4/4`、`libra --features storage-redb,storage-queue` `command::init_conversion_test::` `29/29`、`libra-core` Redb clippy 与 `libra` Redb+queue clippy（`-D warnings`）全绿；
  - 末次编辑后终验：`cargo +nightly fmt --all -- --check`、`db_migration_test branch_convergence::` `7/7`、`db_migration_test concurrent_` `6/6`、workspace stable/nightly `clippy --all-targets --all-features -- -D warnings`、`RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features` 与 `cargo build --bin libra` 均退出 0；
  - Codex R33 只读审计（`codex_audit_r33.txt`）返回 `(P0: 0, P1: 0, P2: 0, P3: 0; total: 0) and APPROVE`（推送 `main@477ac29d` 后 `1/6..4/6` 与 CodeQL 全绿，`5/6` 仅余 2 项测试夹具失败移交 `R261209-18`）。

---

### [R261209-18] CI (`477ac29d`): 隔离 `http_test` `413` 提前拒绝辅助与全路径 HTTP 帧校验、放宽就绪/预检屏障等待，并上调 `live_checkpoint::tests::deliver` 超时至 60s

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-17`
- **触发问题（`48907775066` / Job `150675129332`，`/tmp/ci_48907775066_150675129332.log`，`3,658` 测运行 `3,656 passed / 0 flaky / 2 failed`）**：
  1. `libra::agent_mcp_suite::http_test::oversized_body_is_413`（`tests/agent_mcp_suite/http_test.rs:315`，`3/3` 失败，`Broken pipe`）：`send_raw_http` 在写入请求头后分写 >256 KiB 请求体；当服务端根据 `Content-Length` 提前合法返回 `413 Payload Too Large` 并关闭连接时，`stream.write_all(body).expect(...)` 在读取缓冲区中已就绪的 `413` 响应前即因 `BrokenPipe` panic。
  2. `libra-ai` `capture::live_checkpoint::tests::reasoning_actual_terminal_seal_then_store_preserves_owned_carrier`（`crates/libra-ai/src/capture/live_checkpoint.rs:7396`，`3/3` 失败，`capture checkpoint deadline elapsed before the write began`）：`#[cfg(test)]` 辅助函数 `deliver()`（`L7024`）使用硬编码 `CaptureDeadline::from_budget_millis(5000)`，在拉起真实 helper 二进制并执行检查点事务时受饱和负载影响超过 `5s`（同一测试后续 `replay_for_doctor` 已使用 `60s`）。
- **修复内容（仅 2 个测试文件，0 生产代码改动）**：
  - `tests/agent_mcp_suite/http_test.rs`：
    - 经 Codex R34（发现宽容任意读取重置会掩盖截断 `200` 响应的 P1）与 R35（指出 loopback `SO_SNDBUF` 吸收完整 256 KiB 请求体后服务端提前关闭仍会触发只读端重置的 P2）迭代加固：抽取共享内核 `send_raw_http_inner(..., allow_early_reject_close)`，保留默认 `send_raw_http` 严格模式（`allow_early_reject_close = false`，写/刷/读任一步骤断连均立即 panic），并新增专用 `send_raw_http_early_reject`（`allow_early_reject_close = true`）仅用于 `oversized_body_is_413` 与 `server_survives_413`。
    - 在 `parse_http_response` / `parse_http_response_with_framing_check`（配合 `validate_chunked_complete`）强制校验响应体 `Content-Length` 精确长度与 `Transfer-Encoding: chunked` 终结分块，且当 `early_reject` 路径发生读取重置时要求响应必须具备显式帧头且未截断。
    - 将 `HttpServer::spawn` 就绪超时（`15s`）及 5 处 `ready_file` 轮询 `wait_deadline`（`10s`）统一放宽至 `60s`。
  - `crates/libra-ai/src/capture/live_checkpoint.rs`：将 `#[cfg(test)] async fn deliver()`（`L7024`）预算由 `5_000ms` 放宽至 `60_000ms`。
- **验收标准**：
  - [x] AC1: 本地通过 SQLite + Redb+queue `agent_mcp_suite::http_test`、`live_checkpoint::tests::reasoning_`、`compat_agent_architecture_guard`（`65/65`）、`compat_matrix_alignment`（`32/32`）、`cargo +nightly fmt --all -- --check`、Redb+queue/workspace stable+nightly Clippy（`-D warnings`）、`cargo doc`、`cargo build --bin libra`，以及 Codex R36 只读终审（`P0: 0 · P1: 0 · P2: 0`，`VERDICT: PASS`）。
  - [x] AC2: 签名提交推送 `main@12a19b74b` 后，`CodeQL Advanced`（`49053862229`）、`CodeQL - Code Quality`（`49053861746`）、`compat-rustfmt`、`compat-clippy`、`compat-redundancy`、全部 6 个 `compat-offline-core` 分片以及 `compat-redb-queue-1/6`..`3/6` 全部通过（本地全量 SQLite `22,276/22,276` 与 Redb+queue `21,601/21,601` 亦一次全绿）；`compat-redb-queue-4/6`（`151190052927`，`3,541/3,542 passed`）暴露的单条 diff 斑马测试墙钟超时失败移交 `R261209-19` 收口。
- **验证回执（`/tmp/r261209_18_precheck.log`、`/tmp/r261209_18_precheck3.log`）**：
  - `libra-ai` SQLite `capture::live_checkpoint::tests::reasoning_` `6/6`（`precheck.log`）；末次 `http_test.rs` 终改后（`precheck3.log`）：`cargo +nightly fmt --all -- --check` PASS、SQLite `agent_mcp_suite::http_test::` `72/72`、`compat_agent_architecture_guard` `65/65`、`compat_matrix_alignment` `32/32`、Redb+queue `oversized_body_is_413` `1/1` 与 `server_survives_413` `1/1`、Redb+queue 与 workspace stable/nightly `clippy -D warnings`、`cargo doc --no-deps --all-features` 与 `cargo build --bin libra` 均退出 0；
  - Codex 审计闭环：`codex_audit_r34.txt`（`P0:0 · P1:1 · P2:0`）-> `codex_audit_r35.txt`（`P0:0 · P1:0 · P2:1`）-> `codex_audit_r36.txt`（`P0: 0 · P1: 0 · P2: 0 · VERDICT: PASS`）；Run `49053862167` 重跑通过 `compat-offline-core-1/6..5/6 + compat-offline-core`（含上次 `5/6` 两项）及 `compat-redb-queue-1/6..3/6`，唯一剩余失败 `compat-redb-queue-4/6`（`151190052927`）已转 `R261209-19`。

---

### [R261209-19] CI (`12a19b74b`): 预解析 `compute_move_tags_zebra_indent` 缩进分组与逆序索引、限定双引擎回放距离，并固化确定性工作量与 Debug 墙钟门禁

- **Lifecycle**: `done` | **Acceptance**: `remote-ci-passed` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-18`
- **触发问题（`49053862167` / Job `151190052927`，`/tmp/ci_49053862167_151190052927.log`，`3,542` 测运行 `3,541 passed / 1 failed`）**：
  - 在自托管笔记本运行器 8 并发未优化 Debug 构建（`CARGO_PROFILE_TEST_DEBUG: 0`、`NEXTEST_TEST_THREADS: 8`）下，`compat-redb-queue-4/6` 仅余 1 条单测 3 次重试均因墙钟阈值失败：
    - `libra command::diff::render::zebra_tests::compute_move_tags_zebra_handles_periodic_blocks_within_linear_bound`（`src/command/diff/render.rs:4317:9`）：3 次重试分别耗时 `995.98ms`、`996.56ms`、`977.86ms`（单测断言 `< 500ms`；本地桌面端为 `150–180ms`）。
  - 根因：
    1. `compute_move_tags_zebra_indent` 在内层候选循环（最多 `128` 候选 × `8,000` 行）中逐次重复调用 `diff_line_body`、`leading_indent`（迭代器链）与整串 `cur_rest != mat_rest` / `opp_runs.get(cur_rest)` 哈希查找；
    2. `zebra_tests`（`< 500ms`）与同文件 `order_tests::apply_orderfile_handles_adversarial_multi_star_pattern_within_budget`（`< 5ms`）在未优化 Debug 并发环境缺少足够调度余量；
    3. 进一步源码审计发现两项既有边界隐患：超过 512 个不同缩进组后的 `MatchLonger` / `CurrentLonger` 对称查找覆盖不足，以及双引擎 `rewind_steps` 按次数而非回放距离计数导致的低 `alnum` 区块 `Θ(n²)` 回放风险。
- **修复内容（仅 1 个源文件 `src/command/diff/render.rs`，算法判定/限幅/交替与消光语义完全等价并修复既有边界缺陷）**：
  - `leading_indent` 改用字节索引 `while` 循环；新增私有 `ParsedIndentLine<'a>`（`kind`、`ws`、`rest_id`、`empty_body`）、`line_alnum: Vec<usize>`、引用传参 `compute_ws_delta_parsed` 与共享辅助 `push_ws_group_runs`。
  - 新增 `WsRunIndex` 按前导空白 `ws` 对 Run 分组并在超过 `MAX_ZEBRA_INDENT_SCAN`（`512`）组时于首轮遍历后按需构建无深度上限的逆序排序索引 `sorted_by_rev_ws`（结合 `partition_point` 范围查找 `MatchLonger` / 精确匹配、`common_suffix_len` 有界 LCP 跳跃查找 `CurrentLonger` 与空缩进 `""` 兜底）；常规 ≤512 组 diff 零额外分配与排序。
  - 在 `compute_move_tags_zebra_exact` 与 `compute_move_tags_zebra_indent_impl` 双引擎中均按 `replay_distance = prev_len.saturating_sub(1)` 扣减回放预算（`indent` 引擎使用 `flat.len() * 4 + 256`），消除低 `alnum` 场景 `Θ(n²)` 回放，并通过 `compute_move_tags_zebra_indent_impl<const TRACK_WORK: bool>` 将生产路径（`TRACK_WORK = false`，零运行时计数开销）与测试工作量统计（`compute_move_tags_zebra_indent_with_work`）统一。
  - 单测与门禁加固（响应 Codex R37–R41 连续复核）：
    - `order_tests::apply_orderfile_handles_adversarial_multi_star_pattern_within_budget`：Debug 墙钟上限 `50ms`，并叠加 `apply_orderfile_with_budget(..., 2_000)` 确定性工作预算断言；
    - `zebra_tests`：`MAX_ZEBRA_LINEAR_TEST_BUDGET = Duration::from_millis(750)`（严格低于 CI 978–996ms 退化路径并留足优化后跑批余量），并校验 `flat_indent`（`work_steps <= flat_indent.len() * 2 + 16`）、`pairs = 2_000` 周期基准及增量边际步数（`step_delta <= line_delta * MAX_ZEBRA_INDENT_CANDIDATES + MAX_ZEBRA_INDENT_SCAN * 2`）；
    - 新增 `compute_move_tags_zebra_indent_preserves_empty_wildcard_and_incompatible_ws_semantics`、`compute_move_tags_zebra_indent_matches_compatible_run_beyond_scan_cap`（覆盖 A 重复不兼容、B 600 异构 `CurrentLonger`、C1/C2 逆向及同尾 `\t` `MatchLonger`、D1/D2 512/520/521 字节超深缩进双向对称）与 `compute_move_tags_zebra_bounds_low_alnum_rewind_replay_distance`。
- **验收标准**：
  - [x] AC1: 本地通过 SQLite / Redb+queue `command::diff::render::` 单测（各 `14/14`）、`nextest` 隔离进程版 `diff_test`（`190/190`）与 `range_diff_test`（`5/5`）、`compat_matrix_alignment`（`32/32`）、`cargo +nightly fmt --all -- --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo doc --no-deps --all-features`、`cargo build --bin libra` 与 Codex R41 只读终审（`P0: 0 · P1: 0 · P2: 0 · P3: 0 · VERDICT: PASS`）。
  - [x] AC2: 提交推送 `main@4a81e54eed` 后，远端 `Check, Build and Test`（Run `49166609679` 全部 15/15 Job，于 `2026-12-14T08:38:23Z` 完成）、`CodeQL Advanced`（`49166609678`）与 `Code Quality: Push on main`（`49166609429`）已 100% 全绿，且已发布 GitHub Release `v0.30.806`（含 `PM-24` 全部 5 条字面声明）；其后 `Build and Release to R2`（Run `49247218580`）在 Windows Release 构建暴露的 `crates/libra-core/src/utils/util.rs:2837` 历史签名失配，依不可变发布规则滚前移交 `R261209-20`（`v0.30.807`）收口发布与 414 条 Issue 关单（保持 `#983` OPEN）。
- **验证回执（`/tmp/r261209_19_precheck5.log`）**：
  - `cargo +nightly fmt --all -- --check` PASS、SQLite `command::diff::render::` `14/14`（`0.12s`）、Redb+queue `command::diff::render::` `14/14`（`0.11s`）、`cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(/diff_test::/) | test(/range_diff_test::/)'` `190/190`（`47.832s`）、`compat_matrix_alignment` `32/32`（`2.12s`）、`cargo clippy --all-targets --all-features -- -D warnings` PASS、`RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features` PASS、`cargo build --bin libra` PASS；
  - Codex 只读审计闭环：`codex_audit_r37.txt`（`P0:0 · P1:0 · P2:2`）-> `r38`（`P0:0 · P1:0 · P2:2`）-> `r39`（`P0:0 · P1:0 · P2:1`）-> `r40`（`P0:0 · P1:0 · P2:1`）-> `codex_audit_r41.txt`（`P0: 0 · P1: 0 · P2: 0 · P3: 0 · VERDICT: PASS`）；远端 `49166609679`（15/15）、`49166609678`、`49166609429` 全部 `completed/success`。

---

### [R261209-20] Release (`49247218580` / `v0.30.806`): 修复 Windows `windows_resolve_gitdir_pointer_beneath` 编译错误与 `config_store.rs` 告警并不可变滚前 `v0.30.807`

- **Lifecycle**: `in-progress` | **Acceptance**: `local-precheck-passed` | **Priority**: `P0` | **Kind**: `ci_fix` | **Depends on**: `R261209-19`
- **触发问题（`Build and Release to R2` Run `49247218580` / Job `151508031146`，`/tmp/ci_49247218580_151508031146.log`）**：
  - `main@4a81e54eed` 于 `2026-12-14` 通过 `Check, Build and Test` 全部 15 个 Linux/macOS CI Job 并发布 GitHub Release `v0.30.806`；随后触发的 `Build and Release to R2` 在 `windows-latest`（`x86_64-pc-windows-msvc`，nightly）稳定版构建步骤失败（其余 3 个 Unix 矩阵分支因 `fail-fast: true` 取消，未上传任何 R2 制品）：
    1. `crates/libra-core/src/utils/util.rs:2837:9`（`#[cfg(windows)] fn windows_resolve_gitdir_pointer_beneath`）：`error[E0308]` — 调用 `crate::utils::beneath::read_regular_file_beneath(dir_handle, Path::new(marker_name), 4096)` 参数类型不匹配（`beneath::read_regular_file_beneath` 签名为 `(worktree_root: &Path, dir_rel: &Path, name: &OsStr)` 且无上限参数，而此处传入已钉住目录句柄 `dir_handle: &fs::File` 与 4096 字节上限）。
    2. `crates/libra-core/src/storage/config_store.rs:1326:5`（`open_or_create_lock_file`）：Windows 构建下 `role: DatabaseRole` 未在 `#[cfg(not(unix))]` 路径使用触发 `warning: unused variable: role`。
    3. 后续补齐 `--tests` Windows 交叉编译门禁时发现 `crates/libra-core/src/storage/config_store.rs:5618,5667-5668,5714`（`#[cfg(all(test, windows, feature = "storage-redb"))]`）存在既有 `windows-sys` 编译错误（`Foundation::PSID` 与 `u32::from(control) & SE_DACL_PROTECTED`）。
- **修复内容**：
  - `crates/libra-core/src/utils/util.rs`：将 `windows_resolve_gitdir_pointer_beneath` 改用既有按目录句柄安全有界读取函数 `crate::utils::beneath::read_file_beneath_bounded(dir_handle, Path::new(marker_name), 4096)`，复用其防重解析点/逃逸与 4096 字节严格截断拒绝语义；并新增 `#[cfg(windows)]` 单测 `windows_pinned_workdir_nested_repo_pointer_respects_bounds_and_reparse_points`（覆盖有效相对 `../../external-git-dir` `.git` 指针、绝对 `libradir:` `.libra` 指针、`>4096` 字节超大标记 fail-closed、`.git` 与工作区逃逸 NTFS junction、可选文件 symlink 及 `list_workdir_files_for_ls_files_others` 边界遍历）。
  - `crates/libra-core/src/storage/config_store.rs`：在 `open_or_create_lock_file` 入口添加 `#[cfg(not(unix))] let _ = role;` 消除非 Unix 未使用变量告警；修复既有 Windows Redb 测试块中 `Foundation::PSID`（改用 `std::ptr::null_mut()`）与 `u32::from(control) & SE_DACL_PROTECTED`（改为 `u16` 按位与 `control & SE_DACL_PROTECTED`）编译错误。
  - `.github/workflows/release.yml`：在 `Build Dual-Channel Binaries (Windows)` 之前插入 `Run Windows pinned-workdir regression test` 门禁步骤（仅当 `matrix.target.os == 'windows'`），于真实 `windows-latest` NTFS 节点依次以 `storage-sqlite` 与 `storage-redb,storage-queue` 运行 `utils::util::test::windows_pinned_workdir_nested_repo_pointer_respects_bounds_and_reparse_points` 并强制断言 `test result: ok. 1 passed; 0 failed;`，未通过前拒绝构建及上传 Windows 制品。
  - 不可变版本滚前（保留失败的 `v0.30.806` 标签不动，三处版本面同步推进至 `0.30.807`）：`Cargo.toml`、`install.sh`、`install.ps1` 与 `Cargo.lock`（仅 5 个工作区包从 `0.30.806` 更新至 `0.30.807`）。
- **验收标准**：
  - [x] AC1: 本地 13 项预检与工作流守卫全部通过（`cargo +nightly fmt --all -- --check`、`release.yml` `YAML` 与 `test-upgrade` 守卫、`compat_release_homebrew_verify` + `compat_release_rclone_env_guard` + `compat_agent_architecture_guard` + `compat_version_surface_sync` + `compat_matrix_alignment` 共 `105/105`、SQLite 与 Redb+queue `libra-core` 单测、stable & nightly `clippy --all-targets --all-features -- -D warnings`、`cargo doc --no-deps --all-features`、`RUSTUP_TOOLCHAIN=nightly cargo-zigbuild check --target x86_64-pc-windows-gnu` 双通道二进制与双后端 `libra-core --tests`，以及最终 `cargo build --bin libra`；本机为无 Windows/Wine 的 Linux 环境，故 Windows 运行时实测按架构拆入 AC2 远端门禁，第三方 `gpui-pre` 已核验 `crates/libra-gui` 无额外 Windows 条件编译且 Run `49247218580` Windows MSVC 已编过 `gpui-pre`）。
  - [ ] AC2: Codex R44 只读终审 PASS、签名提交推送 `main` 后，远端 `Check, Build and Test`（15/15）、`CodeQL Advanced`、`Code Quality: Push on main` 100% 全绿，发布 GitHub Release `v0.30.807`（校验 `PM-24` 全部 5 条字面声明）且 `Build and Release to R2` 必须在真实 `windows-latest` NTFS 节点先行通过新增 `Run Windows pinned-workdir regression test`（SQLite 与 Redb+Queue 均 `1 passed; 0 failed`）后再完成全部平台构建/脚本/Tap/Manifest 100% 成功，并在 `#983` 评论 Milestone-1 进展（保持 OPEN）后严格关闭 414 条已解决基准 Issue（保持 `#983` 与基准后 `#1110`/`#1112`/`#1114`/`#1115` 开启）。
- **验证回执（`/tmp/r261209_20_precheck3.log`、`/tmp/r261209_20_workflow_checks.log`）**：
  - 本地 13 项预检（`/tmp/r261209_20_precheck3.log`）：`cargo +nightly fmt --all -- --check` PASS、`compat_version_surface_sync` `2/2`（`0.004s`）、`compat_matrix_alignment` `32/32`（`2.366s`）、`libra-core` SQLite `96/96`（`0.174s`, `1548 skipped`）、`libra-core` Redb+Queue `99/99`（`0.347s`, `1629 skipped`）、stable `clippy -D warnings` PASS（`45.55s`）、nightly `clippy -D warnings` PASS（`39.17s`）、`cargo doc --no-deps --all-features` PASS（`37.29s`）、`win zigbuild stable bin` PASS（`15.15s`）、`win zigbuild beta bin` PASS（`16.78s`）、`win zigbuild libra-core tests (sqlite)` PASS（`4.60s`）、`win zigbuild libra-core tests (redb+queue)` PASS（`25.66s`，且 `util.rs` 与 `config_store.rs` 均 0 warning）、`cargo build --bin libra` PASS（`33.48s`）。
  - 工作流守卫复检（`/tmp/r261209_20_workflow_checks.log`）：`TEST_UPGRADE_GUARD_OK`、`YAML_OK`、`cargo +nightly fmt --all -- --check` PASS、`compat_release_homebrew_verify` + `compat_release_rclone_env_guard` + `compat_agent_architecture_guard` + `compat_version_surface_sync` + `compat_matrix_alignment` 合计 `105/105` PASS（`8.587s`）。
  - 审计进展：Codex R42（`/tmp/codex_audit_r42.txt`，`P0:0 · P1:1 · P2:1 · P3:0`）的两项问题均已关闭；Codex R43（`/tmp/codex_audit_r43.txt`，`P0:0 · P1:1 · P2:0 · P3:0`，P2 已归零）指出新增 Windows 回归单测在 Linux 宿主机仅交叉编译而未运行时执行——现已通过在 `.github/workflows/release.yml` 中接入 fail-closed 构建前真实 `windows-latest` 双后端单测门禁将该运行验证纳入 `v0.30.807` AC2 必过门；待执行 Codex R44 只读终审。
