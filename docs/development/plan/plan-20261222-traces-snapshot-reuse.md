# Transcript 快照分片复用

> 2026-12-25 20:47:55 UTC · v0.9 · #1316 已发布 v0.30.811。用户指定其余八卡仅合入 main，取消 #1403 的 812 增量。当前核验至 LTS-05，最终远端验收待执行。

## 使用规则

本计划遵循仓库 AGENTS.md 与 [计划模板](plan-template.md) 的 ER、GC、G 全部适用条款。每次推进任务卡须同一精确变更同步 [plan-status.md](plan-status.md)，登记版本、SHA、UTC 秒级时间及依赖变化。执行证据只写回本计划。不得在计划中保存凭据、真实正文或租户标识。

## 文档职责

每次正常采集仍可独立恢复当时的完整脱敏正文。只改变新写入的分片边界，降低同一 stream 多轮追加产生的唯一 Blob 字节数。

## 事实基线

crates/libra-ai/src/observed_agents/transcript_source.rs:200 从头有界读取，capture/live_checkpoint.rs:775 的覆盖判断可跳过重复事件。history.rs:3782 使用本次完整脱敏输入。traces.rs:544 的 50 MiB 同时承担分片目标与超长行上限。history.rs:12548 起有边界测试。docs/development/tracing/agent.md:1149 记录旧策略。空、部分、子代理边界和导出器快照各自保留原语义。

## 已决议设计决策

### ADR-LTS-01 独立快照与内容复用

在脱敏完成后，按 JSONL 行贪心装入固定软目标，保持原字节、CRLF 和无换行结尾。超目标单行独占一片，超过 50 MiB 按原硬限制报错。输入可被重写，禁止按旧长度盲目截尾，禁止依赖父快照恢复。比较 64、256、1024 KiB，首选 256 KiB，按下一节实测定值。旧分片器留作对照及兼容回退。暂不引入 FastCDC 依赖，若中间编辑负载不达预期再单独评估。

Mega2 src/ceres/traces/manifest.rs:172 要求 .001 到 .999。超出时从头倍增软目标至原硬上限，序列化清单超过 1 MiB 时同样重算。写对象前完成布局预检，仍不可表示则返回已有受控错误，不截断、不写 .1000。单片仍用 oid，多片使用 chunked 与有序 parts。content_hash 覆盖逻辑流，其他输入相同时不因布局变化而变。允许 manifest、tree 和 commit OID 改变。

### ADR-LTS-02 验收指标

采用下方共享负载。达标候选中优先选对象较少者，再比较写入耗时。只保证完整稳定前缀复用，尾片、插入行和切换分片目标可能重写。额外记录每轮 CPU、峰值内存、写入次数及 P95，与相同机器、构建和预热条件的旧策略对比。不得额外复制整份正文，仍受原采集截止时间约束。

## 与其它计划的关系

2026-12-22 核对以下本地 HEAD 和工作区源码。计划路径为本轮新增，SHA 指代码参照。执行前复核差异并登记实际受测版本。

| 仓库 | 代码基线 | 关联计划 |
|---|---|---|
| libra | `9f6df82a16bc47feee21bc44a0da2802ac835795` | `docs/development/plan/plan-20261222-traces-snapshot-reuse.md` |
| mega2 | `4cf38086bcca92186245d8dcbfa30b21b43063c5` | `docs/plan/plan-20261222-traces-snapshot-read.md` |
| megaui | `db76577bf90e7bc13c420adc63e6d2ab8e80e214` | `docs/plan/plan-20261222-traces-workspace.md` |

继承 plan-20261015.md 的 scoped Git 契约，保持 refs/libra/traces、协议和既有 epoch。该计划具名 code-only 例外不适用于本计划。

## 评审结论与修订记录

首轮独立交叉评审 FAIL，已修订，复审以冻结文件摘要对应的独立结论为准。已启动本地实施。以下参数为拟议门槛，实测前不得写成已达成。

### 修订历史

| UTC | 版本 | 内容 |
|---|---|---|
| 2026-12-22 08:14:17 UTC | v0.1 | 建立 LTS-01..LTS-05，登记跨仓接口和验收矩阵。 |
| 2026-12-22 08:22:03 UTC | v0.2 | 复核旧读者与输入上限，冻结唯一字节模型及 Git 交付边界。 |
| 2026-12-22 08:37:53 UTC | 执行 | LTS-01、LTS-02、LTS-03 实施中，验收空，其余 pending。 |
| 2026-12-22 08:50:07 UTC | 执行 | LTS-01、LTS-02、LTS-03、LTS-04、LTS-05 实施中，候选开发，验收空。 |
| 2026-12-22 10:31:02 UTC | 本地专项 | LTS-01..05 已实现，8 组归档、816 份快照及回退专项通过。全量基线与发布门未完成。 |
| 2026-12-22 12:11:53 UTC | 资格验证 | 基线更新到 486e9d2。增补真实阈值及旧读者 408 份回放。 |
| 2026-12-22 17:15:19 UTC | v0.3 | ER-10、ER-13 对两项独立基线失败登记 FIX-LTS-01、FIX-LTS-02，阻塞 LTS-01，后续沿原依赖链发布。 |
| 2026-12-24 14:28:12 UTC | v0.4 | 纳入上游 #1316 及 Windows 测试更新。补列 FIX-LTS-02 官网页、FIX-LTS-02 与 LTS-03 的兼容矩阵、LTS-04 测试索引与 LTS-05 测试索引和串行登记表，保持七张独立卡的依赖和发布边界。 |
| 2026-12-24 14:37:02 UTC | v0.5 | ER-05 R1 发现重复 OID 误报。LTS-03 同步处理同一物理布局的 doctor 校验与索引修复，新增 1 个生产落点、1 个生产文件及 2 项验证，维持原依赖及独立发布边界。 |
| 2026-12-24 14:42:47 UTC | v0.6 | ER-05、G-03 复核后拆出 FIX-LTS-03，使用独立构造的旧协议归档。复核各卡验收与验证计数，更新对应写集和前置条件。 |
| 2026-12-24 15:26:50 UTC | v0.7 | 根据 ER-05 R4 评审拆出 FIX-LTS-04，先阻止 GUI 拼接缺片正文。补充 FIX-LTS-02 跨版本验证和独立 Git 对象目录的重建说明。 |
| 2026-12-24 16:31:58 UTC | v0.8 | 固定 `0b0f98b33c0a3ca86cf653a1c4086e3532c47bb8`。按 #1346 保留测试套件合并、显式目标和文档更新，调整 FIX-LTS-03 的验证命令与测试索引；已合入的 FIX-LTS-01 保留当时验证记录。 |
| 2026-12-25 09:20:33 UTC | v0.9 | 依用户指令将 FIX-LTS-02、LTS-01、LTS-02、FIX-LTS-03、FIX-LTS-04、LTS-03、LTS-04、LTS-05 改为一组主线交付，保留已发布 FIX-LTS-01。原独立发布规则仅作历史记录。 |

## 适用范围与成功定义

快照功能改变脱敏后的物理分片。独立前置卡处理构建、跨平台兼容以及旧协议下已有的 doctor 分片核验问题。以唯一正文放大率、旧读者兼容性和 Git 恢复为准，API 展示由 MTS 与 TUI 验收。

## 全局工程约束

原始归档为恢复依据。Git push 成功、索引追平、真人可读、浏览器呈现分别记录。不可用模拟测试替代真实联调。每层都用独立测试身份、隔离数据和合成正文。禁止改写既有历史、扩大读取权限或用公开日志保存正文。既有消费者继续支持单 oid 与有序 parts。

## 执行检查必备需求（强制）

开卡复核写集、依赖与 G-01 至 G-11，先复现再实现。验证命令从仓库根运行，新增测试名或文件名包含表中筛选词（TUI-01 的真人对照为手工联调，Bot 测试只作回归），零匹配、跳过或缺少环境均不得登记通过。每卡执行模板 A/B、ER-05、ER-06、ER-08、ER-13 及适用 C/D 门。每推送执行 cargo +nightly fmt --all --check 与 cargo clippy --all-targets --all-features -- -D warnings。全量命令为 source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2。ER-14 最终全量和 release build 必须通过。 版本面只校验一致性并撤销 812 增量，签名、DCO 和远端检查按 v0.9 串行，未实测的远端门保持 remote-pending。终止链纯文档记账按模板下一次例行同步补记实际 SHA、运行与结论。

## 实施顺序

### 依赖登记表

| 编号 | 交付与解除条件 | 状态 |
|---|---|---|
| DEP-LTS-01 | MTS-01 的隔离栈与合成归档对照，供 LTS-05 使用。只依赖现有 Git push/fetch，不等待新 API。 | 本地联调通过，见 v0.9 实测范围。MTS-01 本地提交 badea026，远端版本交付按 Mega2 回执另验 |

### 发布分组与并发窗口（v0.9 仅合入主线）

用户明确要求本轮 Libra 仅合入 `origin/main`。此指令仅覆盖本计划尚未交付的八卡，取代逐卡升版、逐卡推送与渠道发布要求。本计划用 `main-only (#1403)` 标记该指令对 ER-04、ER-08、ER-12 与 G-07 发布安排的调整，不沿用模板 v2.16 的旧具名例外，也不设 G-08 家族发布卡。LTS-05 保留实施任务类型，仅在其本地验收后统一执行本组提交检查、推送和远端核验。保留 FIX-LTS-01 的 #1316、主线 `cc7121d7264615a614b13e3a80ad5a84f86722fa` 及 v0.30.811 历史，不回滚已发布版本。取消 #1403 中尚未发布的 0.30.812 增量。主协调 Codex 独占本组交付，按依赖表串行追加签名提交，独立审查与只读证据核对可并行。

1. 以 #1403 的 `e6ea9a9dedbb86f1a3a23089ab9efa1b8e85e241` 为已推送祖先，核实基线 `0b0f98b33c0a3ca86cf653a1c4086e3532c47bb8`、分支 `fix/lts-02-changed-paths-platform`、远端头及差异。FIX-LTS-02 追加纠正提交，恢复 Cargo.toml、install.sh、install.ps1 的基线版本，经 Cargo 工具刷新 Cargo.lock，四文件与基线逐字比较并检查版本一致性。主线如有独立更新，核验实际相交路径和合并结果，保留已推送祖先，禁止强推。
2. 从 FIX-LTS-02 的版本恢复到 LTS-05，八卡分别执行适用 A/B、ER-05 本机 Claude 复审、ER-06/06a、ER-13，并复核 G-01 至 G-11。先记录本地验收，后按实际差异审查。FIX-LTS-02 撤销安装器版本行命中 T-1，FIX-LTS-03、LTS-03、LTS-05 保留 T-5。四阶段均在隔离 Linux 机执行双环境全量。逐卡检查 commit.gpgSign、vault.signing，以 `libra commit -S -s` 签名并核对签名、DCO、作者、父提交、树和精确写集。每卡仅承接已验证的前置产物。LTS-01 必须在 FIX-LTS-02 的版本恢复提交验签通过后开始。后续依赖失败则暂停，修复后重验。
3. LTS-05 承载整组最终门。对同一最终树核验版本一致性、真实安装冒烟、文档、格式、严格 Clippy、双环境全量、release 构建和适用矩阵。核对全部签名及最终变更，确认 #1403 远端头未变后一次快进推送。不得创建新 PR、标签、GitHub Release 或渠道制品。release 构建仅用于本地验证。
4. 核对 #1403 最终 head、实际合并测试 SHA、base.yml 所有适用分片和汇总以及 codeql.yml 适用矩阵，逐项记录事件、运行、作业与结论。失败、取消和缺失均不计通过。仅在全部通过时锁定已审头 squash 合入 main，事前确认合并策略能保留有效签名与 DCO。合并后重新核验 squash 提交自身签名、DCO、树等价、origin/main 包含关系及该 SHA 的适用 main 检查。保留各原签名提交与最终 SHA 映射。发布工作流、标签和分发验收均为 N/A。未取齐证据不得登记 done / complete。

跨仓依赖保持原顺序。MTS-01 为 LTS-05 提供旧栈，MTS-11 消费 LTS-05。TUI-01 的真实验收依赖 MTS-10，TUI-08 在 MTS-11 后联调。

### Phase 0 基线冻结

进入条件为计划通过评审且执行范围明确。退出条件为入口卡完成本地验证并记录版本、合成数据和复现结果。

### Phase 1 实施与联调

按下表逐卡推进，最后一张在独立环境中验收本仓交付。三仓共同终点为 TUI-08，不能以任何单仓收口代替。

| 任务 | 交付 | 前置 | Lifecycle / Acceptance |
|---|---|---|---|
| FIX-LTS-01 | 恢复 Windows LFS 测试目标编译 | none | done / complete |
| FIX-LTS-02 | 原生 Git changed-path v1 的平台互操作 | FIX-LTS-01 | in-progress / locally-accepted |
| LTS-01 | 冻结旧布局与成本基线 | FIX-LTS-01,FIX-LTS-02 | in-progress / locally-accepted |
| LTS-02 | 实现行边界分片策略 | LTS-01 | in-progress / locally-accepted |
| FIX-LTS-03 | 修复共享分片的 doctor 核验 | LTS-02 | in-progress / locally-accepted |
| FIX-LTS-04 | 拒绝在 GUI 中拼接缺片正文 | FIX-LTS-03 | in-progress / locally-accepted |
| LTS-03 | 切换新写入的物理布局 | LTS-02,FIX-LTS-03,FIX-LTS-04 | in-progress / locally-accepted |
| LTS-04 | 验证旧读者与共享对象生命周期 | LTS-03 | in-progress / locally-accepted |
| LTS-05 | 验证 Mega2 归档成本与恢复 | LTS-04,DEP-LTS-01 | in-progress / locally-accepted |

## 任务卡

### 任务卡粒度审计表

| 任务 | type | axis | recovery | complete | self-contained | AC | VER | landing / prod-files | scope | deps | writeset | release | split-from | exception |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| FIX-LTS-01 | implementation | 恢复 Windows LFS 测试目标编译 | 回退测试 crate 属性 | yes | yes | 2/8 | 2/8 | 0 / 0 | S | none | 串行 | independent | N/A | N/A |
| FIX-LTS-02 | implementation | Git v1 平台互操作 | 重建提交图 | yes | yes | 8/8 | 3/8 | 1 / 1 | S | FIX-LTS-01 | 串行 | main-only (#1403) | N/A | v0.9 #1403 仅主线交付 |
| LTS-01 | implementation | 冻结旧布局与成本基线 | 恢复旧写入策略并复测混合历史 | yes | yes | 4/8 | 1/8 | 0 / 0 | M | FIX-LTS-01,FIX-LTS-02 | 串行 | main-only (#1403) | N/A | v0.9 #1403 仅主线交付 |
| LTS-02 | implementation | 实现行边界分片策略 | 恢复旧写入策略并复测混合历史 | yes | yes | 6/8 | 1/8 | 0 / 0 | M | LTS-01 | 序列化于 LTS-01 | main-only (#1403) | N/A | v0.9 #1403 仅主线交付 |
| FIX-LTS-03 | implementation | doctor 共享分片核验 | 恢复旧校验并暂停相关修复 | yes | yes | 8/8 | 3/8 | 1 / 1 | S | LTS-02 | 串行 | main-only (#1403) | LTS-03 | v0.9 #1403 仅主线交付 |
| FIX-LTS-04 | implementation | GUI 缺片正文处理 | 恢复原 GUI 读取逻辑 | yes | yes | 3/8 | 1/8 | 1 / 1 | S | FIX-LTS-03 | 串行 | main-only (#1403) | LTS-03 | v0.9 #1403 仅主线交付 |
| LTS-03 | implementation | 切换新写入的物理布局 | 恢复旧写入策略并复测混合历史 | yes | yes | 8/8 | 2/8 | 1 / 2 | M | LTS-02,FIX-LTS-03,FIX-LTS-04 | 序列化于 FIX-LTS-04 | main-only (#1403) | N/A | v0.9 #1403 仅主线交付 |
| LTS-04 | implementation | 验证旧读者与共享对象生命周期 | 恢复旧写入策略并复测混合历史 | yes | yes | 8/8 | 3/8 | 0 / 0 | M | LTS-03 | 序列化于 LTS-03 | main-only (#1403) | N/A | v0.9 #1403 仅主线交付 |
| LTS-05 | implementation | 验证 Mega2 归档成本与恢复 | 恢复旧写入策略并复测混合历史 | yes | yes | 8/8 | 3/8 | 0 / 0 | M | LTS-04,DEP-LTS-01 | 序列化于 LTS-04 | main-only (#1403) | N/A | v0.9 #1403 仅主线交付 |

### Task FIX-LTS-01: 恢复 Windows LFS 测试目标编译

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete

**Description:** 仅放宽测试 crate 的编译期递归深度上限，保留原测试逻辑及所有断言。

**Out of scope:** 不改 LFS 生产路径、全局编译参数、测试筛选器和线程栈。

**Current evidence:** 基线 486e9d2 的 tests/windows_lfs_test.rs:837 使用多线程 tokio 测试，Rust 1.99.1 的类型查询需要 130 层，超过默认 128。下列已勾选项为 #1316 合入时的历史证据。#1346 后递归上限由 misc_core_suite 承载；在新基线复验用 `cargo test --test misc_core_suite windows_lfs_test::`、`cargo nextest run --test misc_core_suite -E 'test(windows_lfs_test::)'`。安装烟测改用 `cargo test --test misc_core_suite install_smoke_test::`。

**Acceptance criteria:**

- [x] 递归上限 256 只作用于 windows_lfs_test，原有测试函数不变。
- [x] 原编译失败消失，全部六项通过且无跳过。

**Verification:**

- [x] `source .env.test && cargo test --test windows_lfs_test`
- [x] `source .env.test && cargo nextest run --test windows_lfs_test`

**Full-suite trigger:** none，I 仅含单一测试目标和计划记录。

**Dependencies:** 无

**Deliverables:** N/A

**Implementation write set:** tests/windows_lfs_test.rs、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** Inherited

**Files likely touched:** tests/windows_lfs_test.rs

**Docs and compatibility impact:** 不影响生产命令和协议，不涉及网站。

**Rollback mode:** revert

**Migration and rollback:** 未发布时回退测试 crate 属性并复现原错误。发布后修复走新版本。

**Security and privacy:** 只用回环 LFS 服务和临时目录。

**Performance budget:** 只改变编译器查询深度上限。

**Estimated scope:** S

**Version increment:** patch

**Release boundary:** independent

**C/D coverage from:** self

**D 门:** 执行“各独立卡远端门”。本卡 `fix/lts-01-windows-lfs-recursion` PR 的 head SHA 与 main push 的 merge SHA 分别核对 base.yml 全部分片与汇总、CodeQL analyze 两个矩阵项。对该 merge SHA 执行 gh release create，按 `v0.30.811` tag 核对 release.yml 的适用构建、上传、分发和下载验证。

**Granularity:** `type=implementation; axis=恢复 Windows LFS 测试目标编译; recovery=回退测试 crate 属性; complete=yes; self-contained=yes; AC=2/8; VER=2/8; landing=0; prod-files=0; scope=S; deps=none; writeset=串行; release=independent; split-from=N/A; exception=N/A`

### Task FIX-LTS-02: 原生 Git changed-path v1 的平台互操作

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 按目标平台 C char 符号规则生成新 v1 过滤器，并兼容旧图。

**Out of scope:** 不改变格式、命令参数或版本 2 的无符号约束，不自动改写已有图。

**Current evidence:** 基线 486e9d2 的 src/command/commit_graph.rs:705 固定对 v1 做符号扩展。Linux arm64 原生 Git 对签名不同的路径过滤器可能漏查非 ASCII 路径，tests/command/commit_graph_test.rs:607 可复现。

**Acceptance criteria:**

- [x] 支持 Git 2.56.0 signed v1 黄金向量。
- [x] 支持 Git 2.56.0 unsigned v1 黄金向量。
- [x] 新 v1 输出等于目标 ABI 的参考向量。
- [x] v1 校验要求一个过滤器的所有路径匹配同一编码。
- [x] 拒绝错标 v2 的 signed 样本。
- [x] Linux arm64 原生 Git 能在单层新图上读取 café 历史。
- [x] 分层图通过原生校验。
- [x] 损坏图校验失败。

**Verification:**

- [x] `source .env.test && cargo test -p libra --lib bloom_filter_bytes_match_git_v1_reference_vectors`
- [x] `source .env.test && cargo test --test command_test command::commit_graph_test`
- [x] `source .env.test && cargo nextest run -p libra -E 'test(bloom_filter_bytes_match_git_v1_reference_vectors) | test(command::commit_graph_test::)'`

**Full-suite trigger:** T-1，撤销 install.sh 和 install.ps1 未发布的版本行，按安装器写集执行双环境全量。

**Dependencies:** FIX-LTS-01

**Deliverables:** N/A

**Implementation write set:** src/command/commit_graph.rs、docs/commands/commit-graph.md、docs/commands/zh-CN/commit-graph.md、../libra-backend/apps/tanstack-app/content/docs/commands/commit-graph.en.md、COMPATIBILITY.md、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md、Cargo.toml、Cargo.lock、install.sh、install.ps1

**Release write set:** N/A

**Files likely touched:** src/command/commit_graph.rs、docs/commands/commit-graph.md、docs/commands/zh-CN/commit-graph.md

**Docs and compatibility impact:** docs/commands/commit-graph.md 和 docs/commands/zh-CN/commit-graph.md 补充跨 ABI 的重新生成步骤，COMPATIBILITY.md 登记跨平台兼容限制。按 ER-06a 核对并同步 cf 上的 ../libra-backend/apps/tanstack-app/content/docs/commands/commit-graph.en.md。既有命令、选项和错误码保持不变。

**Rollback mode:** revert

**Migration and rollback:** 保留对象和引用，按目标 ABI 重建提交图。已发布版本只前滚修复。

**Security and privacy:** 仅使用合成路径和临时对象目录，不放宽校验和与结构验证。

**Performance budget:** v1 单一编码校验失败才回查另一种编码，不引入全图副本。

**Estimated scope:** S

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** LTS-05

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=Git v1 平台互操作; recovery=重建提交图; complete=yes; self-contained=yes; AC=8/8; VER=3/8; landing=1; prod-files=1; scope=S; deps=FIX-LTS-01; writeset=串行; release=main-only (#1403); split-from=N/A; exception=v0.9 #1403 仅主线交付`

### Task LTS-01: 冻结旧布局与成本基线

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 在现有单测模块构造可重复的逐轮追加输入，保留旧策略作为测试对照。

**Out of scope:** 下一行为由 LTS-02 承接，本卡不提前实施。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 基线 | history.rs:3782 与 traces.rs:544 使用 50 MiB 阈值 |

**Acceptance criteria:**

- [x] 历史布局的每次重组等于当轮脱敏输入
- [x] 100 轮基线累计恰为 5050 × 100 KiB
- [x] 相同正文的重复引用只计一次唯一 OID
- [x] 空正文沿用单 Blob

**Verification:**

- [x] `cargo test -p libra-ai --lib snapshot_baseline`

**Full-suite trigger:** none

**Dependencies:** FIX-LTS-01,FIX-LTS-02

**Deliverables:** N/A

**Implementation write set:** crates/libra-ai/src/history.rs、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** N/A

**Files likely touched:** crates/libra-ai/src/history.rs

**Docs and compatibility impact:** N/A，仅测试或内部对照，不调整公开接口。

**Rollback mode:** revert

**Migration and rollback:** 恢复旧写入策略并复测混合历史。不改数据库格式，重跑本卡 Verification。

**Security and privacy:** 仅使用脱敏合成输入，不放宽源读取上限。

**Performance budget:** 适用 ADR-LTS-02，不增加完整正文副本。

**Estimated scope:** M

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** LTS-05

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=冻结旧布局与成本基线; recovery=恢复旧写入策略并复测混合历史; complete=yes; self-contained=yes; AC=4/8; VER=1/8; landing=0; prod-files=0; scope=M; deps=FIX-LTS-01,FIX-LTS-02; writeset=串行; release=main-only (#1403); split-from=N/A; exception=v0.9 #1403 仅主线交付`

### Task LTS-02: 实现行边界分片策略

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 先在测试域实现纯切片函数，比较候选目标并冻结参数。

**Out of scope:** 下一行为由 LTS-03 承接，本卡不提前实施。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 基线 | traces.rs:671 现有硬阈值会拒绝超过阈值的单行 |

**Acceptance criteria:**

- [x] 相同输入得到相同边界
- [x] 未追加到的完整前缀分片 OID 稳定
- [x] 跨软目标的长行完整保留
- [x] 超过旧硬上限时沿用原错误
- [x] 超出三位序号范围时走兼容策略
- [x] 容量基准达到 ADR-LTS-02

**Verification:**

- [x] `cargo test -p libra-ai --lib snapshot_partition`

**Full-suite trigger:** none

**Dependencies:** LTS-01 交付的「冻结旧布局与成本基线」验收结果。

**Deliverables:** N/A

**Implementation write set:** crates/libra-ai/src/traces.rs、crates/libra-ai/src/history.rs、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** N/A

**Files likely touched:** crates/libra-ai/src/traces.rs、crates/libra-ai/src/history.rs

**Docs and compatibility impact:** N/A，仅测试或内部对照，不调整公开接口。

**Rollback mode:** revert

**Migration and rollback:** 恢复旧写入策略并复测混合历史。不改数据库格式，重跑本卡 Verification。

**Security and privacy:** 仅使用脱敏合成输入，不放宽源读取上限。

**Performance budget:** 适用 ADR-LTS-02，不增加完整正文副本。

**Estimated scope:** M

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** LTS-05

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=实现行边界分片策略; recovery=恢复旧写入策略并复测混合历史; complete=yes; self-contained=yes; AC=6/8; VER=1/8; landing=0; prod-files=0; scope=M; deps=LTS-01; writeset=序列化于 LTS-01; release=main-only (#1403); split-from=N/A; exception=v0.9 #1403 仅主线交付`

### Task FIX-LTS-03: 修复共享分片的 doctor 核验

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 在 E5 树中逐位置核对分片声明，按唯一对象修复索引。

**Out of scope:** 不切换写入布局，不重写历史，不调整导出格式。

**Current evidence:** doctor.rs 原先把同一角色内重复出现的 OID 视为损坏，且按 OID 合并修复目标后丢失另一角色的树证据。旧版 E5 多片归档也能表示重复内容。

**Acceptance criteria:**

- [x] 同一正文对象在不同位置合法复用。
- [x] 重复路径被拒绝。
- [x] 路径对应的 OID 与树不符时拒绝修复。
- [x] 次序错乱的分片声明被拒绝。
- [x] 未声明的分片使核验失败。
- [x] 生命周期与正文内容相同时保留两种树角色的核验证据。
- [x] 合成 E5 归档按唯一 OID 补齐索引。
- [x] 第二次修复不再写入索引。
- [x] ER-06 逐文件验收下列文档同步。

**Verification:**

- [x] `cargo test -p libra --lib snapshot_doctor_binds_each_shared_part_to_one_tree_leaf`
- [x] `cargo test -p libra --lib shared_empty_blob_object_index_priority_is_deterministic_and_sticky`
- [x] `cargo test --test agent_ai_suite agent_doctor_repair_test::`

**Full-suite trigger:** T-5 明确执行全量，覆盖共享对象索引修复。

**Dependencies:** LTS-02

**Deliverables:** N/A

**Implementation write set:** src/command/agent/doctor.rs、tests/agent_doctor_repair_test.rs、tests/INDEX.md、docs/commands/agent.md、docs/commands/zh-CN/agent.md、docs/development/tracing/agent.md、COMPATIBILITY.md、../libra-backend/apps/tanstack-app/content/docs/commands/agent.en.md、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** N/A

**Files likely touched:** src/command/agent/doctor.rs、tests/agent_doctor_repair_test.rs、tests/INDEX.md

**Docs and compatibility impact:** docs/commands/agent.md、docs/commands/zh-CN/agent.md、docs/development/tracing/agent.md、COMPATIBILITY.md、../libra-backend/apps/tanstack-app/content/docs/commands/agent.en.md。登记旧版误报与升级后复查步骤。未增加命令选项或错误码。

**Rollback mode:** revert

**Migration and rollback:** 保留现有对象与索引，恢复旧核验逻辑后暂停对含重复分片的快照做自动修复，发布后前滚修正。

**Security and privacy:** 保持内容无关诊断，仅从树中存在的对象推导修复目标。

**Performance budget:** 沿用 4096 项声明、树条目及对象上限，仅保存路径和对象标识，无正文副本。

**Estimated scope:** S

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** LTS-05

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=doctor 共享分片核验; recovery=恢复旧校验并暂停相关修复; complete=yes; self-contained=yes; AC=8/8; VER=3/8; landing=1; prod-files=1; scope=S; deps=LTS-02; writeset=串行; release=main-only (#1403); split-from=LTS-03; exception=v0.9 #1403 仅主线交付`

### Task FIX-LTS-04: 拒绝在 GUI 中拼接缺片正文

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 读取会话详情时，只要当前快照在读取上限内有正文分片无法读取，就放弃该快照的正文，沿用现有的历史快照和生命周期事件回退路径。

**Out of scope:** 不改写入布局、CLI 导出、事件解析、界面控件、读取上限或索引。

**Current evidence:** R4 复审发现 session_detail.rs 在读取失败后继续拼接后文。旧版多片归档也可能出现该问题，新布局使较短正文也能触发此路径。

**Acceptance criteria:**

- [x] 合成旧协议三位置归档中间对象缺失时，正文读取返回空结果。
- [x] 恢复中间对象后，按原顺序读取全部三条记录，首尾重复对象保留两次。
- [x] 恢复后的完整正文未标记截断。

**Verification:**

- [x] `cargo test -p libra-gui --lib data::session_detail::tests`

**Full-suite trigger:** none，改动仅涉及 GUI 私有读取函数及同模块测试。

**Dependencies:** FIX-LTS-03

**Deliverables:** N/A

**Implementation write set:** crates/libra-gui/src/data/session_detail.rs、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** N/A

**Files likely touched:** crates/libra-gui/src/data/session_detail.rs

**Docs and compatibility impact:** N/A，恢复现有完整正文语义，沿用历史快照来源标记，不改变命令、归档格式或公开接口。

**Rollback mode:** revert

**Migration and rollback:** 无数据迁移。恢复原 GUI 读取逻辑后，应避免用缺片归档的会话详情核对完整正文，修复后前滚。

**Security and privacy:** 不写入归档，不展示缺片两侧拼接出的内容或原始对象读取错误。

**Performance budget:** 沿用 4 MiB 正文读取上限，遇到首个读取错误即返回，不增加对象读取次数。

**Estimated scope:** S

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** LTS-05

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=GUI 缺片正文处理; recovery=恢复原 GUI 读取逻辑; complete=yes; self-contained=yes; AC=3/8; VER=1/8; landing=1; prod-files=1; scope=S; deps=FIX-LTS-03; writeset=串行; release=main-only (#1403); split-from=LTS-03; exception=v0.9 #1403 仅主线交付`

### Task LTS-03: 切换新写入的物理布局

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 将已验证策略接入普通脱敏快照 writer，仍从每次完整输入独立构树。

**Out of scope:** 下一行为由 LTS-04 承接，本卡不提前实施。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 基线 | history.rs:3791 逐片写入对象，traces.rs:821 选择 oid 或 parts |

**Acceptance criteria:**

- [x] 单片使用 oid
- [x] 多片声明与按原顺序生成的 (path, oid, byte_len) 元组序列逐项相等
- [x] 逻辑内容哈希与旧策略逐字节一致
- [x] 中间改写后不引用过期尾部
- [x] 截短后不引用过期尾部
- [x] 重复 OID 保留所有逻辑位置
- [x] 注入写失败后无半成品 ref
- [x] 敏感标记跨分片边界仍不落盘
- [x] ER-06 逐文件验收下列文档同步。

**Verification:**

- [x] `cargo build --bin libra`
- [x] `cargo test -p libra-ai --lib snapshot_writer`

**Full-suite trigger:** T-5 存储及读取路径显式全量

**Dependencies:** LTS-02，FIX-LTS-03，FIX-LTS-04。

**Deliverables:** N/A

**Implementation write set:** crates/libra-ai/src/history.rs、crates/libra-ai/src/traces.rs、docs/development/tracing/agent.md、docs/commands/agent.md、docs/commands/zh-CN/agent.md、../libra-backend/apps/tanstack-app/content/docs/commands/agent.en.md、COMPATIBILITY.md、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** N/A

**Files likely touched:** crates/libra-ai/src/history.rs、crates/libra-ai/src/traces.rs

**Docs and compatibility impact:** docs/development/tracing/agent.md、docs/commands/agent.md、docs/commands/zh-CN/agent.md、../libra-backend/apps/tanstack-app/content/docs/commands/agent.en.md、COMPATIBILITY.md。校对本卡行为、限制和兼容说明。

**Rollback mode:** revert

**Migration and rollback:** 恢复旧写入策略并复测混合历史。不改数据库格式，重跑本卡 Verification。

**Security and privacy:** 仅使用脱敏合成输入，不放宽源读取上限。

**Performance budget:** 适用 ADR-LTS-02，不增加完整正文副本。

**Estimated scope:** M

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** LTS-05

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=切换新写入的物理布局; recovery=恢复旧写入策略并复测混合历史; complete=yes; self-contained=yes; AC=8/8; VER=2/8; landing=1; prod-files=2; scope=M; deps=LTS-02,FIX-LTS-03,FIX-LTS-04; writeset=序列化于 FIX-LTS-04; release=main-only (#1403); split-from=N/A; exception=v0.9 #1403 仅主线交付`

### Task LTS-04: 验证旧读者与共享对象生命周期

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 在原读取路径增加双向兼容和共享对象回归用例。

**Out of scope:** 下一行为由 LTS-05 承接，本卡不提前实施。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 基线 | src/command/agent/checkpoint.rs:2365 按清单读取，旧 v1 另有读取分支 |

**Acceptance criteria:**

- [x] 新读者导出 v1 黄金样本与预期逐字节一致
- [x] 新读者导出旧单片黄金样本与预期逐字节一致
- [x] 新读者导出旧多片黄金样本与预期逐字节一致
- [x] 基线读者可读取新布局
- [x] 损坏分片不会返回成功的完整正文
- [x] 清理一个引用后仍可导出另一存活快照
- [x] 重试不会重复发布同一历史
- [x] 同一测试库混写新旧布局可继续追加

**Verification:**

- [x] `cargo test -p libra-ai --lib snapshot_compat`
- [x] `cargo test --test command_test agent_checkpoint_export_test`
- [x] 用固定基线二进制在独立副本读取候选写出的全部快照，比较逻辑字节摘要

**Full-suite trigger:** none

**Dependencies:** LTS-03 交付的「切换新写入的物理布局」验收结果。

**Deliverables:** N/A

**Implementation write set:** crates/libra-ai/src/history.rs、tests/command/agent_checkpoint_export_test.rs、tests/INDEX.md、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** N/A

**Files likely touched:** crates/libra-ai/src/history.rs、tests/command/agent_checkpoint_export_test.rs、tests/INDEX.md

**Docs and compatibility impact:** N/A，仅测试或内部对照，不调整公开接口。

**Rollback mode:** revert

**Migration and rollback:** 恢复旧写入策略并复测混合历史。不改数据库格式，重跑本卡 Verification。

**Security and privacy:** 仅使用脱敏合成输入，不放宽源读取上限。

**Performance budget:** 适用 ADR-LTS-02，不增加完整正文副本。

**Estimated scope:** M

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** LTS-05

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=验证旧读者与共享对象生命周期; recovery=恢复旧写入策略并复测混合历史; complete=yes; self-contained=yes; AC=8/8; VER=3/8; landing=0; prod-files=0; scope=M; deps=LTS-03; writeset=序列化于 LTS-03; release=main-only (#1403); split-from=N/A; exception=v0.9 #1403 仅主线交付`

### Task LTS-05: 验证 Mega2 归档成本与恢复

**Task type:** implementation

**Lifecycle / Acceptance:** in-progress / locally-accepted

**Description:** 对同一批合成数据做新旧 writer 端到端对照，验证归档、查询和恢复。

**Out of scope:** 生产部署与真实租户数据迁移永久排除，本卡只使用隔离环境。

**Current evidence:**

| 事实 | 证据 |
|---|---|
| 基线 | Mega2 src/ceres/traces/manifest.rs:161 要求连续三位序号，trace_object_storage.rs:22 以 stream 隔离 |

**Acceptance criteria:**

- [x] legacy 完成协议矩阵
- [x] active 完成协议矩阵
- [x] 已发布 manifest 的每个 part 都是本流可见成员
- [x] fetch 后离线重组与原逻辑摘要一致
- [x] 重推相同 tip 不增加最终对象数
- [x] 唯一正文体积达到 ADR-LTS-02
- [x] 按新旧策略分别记录传输字节
- [x] 回退 writer 后仍可追加到原 stream

**Verification:**

- [x] `cargo test -p libra-ai --lib snapshot_roundtrip`
- [x] `cargo test --test command_test agent_push_test`
- [x] 执行共享负载，按本卡验收项在实施证据汇总登记逐项结果及该阶段实际依赖 SHA（后续仓库未参与时明确记 N/A）

**Full-suite trigger:** T-5 明确执行全量收口

**Dependencies:** LTS-04 交付的「验证旧读者与共享对象生命周期」验收结果。DEP-LTS-01，MTS-01 的隔离栈与合成归档对照，供 LTS-05 使用。只依赖现有 Git push/fetch，不等待新 API。

**Deliverables:** N/A

**Implementation write set:** crates/libra-ai/src/history.rs、tests/command/agent_push_test.rs、tests/INDEX.md、tests/SERIAL_REGISTRY.tsv、docs/development/plan/plan-20261222-traces-snapshot-reuse.md、docs/development/plan/plan-status.md

**Release write set:** N/A

**Files likely touched:** crates/libra-ai/src/history.rs、tests/command/agent_push_test.rs、tests/INDEX.md、tests/SERIAL_REGISTRY.tsv

**Docs and compatibility impact:** N/A，仅测试或内部对照，不调整公开接口。

**Rollback mode:** revert

**Migration and rollback:** 恢复旧写入策略并复测混合历史。不改数据库格式，重跑本卡 Verification。

**Security and privacy:** 仅使用脱敏合成输入，不放宽源读取上限。

**Performance budget:** 适用 ADR-LTS-02，不增加完整正文副本。

**Estimated scope:** M

**Version increment:** N/A

**Release boundary:** main-only (#1403)

**C/D coverage from:** self

**D 门:** 依 v0.9 交付范围，由 LTS-05 统一核对 #1403 的最终 PR 和 main 检查，标签与渠道不适用。

**Granularity:** `type=implementation; axis=验证 Mega2 归档成本与恢复; recovery=恢复旧写入策略并复测混合历史; complete=yes; self-contained=yes; AC=8/8; VER=3/8; landing=0; prod-files=0; scope=M; deps=LTS-04,DEP-LTS-01; writeset=序列化于 LTS-04; release=main-only (#1403); split-from=N/A; exception=v0.9 #1403 仅主线交付`

## 测试矩阵

| 场景 | 输入 | 验收 |
|---|---|---|
| 测试编译 | Rust 1.99.1，Windows LFS 测试 crate | 仅该目标放宽编译递归上限，六项通过 |
| 提交图 | Git 2.56.0 v1 两种平台向量、错标 v2 | 原生读写和旧图校验正确 |
| doctor | 合成 E5 多片重复对象、空生命周期与空正文 | 按路径与对象核验，按唯一 OID 修复索引 |
| 正常追加 | 同一流内 S1 的 100 次追加，S2 穿插两个检查点 | S1 和 S2 的真实归属独立，按清单逐个还原 |
| 边界 | 空、缺失、部分、无末尾换行、CRLF、多字节字符、长行、重复块 | 明确状态，不拼接不同快照，不截断字符 |
| 旧新混合 | 旧单片、旧 50 MiB 多片、新多片、相同内容不同布局 | 对应快照的逻辑字节相等，允许 OID 不同 |
| 阈值 | 软目标和 50 MiB 前后各一字节、999/1000 片 | 与源端硬限制和三位编号一致 |
| 恢复 | 失败重试、重启、索引滞后、追加后回退版本 | 无数据丢失，区分原始归档与可查询状态 |
| 真人读取 | A 获权、B 无权、A 撤权、同流不同会话 | 逐请求鉴权，错误不泄漏正文 |

## 追溯表

| 任务 | 目标 | 测试筛选词 | 关键判据 |
|---|---|---|---|
| FIX-LTS-01 | 恢复测试编译 | windows_lfs_test | 6/6 |
| FIX-LTS-02 | 兼容原生路径过滤器 | commit_graph_test | café 路径可读 |
| LTS-01 | 冻结旧布局与成本基线 | snapshot_baseline | 空正文沿用单 Blob |
| LTS-02 | 实现行边界分片策略 | snapshot_partition | 容量基准达到 ADR-LTS-02 |
| FIX-LTS-03 | 逐片核验 | snapshot_doctor | 重复对象只修复一次 |
| FIX-LTS-04 | GUI 缺片正文处理 | snapshot_gui | 中间对象缺失时不显示拼接正文 |
| LTS-03 | 切换新写入的物理布局 | snapshot_writer | 敏感标记跨分片边界仍不落盘 |
| LTS-04 | 验证旧读者与共享对象生命周期 | snapshot_compat | 同一测试库混写新旧布局可继续追加 |
| LTS-05 | 验证 Mega2 归档成本与恢复 | snapshot_roundtrip | 回退 writer 后仍可追加到原 stream |

## 里程碑验收与回滚

LTS-05 只验 MTS-01 提供的旧栈。逐轮执行 `libra agent push --mega2 --target /project`，从独立空仓经 Git fetch 离线按 manifest 拼回每个 checkpoint，逐字节比较合成输入。故障后恢复旧 writer 并在同一条历史追加，确认混合归档可恢复。无需新查询 API 或工作区。

LTS-02/03 的预检必须覆盖 history.rs:3933 最终序列化的全部字段，包括 reasoning_artifacts。通过与正式写入相同的序列化器、实际长度及同宽 OID 占位预估总长；在写 ref 前再检查实际清单。软目标超过上限时按 min(2×目标,50 MiB) 重算，达到硬上限只尝试一次。对旧单片可表示但新布局超过预算的输入回退原策略。失败保留旧 tip，按已有 in-flight 恢复流程清理，禁止删除共享对象。旧 reader 验证使用固定基线独立构建，读取候选写出的新多片而非重新采集。

### 故障恢复矩阵

按责任层执行。上传归 LTS-05，API 恢复归 MTS-11，真人浏览器归 TUI-08。其他层仅供故障分流，不反向阻塞本仓验收。

| 症状 | 处理 | 恢复验证 |
|---|---|---|
| 上传失败 | 保留本地历史，确认远端 tip 后重试 | 已发布 tip 与唯一对象数 |
| Git 正确而 API 缺页 | 停止开放有误的读面，重建投影 | Git 与分页字节摘要相等 |
| 用户切换后数据残留 | 关闭入口并清空本地状态 | 双用户真实浏览器复验 |

## 风险登记

| 风险 | 负责人 | 限制措施 |
|---|---|---|
| 小块导致对象数量上升 | Libra | 同时测对象数、清单大小和 Push 预算 |
| 历史投影与新写并发 | Mega2 | 固定水位重放，切换前比较与重试 |
| 上游未启用或身份不可用 | MegaUI | 保持入口关闭，记录依赖，禁止使用共享令牌 |

## 性能与容量摘要

### 共享样本与判定口径 R2

LTS-01 定义样本，MTS-01 可独立按下列算法构造。S1 每轮追加 100 行，共 100 轮。第 i 行（0..9999）的 ASCII 前缀为 `{"seq":i,"text":"`，i 替换为无前导零十进制。追加小写 x，最后追加双引号、右花括号、LF，使整行恰为 1024 字节。计量点为脱敏后交给 writer 的确定性输入，断言末轮 SHA-256 为 `e36d54cf82011f698f6cc2a60a6980208159e1d049a7dd0f2a58d224523768ae`。真机 hook 另用受支持 provider 的合成会话证明采集，不能假设任意 JSONL 会触发 100 个 Turn。

| 软目标 | 不同正文 OID | 清单中引用次数 | 唯一正文 B | 放大 |
|---|---:|---:|---:|---:|
| 旧 50 MiB | 100 | 100 | 517120000 | 50.5000 |
| 64 KiB | 250 | 7938 | 13279232 | 1.2968 |
| 256 KiB | 138 | 2022 | 23240704 | 2.2696 |
| 1024 KiB | 109 | 544 | 60989440 | 5.9560 |

上表为按行边界枚举前缀的理论对照。按每个独立空栈、单 stream、单 hash_kind 的 S1 最终可达正文 OID 集合去重。实测分母 10,240,000 B，门槛 ≤3 倍且相对旧版减少 ≥90%，不能用总传输量代替。选达标且唯一对象最少的候选，预计 256 KiB。逐轮 push，扫描最终键与 manifest 交叉核对，另计遗留未引用对象、全部 Git 字节、PACK、投影及关联行、每轮 P95 和峰值 RSS。新旧策略同硬件同配置，记录预热、样本数、版本。相同 tip 重试增量须为零。中间插入、截尾和布局切换另测，不承诺其稳定前缀。

将 S2 的两个 checkpoint 插在 S1 第 20、80 轮之后，排除在 S1 容量统计之外。另建小样本 F，含同一流两个会话、重复 part、多字节跨页、末尾唯一标记、空与缺失正文。旧单片与新多片用相同逻辑输入分开归档。真实文件采集遵守 observed_agents/transcript_source.rs:49 的 16 MiB 上限，越界只验原拒绝或降级语义。50 MiB ±1、999/1000 片及超限逻辑长度使用独立 writer、构造归档或计数 reader，不通过放宽采集限制制造样本。

### 交付证据与停止条件

MTS-01 在 tests/integration_traces.rs 建立可重跑的隔离栈准备入口，登记命令、固定版本、临时项目、server_id、测试身份及绑定方式、探活与销毁步骤，不记录密钥。LTS-05 和 MTS-11 必须各自在 SHA-1/256 × legacy/active 四组独立空栈执行新旧对照，记录每组 stream、tip、计数和摘要。每次核查数据库实际状态，禁用、跳过或无测试命中均不算通过。TUI-08 复用这四组已验证归档和相同服务构建，重新 push 小样本 F，补齐浏览器验证。服务或输入变化则重跑受影响的上游矩阵。各仓仅对下列本层门负责，后继测试不作为上游完成的前置。

## 兼容与文档收口

同步开发文档及中英文 agent 文档。网站同步前核验 libra-backend 的 VCS 类型与 cf 分支，按 ER-06a 逐文件登记。无 CLI、SQLite、公开错误码或新 test target 变化。 若受测契约发生变化，先更新受影响卡、依赖与写集并复审。

## 实施证据汇总

### v0.9 分阶段核验

- **历史交付。** #1316 已完成，详见下方原始回执。#1403 原头在上述基线上曾包含 812。旧 CI 的 job 159874465393 记录迁移旧版读者意外接受新库，159874465613 记录 GPG、MCP 限流及 Git 2.55.0 的 blame 显示差异。保留原失败，不将旧运行作为新头回执。
- **R6b 联合资格。** 2026-12-24 22:03 UTC，基线同上，0.30.811，18 项清单 SHA-256 `6ec314a4b35b0d435a94725dd8340a9c3ce6d2c76a15a0daaa8a1780e5f07ab4`。Linux 初次全量因隔离副本缺根标记失败 5 项。恢复隔离夹具后全量 22,540 项通过，含 1 项重试，另 53 项按配置跳过。全量日志摘要 `9efa4b6f2073f2e20b11d8389030f517dbc808547a2f77317278d1f61a8f7f77`。格式、严格 Clippy、真实 Bash 和 PowerShell 安装冒烟、macOS release 构建通过。独立审查仅覆盖原输入。
- **真实矩阵。** 2026-12-24，本地源码基点 Libra `0de426ab9c9bdceb9cf7708f72029a26767f19fe`、Mega2 `1120388b7f53c12e22f32077069f8b82d55c3ec1`、MegaUI `10fcde2bd82e54f432dd018dd5f3c056cdaf91ea` 加各自候选改动。SHA-1/256 × legacy/active 新旧各一空栈，Git 重组 816/816，旧读者导出新档 408/408，百轮正文唯一字节减少 95.51%，上传 PACK 增幅 8.17% 与 9.70%。正式版 0.30.811 四组独立补验另计。该联调和 R6b 本地 204 项是两套证据。
- **后续验收。** 下表只列先行资格。外部证据清单 SHA-256 为 `dea43ee10df294ea24f51cfe3e4c7653833a2fce6c5a7393ecf4ec00c6f23a16`，仅登记文件摘要，清单及原始日志不提交。当前变更的逐卡验收、ER-05、签名、最终测试、CI 与合并后证据按实际阶段追加。未登记项待执行。旧版本安装记录不代表当前版本面验收。官网同步按实际来源另核，不由本 PR 自动交付。

| 卡片 | 原切片 SHA-256 前 12 位 | 先行实测与复核范围 |
|---|---|---|
| FIX-LTS-02 | `671cb386d37a` | 独立树升版前向量 1/1、命令 5/5、Nextest 6/6，Linux arm64 Git 2.56.0 单层与分层图互读通过。未发布的 812 候选安装仅保留历史证据。复核版本恢复、安装与文档。 |
| LTS-01 | `66bf5c9ec25b` | snapshot_baseline 1 项通过，100 轮旧布局对照用于后续放大率计算。 |
| LTS-02 | `c3c49a89935b` | snapshot_partition 3 项通过，独立验证行边界与重组。切片只增加测试和分片辅助逻辑，写入切换留给 LTS-03。 |
| FIX-LTS-03 | `d8111990fea9` | doctor 绑定和角色单测各 1 项、agent_ai_suite 中 47 项通过。真实 hook 重复对象与旧版导出通过。T-5 全量仍须绑定本阶段树。 |
| FIX-LTS-04 | `9db69ba34e52` | 缺片用例先复现错误拼接，再通过详情 5 项与 GUI 137 项。覆盖已登记对象读取失败时的候选回退和有序恢复。 |
| LTS-03 | `bf2188e5b648` | snapshot_writer 3 项通过。16 MiB、64 片子代理各平台压力各 20/20，macOS release P95 2,210 ms，Linux debug P95 2,428 ms。T-5 全量须绑定本阶段树。 |
| LTS-04 | `2d58e15949e8` | snapshot_compat 1 项、导出 17 项、推送 9 项通过。R6b 的 SHA-1/256 各 102 份本地归档经旧读者导出 204/204 并验证旧版追加。各筛选器可能重叠。 |
| LTS-05 | `dd2799c8534a` | snapshot_roundtrip 1 项通过。独立联调为早期候选，见下方真实矩阵。对最终依赖、归档与实测输入做差异核验，变化时重跑受影响矩阵。T-5 与 ER-14 收口仍待最终树实测。 |

- 2026-12-25 12:05:31 UTC · FIX-LTS-02 · local · 以 e6ea9a9 追加恢复，四个版本文件与 0b0f98b33 逐字一致。Rust 1.101.0 的版本与安装器各 2/2，安装 Nextest 2/2，bash -n、格式、严格 Clippy 通过，Bloom 单测 1/1、命令 5/5、Nextest 6/6。Linux arm64 Git 2.56.0 单层、分层、旧 v1、错标 v2 和非 ASCII 查询通过。cf 相同命令页在 R6b 本地验收，网站交付单独核对。首轮 Linux 诊断误复用旧测试，停止后重新复制同源文件并重编。T-1 双环境运行 6,728.576 秒，22,527/22,527 通过，36 慢、5 项第二次通过，53 项按配置跳过。重试包括下方两项基线记录覆盖的四个用例及并发迁移断言，后者另跑 10/10。摘要 3ea2232ae1577f8cbe77b6879655e72ca71445d9633a83e105c9f46834e687cb。2,743 项全量输入与本次变更仅两份验收计划文本不同。
- 2026-12-25 12:07:21 UTC · FIX-LTS-02 · note · ER-13 补记。并发迁移用例 db_migration_test::agent_kind_check_rebuild_runs_once_under_concurrent_upgrades 在独立复测未复现，未判定为基线问题，后续保留该用例。专项摘要 88ef79bf74e6147e0c4aa5e5b0c82799fe24d45390f2bb5693aeae5b25c82d0a 与前项 T-1 结果配套。官网独立记录显示 cf 的 0458719a4ceb9dfb281400e18ada9eb7cb2803f4 已推送，作业 159816826119 成功，英中两语的 agent、commit-graph 四页均返回 200。
- 2026-12-25 12:09:35 UTC · FIX-LTS-02 · review · Codex 与本机 Claude R2 PASS，清单 8a7b02addb5abe162c2160b944818a22377b35c4b99e190aa1c0b17329e1f689。Libra 协调人 Codex 接受 P2 并补记适用范围。跨平台写入和验证需含 #1403 的构建，仍报 0.30.811 的正式版不含该修复。主协调者在最终 CI 核实旧版迁移拒绝、GPG、MCP 限流与原生 Git 2.56 的 blame 差异，不以旧失败作通过凭据。Linux arm64 Rust 1.99.1 的 T-1 日志窗口为 2026-12-25 10:04:47 至 12:04:44 UTC，Nextest 440d508b-bd85-4313-89f1-2690704947d1。Git 2.56.0 分层与兼容实测摘要分别为 3d18ce4eb6ffee18b341f4e2cf8933c7029cd399f5e6424f6cf3c843755884a5、8ab5b4b0405eaed4dfa6a2e6015a5fdbeaf9f8257a2df07f8106da63abffaf6a。
- 2026-12-25 12:09:35 UTC · FIX-LTS-02 · signed · 4777ff00efd60972a4ce53edf38a092987be9cf0，父 e6ea9a9，树 c7aca4467a07ee5256f67c662d00db818f62e759。签名、DCO、六文件逐字节核对和干净工作区通过。
- 2026-12-25 12:23:16 UTC · LTS-01 · local · 父 4777ff0。1 项 snapshot_baseline 通过，100 轮旧布局逐轮重组相同，100 个唯一对象、100 次引用、517,120,000 字节。复用首行的对照为 101 个唯一对象、200 次引用、517,018,624 字节，空输入保留单 Blob。Rust 1.101，版本及安装夹具各 2/2，Nextest 安装 2/2，格式和严格 Clippy 通过。仅修改模块内测试及两份计划，无额外 ER-13 触发。摘要 4fa85efdb0625da7d68b168e400245cca4cbb65a7c753f8e942851183004bd80。
- 2026-12-25 12:25:19 UTC · LTS-01 · review · Codex 独立复核与本机 Claude PASS，清单 a7b3ec7f0bc49ddbd0876bbb303217523c808f62e564535de0a0451ee072c964，Claude 回执 767f3be9e7f223179b085ec52b963688c37154bef414f9a0f2e5b84ebf6d5e29。Codex 接受分片器单测限定范围，耗时 0.63 秒，写入调用者由 LTS-03 覆盖。安装 Nextest 及严格 Clippy 实际参数已核。
- 2026-12-25 12:25:19 UTC · LTS-01 · signed · 4c1119d0ed3aac284818fe0779621da02cca8742，父 4777ff00，树 4a1e0ee916560447094a4f3207c660453b0477b4。验签、DCO、3 文件逐项核对与工作区清洁通过。
- 2026-12-25 12:31:03 UTC · LTS-02 · local · 父 4c1119d。Rust 1.101 的 snapshot_partition 三项均通过。覆盖行边界、完整前缀、空输入、50 MiB 硬上限及兼容回退。64、256、1024 KiB 目标的唯一正文字节分别为 13,279,232、23,240,704、60,989,440；256 KiB 对应 138 个对象和 2,022 次引用。此阶段仅测试辅助逻辑，实际写入由 LTS-03 验证。版本、安装和安装 Nextest 均 2/2，格式、严格 Clippy 通过。摘要 a5ccc772d4d24e4bcc8f93b0b68f39dc03a0d3f004363041d078ba006436f7b0。
- 2026-12-25 12:32:34 UTC · LTS-02 · review · Codex 独立复核与本机 Claude PASS，清单 4b35bc702e4f1c206cdf0f908c04f1e42d3da97e4f91eac979ba9cbb8ede3413，Claude 回执 50da9688a78f1d96c96e7d60c1de0e79ea5d04a9c13b504075da2c443a9ebb42。Codex 接受 P2 并核算 256 KiB 为达标方案中唯一对象最少者，2.2696 倍与 95.5057% 降幅均达标。清单超限回退可重切前缀，不承诺跨目标保留 OID。共享错误构造与实际序列化在 LTS-03 核对。
- 2026-12-25 12:32:34 UTC · LTS-02 · signed · 4619245a1bdb0571303cf736a4b526055cac0efa，父 4c1119d0，树 a36e4a5bfabc7aca70160086be8223874c199ef2。验签、DCO、4 文件逐项核对与工作区清洁通过。
- 2026-12-25 15:02:11 UTC · FIX-LTS-03 · local · 父 4619245。Rust 1.101 下 doctor 绑定与角色单测各 1 项、集成 47 项通过。版本、安装及安装 Nextest 均 2/2，格式与严格 Clippy 通过。摘要 45c98b136a17a9f47760b745245010daa76867f04fa469c1bc7a450446d6767f。ER-06 的 COMPATIBILITY.md、agent 命令英中两页和 tracing/agent.md 各与已审中间稿一致，cf 同源页的本地验收摘要 7abf35e2306353a7b80e289b8884bab371cb44f248e8225e52b8570e5b96c52b，网站远端另验。Linux arm64 Rust 1.99.1 T-5 双环境 17dd8ebc-189d-4e21-afc2-9a75a3476a55，6,762.119 秒，22,533 项全过，35 慢、无重试，另 53 项配置跳过。仅对临时 git-src 夹具关闭自动维护。首次测试启动前输入重定向失败，第二轮 2,743 文件与首次相同，复用同源 CLI 后重编测试。外层重复编译提示检查未命中，已逐项核实源摘要和目标用例。全量摘要 52d69071dcac84ef064e6b37e02fb2afddb2aa8063a3b142b0cedc3aecb0277c。
- 2026-12-25 15:05:06 UTC · FIX-LTS-03 · review · Codex 独立复核与本机 Claude PASS，清单 42d2c29614c273d23176002e17dea18e85539533e10c56da6e39c7f392ab6d77，Claude 回执 a54cf4ab6f3cce042ba1debc3503caafe7dc2f62f2112488250525726c909cce。Codex 核实 history.rs:3794 和 traces.rs:891–912 中的写入器按 .001 起编，分片声明 chunked 与 parts 且不写顶层 oid。checkpoint_writer_chunks_transcript_with_task_scoped_test_threshold 和 snapshot_doctor_repairs_shared_transcript_parts_once 实测通过。专项前后检查同一已应用切片，应用前另核前态。ER-06 为强制门不计独立 AC。仅含 #1403 的构建适用。
- 2026-12-25 15:05:06 UTC · FIX-LTS-03 · signed · e81cf180ffe59fe81f62e8bf617d751c9bab581a，父 4619245a，树 88df10b0bda4d484c22b9ee722d129eed99764ac。验签、DCO、9 文件逐项核对与工作区清洁通过。
- 2026-12-25 15:21:47 UTC · FIX-LTS-04 · local · 父 e81cf18。Rust 1.101 的 data::session_detail::tests 5/5，含 snapshot_gui_rejects_unreadable_middle_part。已有树条目对应的对象不可读时放弃整份候选，恢复后按 A/B/A 原序读取。版本、安装及安装 Nextest 各 2/2，格式和严格 Clippy 通过。仅改 GUI 私有读取逻辑、同模块测试和计划，无新增 CLI 表面。摘要 527d86fda8cf86af4fe56007a9b3bb64fbb8ad8305090e371412207f06b902b1。
- 2026-12-25 15:23:03 UTC · FIX-LTS-04 · review · Codex 独立复核与本机 Claude PASS，清单 e120ae3024c7adadef498d78b5e2586288c74835db64182364eae5f1891c8d30，Claude 回执 ff86c24ff65a24f9b7901382883bea1f76fa83aa2f292cfcb295dc0a52ada7a5。Codex 接受 P2。调用者在 session_detail.rs:515–565 依次查找较早快照并可回退到生命周期事件。该分支按代码核查，无新增端到端来源标签断言或诊断日志，范围限已有树条目读取失败。
- 2026-12-25 15:23:03 UTC · FIX-LTS-04 · signed · bc46b9248016ae62512a46d4fc5afa183d0a9b58，父 e81cf180，树 62444fd5d282de419b433bc3a393bb0a2080266e。验签、DCO、3 文件逐项核对与工作区清洁通过。
- 2026-12-25 18:02:18 UTC · LTS-03 · local · 父 bc46b92。Rust 1.101 的 CLI、snapshot_writer 3/3、版本及安装各 2/2、安装 Nextest 2/2、格式、严格 Clippy 和优化构建通过。摘要 8d8c10049f61bf19245f0e2e192f1c1c56af63225e61b83399b884ebd0b0008c。16 MiB 子代理写入 20/20，P95 2,693 ms，最大 2,747 ms。真实并发读取 20/20，P95 3.962 秒，最大 3.981 秒，均导出 1,024 条且摘要一致。ER-06 逐项比对 COMPATIBILITY.md、agent 英中命令页和 tracing/agent.md，与 R6b 终稿相同。网站同源稿摘要 03ee796e85165f98ac5e8f915ff18d0ff30d9e2019681e1d56e4251fa48ba69c，远端单独核验。Linux arm64 Rust 1.99.1 T-5 双环境 fba56ee3-a484-4022-be62-369c76a2bb67 执行 8,552.526 秒，22,537 项全过、46 慢、1 项重试通过，53 项配置跳过。仅临时 git-src 夹具停用自动维护。重试另见 DEFER-LTS-03。日志摘要 cee4f48ef358edd76d2c83ffd53534589ebfb165949909136f221c902c13068a。
- 2026-12-25 18:07:59 UTC · LTS-03 · review · Codex 独立复核与本机 Claude PASS，清单 32b27897a61909697c6eff6ceeac90fff1d4bf43c2d14ff49cf47e21bcd9fd23，Claude 回执 837542648f1e621b65b588e6a3ccd12afcc91023580d6e7d76bf82b734167d21。Codex 接受 P2。traces.rs:704–709 在包括空输入的所有成功路径上测量清单，写入后复核实际长度。旧清理标记上限 768 未改，提高采集上限前须复核。现有 chunked_show_keeps_safe_summary_json_contract 通过。另由 LTS-04、LTS-05 验证导出与推送，未单列 review、investigate 与 MCP 的大文件专项。
- 2026-12-25 18:07:59 UTC · LTS-03 · signed · 13bd3baf2a3cae7d3dc66ed0fb9bcbb221adcb0f，父 bc46b924，树 fde008e2616866b36c7b0e016881d6ebcb50c4b1。验签、DCO、8 文件逐项核对与工作区清洁通过。
- 2026-12-25 18:15:53 UTC · LTS-04 · local · 父 13bd3ba。Rust 1.101 的 snapshot_compat 1/1，agent_checkpoint_export_test 17/17，当前卡新写入样本由固定旧版 0.30.810 读取。另独立回放历史候选四组 408/408，不代替本次新归档。版本、安装及安装 Nextest 各 2/2，格式、严格 Clippy 通过。摘要 1b3a8bb329e34be04bb5a54bfad6231d636fe78dfe2c5262ddaf78690b2ed54c。
- 2026-12-25 18:19:54 UTC · LTS-04 · note · 补验清单 63f03cd2b9301a9c6c8111a108059228b741f360985b21b5471456b30a02188f。当前 CLI 47a70300 对 v1_claude_code 固定树 188c5b17 逐字节 450 B 一致，旧 51bededc 驱动的单片 4/4、50 MiB+27 B 双片 1/1 一致。在同库经真实 hook 依次 .810→.811→.810→.811 追加四次，两版每轮回读全部历史一致。显式设置 LTS_BASELINE_READER=0.30.810 对应二进制路径，snapshot_compat_export_shared_parts 通过。另 ref_cas_head_changed_rebuilds_commit_before_retry 与 scoped_checkpoint_retry_indexes_only_winning_attempt_objects 均通过。清理断言限 prune 后存活快照导出。
- 2026-12-25 18:21:16 UTC · LTS-04 · review · Codex 独立复核与本机 Claude PASS，清单 2a522959bfef6f43342f74bb369bc6515dad942fe3a5c844a1e3171feb302c71，Claude 回执 c5563eb7d788f872a8aee23d31dc3be989a0b944a2fb30f0008b4010699c4648。Codex 核实并接受剩余 P2。见 main-local/LTS-04/{oracle.py,oracle.log,again.log,old.sh}，.811 为本轮候选 47a7030021e135f702749e19083effabd4794e7b115b7b8c76efb0765bef4eb0，.810 为 9b20f77454cf190596dd197f235079e1a7ff8f009f9429bc299b86836766f434。旧读者以显式变量实测为准，清理仅验 prune，重复会话仅为受控夹具且校验完整输出。
- 2026-12-25 18:21:16 UTC · LTS-04 · signed · e19ccc726e830654868ca834802e264819f9c1aa，父 13bd3baf，树 af163c5fd4805c580347e658388aeb071a641ddf。验签、DCO、5 文件逐项核对与工作区清洁通过。
- 2026-12-25 20:47:49 UTC · LTS-05 · note · 2026-12-25 19:14:19–20:42:16 UTC，Libra 父 e19ccc726e830654868ca834802e264819f9c1aa 加本卡，CLI ce930f1e、驱动 a85aa8bc；对照 0.30.810（9b20f774、51bededc）。Mega2 18de7cdcfedc87076cc6b7e6f5735e0a9b829ff0，服务 06d87cb1，MegaUI N/A。legacy、active 各 SHA-1/256 新旧空栈共 8 组，每组 S1 百轮、S2 两次，816/816 逐提交重组吻合。流内可见集合等于 Git 可达集合，重推同 tip 前后旧 1023、新 1061 均无新增，孤立 0。新旧读者交叉各 408/408。另开 8 栈，同流回滚追加 4/4、旧双片 4/4。清理后专库 0。
- 2026-12-25 20:47:49 UTC · LTS-05 · note · 按 legacy SHA-1、legacy SHA-256、active SHA-1、active SHA-256 顺序，旧→新上传 PACK 字节 2642770→2858759、2730488→2995215、2642784→2858756、2730503→2995213（增加约 8.17% 至 9.70%），取回 2623310→485992、2708142→619649、2623329→485989、2708159→619650。S1 唯一正文 517120000→23240704 B（减少 95.51%，末次正文 2.2696 倍）。逐组指标和 tip 见 log-lts05-final/runs/lts-vfz1lo3c/logs/summary.json，摘要 bebb2fe6803c1ad37320419063ba53e8ab4d1d638d3c6304bf7b1ea17b0398ff。
- 2026-12-25 20:47:49 UTC · LTS-05 · note · 正式 Linux arm64 0.30.767（59faca46）在私有动态库隔离环境显式设置 LIBRA_TEST_OLD_BINARY，namespace_reference_old_binary_refuses 1/1，另验 status 与 config set --local 均因库版本太新退出 128，四文件逐字不变。未改系统 PATH。收口两项二次通过，授权读取见 DEFER-LTS-04。commit_partial_pathspec_scaling 首轮中位比 21.60 倍超过 20 倍，降载后原用例候选 4.47x、基线 10.27x 均通过。保留首轮结果，不认定基线故障。
- 2026-12-25 20:47:55 UTC · LTS-05 · local · 专项 905c87c2、终态 69ad9fd1。Rust 1.101，snapshot_roundtrip 1/1、agent_push_test 9/9，旧读者本轮 204/204，另回放历史 408/408。终态 34 项命令通过，含版本与安装、GUI 137、真实 hook 后 doctor、格式及严格 Clippy，20 轮写入与并发各通过，P95 为 2449 与 2522 ms。cargo build --release --locked 得 0.30.811（1be552d1）。Linux 双环境全量 22540/22540，39 慢、2 次二试、53 配置跳过，含串行登记 27 项，生成配置无漂移。2743 文件校验一致，全量后签名前只回填两份计划。证据清单 528f62613a1fa04430b310fb2880bd3216c3290d1d56b1ffa585fb34f34bf73a。源码构建须包含 #1403，已发布 0.30.811 不含本组。网站、PR 检查和主线验收另行核对。

### v0.8 及此前的历史回执

- 2026-12-24 17:52:05 UTC · FIX-LTS-01。签名及 DCO 提交 a8511bb169666f87ad0ba61613a1041412429ba5，PR #1316 的 base.yml 51140315402 与 CodeQL 51140315195 通过。合并 cc7121d7264615a614b13e3a80ad5a84f86722fa，main 上 51238998794、51238998889 通过。v0.30.811 指向该合并，release.yml [51604679572](https://github.com/libra-tools/libra/actions/runs/51604679572) 第三次验证 9/9。头两次 Homebrew 验证因 macOS 队列没有分配运行器取消。在恢复后仅重跑验证 159604739808，未重复上传。两个安装器版本、stable 与 beta 各四个平台的下载长度及 SHA-256 均与各自清单一致。官网安装的 darwin-arm64 稳定版在四组真实身份链路上逐组通过 833177 B、7 页、同 tip 零新增对象复验。

- 2026-12-24 22:29:56 UTC · FIX-LTS-02 升版后复测。版本一致性 2/2、安装脚本 2/2、参考向量 1/1、命令测试 5/5、nextest 6/6、格式、严格 Clippy 与 release 构建通过。隔离安装 0.30.812，SHA-256 为 b00c4cd3e1609152a2129cfa39c949a604371bb9ac198848c63f604393de6086。另有未改动的 session、grep 和 read_tree 构建警告及 block 依赖兼容提示。
- 2026-12-24 17:52:05 UTC · FIX-LTS-02。0b0f98b33 独立树，版本面 2/2，misc_core_suite 的 Bash 与 PowerShell 7.7.1 冒烟 2/2，v1 参考向量 1/1、command::commit_graph_test 5/5、nextest 6/6，nightly fmt、全目标全特性 Clippy -D warnings 通过。Linux arm64 Git 2.56.0 读写 café，单文件、split replace、两层 split 均通过。旧版验证新图如预期报告 LBR-REPO-002，已同步两语说明与官网英文页，独立 Claude 及 Codex 复审通过。macOS 调试链接有 compact unwind 警告。未升版，未发布。

- 2026-12-24 14:42:47 UTC · v0.5 本机 Claude R2 静态复审 PASS，记录子代理预算和标题时间两项 P2。交叉复审指出多角色共享 OID 证据丢失及独立验收计数超限。v0.6 改为按树角色保留证据，补测错序和共享空对象，并将 doctor 拆为独立前置修复。标题时间已同步，合并候选将另复测 8 秒子代理预算。

- 2026-12-24 14:37:02 UTC · 本机 Claude R1 对合并候选补丁 `69bb46192d062f9dd4094e304990e5f1d6f12418801ab9d765a2d059923e60a5` 给出 FAIL。用修复前 256 KiB 候选、三个合成 Claude JSONL 记录 `[A,A,B]` 和真实 hook 重现。两个正文对象均已建立索引，doctor 仍报告 `missing_objects`。LTS-03 补充路径与对象一一核对及修复测试，待复验。

- 2026-12-24 14:28:12 UTC · 隔离克隆 main `0de426ab9c9bdceb9cf7708f72029a26767f19fe`，保留 [#1316](https://github.com/libra-tools/libra/pull/1316) 的 `cc7121d7264615a614b13e3a80ad5a84f86722fa` 和后续 Windows 测试。顺序应用 FIX-LTS-02、LTS-01..05，合并候选用于本地回归。独立卡须按各自最终版本重新验收。

- 2026-12-22 17:39:00 UTC · FIX-LTS-01 升版后本机 Claude R2 审查 `d07141344213b31309663d722213069e25141bc45b5ec0210c661645962badb4` 结论 PASS。随后仅按 P2 建议补齐各卡 D 门及索引中原 R2 回执的适用范围。

以下保留原执行口径。v0.9 的复选框只按当次验收登记。

- 2026-12-22 17:36:35 UTC · FIX-LTS-01 独立候选。升版前再次 fetch，main 仍为 `486e9d2`，最新 Release 为 v0.30.810，未见 v0.30.811 标签。parity 通过后调整 Cargo.toml 的 workspace.package.version（根包继承）和两个安装器的版本常量。执行 `cargo check` 刷新 Cargo.lock，确认仅八个 workspace 包升至 0.30.811。随后 `bash -n install.sh`、`cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings` 通过。加载 .env.test，重跑本卡两项 Verification，均为 6/6，nextest ID `6ac5d041-a4f4-440c-96e3-0802a70a7b1e`。版本校验 2/2，`cargo nextest run --test compat_version_surface_sync --test install_smoke_test` 为 4/4，ID `16de661b-260f-4723-b15d-035bc2cee31f`，含实际 shell 与 PowerShell 7.7.1 隔离冒烟。`cargo build --release` 成功，耗时 7 分 11 秒，产物报告 0.30.811，SHA-256 为 `06afa8d4a4577f9ecdfbceb88136cf50cd220ece92b1e8e76519cd19ac7c7f79`。既有 release 配置的未使用代码警告及 block 0.1.6 的未来兼容警告保留。尚未进入系统安装步骤。
- 2026-12-22 17:20:43 UTC · FIX-LTS-01 本机 Claude R1 审查 PASS，输入差异 SHA-256 为 `f388b5e57d65248861200f143ec2f86c9e550c0cb2597ae891374243cf0fb0b9`。按 P2 建议重置未交付卡片的勾选和生命周期，区分 R2 原方案与 v0.3，调整索引位置和依赖类型。升版前 fmt、严格 Clippy、bash 语法检查和安装冒烟均通过。使用临时 PowerShell 7.7.1 实际执行两个平台安装脚本测试，nextest `b47b52b4-49bb-4812-9d24-980a354417f9` 含版本校验共 4/4。

- 2026-12-22 17:18:02 UTC · FIX-LTS-01，基于 main `486e9d264817aba2c08ea50fa2851e777f09e5d5`，独立分支 `fix/lts-01-windows-lfs-recursion`。干净源码执行 `source .env.test && cargo test --test windows_lfs_test`，Rust 1.99.1 退出 101，定位 tests/windows_lfs_test.rs:837 的查询深度 130。仅加 crate 属性后重跑 6/6，nextest `bbddae4c-7565-4a7a-8f07-5ce17c65c044` 亦 6/6，无跳过。版本面 0.30.810，parity 2/2。G-01 至 G-11 复核单轴、无生产落点、仅计划写集串行。A 命中 Rust 集成测试，B 无额外类型门。17:17:05 UTC 主协调 Codex 独立审查 PASS。ER-13 以实施写集判定，未触及共享测试设施或安装行为，版本同步属于 G-10 的 R 写集，bump 后另跑安装冒烟和版本校验。签名前检查 commit.gpgSign 和 vault.signing 均未设置，将显式使用 -S 和 -s。
- 2026-12-22 17:18:02 UTC · FIX-LTS-02 在同一干净 main 的 Linux arm64 副本复现。原生 Git 2.56.0，`source .env.test && cargo test --test command_test commit_graph_changed_paths_writes_and_verifies_bidx_bdat_and_matches_git_oracle` 退出 101，tests/command/commit_graph_test.rs:607 的期望为 side-cafe，实际为空。下列合并候选包含其修复，FIX-LTS-01 的独立发布树未引入此修复。

- 2026-12-22 17:00:08 UTC · 全量资格通过。Rust 1.99.1，nextest 0.9.143，六线程，默认 features，同时加载 `.env.test` 和 `.env.live-test`，未传测试过滤器。运行 `e691ff87-f621-4351-bce2-fbede26c394a` 共 186 个测试目标、22,526 项首次通过（26 slow，0 flaky），0 失败，默认跳过 53 项，耗时 6,546.341 秒。含 ABI 修复、真实阈值、限时写入与串行注册表，测试副本源文件摘要清单 SHA-256 为 `ec3368ec0954c4c2199dce34926c47d378eedae1aa403bb190a8c7de96ab5594`，运行后再次逐文件校验一致。日志 SHA-256 为 `b8dc4c076967bd56e1e4d60f57f09a59c7af9942d383de15c9ceddc691c00d13`。该次为未 bump 的合并候选本地资格，不代替逐卡发布、签名或远端验收。
- 2026-12-22 15:10:59 UTC · 在本机隔离的 Debian 12 arm64 测试副本按文件 SHA-256 核对 2,737 个源文件。双环境执行 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`。首轮缺 GPG、Node，补齐工具后重启。资格树加入提交图修复之前，运行 `610e8491-132d-49c8-8249-6503e5b0bf27` 的 22,526 个测试中 22,502 通过（6 flaky），24 失败。其中 1 个为提交图 ABI 问题，18 个涉及系统 Git 版本、压缩工具或默认分支，5 个因测试副本缺少本地仓库元数据。采用未改源码的原生 Git 2.56.0、Node 26.8.2、系统压缩工具、Git 默认初始分支，在测试副本初始化本地 Libra 仓库。提交图和环境相关失败及 5 个不稳定项复跑 24/24 通过（1 flaky），串行分类及注册表复跑 27/27 通过。
- 2026-12-22 14:17:29 UTC · 独立上游修复。Linux arm64 的 C char 为 unsigned，原生 Git 2.56.0 在读取旧版 Libra 生成的 changed-path Bloom v1 时漏掉 `dir/café.txt`。只改 `src/command/commit_graph.rs`，v1 按目标 C ABI 写入，同一提交的全部路径须按同一编码验证，旧 signed v1 和原生 unsigned v1 均可回读。v2 仍只接受 unsigned。旧图层不会自动重写，跨 ABI 交给原生 Git 使用前，应以目标平台重新生成完整提交图。向量测试在 macOS、Debian arm64 各通过一次，Linux `cargo test -p libra --test command_test command::commit_graph_test -- --test-threads=2` 5/5 通过。用旧版生成 signed v1 后新版验证成功，改为 v2 且重算校验和时准确拒绝，再用新版重建 unsigned v1，原生 Git verify 和路径历史均成功。独立本机 Claude 评审 PASS。变更后重新运行 fmt、严格 Clippy、release 均通过，release SHA-256 更新为 `e4c6cea63c9b33d6d8cacf6b8182f1521d3249904824f6d4cb5a9a981f96a6fa`。
- 2026-12-22 13:33:28 UTC · 资格树 macOS arm64 的 `cargo build --release` 成功，程序 SHA-256 为 `d16c4cb40e00a4ca3a4a7d0a889cc91398bae3b3a5aa320a681f86c5b528d76e`。本机 Claude R1 指出资格测例覆盖问题，随后补充真实写入助手的限时验证、显式环境锁和分片内容断言。R2、R3、R4 实现评审 PASS。用 `LTS_CHILD_DEADLINE=1` 运行 `snapshot_writer_scoped_sha256_deadline_with_repeated_parts`，子代理 16 MiB、64 个不同正文对象、含附件、8 秒总预算，debug 和 release 各 20 次均通过。P95 / 最大耗时分别为 4,311 / 4,328 ms、1,739 / 1,820 ms。此样本只测写入阶段。
- 2026-12-22 13:33:28 UTC · 针对 R4 补测生产投影上限。独立副本复用 scoped_artifact_fixture 和同一 release 助手，旧组按 `486e9d2` 原始 history.rs、traces.rs 编译。SHA-256 子代理，SQLite 测试事务，空推理附件，连续 256 KiB 单行记录逐行编号，写入窗口 4 秒，读回逐字节验证。每次在独立进程和空仓运行，编译产物与系统缓存已热。8 MiB 对照组各 20 次均成功。旧版单片 P95 / 最大 506 / 511 ms，候选 32 片为 1,546 / 1,567 ms。分片增加写入助手调用，存在延迟代价。24 MiB 时，旧版一次尝试即因 base64 数据及请求外壳合计超过 33,554,432 B 而拒绝，候选 96 片 20/20 通过，P95 / 最大 2,906 / 3,379 ms。以上从进入 append 前至 SQLite 提交确认计时，不含子代理发现、投影和调度开销，不保证所有负载下的端到端时限。

- 2026-12-22 12:36:07 UTC · 资格仓 `486e9d2` 加本批未提交差异。macOS arm64，Rust 1.99.1，`cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings` 均成功。先构建真实 CLI，再执行 `cargo test -p libra-ai --lib history::tests::snapshot_ -- --nocapture` 8/8 通过。命令测试二进制选取 agent_push_test、agent_checkpoint_export_test 并显式配置旧版读者，26/26 通过。隔离 home 的旧 writer 子进程恢复 32 MiB 栈设置，SHA-1 与 SHA-256 四轮本地回退追加 2/2 通过。旧版回读的四组来源均为下表原始候选写入器。资格仓新增同次写入按相等字节复用已成功写入的分片，保留全部逻辑位置。跨次仍须确认对象实际存在，不依靠索引替代物理检查。
- 2026-12-22 12:36:07 UTC · 当前资格 CLI 的 SHA-256 为 `7fd53bf35b543417ce9ff9d2dd13328842d7ffe4a2dd4c6f7be12ae862bdbdfe`，命令测试程序为 `b4d81706e40ba8788553de99cbd062c30393236b10002261825544e0d8bf0097`。另用 `LTS_HOOK_MULTIPART=1` 与空目录 `LTS_HOOK_DIR` 跑 snapshot_roundtrip，真实 Claude Code SessionEnd 入口处理 193 行合成输入 828,525 B，采集用时 2,563 ms。四片重组后与脱敏导出 828,533 B 逐字节一致。
- 2026-12-22 12:36:07 UTC · 独立重复运行 `snapshot_writer_scoped_sha256_deadline_with_repeated_parts` 20 次，真实 SHA-256 写入助手、CaptureScope、SQLite 事务、推理附件及 33 个位置共 8,650,752 B，32 个不同正文对象，输出 47 次对象写入。对照 spool replay 既定 30 s 预算，写入到提交确认的 P95 2,744 ms，最大值 2,794 ms，全部成功，未剔除首轮。该计时不含 provider 解析和消费队列等待，不外推到更短的子代理预算。

- 2026-12-22 12:11:53 UTC · 资格树从上游 main 的 `486e9d264817aba2c08ea50fa2851e777f09e5d5` 独立浅克隆，版本 0.30.810。保留同批功能与原归档，加入 256 KiB、50 MiB 的 −1、等值、+1 字节回归，统一超长行的完整错误提示。上游已经修复旧版两项平台 Clippy 问题。为全量编译，将独立测试目标 windows_lfs_test 的查询递归上限从默认 128 调为 256，旧树实测需要 130。macOS 上 cherry-pick 条件原子替换缺少 Linux 的 RENAME_EXCHANGE 与 F_SETLEASE，写冲突标记时返回 LBR-IO-002，后续继续操作返回 LBR-REPO-003。全量采用本机隔离 Linux 环境，不削弱保护或跳过用例。
- 2026-12-22 12:08:37–12:10:50 UTC · LTS-04 旧读者全样本回放。使用下表固定基线 CLI（0.30.810，SHA-256 `9b20f77454cf190596dd197f235079e1a7ff8f009f9429bc299b86836766f434`）验证下表四个候选 tip。对临时独立副本逐一验 OID，从原提交树重建 SQLite 索引，用旧版 `agent checkpoint export` 导出，按原始 oracle 比较长度和 SHA-256。legacy、active 各两种哈希，四组共 408/408 通过，失败 0、跳过 0。每组 102 份，含 4 份单片和 98 份多片，合计 517,120,020 B。独立汇总 SHA-256 为 `ef87c1486bda913faec492c2140f9e95edf8c03d73be20573d1c33206f0918db`。

- 2026-12-22 10:30:25 UTC · LTS-01..05 功能专项通过。libra-ai 的 snapshot_ 6/6，agent_checkpoint_export_test 与 agent_push_test 两组共 26/26，另跑下表 8 组 816 份真实归档、8 次同 tip 重试。libra-backend cf 441ba1f0 的 agent.en.md 已同步，本地 typecheck/build 通过。未取得 C/D，全量 Clippy 在 cherry_pick.rs:4435、reset.rs:4723 报错，nextest 全量编译在 windows_lfs_test.rs:837 达递归限制，另有 cherry-pick vault 测试报 LBR-REPO-003。旧版 9f6df82 也复现。保留主目录现有改动，未发布。

- 2026-12-22 10:14:40 UTC · LTS-05 · legacy 两种哈希新旧共 4 组各自 102 次推送，逐项 Git fetch 和独立重组均通过，唯一正文 517,120,000 → 23,240,704 B，减少 95.5057%，末轮 2.2696 倍。上传 PACK SHA-1 2,642,754 → 2,858,761 B，SHA-256 2,730,476 → 2,995,223 B。1023 → 1061 个 Git 对象，孤立键 0。原始组别、stream、tip、版本及测量口径见本节实测表。

- 2026-12-22 09:26:55 UTC · 独立 9f6df82 旧单片、50 MiB+27 B 双片由新 CLI 导出 2/2。legacy 两种哈希各四轮后，旧 writer 同流追加成功。真实 Claude SessionEnd 经脱敏、导出、推送和回读 273 B，F 另验 CRLF。nextest 定向 26/26 与 6/6，nightly fmt 通过。--all --no-run 因 windows_lfs_test.rs:837 递归深度失败，在旧版独立复现。Clippy 被原 cherry_pick.rs、reset.rs 警告阻断。

- 2026-12-22 09:00:00 UTC · 本地旧版 9f6df82 和候选 100+2 在 SHA1 / SHA256 均完成。S1 旧 100 OID、517120000 B，新 138 OID、23240704 B，降低 95.51%。含 S2 等 Git 原始字节依次为旧 517700829 / 517790589，新 24248480 / 24407432。P95 毫秒依次为旧 469 / 412、新 1357 / 913。主机并发负载高，需分开看空间与时延。旧 reader 导出 17/17，agent_push_test 9/9，本地回退旧 writer 追加通过。宽筛选 30/31，cherry_pick 冲突测试在旧版独立复现 LBR-REPO-003。远端进行中。

- 2026-12-22 08:50:07 UTC · LTS-01..03 主仓 snapshot_ 6/6，通过 SHA1 成本基线、四角色哈希和故障回退。旧 CLI 独立副本读通。legacy SHA1 初测四轮 5 个正文 OID，761856 B。其余组合遭遇 503 query_timeout，降低并发复测。 全链路隔离项目统一使用现有 fixture 的 /project，各栈独立数据库和对象目录。

- 2026-12-22 08:37:53 UTC · LTS-01 当前检出 cargo test -p libra-ai --lib snapshot_baseline 1/1 通过，LTS-02 分片对照与 LTS-03 写入预检在本地验证。cf 的 agent.en.md 定向同步复查无漂移，pnpm typecheck 与 pnpm build 返回 0。未完成发布验收。

### 2026-12-22 快照复用实测

测试使用独立空栈，每个流包含 S1 的 100 轮追加和 S2 在第 20、80 轮之后各一次写入。
每轮 S1 添加 100 行，每行 1,024 B。末轮共 10,240,000 B，正文 SHA-256 为
`e36d54cf82011f698f6cc2a60a6980208159e1d049a7dd0f2a58d224523768ae`。
下表只列已完成逐轮推送、同一 tip 重试并通过独立取回的实测。每组执行 103 次 `agent push`，
其中 102 次发送 receive-pack，末次重试报告 `up_to_date=true` 和 `objects_pushed=0`。
每组在无 alternates 的空仓库执行 `mega2 traces fetch`，从落盘 ref 和提交树定位清单，
按位置重组并逐字节比较 102 个检查点。S1 容量按流内唯一正文 OID 统计，S2 两个 OID 共 20 B 单列排除。
Git 原始字节包含 S2、所有历史树、清单、提交和其他对象，按可达 OID 去重。上行 PACK 与 HTTP 请求体为本地代理累计值，
取回 PACK 为新仓库中实际安装的归档文件长度。

Libra 0.30.810，macOS arm64，SQLite，Rust 1.99.1，Cargo test 调试构建。
基线从 `9f6df82a16bc47feee21bc44a0da2802ac835795` 独立导出，只移入相同的 `agent_push_test.rs` 测试驱动。
候选基于同一提交，使用本地 256 KiB 写入实现。写入器直接链接于集成测试，推送和取回使用对应 CLI。
以下 SHA-256 标识实际写入源和 CLI，避免仅凭相同的版本号判断布局。

| 写入器 | `crates/libra-ai/src/history.rs` | `crates/libra-ai/src/traces.rs` | CLI |
|---|---|---|---|
| 基线 | `93d68c74ff08ddcfb794dbfae1e0e5e8b5244fced685506c69c7abdf53f804d4` | `bb6e009428c8300fc70a72206b195a49dc27600e9ab2fd466b8e41cb29dca1ec` | `9b20f77454cf190596dd197f235079e1a7ff8f009f9429bc299b86836766f434` |
| 候选 | `c6c18b8fb8a5e8e9cb7f2173a22bc8517b85cf97afb24f930f41102d5ca1dd9b` | `72cd7e89190540680f99219771dd3aae1b9b78fca6289adcbad2668d5fb21793` | `71084dc75b74f68bfc651bf766ae571b49cc9a9699b78fd0c1bdaa1d669e8768` |

对应 Mega2 可执行文件 SHA-256 如下。

- legacy SHA-1 两组使用 `009b4a7714be2aff2afcf240d7cc731397df970285b77e6d2c5e8686646ad297`。
- legacy SHA-256 两组使用 `ae2de7206b16af28002148b6b76d7993dd2080d191517b69ed24f85ae4502ada`。
- active 四组使用 `b0b6077e44f3af7cd5b6ec631afb0c89451551e8daa760a387674c838d1e95c5`。
- 各组普通仓库为 SHA-1。表中哈希种类指 traces 流。

使用 `LTS_ROUNDS=100`、`LTS_HASH_KIND=sha1` 或 `sha256`、`LTS_EXPECT_LAYOUT=baseline` 或 `candidate`，
设置隔离栈的 `LTS_MEGA2_URL`、临时测试凭据文件 `LTS_MEGA2_TOKEN_FILE` 和空目录 `LTS_ORACLE_DIR`。
运行 `cargo test --locked --test command_test snapshot_roundtrip -- --nocapture`，命中 1 项。
计时复测直接使用同一测试可执行文件和 `RUST_MIN_STACK=33554432`，由 `/usr/bin/time -l` 记录最大 RSS。
每组进程均从首轮开始计量，不剔除首轮。P95 取 100 个 S1 本轮样本生成、写入至推送确认耗时排序的第 95 个值。
并发测试共享宿主机。legacy 旧版投影在 SHA-1 基线、候选分别提交 34、37 次，SHA-256 基线、候选分别提交 31、32 次后暂停。
时延反映该次实际负载，不能用于推断生产吞吐。以下仅在相同存储模式、相同哈希及相同服务构建的两种写入器间做对照。

| 组别 | UTC 起止 | stream | 最终 tip | 实际上传次数 |
|---|---|---|---|---:|
| legacy SHA-1 基线 | 08:56:53–10:12:35 | `fe79a7a1-2ba5-4efb-8613-09b85be0a11e` | `0882b89286c970825450496a9c67c9c27a90215f` | 102 |
| legacy SHA-1 候选 | 08:55:45–10:05:31 | `b79aa4ef-3828-4dfe-b88c-dbf4929b8e1d` | `dfb4f34e86f4a9f16be7dcc3009812d904b37c53` | 102 |
| legacy SHA-256 基线 | 08:57:28–10:13:28 | `ce998c3f-61de-4456-a48c-3399720b79d3` | `45ce6c563418674911ea292135e4b8b74fdc85a4fddbfb81d9464618b4977855` | 102 |
| legacy SHA-256 候选 | 08:57:28–10:07:16 | `76b4b024-9858-4d80-8f5f-240a6d77c28a` | `c3e4954d7525144a46fb2dd487fc3f13fa34ffcde084e8ec208ba0cec4d13d19` | 102 |
| active SHA-1 基线 | 09:27:07–10:23:56 | `3ebfef63-9ca2-413d-befb-2b7f8c24e73b` | `62ad8391f9e2c211db91e62972da2d98d1b5b333` | 102 |
| active SHA-1 候选 | 09:27:07–10:20:37 | `84e50aff-e9fe-41df-b66d-ac410519da02` | `41f5a50943843b9fcd18b0966a2810a6a30cf21c` | 102 |
| active SHA-256 基线 | 09:27:07–10:23:59 | `081f21e0-7e2c-4735-9856-dae02401e818` | `bafa9302e03ecc5db8f501c5085816134a4ec2192b570a456f2ad72df30bd7dd` | 102 |
| active SHA-256 候选 | 09:27:07–10:20:30 | `ba67a2f0-9230-48e9-a114-04bac5f81a40` | `97f57f92e2b7c3917588937b070c7b059a118c1309bf18ac4281bde69c5a0256` | 102 |

| 组别 | S1 OID 数 / B | Git 对象数 / B | HTTP 请求体 B | 上传 PACK B | 取回 PACK B | P95 ms | 最大 RSS B | 测试秒数 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| legacy SHA-1 基线 | 100 / 517120000 | 1023 / 517700829 | 2657340 | 2642754 | 2623306 | 124462 | 1305821184 | 4541.72 |
| legacy SHA-1 候选 | 138 / 23240704 | 1061 / 24248480 | 2873347 | 2858761 | 485989 | 109823 | 556810240 | 4186.25 |
| legacy SHA-256 基线 | 100 / 517120000 | 1023 / 517790589 | 2752100 | 2730476 | 2708136 | 119254 | 1308360704 | 4559.64 |
| legacy SHA-256 候选 | 138 / 23240704 | 1061 / 24407432 | 3016847 | 2995223 | 619655 | 120097 | 549224448 | 4188.11 |
| active SHA-1 基线 | 100 / 517120000 | 1023 / 517700829 | 2657355 | 2642769 | 2623310 | 92437 | 1306607616 | 3409.02 |
| active SHA-1 候选 | 138 / 23240704 | 1061 / 24248480 | 2873350 | 2858764 | 485997 | 89489 | 551845888 | 3209.83 |
| active SHA-256 基线 | 100 / 517120000 | 1023 / 517790589 | 2752106 | 2730482 | 2708147 | 93801 | 1300103168 | 3411.85 |
| active SHA-256 候选 | 138 / 23240704 | 1061 / 24407432 | 3016845 | 2995221 | 619652 | 83943 | 550109184 | 3202.75 |

每个已完成的候选组都由 2,022 次 S1 分片引用重组出 100 份完整快照，唯一正文为末轮的 2.2696 倍。
固定基线的同一输入有 100 次 S1 引用，唯一正文 517,120,000 B。候选减少约 95.51%。
该样本的大量重复字符可被单个 PACK 内的压缩器高效压缩，不能将正文存储节省直接套用到网络流量。
legacy SHA-1 的候选上传 PACK 相对基线变化 +8.17%。
legacy SHA-256 的候选上传 PACK 相对基线变化 +9.70%。
active SHA-1 的候选上传 PACK 相对基线变化 +8.17%。
active SHA-256 的候选上传 PACK 相对基线变化 +9.70%。

Mega2 端逐流核查 102 次接收，最终可见对象数均等于表中的 Git 对象数，未引用键均为零。
legacy 的旧版投影曾暂停，不能以当时的部分进度判定检索可用。
active 四组均完成 102 份投影，基线 102 个 part，候选 2,024 个 part，各 733 行 fragment、32,114 行 membership。
两种写入器在 active 分别使用 410 和 448 个 blob 键。投影与回放的完整口径见 Mega2 的
`docs/plan/plan-20261222-traces-snapshot-read.md`。

兼容性另在独立流验证。新读者导出基线四份单片及 52,428,827 B 双片，旧读者从独立副本导出候选的共享分片。
两种存储和两种哈希的四组回退均在候选写入四轮后，由旧写入器追加单片，确认原 stream、前 tip 和新 tip。
真实 Claude Code `SessionEnd` hook 使用隔离目录中的合成来源，校验脱敏和非 ASCII 标记，再对照 CLI 导出与取回正文。
此项独立于 100 轮写入器样本，不将人工构造的长正文计作 hook 采集。

逐卡登记 UTC、SHA、命令、命中数、通过/失败/跳过数、指标、回滚结果和 C/D 运行标识。外部依赖缺失记 blocked。

### 复现 24 MiB 子代理写入窗口

`LTS_CHILD_DEADLINE=1` 指向源码中的 16 MiB 压力样本，含一个附件，预算 8 秒。13:33:28 UTC 的追加实验单独测量发现阶段已耗用一半时间时的 4 秒写入窗口，不把 16 MiB 当作生产上限。4 秒除以 P95 和最慢值分别为 1.38 和 1.18。该余量未扣除投影、多来源调度或更慢文件系统的额外耗时，负载升高仍可能超时。超时必须保持旧引用，按原有失败与重试流程处理。

在 Unix 独立测试副本中用同一个 shell 执行两组。先进入候选副本，执行 `export CARGO_TARGET_DIR="$PWD/target"` 和 `cargo build --release --bin libra`，再执行 `export LTS_EXPECTED_HELPER="$CARGO_TARGET_DIR/release/libra"` 和 `HELPER_SHA=$(shasum -a 256 "$LTS_EXPECTED_HELPER")`。换组时保留该绝对路径及环境，只编译 libra-ai 测试，不重建助手。本次实验使用提交图修复前的候选，助手 SHA-256 为 `d16c4cb40e00a4ca3a4a7d0a889cc91398bae3b3a5aa320a681f86c5b528d76e`。旧组取 `486e9d264817aba2c08ea50fa2851e777f09e5d5` 的 `crates/libra-ai/src/history.rs` 及同目录的 `traces.rs`，新组取本次候选的对应文件。仅在两组副本的 `history.rs` 内 `struct ArtifactCatalogExtra` 前加入下列临时测试。旧组将 `assert_eq!(parts.len(), 96)` 的期望改为 1。复现 8 MiB 时将记录数改为 32、总长度改为 8 MiB，新组期望 32 片。旧组 24 MiB 在提交处返回请求过大，不能报告成功样本耗时。

```rust
#[cfg(unix)]
#[tokio::test]
async fn lts_child_checkpoint_24() {
    let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha256);
    let id = "ee000000-0000-4000-8000-000000000004";
    let (_dir, conn, manager, fence, scope) = scoped_artifact_fixture(id).await;
    let metadata = artifact_test_metadata();
    let events = RedactedBytes::new_unchecked(b"{}\n".to_vec());
    const CHUNK: usize = 256 * 1024;
    let mut bytes = Vec::new();
    for index in 0..96 {
        let start = bytes.len();
        bytes.extend_from_slice(format!(r#"{{"i":{index},"text":""#).as_bytes());
        bytes.resize(start + CHUNK - 3, b'x');
        bytes.extend_from_slice(b"\"}\n");
    }
    assert_eq!(bytes.len(), 24 * 1024 * 1024);
    let body = RedactedBytes::new_unchecked(bytes);
    let catalog = ArtifactCatalogExtra(id);
    let helper = crate::utils::test::real_libra_helper_binary();
    let expected = std::path::PathBuf::from(std::env::var_os("LTS_EXPECTED_HELPER").unwrap());
    assert_eq!(helper.canonicalize().unwrap(), expected.canonicalize().unwrap());
    eprintln!("LTS helper={}", helper.display());
    let start = Instant::now();
    let deadline = CaptureCommitDeadline::from_budget(Duration::from_secs(4)).unwrap();
    let params = CheckpointCommitParams {
        scope: CheckpointScope::Subagent,
        transcript_redacted: &body,
        metadata_json: &metadata,
        txn_extra: Some(&catalog),
        deadline: Some(deadline),
        ..artifact_params(&metadata, &scope, id, &fence.generation, &events, &[])
    };
    let commit = crate::internal::ai::authorized_read::with_test_helper_program(
        helper,
        manager.append_checkpoint_commit(params),
    )
    .await
    .unwrap();
    assert!(Instant::now() < deadline.monotonic());
    eprintln!("LTS scoped_ms={}", start.elapsed().as_millis());
    assert_eq!(test_table_row_count(&conn, "agent_checkpoint").await, 1);
    let manifest = read_checkpoint_manifest_value(&manager, &commit, id).await;
    let entry = &manifest["entries"]["transcript"];
    let parts = entry["parts"]
        .as_array()
        .map_or_else(|| std::slice::from_ref(entry), Vec::as_slice);
    assert_eq!(parts.len(), 96);
    let mut recovered = Vec::new();
    for part in parts {
        let oid =
            crate::internal::object_format::parse_repo_oid(part["oid"].as_str().unwrap()).unwrap();
        recovered.extend_from_slice(&read_git_object(&manager.repo_path, &oid).unwrap());
    }
    assert!(recovered == body.bytes());
}
```

每组执行 `RUST_MIN_STACK=33554432 cargo test --release -p libra-ai --lib lts_child_checkpoint_24 -- --nocapture`，将输出 `Running unittests` 行括号内的可执行路径设为 `TEST_BIN`。确认只命中一项后，核对助手路径和摘要再独立启动 20 次。核对历史运行时须匹配上面的完整 SHA-256，重新构建后若摘要不同，须将新摘要单独登记，禁止合并两次数据。升序排列第 19 个值为 P95，第 20 个为最大值。

```bash
set -euo pipefail
test -x "$LTS_EXPECTED_HELPER"
test "$(shasum -a 256 "$LTS_EXPECTED_HELPER")" = "$HELPER_SHA"
for sample in {1..20}; do
  RUST_MIN_STACK=33554432 "$TEST_BIN" lts_child_checkpoint_24 --nocapture
done
```

## Codex Review log

本机 Claude R5 对 `7e678212bd41f8939fbd5afc50f25a81d7878e9bc710d2d4b60f283eee8950b7` 复审 PASS，未发现 P0/P1。按 P2-C 补全临时压力样本复现步骤和时限风险，未改程序或测试源文件。

本地 Claude Code 实现审查首轮 FAIL。补充环境锁、受限 helper 真实多片测试、故障清理、损坏对象、跨阈值脱敏及清单尺寸校验。第二轮 `0ce671c2c7ad1bcf3c72e71c72769edd36486369ec1dfa82731ae580d353ca4b` 结论 PASS。继续处理其 P2 建议，补测 32 个不同分片、回退测试线程栈、逻辑顺序和错误反馈入口，最终按新摘要复审。

R1 · 2026-12-22 08:22:03 UTC · 三位独立审阅者分别核对容量与恢复、API 契约、跨仓依赖与联调，结论均为 FAIL。复核旧读者与输入上限，冻结唯一字节模型及 Git 交付边界。 R2 及后续轮次以冻结 SHA-256 的外部评审回执为准，避免修改已审字节。

## 非目标与延后项

本期不改历史 Git 对象、不跨租户去重、不开放写入型 UI，不把搜索片段当作原始正文。独立搜索页面和会话用量分析不在当前浏览链路范围。

### DEFER-LTS 基线回归跟踪

2026-12-25 11:31:21 UTC，T-1 的三项 Git 转换与一项 Hermes 测试均在第二次尝试通过。单独从 `0b0f98b33c0a3ca86cf653a1c4086e3532c47bb8` 用 Libra 导出完整基线，归档 SHA-256 为 `60c58f76883b0ff6dface05459a5d46db64711bc52261868e20be06835b791c7`。在独立 Linux arm64 源码和构建目录重编，Rust 1.99.1、Git 2.56.0。两项既有问题按 ER-13 分别登记，后续各阶段仍须执行相应用例，任何耗尽重试的全量失败仍阻塞验收。

| 编号 | 内容 | 延后理由及复现 | 重启条件 | 归属 |
|---|---|---|---|---|
| DEFER-LTS-01 | Hermes 只读目录下的 SQLite WAL 判定 | 基线 `agent_ai_suite` 的 `agent_import_test::hermes_source_sqlite_reads_wal_and_refuses_a_read_only_directory` 连跑 20 次，第 16 次同样在 tests/agent_import_test.rs:5501 未得到 Unavailable。该采集器与测试均未在本组修改，原因待定位。 | 独立复核 SQLite 读连接及共享内存文件生命周期，或全量超过重试上限时立即处理 | [Hermes 采集](plan-20261018-hermes-capture.md) |
| DEFER-LTS-02 | 合成 Git 转换夹具的目录快照 | 基线 `command_test` 的 `init_from_git_rejects_blake3_object_format`、`init_from_git_rejects_sha256_source_git`、`init_from_git_rejects_unknown_source_format` 分别在 25 轮内失败 8、13、12 次。33 次均涉及 Git 自身的 `objects/maintenance.lock`。只对临时 git-src 夹具停用自动维护后 75/75 通过。转换代码与测试不在本组写集。 | 独立修正夹具时复测三项，或全量超过重试上限时立即处理 | [Git 转换](issues/487.md) |

复现记录 SHA-256 分别为 `1f1f1af9b7bd3c7da5a290ddc2a3d046226a3c1d62e60d90c338fc370f4238a8`、`a81b18b577327eef16f7eeea8338a822a3cbf3993c591950f89aa5f622b0953f`，Git 条件配置对照为 `36d683fdbf14c16baa3c60d62a30367085def70f4c5cf731329c2d2bf39cfa6d`。


**DEFER-LTS-03** · 2026-12-25 18:01:55 UTC，LTS-03 的 T-5 中，`subagent_content::tests::bounded_discovery_outer_cancellation_kills_pipe_holding_descendant` 首次在 `crates/libra-ai/src/subagent_content.rs:8787` 观察到发现助手早于外层取消结束，第二次通过。单独诊断 10 轮有 1 次复现。未改该模块。用上方 0b0f98b33 纯基线原测试重编，35 轮中第 1 轮同一行复现，第 3、27 轮触发同一用例的第 8799 行断言，其余 32 轮通过。日志摘要 `be16878766cb8875eed4f092647841a59e887b00f3b5d8628446530c6bb9eb65`。此项归属子代理发现助手的进程取消与测试夹具，独立核查其进程组和管道时重启。未判定根因。后续全量仍保留原用例，重试耗尽即阻塞。


**DEFER-LTS-04** · 2026-12-25 20:47:55 UTC，LTS-05 收口中，授权读取助手的 `registered_helper_outer_cancellation_kills_descendant_holding_pipes` 首次在 `crates/libra-ai/src/authorized_read.rs:2081` 观察到外层取消前助手已结束，第二次通过。隔离复测候选与 0b0f98b33 纯基线各 35 轮，源码摘要均为 `c8cce439f2a260535d8d3352b26a82a1aab19ecc5b004c986fed8e892ec2b792`。候选第 1 轮、基线第 1 与 11 轮复现同一断言。两树另各 1 次触发第 2093 行，其余 33 和 32 轮通过。对照日志 `ae31434f4b1db49a2378f4abdee76157eec73f63649dc20865e3c40b56f1ca65`。留待授权读取助手进程管理专项复查时序，未推断具体根因。未改测试，后续门仍保留原用例，重试耗尽即阻塞。

## 完成判据

- [ ] 所有卡均达到 done / complete，状态索引和证据一致。
- [ ] 本仓负责的矩阵与恢复演练通过，外部交付版本可追溯。
- [ ] 全量测试、文档、评审、签名及适用 PR 与主线检查均有实证。
