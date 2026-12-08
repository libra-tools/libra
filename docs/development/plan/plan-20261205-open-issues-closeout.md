# Open Issues 遗留项全量收口计划总览（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 来源：在历史 793/793 路线图任务卡 100% 闭环并发布 `v0.30.806`、关闭全部 212 个经两轮严格核验已解决的 Open Issues 之后，将剩余全部 **203 个未关闭 Open Issues**（含正文缺口、评论新问题、历史延后/未勾选偏差项与架构评估项）零遗漏归入本日期计划。
> 当前总进度：**191/203 `done / locally-accepted`（94.1%），0 `in_progress`（partial），12 `pending`**（Wave AA：25 张 `done`；Wave AB：25 张 `done`；Wave AC：30 张 `done`，含 `DFP-17` 转 `done` 与新命令 `verify-commit` 落地；Wave AD：33 张 `done`，**100% 闭环 `SAA` 10/10**，新增顶层命令 `mktree` 与 `diff-pairs`；Wave AE：36 张 `done`，**100% 闭环 `BAT` 3/3**，新增全局 `--no-replace-objects`、`benchmark/memory/adapter/` 生产四臂适配器、`benchmark/worktree_fuse/abc_bench.sh` 首方 FUSE A/B/C 基准与 `NO-GO` 收口、`diff-files`/`read-tree`/`archive`/`push`/`fetch`/`commit`/`merge`/`replace` 全链路增强；Wave AF：26 张 `done`，**100% 闭环 `MP2` 21/21**，新增顶层命令 `pack-refs` 与 `submodule`、并行 checkout worker + `GIT_TRACE2_EVENT`、`filter-process` 长驻过滤器、全写命令指针布局与 `--ref-storage-format=files|reftable|sqlite|redb`、`pull`/`push`/`blame`/`cat-file`/`rev-list` 历史延后全量收口、`log`/`show`/`diff` 8 卡、`commit-msg`/scissors 与 `clean -ffdxn -e` 目录剪枝；Wave AG：16 张 `done`，**100% 闭环 `DFP` 28/28、`GAW` 15/15 与 `PLM` 13/13**（累计闭环 **6/12** 份领域子计划），新增全局 `--attr-source`/`GIT_ATTR_SOURCE` 与 `--no-lazy-fetch`/`GIT_NO_LAZY_FETCH`、完整 `bundle-uri`（`refs/bundles/*`、HTTP/HTTPS、嵌套列表、服务端 v2 `bundle-uri`、增量/thin bundle）+ `GIT_TRACE_PACKET`/`GIT_TRACE_PACKFILE` + bare clone 直接 `refs/heads/*` + `clone -u`/`--upload-pack` + `clone --reference` 真实 alternates 协商 + 任意 `refs/*` 命名空间、`format-patch --all`/`rerere`/Git 对齐 `am --abort` + `diff-tree` 全量 `DEFER-DTR-05` 选项面、`grep --recurse-submodules`（`.libra`/`.git` + `SKIP_WORKTREE`）、`trace2` promisor fetch + `apply` C 风格八进制引号解转义、`--word-diff=plain --color` + `diff.<driver>.wordRegex` + `--histogram` xdiff 移位组重算、`status` `-M=`/粘连 `-u`/`--ignore-submodules`/porcelain v2 头序 + `revert` 三阶段冲突、`branch -d` bisect-in-use 守卫、双后端无值配置键与 `log.decorate`/`log.excludeDecoration`、以及 `GIT_REFLOG_ACTION` + `rebase --apply` 兼容模式）。

## 子计划清单（12 份领域计划，合计 203 张任务卡）

| 计划文件 | 前缀 | 卡片数 | 已完成 | 编码实现 | 核验补测 | 领域范围 |
| --- | --- | ---: | ---: | ---: | ---: | --- |
| [plan-20261205-global-init-config-infra.md](plan-20261205-global-init-config-infra.md) | `GIC` | **18** | 13 | 14 | 3 | Global CLI, Init, Config, Status, Tracing, Aliases, Extensions & Cloud Infra |
| [plan-20261205-refs-branch-tag.md](plan-20261205-refs-branch-tag.md) | `RBT` | **13** | 12 | 13 | 0 | Refs, Branch, Tag, For-Each-Ref, Update-Ref & Symbolic-Ref |
| [plan-20261205-checkout-switch-restore.md](plan-20261205-checkout-switch-restore.md) | `CSR2` | **15** | 12 | 14 | 1 | Checkout, Switch, Restore & Sparse-Checkout |
| [plan-20261205-clone-fetch-push.md](plan-20261205-clone-fetch-push.md) | `CFP` | **26** | 25 | 26 | 0 | Clone, Partial-Clone, Fetch, Push & Remote |
| [plan-20261205-merge-pull.md](plan-20261205-merge-pull.md) | `MP2` | **21** | **21** | 21 | 0 | Merge, Pull, fmt-merge-msg, Conflicts & Strategies（**21/21 已全清**） |
| [plan-20261205-diff-format-patch.md](plan-20261205-diff-format-patch.md) | `DFP` | **28** | **28** | 25 | 3 | Diff, Diff-Files, Diff-Tree & Format-Patch（**28/28 已全清**） |
| [plan-20261205-log-show-describe-blame.md](plan-20261205-log-show-describe-blame.md) | `LSD` | **27** | 26 | 27 | 0 | Log, Show, Describe & Blame |
| [plan-20261205-commit-signing-notes.md](plan-20261205-commit-signing-notes.md) | `CSN` | **14** | 13 | 14 | 0 | Commit, Hooks, GPG/SSH Signing, Notes & Replace |
| [plan-20261205-sequencer-am-apply.md](plan-20261205-sequencer-am-apply.md) | `SAA` | **10** | **10** | 9 | 1 | Cherry-Pick, Revert, Rebase, Am & Apply（**10/10 已全清**） |
| [plan-20261205-grep-archive-worktree-reset-clean.md](plan-20261205-grep-archive-worktree-reset-clean.md) | `GAW` | **15** | **15** | 14 | 1 | Grep, Archive, Worktree, Reset, Clean, Rm, Mv & Submodule（**15/15 已全清**） |
| [plan-20261205-plumbing-misc.md](plan-20261205-plumbing-misc.md) | `PLM` | **13** | **13** | 12 | 1 | Plumbing (cat-file, rev-list, rev-parse, update-index, ls-files, read-tree, repack, check-ignore, fsck, var)（**13/13 已全清**） |
| [plan-20261205-bench-arch-tracking.md](plan-20261205-bench-arch-tracking.md) | `BAT` | **3** | **3** | 0 | 0 | Memory Benchmark Harness, FUSE Worktree Analysis & Meta Tracking Closeout（**3/3 已全清**） |
| **合计** | | **203** | **191** | **189** | **10** | 其余：`benchmark_or_analysis`=3, `tracking_closeout`=1 |

## 执行与关单门禁

1. **零重叠波次并行**：每波并行推进互不重叠源码域的任务卡；优先清零 `verify_and_test`（快速验证+补齐回归测试并关单）与 P0/P1 编码卡。
2. **全量本地门禁**：`cargo +nightly fmt --all --check`、默认与 `--all-features` `cargo clippy --workspace --all-targets -- -D warnings`、`rustdoc -D`、纯 Redb 编译、全量 `compat_*`（`-E 'binary(/^compat_/)'`）、双后端目标测试与架构守卫。
3. **Codex 只读终审**：每波必须获得 Codex `VERDICT: PASS`（0 P0 / 0 P1 / 0 P2）后方可提交推送。
4. **文档与网站同步**：保持 `COMPATIBILITY.md` 精确 `2337` 行，同步 `docs/commands/`、`docs/development/plan/plan-status.md`、`plan-long.md` 及 `/mnt/data/libra-backend`（`cf`）网站文档。
5. **严格关单**：仅当某 Issue 对应卡片达到 `done`、代码已推送合入且对应 CI 全绿后，调用 `gh issue close <num> --reason completed` 附证据关单。
