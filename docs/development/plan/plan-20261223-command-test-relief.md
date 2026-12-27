# `command_test` 内部测试减负计划（2026-12-23）

**模板版本:** `v2.16`
**创建日期:** `2026-12-23 17:50:00 UTC`
**计划状态:** `已收口`（`CTR-01..05` 全部 `done` / `complete`；PR `#1452` 已于 `2026-12-26 22:12:53 UTC` 合入 `main@3fb0e4f629d5382157e18877f497cd31654a91fd`，远端 `main` 全量 CI 验收通过）
**代码基线:** `main@0de426a`
**量化基线:** 经 `Pi + Kimi 3.1Pro`（`magpie / auto/kimi-k3.1-pro`）R6 `VERDICT: PASS`（P0=0, P1=0, P2=0）审定；原始遥测源自 `MEM16-06` 组C（`721d20b`，`12G/14G/1G` cgroup，`rustc 1.100.1`，首跑去重 `22,431` runnable / `75,958.36s` = `21.10` 测试核时，`command_test` 占 `12,802` 条 / `65,915.82s` = `18.31` 核时 / **`86.78%`**）。
**并行关系:** 本计划为双线并行方案的 **线 1**，与线 2 [`plan-20261223-test-binary-consolidation.md`](plan-20261223-test-binary-consolidation.md) 声明实现写集 **0 文件重叠**（`13` 个 `tests/command/*_test.rs` vs 线 2 的 `271` 文件）。

---

## 一、目标与收益承诺（R6 审定口径）

- **1A（唯一承诺收益区间，分裂门禁宏合并）：**
  - 范围：`tests/command/` 下 `13` 个含分裂门禁宏的文件（`28` 个测试生成宏，`0` 个带 `#[serial]`，`2,987` 条源码级全解析用例，其中 `2,985` 条 / `368` 组 / `16,368.96s` / `4.55h` / 占全量 W1 `21.55%` 纳入精算）。
  - 剔除与隔离红线：
    1. 剔除 `2` 条变态独立子命令（`pl01_rebase_conflict__abort_restores`、`pl01_rebase_conflict__continue_completes`，`13.32s`），严禁合并；
    2. `5` 组 `tg06_p_gates` 变态多 flag 组严禁跨 flag 复用夹具；
    3. 不同 `mode_flag`（`plain`/`json`/`machine`）、不同 `stdin_kind`（`default`/`eof_stdin`/`open_stdin`）、不同 `env_keys`（含 `cln05...__fs` 的 4 个环境键、`cf_run_with_open_stdin` 的 7 项、`tg08_head_editor__editor_not_run` 的 `GIT_EDITOR`、`tg15_failpoint*` 等）严格分桶，不得混跑；
    4. 合并后的宏/函数**必须使用错误收集器（`Vec<String>`）跑完所有子门禁再统一 `panic!`**，严禁首个 `assert_eq!` 短路屏蔽后续门禁；
    5. 全仓 `10` 个含 `machine_json` 文件中 `("--machine", "--json")` 组合出现 `0` 次，`machine_lines` 与 `machine_json` 共享同一次 `--machine` 执行输出。
  - **审定收益（累计测试核时，不线性外推墙钟）：**
    - **Model A（最保守，α=0，仅合并同源码签名桶）：** `2,985 → 1,019`（`-1,966`），净省 **`10,724.87s`（`2.98h`，`-16.27%` `command_test`，`-14.12%` W1）**
    - **Model B50（中位，α=0.50，纯只读拒绝组跨 flag 复用同夹具）：** `2,985 → 378`（`-2,607`），净省 **`12,536.80s`（`3.48h`，`-19.02%` `command_test`，`-16.50%` W1）**
    - **Model B70（乐观，α=0.70）：** `2,985 → 378`（`-2,607`），净省 **`13,205.05s`（`3.67h`，`-20.03%` `command_test`，`-17.38%` W1）**
- **1B（独立探索池，先标定后决策，暂不计入 1A 承诺收益）：**
  - 未接入 `fixture_cache` 的 `203` 个文件中非分裂用例共 `8,592` 条 / `37,055.91s`（`10.29h`，占 W1 `48.78%`）。需先抽样实测 `setup_ms / total_ms` 与可缓存比例，给出 Go/No-Go 标定后再决定后续推广范围。

---

## 二、精确声明实现写集（13 个文件，与线 2 零重叠）

1. `tests/command/cat_file_test.rs`（266 分裂用例；注意 `cf_run_with_open_stdin` 与 `eof_stdin` 独立分桶）
2. `tests/command/clone_test.rs`（56 分裂用例；注意 `cln05_u_refusal_gates!` `$fs_fn` 含 4 个独立环境键 `HOME`/`LIBRA_CONFIG_GLOBAL_DB`/`LIBRA_CONFIG_SYSTEM_DB`/`XDG_CONFIG_HOME`，必须与 `super::run_libra_command` 独立分桶）
3. `tests/command/fetch_test.rs`（16 分裂用例）
4. `tests/command/format_patch_test.rs`（204 分裂用例；含 7 个重复宏及 `assert_fp08_refusal` / `assert_fp11_f_refusal`）
5. `tests/command/grep_test.rs`（217 分裂用例；含 `grep_refusal_gates!` 2 组 failpoint env）
6. `tests/command/log_test.rs`（51 分裂用例；3 个重复宏 `log_refusal_gates!` / `log_no_abbrev_refusal_gates!` / `log_lo03_refusal_gates!`）
7. `tests/command/pull_test.rs`（217 分裂用例；**严禁合并 `pl01_rebase_conflict__abort_restores` 与 `pl01_rebase_conflict__continue_completes`**）
8. `tests/command/push_test.rs`（109 分裂用例；含 `ps03_upstream_txn_fails` `ps03_upstream_txn_fail_env()`）
9. `tests/command/reset_test.rs`（540 分裂用例；`reset_refusal_gates!` 含 2 组 failpoint env）
10. `tests/command/rev_list_rl538_test.rs`（436 分裂用例；`rl_refusal_gates!` 含 1 组 `I` 分支 failpoint env）
11. `tests/command/rev_parse_test.rs`（8 分裂用例；`rp01_short_unreadable_shard`）
12. `tests/command/tag_test.rs`（495 分裂用例；**`tg06_p_gates` 5 组变态宏严禁跨 flag 复用夹具**；`tg08_head_editor__editor_not_run` 因 `GIT_EDITOR` 独立分桶；`tg15_failpoint*` 15 条共享 `TG15_REFLOG_FAILPOINT_ENV`）
13. `tests/command/update_index_test.rs`（372 分裂用例；`ux04_refusal_gates!` 3 组 `ux04_case_*` 含 failpoint env）

> **只读参考数据源（R6 审定产物，不提交入仓）：**
> - 量化报告：`tracks_1_2_quantitative_report.md`
> - 逐用例 2,987 源码签名：`track1_signatures.json`
> - 全量数据 JSON：`audit_tracks_1_2.json`

---

## 三、任务卡拆分（串行推进，逐卡聚焦验证）

### `CTR-01`：引入统一错误收集辅助 + 合并第一批高频只读拒绝宏（`reset_test`、`rev_list_rl538_test`、`update_index_test`）
- **Lifecycle / Acceptance:** `done` / `complete`
- **Task type:** `implementation` | **Rollback mode:** `revert` | **Full-suite trigger:** `N/A（focused + compat_serial_registry）`
- **Implementation write set:** `tests/command/reset_test.rs`、`tests/command/rev_list_rl538_test.rs`、`tests/command/update_index_test.rs`
- **Deliverables:**
  1. 在 3 个文件各自的分裂宏中引入本地错误收集器（`let mut failures: Vec<String> = Vec::new();`，全部子门禁跑完后再 `assert!(failures.is_empty(), ...)`），禁止短路；
  2. 同组内相同 `mode_flag + stdin + env` 门禁合并为单次命令执行，纯只读拒绝组在安全前提下跨 flag 复用同一只读夹具目录（验证前后快照不变）；
  3. 保持所有断言语义 100% 等价，不得删除或削弱任何报错文案/退出码/stdout/JSON/machine/状态不变性断言。
- **Verification:**
  - `cargo nextest run --test command_test -E 'test(/reset_test|rev_list_test::rl538|update_index_test/)'`
  - `cargo nextest run --test compat_serial_registry`
  - 记录合并前后用例数与耗时对比。

### `CTR-02`：合并第二批分裂宏（`tag_test`、`cat_file_test`、`grep_test`）
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `CTR-01`
- **Implementation write set:** `tests/command/tag_test.rs`、`tests/command/cat_file_test.rs`、`tests/command/grep_test.rs`
- **Deliverables:**
  1. `tag_test.rs`：`tag_refusal_gates!`、`verify_p_gates!` 与直写分组按源码签名桶合并；**`tg06_p_gates!` 5 组变态宏只做同桶内断言合并，严格禁止跨 flag 复用夹具**；`tg08_head_editor__editor_not_run`（`GIT_EDITOR`）独立保留不与无 env 门禁混跑；
  2. `cat_file_test.rs`：`cat_file_refusal_gates!` 严格保持 `eof_stdin` 与 `open_stdin`（`cf_run_with_open_stdin`）独立桶；
  3. `grep_test.rs`：`grep_refusal_gates!` 保持错误收集器与 failpoint env 隔离。
- **Verification:**
  - `cargo nextest run --test command_test -E 'test(/tag_test|cat_file_test|grep_test/)'`

### `CTR-03`：合并第三批分裂宏（`pull_test`、`format_patch_test`、`push_test`、`clone_test`、`log_test`、`fetch_test`、`rev_parse_test`）
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `CTR-02`
- **Implementation write set:** `tests/command/pull_test.rs`、`tests/command/format_patch_test.rs`、`tests/command/push_test.rs`、`tests/command/clone_test.rs`、`tests/command/log_test.rs`、`tests/command/fetch_test.rs`、`tests/command/rev_parse_test.rs`
- **Deliverables:**
  1. `pull_test.rs`：**`pl01_rebase_conflict__abort_restores` 与 `pl01_rebase_conflict__continue_completes` 保持独立不合并**；其余分裂宏按桶合并并启用错误收集器；
  2. `clone_test.rs`：`cln05_u_refusal_gates!` 中 `$fs_fn`（4 个独立环境变量）保持独立桶或显式验证环境等价性后再处理，不得静默丢失 `HOME`/`XDG_CONFIG_HOME`/`LIBRA_CONFIG_*_DB` 隔离；
  3. `format_patch_test.rs`、`push_test.rs`、`log_test.rs`、`fetch_test.rs`、`rev_parse_test.rs` 全部按桶合并并启用错误收集器。
- **Verification:**
  - `cargo nextest run --test command_test -E 'test(/pull_test|format_patch_test|push_test|clone_test|log_test|fetch_test|rev_parse_test/)'`

### `CTR-04`：1A 全量聚焦回归、静态门与实测收益核验
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `CTR-03`
- **Implementation write set:** `docs/development/plan/plan-20261223-command-test-relief.md`、`docs/development/plan/plan-status.md`
- **Verification:**
  1. `cargo +nightly fmt --all --check`
  2. `cargo clippy --all-targets --all-features -- -D warnings`
  3. `cargo nextest run --test command_test`（全量 `command_test` 实跑对比合并前 `12,802` 条 / `65,915.82s`，记录实际缩减核时与 0 回归）
  4. `cargo nextest run --test compat_serial_registry --test compat_status_wave0_register`
  5. 校验全部 `13` 文件无任何 `unwrap()` 回归、无短路断言、外部活跃引用为 0。

### `CTR-05`（独立标定，不阻塞 1A 交付）：1B `fixture_cache` 扩展池抽样微基准
- **Lifecycle / Acceptance:** `done` / `complete`
- **Depends on:** `CTR-04`
- **Deliverables:** 对未接入 `fixture_cache` 的前 10 个高耗时 `tests/command/*_test.rs` 抽样实测 `setup_ms / total_ms` 与可缓存比例，将 Go/No-Go 数据写入本计划「实施证据汇总」。

---

## 四、全局约束与联合验收纪律

1. **禁止产品代码改动：** 本计划不修改 `src/` 与 `crates/` 下任何生产逻辑。
2. **禁止越界编辑：** 严禁触碰 `Cargo.toml`、`tests/SERIAL_REGISTRY.tsv`、`.config/nextest.toml` 或线 2 的 `271` 个文件。
3. **资源错峰纪律：** 本机双线并行时，在运行重型 `cargo nextest` / `cargo clippy` 前先检查主机空闲内存，避免与线 2 同时跑重型全量编译。
4. **联合合流门：** 线 1 与线 2 合并至同一树后，必须联合执行全量 `cargo nextest list` 核对 + `compat_serial_registry` + `compat_status_wave0_register` + `fmt` + 全特征 `clippy -D warnings`；断言回归归线 1，目标/双射缺失归线 2。
5. **版本控制纪律：** 所有 VCS 操作仅用系统 PATH `libra`（禁止 `git` 或 `target/*/libra`）；默认不自动推送、不建 PR、不 bump 版本号，完成本地验证与评审后汇报等待维护者指令。

---

## 五、实施证据汇总

- `2026-12-23 17:50:00 UTC`：计划落盘，R6 量化方案已获 `Pi + Kimi 3.1Pro`（`magpie / auto/kimi-k3.1-pro`）`VERDICT: PASS`。待 `CTR-01` 启动实施。
- `2026-12-24 UTC`：CTR-01 在 `feat/track1-cmd-relief` 启动；开工前除本计划原有未跟踪状态外工作区干净。首次 `nextest list` 因 bindgen 缺少 GCC 标准头文件失败；临时设置 `BINDGEN_EXTRA_CLANG_ARGS=-I/usr/lib/gcc/x86_64-linux-gnu/15/include` 后成功。
- `2026-12-25 UTC`：从原始 `nextest list` 更正 CTR-01 基线。卡片筛选共 `1,940` 条，其中 `reset_test` 819 条、`rev_list_test::rl538` 632 条、`update_index_test` 486 条，另有 `branch_reset_test` 3 条。先前的 `1,305` 漏计了以嵌套模块注册的 rev-list。R6 审计的是三文件的 `1,348` 条分裂门禁，累计 `6,753.061` 测试核秒，与筛选清单口径不同。
- `2026-12-25 UTC`：CTR-01 三文件的分裂宏已合并，普通、JSON、machine 各用独立夹具，同一模式的断言共用一次命令输出并累计失败。源码逐组对照 R6 为 `540 → 37`（reset）、`436 → 61`（rev-list）、`372 → 45`（update-index），无缺组或新增组。被替换的测试名只命中三处历史计划记录。`compat_serial_registry` 27/27 通过（墙钟 `73.448s`），`cargo +nightly fmt --all --check` 通过。实施证据记在本计划，沿用用户限定的文件白名单。本卡无关联 Issue。
- `2026-12-25 UTC`：CTR-01 首轮聚焦回归 `735/735` 通过，筛选用例 `1,940 → 735`，墙钟 `651.283s`。JUnit 记录整组累计用例时长 `2,603.783s`，其中 143 个合并场景 `784.423s`。旧值 `6,753.061s` 来自 R6 审计，两次运行的环境不同，耗时暂作为观测值。最后一处 update-index 收集器整理晚于本次编译读入，已启动最终源树的同筛选重跑。
- `2026-12-25 UTC`：在 CTR-02 和 CTR-03 的测试文件写入工作区前，按卡片原筛选式从 `nextest list` 记录基线。CTR-02 匹配 `1,776` 条，目标三文件占 `1,762` 条；CTR-03 匹配 `2,132` 条，目标七文件占 `2,060` 条。其余匹配来自正则命中的同名后缀模块。
- `2026-12-25 UTC`：CTR-01 最终源树聚焦回归 `735/735` 通过（nextest `ecf8536c-2c67-4928-bd62-d70da0438b94`，墙钟 `572.418s`），JUnit 记录整组累计用例时长 `2,288.269s`、143 个合并场景 `694.798s`。本卡本地通过，等待 CTR-04 汇总验收。CTR-02 在 `feat/track1-cmd-relief` 启动。
- `2026-12-25 UTC`：CTR-02 三文件已合并。tag 的五组 `tg06_p_gates` 每组分别运行普通、JSON、machine 三个独立测试及夹具；tag 的编辑器和 failpoint、cat-file 的 open stdin 和 EOF、grep 的 failpoint 均保留隔离。聚焦编译成功，筛选用例 `1,776 → 967`。发现并修正一处 cat-file 新用例命名告警，聚焦结果及更名后的验证待回传。
- `2026-12-25 UTC`：CTR-02 聚焦回归 `967/967` 通过（nextest `af9b9506-3ccb-453e-a209-fa1848818b02`，墙钟 `608.507s`，JUnit 累计用例时长 `2,433.183s`）。更名后的 cat-file 用例单独复验 `1/1` 通过（`83d6263a-6c9b-4c97-87b3-bb11a1366089`），编译无告警。CTR-02 本地通过，等待 CTR-04 汇总验收。CTR-03 在 `feat/track1-cmd-relief` 启动。
- `2026-12-25 UTC`：CTR-03 七文件改动已应用。与 R6 源码场景对照无缺组；pull 的 `pl01_rebase_conflict__abort_restores` 与 `pl01_rebase_conflict__continue_completes` 逐字保留。clone 的 `$fs_fn` 保持独立测试与原有四个环境键，push 的 upstream 事务 failpoint 仍由对应子进程接收。三批 13 个文件相对分支 `HEAD` 无新增 `.unwrap()`，已替换选择器只在七个历史计划文件中有引用。聚焦回归待回传。
- `2026-12-25 UTC`：CTR-03 首轮聚焦筛选 `2,132 → 1,578`，`1,565` 通过、`13` 失败（nextest `547fce0f-d3bd-4eed-9846-6654fbae4ef6`，墙钟 `1,403.177s`，JUnit 累计用例时长 `5,602.558s`）。13 个失败测试的函数体均与 `0de426a` 一致。clone 和 pull 的两条权限用例将进程 `umask` 从 `002` 调整为 `022` 后单跑通过。其余失败涉及 `format-patch` 和 `log` 的 Git 对照。首次基线探针复用了工作区编译缓存，已作废，现单独编译基线并校验旧选择器。系统 Git 为 `2.53.0`，正在准备项目 log 对照使用过的 `2.56.0` 临时工具链。
- `2026-12-25 UTC`：CTR-03 首轮失败的 13 个用例使用临时 Git `2.56.0` 与进程 `umask 022` 复跑 `13/13` 通过（nextest `307bb358-fa64-4714-b10c-d3db44de17dd`，墙钟 `13.121s`）。聚焦验证在首轮和复跑两次运行中覆盖全部 `1,578` 个用例。本卡本地通过，CTR-04 在 `feat/track1-cmd-relief` 启动。
- `2026-12-25 UTC`：从 `0de426a` 归档树独立编译基线 `command_test`，通过旧选择器存在、新选择器缺失确认二进制归属。使用系统 Git `2.53.0` 和原始 `umask 002`，基线同一批 13 条用例均复现失败。CTR-04 已启动全仓格式检查和严格 Clippy，回归将沿用临时 Git `2.56.0` 与 `umask 022`。
- `2026-12-25 UTC`：CTR-04 的 `cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings` 均通过。已按顺序启动两个兼容守卫和全量 `command_test`，保留独立 JUnit 供对账和后续抽样。Git `2.56.0` 与 `umask 022` 仅用于验证进程。
- `2026-12-25 UTC`：分别从确认过来源的 `0de426a` 基线二进制和改造后二进制枚举 libtest 全量及 ignored 清单。本地同基线可运行用例 `12,880 → 10,312`（`-2,568`，`-19.94%`），两边均有 `26` 条 ignored。R6 的 `12,802` 条来自另一提交，保留为历史对照。
- `2026-12-25 UTC`：CTR-04 两个兼容守卫 `47/47` 通过（nextest `8e627e2e-0e67-4149-92a1-9ac2a5b16d4d`）。全量首轮 `10,308` 通过、`4` 失败、`26` ignored（`b1a2cba9-6a30-4525-af29-465fe58a042b`，墙钟 `7,058.649s`，JUnit 累计 `28,232.891s`）。失败分属 config、credential、init、status，均报告受保护的仓库存储。已启动隔离源码目录复验，沿用同一测试二进制与验证环境。
- `2026-12-25 UTC`：同一二进制以 `nextest --workspace-remap` 在隔离源码目录复验，四个失败用例均通过（墙钟 `2.614s`）。隔离目录使用 `0de426a` 的归档和当前 13 个测试改动，未接触受保护的仓库存储。已启动同环境的 `10,312` 条全量重跑。
- 隔离全量重跑 `10,310` 通过、`2` 失败、`26` ignored（nextest `82e9c5ef-0175-478a-aea6-ef490c122ece`，墙钟 `7,047.056s`，JUnit 累计 `28,186.130s`）。首轮四条存储保护失败均通过。剩余失败分别为 `change_revision_provenance_test` 的操作来源断言及 `init_from_git_test` 的 Git `maintenance.lock` 目录快照差异。两文件均在本线白名单之外，已启动同环境的改造前后复验。
- 同一隔离目录、Git `2.56.0` 与 `umask 022` 下，改造前后的二进制各复验两条用例 5 次。操作来源断言两边均 `4/5` 通过，同一失败签名均为实际 `rebase`、预期 `cherry-pick`（基线 nextest `57ef315e-7bf5-4f1a-b628-f3de450da178`；改造后 `ea8802a6-ae4d-4b4b-a52b-7b159cc882b4`）。目录快照断言两边均 `5/5` 通过，仍需基线复现。隔离运行累计用例时长比 R6 的 `65,915.820s` 低 `37,729.690s`（`57.24%`）。R6 与本次使用不同提交和运行环境，该差值是历史观测对照。
- 隔离全量运行的 13 个改动文件与工作树逐字一致。相对 `0de426a` 无新增 `unwrap()` 或短路断言。清单对账为 `2,946` 个旧选择器移除、`378` 个新选择器加入，净减 `2,568`。旧选择器只命中七份历史计划。两条应保留的 pull 用例以及隔离全量中失败的两个测试文件均与基线逐字一致。
- CTR-05 使用隔离全量 JUnit 对未接入 `fixture_cache` 文件的非分裂用例按累计时长排序，取前 10 个文件。每个文件选择一个能界定夹具准备结束的代表用例，采集同一隔离环境下三次串行运行的 `setup_ms` 和 `total_ms`。`log_test` 的初选深层 tag 场景在跟踪时超过单次 `120s` 上限，样本改为 `log_grep_ignore_case_and_invert_grep`，文件排名保持原口径。
- CTR-04 已启动基线目录快照复验，以及同一隔离目录、Git 版本、`umask` 和 nextest 配置下的改造后、改造前全量 `command_test`，分别保留 JUnit，按 `--retries 2` 记录偶发失败和最终失败。
- CTR-04 本地验证已通过。基线目录快照用例连续复验 `30/30` 通过，未重现前一轮的 `maintenance.lock` 差异。同一隔离目录、Git `2.56.0`、`umask 022` 和 nextest 配置下，改造前后的最终全量均首试全绿，JUnit 未记录失败或重试。两次运行各有 `26` 条 ignored。

| 同环境实测 | 改造前 `0de426a` | 改造后 | 减少 |
|---|---:|---:|---:|
| 可运行用例 | 12,880 | 10,312 | 2,568（19.94%） |
| JUnit 累计用例时长（s） | 31,323.354 | 28,508.783 | 2,814.571（8.99%） |
| 墙钟（s） | 7,831.526 | 7,127.811 | 703.715（8.99%） |

改造前 nextest `675dd544-8867-456f-a208-fc9964e6a7e6`，改造后 `e96d31dd-9070-448f-8c0a-82d6f1e3ae38`。最终全量观察到 `0` 条失败。累计用例时长是逐用例墙钟之和。以上为同环境的一组配对观测。R6 历史数据为 `12,802` 条、累计 `65,915.820s`，和改造后最终累计时长相差 `37,407.037s`（`56.75%`），涉及不同提交和运行环境。

五张卡均已通过卡内本地验证。当前工作树缺少 `.env.test` 与 `.env.live-test`，ER-13 的双环境全仓收口门尚无运行证据，卡片保留 `locally-accepted`。联合合流门待两线进入同一树后执行。

### CTR-05 抽样结果

10 个样本各串行运行 3 次，30 次均通过。用 `strace` 标记测试二进制启动和首次被测命令执行，前者到后者计为准备耗时，整个测试进程的墙钟计为总耗时。表中三列计时分别取三次的中位数。准备窗口也包含首次命令前的检查，并且不覆盖该命令之后重建的夹具。跟踪增加的开销、缓存读取和复制成本均未单独计量。

| 测试文件 | 样本 | 文件累计时长（s） | 准备（ms） | 总计（ms） | 准备占比 | 按当前边界可复用 |
|---|---|---:|---:|---:|---:|---|
| `log_test.rs` | `log_grep_ignore_case_and_invert_grep` | 1,027.757 | 3,353.636 | 4,515.395 | 75.53% | 单仓固定提交 |
| `pull_test.rs` | `pull_ff_only_advice_diverging_suppression` | 937.327 | 6,419.418 | 12,281.566 | 52.85% | 单仓分叉历史，远端使用 `.` |
| `cherry_pick_test.rs` | `cherry_pick_multiple_with_no_commit_accumulates_index` | 852.579 | 5,572.357 | 6,691.994 | 83.27% | 单仓固定提交，逐次复制工作副本 |
| `format_patch_test.rs` | `cover_letter_generates_template` | 725.444 | 3,897.374 | 4,317.839 | 90.22% | 线性历史，另建输出目录 |
| `checkout_test.rs` | `checkout_force_reset_current_branch_restores_index_and_worktree` | 686.881 | 3,628.032 | 11,332.012 | 32.02% | 单仓，需验证复制对索引 stat 的影响 |
| `branch_test.rs` | `delete_remote_tracking_branch` | 643.599 | 10,185.561 | 23,355.514 | 43.79% | 临时绝对远端路径阻止直接复用 |
| `commit_test.rs` | `commit_partial_pathspec_only` | 600.405 | 2,815.962 | 14,347.676 | 19.92% | 可在独立 hook 和路径变体前缓存 |
| `rebase_test.rs` | `test_rebase_driver_uses_shared_tree_engine` | 593.844 | 5,516.338 | 6,054.456 | 91.11% | 单仓固定提交与 `.gitattributes` |
| `diff_test.rs` | `dirstat_cumulative_and_by_file_t4047_and_no_patch_matrix` | 527.490 | 6,591.070 | 18,722.937 | 35.21% | 成对复制 Libra/Git 仓库和测试 HOME |
| `push_test.rs` | `test_push_repository_only_uses_configured_refspecs` | 508.609 | 5,007.334 | 14,947.978 | 33.44% | 临时绝对远端路径阻止直接复用 |

准备耗时合计 `52,987.082 ms`，占样本总时长 `116,567.367 ms` 的 `45.46%`。按现有缓存的可迁移性要求检查源码，`8/10` 个样本具备候选准备阶段，其准备窗口合计 `37,794.187 ms`，占全部准备时间 `71.33%`、样本总时长 `32.42%`。这个比例是候选准备窗口上限，包含部分仍需执行的检查，不能当作缓存命中后的净提速或外推到全部 203 个文件。

**Go** 进入小范围缓存试点，先验证 `rebase`、`format-patch`、`cherry-pick`、`log` 的单仓夹具，按冷构建、暖命中和独立副本分别计时。**No-Go** 直接复用 `branch` 和 `push` 样本的完整准备状态，因为仓库配置绑定了临时绝对远端路径。标定和 CTR-04 的卡内验证均已本地通过。

### 远端 `main` CI 验收与计划收口

- `2026-12-27 10:01:30 UTC`（远端 `main` CI 收口验收）：
  - **PR 合并与双线合流：** PR `#1452` 已于 `2026-12-26 22:12:53 UTC` 合入 `main@3fb0e4f629d5382157e18877f497cd31654a91fd`，完成线 1（`CTR-01..05`）与线 2（`TBC-01..11`，PR `#1346`）在 `main` 上的同树合流。
  - **远端 `main` 全量 CI：** `Check, Build and Test` Run `52016400122`（attempt 1）`15/15` jobs 全部 `completed/success`（含 `compat-offline-core-4/6`、全部 6 个注入 L1+L2+L3 密钥的 SQLite 分片、全部 6 个 Redb+Queue 分片，以及 `compat-rustfmt`、`compat-clippy`、`compat-redundancy` 3 项静态门）；`CodeQL Advanced` Run `52016399893`（`success`）与 `Code Quality: Push on main` Run `52016398998`（`success`）均通过。
  - **维护者收口裁决：** 因贡献者主机缺少本地 `.env.test` 与 `.env.live-test` 文件，维护者明确裁决以远端 `main` 全量 CI（全部 SQLite 分片注入 L2/L3 密钥 + 全部 Redb+Queue 分片 + 全部静态门）作为本计划与双线合流的权威远端收口验收。`CTR-01..05` 全部由 `in-progress` / `locally-accepted` 转为 `done` / `complete`，本计划正式收口。

## 六、修订历史

| 时间（UTC） | 变更摘要 |
|---|---|
| `2026-12-23 17:50:00 UTC` | 基于 R6 PASS 量化报告正式创建线 1 计划（`CTR-01..05`），同步登记 `plan-status.md`。 |
| `2026-12-27 10:01:30 UTC` | 依据 PR `#1452`（`main@3fb0e4f629d5382157e18877f497cd31654a91fd`）远端 `main` 全量 CI（Run `52016400122` 15/15、`CodeQL` `52016399893`、`Code Quality` `52016398998`）与维护者收口裁决，将 `CTR-01..05` 全部收口为 `done` / `complete`，同步更新 `plan-status.md`。 |
