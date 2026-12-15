# Open Issues 遗留项全量收口计划总览（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 来源：在历史 793/793 路线图任务卡 100% 闭环并发布 `v0.30.806`、关闭全部 212 个经两轮严格核验已解决的 Open Issues 之后，将剩余全部 **203 个未关闭 Open Issues**（含正文缺口、评论新问题、历史延后/未勾选偏差项与架构评估项）零遗漏归入本日期计划。
> 当前总进度：**203/203 `done / locally-accepted`（100.0%，ALL 12/12 领域子计划 100% 闭环），0 `in_progress`（partial），0 `pending`**（Wave AA：25 张 `done`；Wave AB：25 张 `done`；Wave AC：30 张 `done`，含 `DFP-17` 转 `done` 与新命令 `verify-commit` 落地；Wave AD：33 张 `done`，**100% 闭环 `SAA` 10/10**，新增顶层命令 `mktree` 与 `diff-pairs`；Wave AE：36 张 `done`，**100% 闭环 `BAT` 3/3**，新增全局 `--no-replace-objects`、`benchmark/memory/adapter/` 生产四臂适配器、`benchmark/worktree_fuse/abc_bench.sh` 首方 FUSE A/B/C 基准与 `NO-GO` 收口、`diff-files`/`read-tree`/`archive`/`push`/`fetch`/`commit`/`merge`/`replace` 全链路增强；Wave AF：26 张 `done`，**100% 闭环 `MP2` 21/21**，新增顶层命令 `pack-refs` 与 `submodule`、并行 checkout worker + `GIT_TRACE2_EVENT`、`filter-process` 长驻过滤器、全写命令指针布局与 `--ref-storage-format=files|reftable|sqlite|redb`、`pull`/`push`/`blame`/`cat-file`/`rev-list` 历史延后全量收口、`log`/`show`/`diff` 8 卡、`commit-msg`/scissors 与 `clean -ffdxn -e` 目录剪枝；Wave AG：16 张 `done`，**100% 闭环 `DFP` 28/28、`GAW` 15/15 与 `PLM` 13/13**，新增全局 `--attr-source`/`GIT_ATTR_SOURCE` 与 `--no-lazy-fetch`/`GIT_NO_LAZY_FETCH`、完整 `bundle-uri`、`diff-tree` 全量 `DEFER-DTR-05`、`grep --recurse-submodules`、`--word-diff=plain --color`/`--histogram`、`status` porcelain v2、`branch -d` bisect 守卫、无值配置键与 `GIT_REFLOG_ACTION`/`rebase --apply`；**Wave AH（最终收官波次）：12 张 `done`，100% 闭环剩余全部 6 份领域子计划（`CSR2` 15/15、`CFP` 26/26、`RBT` 13/13、`LSD` 27/27、`CSN` 14/14、`GIC` 18/18 — 全量 12/12 闭环）**，新增顶层命令 `sparse-checkout`（重开并取代 D10 拒绝，`init`/`set`/`add`/`list`/`reapply`/`disable`/`check-rules` + cone/non-cone `.libra/info/sparse-checkout` + `add`/`mv`/`rm --sparse` 强制校验 + `checkout`/`switch`/`reset`/`restore`/`merge` 稀疏物化与部分克隆合并 + `GIT_TRACE2_PERF` `promisor`/`fetch_count`）与 `commit-graph`（`write`/`verify`，SHA-1 & SHA-256 `CGPH` v1 + split 链，以及未出生 `branch -d`/`am -3 --abort`）、`checkout --[no-]recurse-submodules` + 仓库 hook `GIT_DIR`/`GIT_WORK_TREE`、原子 `refs/tags/*` D/F + `TAG_EDITMSG` 保留 + 迭代 DFS 环检测 + 外部 GPG/SSH 标签签验 + `%(tag)`/`%(trailers[:opts])` + `fetch --prune-tags`、全局 `GIT_REPLACE_REF_BASE` + `color.decorate.grafted` + `for-each-ref` `refs/replace*/**`、`i18n.commitEncoding`/`i18n.logOutputEncoding`（`RawCommit` 全链路）、有界 `-c include.path`/`includeIf.{onbranch,gitdir,gitdir/i}` + `DEFER-CFG-02` + `trailer.*`/`diff.indentHeuristic`/`core.quotePath`/`repack.writeBitmaps`/`status.displayCommentPrefix`/`core.logAllRefUpdates`/`advice.*`/`transfer.hideRefs`、`!<shell>` 别名 + 只读 Git 布局 `[alias]` 回退、完整 `LIBRA_TRACE`/`GIT_TRACE`、全局 `--bare` 工作树前置守卫与显式 `--work-tree`/`GIT_WORK_TREE` 覆盖 `core.bare=true`/`--bare`）。

## 子计划清单（12 份领域计划，合计 203 张任务卡）

| 计划文件 | 前缀 | 卡片数 | 已完成 | 编码实现 | 核验补测 | 领域范围 |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| [plan-20261205-global-init-config-infra.md](plan-20261205-global-init-config-infra.md) | `GIC` | **18** | **18** | 14 | 3 | Global CLI, Init, Config, Status, Tracing, Aliases, Extensions & Cloud Infra（**18/18 已全清**） |
| [plan-20261205-refs-branch-tag.md](plan-20261205-refs-branch-tag.md) | `RBT` | **13** | **13** | 13 | 0 | Refs, Branch, Tag, For-Each-Ref, Update-Ref & Symbolic-Ref（**13/13 已全清**） |
| [plan-20261205-checkout-switch-restore.md](plan-20261205-checkout-switch-restore.md) | `CSR2` | **15** | **15** | 14 | 1 | Checkout, Switch, Restore & Sparse-Checkout（**15/15 已全清**） |
| [plan-20261205-clone-fetch-push.md](plan-20261205-clone-fetch-push.md) | `CFP` | **26** | **26** | 26 | 0 | Clone, Partial-Clone, Fetch, Push & Remote（**26/26 已全清**） |
| [plan-20261205-merge-pull.md](plan-20261205-merge-pull.md) | `MP2` | **21** | **21** | 21 | 0 | Merge, Pull, fmt-merge-msg, Conflicts & Strategies（**21/21 已全清**） |
| [plan-20261205-diff-format-patch.md](plan-20261205-diff-format-patch.md) | `DFP` | **28** | **28** | 25 | 3 | Diff, Diff-Files, Diff-Tree & Format-Patch（**28/28 已全清**） |
| [plan-20261205-log-show-describe-blame.md](plan-20261205-log-show-describe-blame.md) | `LSD` | **27** | **27** | 27 | 0 | Log, Show, Describe & Blame（**27/27 已全清**） |
| [plan-20261205-commit-signing-notes.md](plan-20261205-commit-signing-notes.md) | `CSN` | **14** | **14** | 14 | 0 | Commit, Hooks, GPG/SSH Signing, Notes & Replace（**14/14 已全清**） |
| [plan-20261205-sequencer-am-apply.md](plan-20261205-sequencer-am-apply.md) | `SAA` | **10** | **10** | 9 | 1 | Cherry-Pick, Revert, Rebase, Am & Apply（**10/10 已全清**） |
| [plan-20261205-grep-archive-worktree-reset-clean.md](plan-20261205-grep-archive-worktree-reset-clean.md) | `GAW` | **15** | **15** | 14 | 1 | Grep, Archive, Worktree, Reset, Clean, Rm, Mv & Submodule（**15/15 已全清**） |
| [plan-20261205-plumbing-misc.md](plan-20261205-plumbing-misc.md) | `PLM` | **13** | **13** | 12 | 1 | Plumbing (cat-file, rev-list, rev-parse, update-index, ls-files, read-tree, repack, check-ignore, fsck, var)（**13/13 已全清**） |
| [plan-20261205-bench-arch-tracking.md](plan-20261205-bench-arch-tracking.md) | `BAT` | **3** | **3** | 0 | 0 | Memory Benchmark Harness, FUSE Worktree Analysis & Meta Tracking Closeout（**3/3 已全清**） |
| **合计** | | **203** | **203** | **189** | **10** | **ALL 12/12 子计划 100% 闭环**；其余：`benchmark_or_analysis`=3, `tracking_closeout`=1 |

## 执行与关单门禁

1. **零重叠波次并行**：每波并行推进互不重叠源码域的任务卡；优先清零 `verify_and_test`（快速验证+补齐回归测试并关单）与 P0/P1 编码卡。
2. **全量本地门禁**：`cargo +nightly fmt --all --check`、默认与 `--all-features` `cargo clippy --workspace --all-targets -- -D warnings`、`rustdoc -D`、纯 Redb 编译、全量 `compat_*`（`-E 'binary(/^compat_/)'`）、双后端目标测试与架构守卫。
3. **Codex 只读终审**：每波必须获得 Codex `VERDICT: PASS`（0 P0 / 0 P1 / 0 P2）后方可提交推送。
4. **文档与网站同步**：保持 `COMPATIBILITY.md` 第 `1..=197` 行精确不移位（Wave AH 移出 absent `sparse-checkout` 并新增 `sparse-checkout` / `commit-graph` 主表行后总计 `2338` 行），同步 `docs/commands/`、`docs/development/plan/plan-status.md`、`plan-long.md` 及 `/mnt/data/libra-backend`（`cf`）网站文档。
5. **严格关单**：仅当某 Issue 对应卡片达到 `done`、代码已推送合入且对应 CI 全绿后，调用 `gh issue close <num> --reason completed` 附证据关单。
