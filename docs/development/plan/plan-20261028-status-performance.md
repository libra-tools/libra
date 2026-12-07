# status 正确性与性能优化任务计划（2026-10-28）

> 模板：`plan-template.md` v2.14。创建时间：2026-10-28 01:56:39 UTC。源码基线：`380c262257c5b4eae0725898444bb092bb86919e`；分支 `remove-status-speedup-proposal`。任务与 Issue 已建立；用户随后授权提交并推送计划文档，本次不实施代码、不发布版本。总览 Issue：[#638](https://github.com/libra-tools/libra/issues/638)。

## 文档职责与范围

以建卡时位于根目录的 `LIBRA_STATUS_PERFORMANCE_REVIEW.md`、`LIBRA_STATUS_PERFORMANCE_REVIEW_AUDIT.md` 和用户后续决策为输入，规划可独立验收的修复与优化。两份报告已由用户移出工作区，不纳入本次提交；此次不重新访问外部副本。本计划正文与 Issue 自包含，不依赖未发布报告链接才可理解。

**非目标：** CE_VALID 默认值及历史标志修复由他人负责，本计划不修改策略、不添加前置依赖。无机会性 status index 写回，无新后台服务，无 SQLite migration，无直接修改全局配置。pack 会话缓存、marker 合并、stat/hash IPC 批处理暂缓。

**成功定义：** 两项正确性缺陷修复；核心路径减少重复工作且输出/错误/安全语义不退化；收益有前后对照，未设置未经测量的 Git 性能追平目标。可选项可以保持 deferred，不阻塞核心轮次完成。

## 事实基线与审计校正

- restore 批量 size 缓存将加载预算 `peak_bytes` 当作 decoded size；缓存只预取未 tracked 路径，不能声称所有更新条目必然受影响。
- status 安全加载根 tree 后，递归子树仍进入会 panic 的 `Tree::load`。
- 默认 rename 和 porcelain v2 可重复展开 HEAD；原报告 `--no-renames` 基准不代表默认命令全部成本。
- `path::objects()` 仍走 ambient storage discovery；缓存 storage 前计算路径也有成本。
- `ignore_sources_for_target` 从 target 的父目录开始，因此检查目录并未预读目录自身的 ignore 文件；仅根预热不能证明 tracked 短路等价。
- 出队 marker probe 明确承担防目录替换的重新验证，不可直接删除；线程池提交次数不能证明固定线程切换下界。
- 审计表的 9,647 次 readlink 属于 242 次总发现的归因，不能全部算给 206 次对象读取。
- 约 733→491 ms、关闭 untracked 约省 200 ms、约 12 万次 idx read 均是历史报告引用。本轮未读取工作区外的原始归档，未独立复算，不承诺各项收益可相加。

## 设计决策与优先级

| 决策 | 约束 |
|---|---|
| ADR-SP-01 | 正确性先行：panic、size 契约为 P1 必选；CE_VALID 完全排除。 |
| ADR-SP-02 | 本轮核心：stat、HEAD 复用、request storage scope、pack 基础查询、ignore 上下文。 |
| ADR-SP-03 | SP-04 为建议可选项，默认本轮不启用；延后缓存/marker/IPC 需复测和新实施决定。 |
| ADR-SP-04 | 不移除 deadline、beneath/no-follow、racy-clean、逐路径错误及部分结果保护以换取速度。 |
| ADR-SP-05 | 现有 load-cost 接口保持保守预算语义，新增 decoded-size 能力；避免误伤 preview 限额。 |

## 与现有工作关系及依赖登记

2026-10-28 查询上游 open Issues 和标题含 status 的历史 Issues，未发现同范围开放任务；#470/#476 等为已关闭的 mode/worktree 兼容工作，不重复开启。#611 为 add/fsck 性能工作，与本计划不等价。`plan-status.md` 未检出同名 status 性能计划。`plan-20261025-qualification.md` 涉及 client_storage/util，实施前必须刷新冲突窗口。

| ID | 产物/负责人 | 可用标准 | 不可用处理 |
|---|---|---|---|
| DEP-SP-STORAGE | 现有资格计划的 storage/util 行为与写集；负责人由该计划登记，不在此虚构 | 开工核验其当前源码及在跑写集，无 I–I 冲突；配置失败不降级的回归可运行 | 暂停 SP-06，先协调顺序，不复用旧 PASS 代替当前验证 |
| DEP-SP-DOCS | 网站仓库 cf 文档交付；负责人待实施指定 | 在用户授权路径内核实 VCS、cf、逐文件路径及无冲突，完成 sync/check、相关前端验证、Claude Code PASS、部署验证 | 公开行为卡不得标 complete；当前仅列候选文件，未访问外仓 |
| DEP-SP-OPT | 用户/维护者对 SP-04 的启用决定 | SP-09 后有明确 adopt 决策及写集重新审查 | 保持 optional pending，不阻塞核心完成 |
| DEP-SP-DATA | 历史 Linux 原始归档或等价隔离 fixture；负责人待指定 | 访问范围获授权、数据/命令可核验；否则选择本工作区临时 fixture 建立新基线 | 不访问相邻目录；历史数字维持引用，不能声称复现历史样本 |

Nowledge 定向检索已尝试，服务连接被环境阻止；本计划依据当前仓库，不依赖未取回的历史结论。

## 全局执行约束与字段默认

- 建卡时各卡 Lifecycle=pending，Acceptance=空且没有 agent-ready 标签；当前状态以任务卡为准。2026-10-29 用户已选定并授权 SP-01 实施；未授权的后续卡不因此获得开工权限。实施前刷新源码、计划、Issue、写集冲突和环境；先复现失败再修复。任务字段列明的 `(new)` 测试必须在同卡新增，过滤零命中不算通过。
- 每次推进同一变更同步本计划与 `plan-status.md`。证据只汇总在本计划，不创建新证据目录/文件；工具临时运行文件不作为独立交付产物。
- 全局继承模板 GC-*、ER-*、G-*；新测试复用现有 target，若需要新增 target/serial lane，先更新卡写集及 `tests/INDEX.md`/registry 等再实施，不暗自扩张。
- **用户资源硬门槛（2026-10-30 澄清）：32G 内存门槛仅约束本机 nextest 执行；本机启动前核验物理总内存及当前资源压力，低于 32G 或无法确认则不启动，不通过降低并发绕过。GitHub Actions CI 不在此限制内，按现有工作流触发全量测试，不要求修改 CI 或增加资源预检。该澄清不授权自动 SSH 到其它主机；本机 not-run 与 CI 实际运行结果分别记账。**
- 全量门采用 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`；只在相关环境已安全核验后运行，不能打印 secrets。每次会推送的卡须 `cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`。全量失败需前滚修复并重跑，focused 通过不能冒充全量。
- implementation 默认 independent，Version increment=patch；Release write set=权威版本面集合（`compat_version_surface_sync`）、工具链更新的 Cargo.lock、artifact。实际提交/推送/Release 需后续授权，本次建 Issue 不包含这些动作。
- implementation 默认 Rollback mode=immutable-release：未发布可回退本卡实现，已发布用修复版恢复；无 schema 迁移，不自动重写历史 index。下载旧版本无法撤销已写出的 stat，必要时安全刷新，不能保留可疑 clean 缓存。
- 默认 Docs and compatibility impact=N/A 仅适用于输出与错误完全不变的内部优化；公开行为变化卡须同卡双语与网站文档。网站路径为候选，DEP-SP-DOCS 核验后才允许开工；遵循用户 standing instruction 直接 cf，通过 Libra 提交推送，不能另建网站分支/PR/worktree。
- 无家族合并发布；C/D coverage=self（实现卡），SP-09 继承下列具体实现卡。SP-00 按用户批准的 EX-SP-00-AUDIT-01 独立文档验收（见下）；该例外不免除评审、fmt、Clippy 或本卡 PR CI，也不授权其它卡开工。

### SP-09 审计记录交付收口（EX-SP-09-CLOSE-01）

**依赖与文档 warning 清理（2026-11-16 12:22 UTC）：** homepage 现为 `https://libra.tools`。未使用的五个直接依赖已删除，`sea-bae` 0.2.2 去掉 `proc-macro-error2` warning，私有 rustdoc 链接改为纯文本。本地全 target check、严格 Clippy、denied private-link rustdoc 均无 warning。这不改变冻结性能矩阵，也不代表整轮性能审计完成。

**rustdoc 断链跟进（2026-11-16 09:33 UTC）：** `e39e86f` 的 CI `compat-clippy` 在文档步骤失败，唯一错误是 `v2/fetch.rs` 链接私有函数 `command::fetch::read_fetch_stream_for_kind`。已去掉链接、保留函数名。本地带 `-D rustdoc::broken_intra_doc_links` 的 `cargo doc --no-deps --all-features` exit0。四个 private-link warning 仍在，当前门不拒绝。全量结果以新 head 的实际 CI 为准。

**PR #1058 CI 恢复（2026-11-16 07:39 UTC）：** 已同步 `origin/main` `4e53393aef9480e2b510e1fe2371977a09783920`，保留原 SP-09 审计及上游状态记录。历史 `compat-scoped-input-windows` 的实际编译错误是 `tests/command/agent_roster_test.rs` 无条件使用 Unix `Permissions::from_mode`；`compat-owner-liveness-macos` 在首个精确测试冷构建 53m40s 后被 60 分钟作业取消。两者已由上游 `292e5edf7`、`36323df63` 修复，随后 `0520d8061` 按维护者指令移除平台与 live job；本次沿用该现行 workflow，不恢复已移除作业，也不把移除记为测试通过。当前 main run `43787918610` 的 rustfmt、`collapsible_if` 与四项协议测试失败已在本 head 修复：仓外协议版本读取使用 `ConfigKv::get_best_effort`，强制 legacy 的 v2-only 广告在 pull 保持 `LBR-NET-002`。仓外 focused 32/32、nightly fmt 与严格 Clippy 均 exit0；本机全量 nextest 保持 not-run。最终 head CI 与合并回执待实际运行后回填。原性能数据仍绑定冻结候选，旧失败记录保留；本次不代表整轮性能审计、最终 ER-05 或延期发布/网站事项完成。

**本次构建版工具例外（2026-11-05 01:27:09 UTC）：** 用户随后明确要求“用本机 Build 的 Libra 解决冲突，然后提交推送”，本次授权取代此前暂缓提交时的工具选择，不修改仓库通用规则。仅使用已在本机验证的冻结 0.30.152 二进制 `/data/libra-performance/sp09-20261104/bin/libra-candidate`（SHA-256 `ad3612fdec4117ec2248a696c88073a6cb0fedad183d955cddfbd191cea8d446`）完成本次冲突解决、签名+DCO提交、推送和核验；不覆盖系统安装。开始前 branch 为 `codex/SP-09`、HEAD 为 f2e7a278，三文件改动仍在；PR #1058 已与 main 冲突，需保全本卡和上游记录后重新验收新 head，旧性能证据仍绑定原冻结源码，不外推至同步后的主线。

**冲突恢复与最终树验证（2026-11-05 01:41:57 UTC）：** 精确备份三文件、保存原 HEAD 归档与 stash 后，fetch 上游至 `9766c98c02abd8f7e77b4bc80d3327f95c009a80`；native merge 仅在 `plan-status.md` 首段冲突，保留 SP-09 和上游资格记录两侧内容并清除标记。合并树的 nightly fmt exit0（16.235s）与 stable 严格 all-targets/all-features Clippy exit0（273.386s）；733 个生产源码/build 路径与原冻结候选逐字节一致，变动为上游测试与文档，不新增本卡产品修改。签名+DCO合并提交 `fc1540622c3ec677d86dce7622c392da4b7c180d` 的父提交为原 `f2e7a278` 和该上游，保留原签名历史。

stash apply 在合并前后均原子拒绝部分上游已变路径，原 stash 未删除。用原 HEAD、已保存工作副本和当前树生成三方回放补丁，经 Libra `apply --check` 后原生应用；仅末尾空行差异在临时比较输入规范化，上游实际内容保留，回放字节逐项核验。nextest --force 与上游相同，无需重复产品/工作流改动；剩余自有变更仅两计划记录。尚待本次最终差异只读复核、后续签名提交推送及新 head CI，未将旧失败或原矩阵记为新运行。

**后续 CI 修复授权（2026-11-04 16:12:30 UTC）：** 用户随后明确要求每 30 分钟检查 PR CI，失败则修复、提交、推送，成功后合并。监控发现 PR #1058 的 offline-core job 126637807659 在安装 nextest 时 exit101（已有不同版本二进制），全量与特性步骤全部 skipped，其余检查成功。按该后续授权，将本卡维护写集扩展为两份计划文档与 `.github/workflows/base.yml`，仅回补上游 `a0632237f596ffbcbeadb98e3c386b6dc58209a8` 的 bootstrap 修复：版本不符时以 `--force` 安装固定 0.9.143，已匹配时仍跳过。此为 CI 恢复，不新增产品行为、不发布版本；本机仍不安装 nextest。原失败保留，修复 head 的全量 CI 必须重新运行，不以回补本身宣称通过。

实际 workflow shell 块已在隔离假 Cargo 下复现 RED：已安装 0.9.142 时 exit101，同现网报错；固定版本存在、未安装、安装失败传播三场景符合预期。修复后须同四场景重验，并完成格式/严格 Clippy 及独立只读评审，签名+DCO提交推送后恢复每半小时监控。合并仅在最新 head 的全部适用检查成功后执行，不使用 admin 绕过、不删除分支。

**修复验证前沿（2026-11-04 16:16:56 UTC）：** 同一实际 workflow shell 的四场景 GREEN 已取得：匹配版本无 install；不匹配/缺失以固定版本、locked、force 安装成功；安装失败 exit19 立即传播。RED/GREEN 原件 SHA-256 分别 `89196de110c360471f37f822a714c178c1e4ad1b2e28b201f7bb0095ec3ca0f9` / `d6731a87275e857f11328d63f9a1eae680d92b0309fba49d16ee51a789f7e917`。本机 Codex 独立只读评审 exit0、`VERDICT: PASS`、无 P0/P1/P2，报告 SHA-256 `8a58cd95cdc9662d9c722041806c117eeafcb28e3d3e30a0a09c7656a2d1746e`；reviewer 未执行测试，只核对实际 diff 与红绿回执。格式/严格 Clippy 补跑仍待终态，修复尚未提交推送，新 head CI 未取得。

**提交前质量门（2026-11-04 16:29:48 UTC）：** `cargo +nightly fmt --all --check` exit0（167.496s），`cargo +stable clippy --all-targets --all-features -- -D warnings` exit0（761.276s）。原件 `ci-fix-quality.json` SHA-256 `ec1f75acd7f20a84e20dbae48ae06ad3162c98f15a209d195a09591edbb4918a`；仅保留第三方 proc-macro-error2 future-incompat 尾注，不伪称项目 lint 失败。四场景 GREEN 与独立 review PASS 均覆盖当前 bootstrap 修改，随后仅补事实记录，不改受审 workflow。现依用户授权签名提交、推送并重启监控，远端全量结果待实际新 head。

**交付阻塞与本地定向终态（2026-11-05 00:08:45 UTC）：** 上述 CI 修复尚未提交或推送，HEAD 仍为 `f2e7a278cd3122d92ff6ee2a7b945889aed42d51`。系统 Libra 0.30.143 的 `add` 反复报 `hash worker returned no result`，进程跟踪见其父进程终止 worker，未确认根因；不改写为暂存成功。用户授权官方升级后，签名 0.30.152 候选的安装前 probe 触发 SIGILL，安装未应用，原系统二进制保留；本机 N5105 无 AVX/AVX2 仅是兼容性线索，不把猜测当作已证实根因。用户明确选择保留“项目构建版仅测试”的限制，故不使用已构建候选处理版本管理，保留三文件改动并暂缓提交推送，不合并失败 head。

原定向 worker 已返回：util 72/72、status 74/74 通过；Wave-0 174 passed / 1 failed，唯一失败 `rename_limit_three_scope_cascade_and_invalid_winner` 在 fixture 暂存时报告 `failed to read storage configuration for LIBRA_STORAGE_TYPE`。该失败不算通过，原 worker 随 exit101 停止，check-ignore 未执行。已另启该单例精确复现及 check-ignore/status-errors 补跑，终态尚待；不将其描述为仍在编译或全绿。PR #1058 当前仍 OPEN、head 未变，offline-core 的旧失败仍在，其余检查成功。

**补充定向结果（2026-11-05 00:22:46 UTC）：** 精确 `command::status_wave0::rename_limit_three_scope_cascade_and_invalid_winner -- --exact --nocapture` exit0、1/1（115.499s，测试执行81.72s）；`command::check_ignore_test::` exit0、12/12（382.452s）；`command::status_error_test::` exit0、14/14（604.919s），均非零命中。原件另存 `focused-followup-results.json`，SHA-256 `5c0838ab354d161dc4f7e48821897925ed038ebe1ab0fba0984a5b93878b2914`。原 Wave-0 全模块174/175失败记录保留；精确单例通过不等同同轮全模块175/175，失败根因尚未确定，不据此关闭最终全量门。用户更新后的 PATH Libra 连 `--version` 都 SIGILL（returncode -4），系统工具阻塞仍在；用户保留构建版仅测试限制，修复仍未提交推送，PR 与 main 的冲突也待系统工具恢复后解决。

2026-11-04 14:23:13 UTC 核验后，用户在已明确获知 Review 整改和剩余验收状态的情况下，要求“设置卡片状态为已完成，然后提交，推送”，随后追加“然后提交 PR”。据此将 SP-09 登记为 `done / complete`，仅表示本次性能审计、脚本整改及现状记录的交付收口，批准精确提交两份计划文档、推送 `codex/SP-09` 并创建 PR；该指令优先于本卡此前“所有门完成才 complete”的交付顺序。

- 性能矩阵、独立复算、补充语义断言及计数重解析已有实测证据；fmt 与严格 all-targets/all-features Clippy 已 exit0。
- 定向 worker 仍在首次编译 `utils::util::`，后续 status/wave0/check-ignore 及 Review 后补入的 status-errors 没有通过结果；不能用本次状态修改冒充已运行。最终 ER-05 评审、EX-SP-09-CI-01 最终 PR 全量及原发布继承缺口继续保持待完成，原未满足 AC/Verification 不勾选。
- 本次提交推送并创建 PR，不宣称核心性能计划最终全量收口完成，不合并、不关闭 #647、不 bump/tag/Release。后续测试失败须如实登记并按归属前滚处置；不把 `done / complete` 的审计交付口径当作远端成功。
- 用户提供的 Review 原文件已按后续明确指令删除；整改事实及保留的原始证据摘要仍在本卡，无需将该文件纳入提交。

### SP-09 远端全量验收安排（EX-SP-09-CI-01）

2026-11-04，用户选定并授权执行 SP-09，明确批准创建 `codex/SP-09` 分支，并由本卡最终 PR 的 CI 承担全量验收。本机物理内存约 14.86 GiB，低于本计划本机 nextest 的 32 GiB 硬门槛；用户要求不安装 nextest。本机全量保持 `not-run`，不以 focused 测试冒充全量，也不以 SP-08 历史 PR 绿灯替代本卡最终树。

- 本地仍须完成完整性能矩阵、语义与前置证据审计、定向验证、fmt 和严格 Clippy；评审要求不豁免。
- 最终 PR 的实际 workflow/ref/head 与覆盖范围须核验。当前 `base.yml` 包含默认特性全量 nextest（注入 L2/L3 所需环境）、doc tests、OTLP/keyring/upgrade 特性步骤及独立 network job；所需环境缺失、运行时 skip 或未覆盖的特性不能宣称已经验证。覆盖不足或适用检查失败时不得标记 `done / complete`。
- 本次授权执行审计与本地工作，不包含提交、推送、创建 PR、合并、关闭 Issue 或发布；取得相应授权后才触发并核验远端门。
- 用户指定物料位于 `/data/`；工作目录为 `/data/libra-performance/`，下载、构建、隔离 fixture 与工具临时采样数据均放在该目录，不使用 `/tmp`。这些工具运行文件不是新增仓库交付物；最终摘要仍只写本计划和 `plan-status.md`。
- 既有发布与网站 `DEFER-*` 保留为未完成，不因本卡审计或 CI 成功自动取得发布覆盖。SP-09 的最终完成须明确其继承范围及所有剩余门。

### SP-08 本地修复卡收口决策（EX-SP-08-CLOSE-01）

2026-11-03，用户在最终定向测试、严格 Clippy/fmt、release build、修正测量干扰后的完整 16 格矩阵、工作量审计和追加 Codex review 全部通过后，明确要求“本地把卡片设置为完成，然后提交、推送、PR，以此触发远端执行”。据此将 SP-08 登记为 `done / complete`：只表示本卡本地代码与评审验收完成，后续签名提交、推送及 PR 用于取得实际远端 CI；不得预称 base.yml、CodeQL 或全量远端测试通过。

独立 patch bump、版本面同步、安装、tag/Release 及发布后置门本次未获授权，转入 `DEFER-SP-REL-08`。本例外只适用于 SP-08 的修复交付，不扩展至其它卡，不免除 SP-09 最终全量收口门，也不授权手动关闭 Issue #648。若最终 PR 检查失败，须前滚修复并重跑相关验收，不把本地 complete 当作远端成功的证据。

### SP-07 先推送触发 PR CI 的专项例外（EX-SP-07-PUSH-01）

2026-11-02，用户授权登记本卡专项例外，并先提交、推送以便后续 PR CI 验证。理由是若 CI 失败不能合并，用户希望先推进交付。该例外只改变本卡推送前门的执行顺序，不表示 CI 已运行或通过，也不把任务标记完成。

- 本机 16 GiB 小于计划规定的 32 GiB nextest 硬门槛；T-1 双环境全量 nextest 保持 `not-run`。本次允许在该门未执行时先推分支；PR CI 结果取得后独立记录，不能改写本机 nextest 事实。
- 本次允许暂缓 SP-07 独立发布的 patch bump、版本面同步、安装、tag/Release 及发布后置门，后续以 `DEFER-SP-REL-07` 跟踪；当前版本仍为 `0.30.132`。不得以本次分支推送称为发布完成。
- **Lifecycle / Acceptance 保持 `in-progress / locally-accepted`。** ER-05 Codex review 已 PASS；PR #937 已创建，base.yml run `41473136033` 与 CodeQL run `41473136093` 当前 pending。分支 push 本身不会触发 `.github/workflows/base.yml`（它只响应 PR、main/release 分支 push 或手动 dispatch）。状态同步提交会改变 PR head，故旧 head 检查不作为最终 D，须以后续 head 的适用检查为准。Issue #646 不由此例外关闭。
- 本例外仅适用于当前 SP-07 候选和此次分支交付，不修改模板、不扩展到其它卡、不免除最终计划全量收口门；所有暂缓事项未完成前，不得将 Acceptance 改为 `complete` 或 Lifecycle 改为 `done`。

### SP-07 CI 收口裁定（EX-SP-07-CLOSE-CI-01）

2026-11-03，用户根据 PR #937 当前最终 head 的全量 CI 通过，明确裁定完结 SP-07。此裁定更新并取代 EX-SP-07-PUSH-01 中“PR CI 后仍不得 complete”及“不得关闭 Issue”的临时状态条件，范围仅限 SP-07。

- T-1 以 PR #937 head `85fd8909056d4bfdf722456544d2ac7a34bfb154` 的 base.yml run `41473911251` attempt 2 全部成功作为远端全量验收：`compat-offline-core` 的 `Run tests (L1 + L2 + L3)`、OTLP、keyring、upgrade tests 均通过；fmt、Clippy、redundancy、network remotes、macOS owner liveness、Windows scoped input、Linux export sandbox 均通过。CodeQL run `41473911247` 的两项也通过。此前 attempt 1 因 runner 未分配而取消，不计为代码失败；attempt 2 为最终证据。
- 本机 dual-env nextest 仍如实记为 `not-run`（16 GiB 主机低于 32 GiB 门槛）；远端全量 CI 满足本卡 T-1 验收目的，不回写成本机执行。实现、同卡测试、ER-05、性能证据和最终 head CI 均已完成，Lifecycle / Acceptance 改为 `done / complete`。
- PR #937 于 `2026-11-02T21:52:33Z` squash merge，merge commit `3f78dadad612f96f48882b61987182a51fbfd393`；Issue #646 于 2026-11-03 按该合并与最终 CI 证据关闭。
- 独立 patch bump、版本面同步及发布仍未执行，继续由 `DEFER-SP-REL-07` 跟踪；本次完结只表示代码任务验收完成，不声称版本发布完成。

### SP-06 修复卡收口决策（EX-SP-06-CLOSE-01）

2026-11-02，在实现、定向回归、fmt、严格 Clippy、release 构建及 SP-00 完整 16 格三方矩阵通过后，用户明确要求“记录本轮测试结果，另外，完成卡片”。本次按修复卡口径将 SP-06 登记为 `done / complete`。这是对本卡 ER-04/ER-08 完整发布切片及远端门顺序的具名例外，不扩展至 SP-07 及以后的任务卡。

- 本机 16 GiB 资源门槛及两份测试环境文件缺失使 T-1 nextest 保持 `not-run`；不得用 focused 测试冒充全量。
- 2026-11-02 用户随后授权提交、推送并创建 PR，明确不做 Release。版本保持不变，不建 tag。PR CI 在推送后单独观察，不在提交前预称远端通过。独立 patch 发布及后置门仍登记为 `DEFER-SP-REL-06`。Issue #645 不由本决策手动关闭。
- 本轮性能对照只汇总已写入各卡的 Git 倍数：SP-00、SP-03 三轮、SP-06 本轮。SP-01/SP-02 没有 status 矩阵；SP-05 测了 Git，但卡片未留下 Git 倍数，原始样本亦不在，不回填。

### SP-05 修复卡收口决策（EX-SP-05-CLOSE-01）

2026-11-01T01:43:25Z，在实现、定向回归、fmt、严格 Clippy、双方 release 构建及 SP-00 完整 16 格矩阵通过后，用户明确要求“关闭任务卡片，然后提交，推送，生成 PR”。本次按修复卡口径将 SP-05 登记为 `done / complete`，这是对模板 ER-04/ER-08 完整发布切片及远端门顺序的本卡具名例外，不扩展至其它任务卡。

- 本机 16 GiB 资源门槛及两份测试环境文件缺失使 nextest 保持 `not-run`；提交、推送和 PR 创建后的适用 CI 单独观察，不在提交前预称远端通过。
- 本次未获版本递增、tag 或 Release 授权，保持当前版本；独立 patch 发布及后置门登记为 `DEFER-SP-REL-05`，不伪称完整发布 C/D 已通过。Issue #644 不由本决策手动关闭，避免将本地卡片状态与 GitHub 生命周期混同。

### SP-03 验证数量与CI收口决策（EX-SP-03-VER-01 / EX-SP-03-CLOSE-01）

2026-10-31，用户在“批准数量例外→提交推送建PR跑CI→收口”的建议上明确要求顺序改为“1→3→2”：把本地整改结果、最终CI成功的完成判据及回执的后续登记方式先写进同一提交，以免CI成功后另建进度提交触发第二轮CI。本决策只针对SP-03本仓库修复交付；本机nextest仍not-run，网站与独立版本发布仍未执行，不冒充完整发布或网站部署完成。当前修复卡在同一最终PR head的适用base.yml与CodeQL全部成功后，满足本次用户批准的收口条件；成功回执按模板v2.14随下一次例行状态同步登记，不专建成功记账提交。

| ID | 豁免项/范围 | Approver | Review round | 证据与有效期 |
|---|---|---|---|---|
| EX-SP-03-VER-01 | 仅SP-03 Verification列允许15/8；全部15个验证门保留 | 用户（本线程“顺序是1 3 2”） | R-SP03-FINAL | 已核对三模型整改关闭证据、指定门计数和单一stat信任/失效轴；仅当前SP-03交付有效，不扩展到其它卡，不免除全量与静态门 |
| EX-SP-03-CLOSE-01 | 当前修复交付先预登记本地完成/CI待验，再统一提交推送建PR；全量证据由同一最终PR head的CI取得，不要求本机先跑nextest；免除为CI成功回执专建记账提交 | 用户（本线程“顺序是1 3 2”） | R-SP03-FINAL | 本机16GiB及两份env缺失仍为not-run；当前候选全量CI不预称通过。仅本次本仓库修复与PR交付；网站按DEFER-SP-DOCS-03延期，独立发布未授权、不执行 |

### SP-02 修复卡收口决策（EX-SP-02-CLOSE-01）

2026-10-30 03:06:14 UTC，在本仓库实现、单元/集成/兼容守卫、EN/zh-CN 命令文档及 `fmt`/严格 `Clippy` 通过后，用户明确要求“首先设置任务完成，然后再提交、推送、创建 PR，版本不变”。本次按用户指令登记 `SP-02` 为 `done / complete`，保持 `Cargo.toml` 版本 `0.30.101` 不变；这是对模板 ER-04/ER-08 完整发布切片及推送后远端门顺序的本卡具名例外，不扩展至其它任务卡。

- 网站 `restore` 文档交付继续由 `DEFER-SP-DOCS-02` 跟踪（仍未执行），独立 `patch` 版本递增、构建安装、tag/Release 与发布后置门转入 `DEFER-SP-REL-02`（仍未执行），均不伪称已完成。
- 本机 16 GiB 内存硬门槛下的 `nextest` 保持 `not-run`；PR CI（`.github/workflows/base.yml` 与 `.github/workflows/codeql.yml`）在本次提交推送并创建 PR 后触发，不在提交前预先宣称远端检查或合并通过（后续远端回执按模板 v2.14 在例行同步补记）。

### SP-01 已知上游 CI 失败合并决策（EX-SP-01-UPSTREAM-CI-01）

2026-10-30，用户在核实失败来源后明确要求“这个问题提出一个 Issue，然后合并 PR 并完成本卡片”。上游问题已登记 [#656](https://github.com/libra-tools/libra/issues/656)，本次授权仅允许 PR #655 在披露该已知上游失败的前提下合并，不修改守卫、不提高基线、不修复 Hermes，也不把该次运行记为全绿。SP-01 保持 done/complete（修复卡口径），网站及发布延期项保持原状。

- head `d9b5eeeb4fab47062088f819732922a410bfdf15` 的 base run [40973355588](https://github.com/libra-tools/libra/actions/runs/40973355588) 失败：10875 项执行，10874 passed（2 flaky）、1 failed、23 skipped，572.500s；唯一最终失败是 `compat_agent_architecture_guard::live_capture_shared_runtime_is_provider_neutral`，三次均报告 extraction.rs 的非测试 AgentKind 引用 16 超过冻结基线 15。其它适用 PR 检查、Clippy、CodeQL 均成功。
- checkout 实证：CI 测试 merge `90e3f4bb600742acc737d9e52018a37007dd10bb`，合并到 main 基线 `6062e382f0099f396f0056438beb5e467a058f68`。extraction.rs 在该基线与 merge 的 blob 均为 `88c131d8a0e6420183c5c647fc860d6558aae0bb`；SP-01 未修改该文件。上游 `760a5529f9840736bf9db9b0a148201481f1ad36` 新增 AgentKind::Hermes 分支；#656 跟踪恢复 provider 中立边界及原守卫要求。
- 本次后续提交仅同步两份计划文档和 PR 已知失败说明，生产代码不变。其新 head 的 CI 与合并后 main CI 各自单独观察；不将先前 head 的成功或失败冒称为新运行。本次合并例外不授权绕过其它新发现的代码缺陷，也不关闭 #656。

### SP-01 修复卡收口决策（EX-SP-01-CLOSE-01）

2026-10-30，用户在 PR #655 的全部检查通过后要求“设置卡片完成，推送更新 PR”。本次以修复实现、本仓库文档及 PR CI 验收作为 SP-01 的完成口径，登记 `done / complete`；这是对模板 ER-04/ER-08 完整发布切片要求的本卡具名例外，不代表版本发布或网站部署已完成，不扩展至其它实现卡。网站交付按用户此前决定转入 DEFER-SP-DOCS-01，独立 patch 发布转入 DEFER-SP-REL-01，均保留为未执行的后续交付项，不作为本次修复卡关闭条件。

验收证据为 PR head `bb88db39feb584792821cfd2589a50ff7651123d`：base run [40910569542](https://github.com/libra-tools/libra/actions/runs/40910569542) 与 CodeQL run [40910569525](https://github.com/libra-tools/libra/actions/runs/40910569525) 均 success；全量 nextest 10841/10841 passed（577.819s、13 slow、23 skipped），其它适用 PR 检查均 SUCCESS。本次后续状态更新只改文档；新 head 的 CI 仍须单独报告，不把旧 head 的运行说成新运行。原本机 16 GiB 的 not-run 记录继续保留，CI 成功不改写本机历史。

### SP-00 独立文档验收决策（EX-SP-00-AUDIT-01）

2026-10-29，用户接受“取消 SP-00 对 SP-01 发布验收的继承，保留 SP-01 对基线的执行依赖”的建议，并明确授权修改、提交和推送。本决策仅针对 SP-00，作为模板 ER-04 对 no-release 卡必须继承发布点 C/D 的具名例外；不修改模板，不扩展至 SP-09 或任何实现卡。

- SP-00 的产物仅为本计划中的基线协议、测量记录和审计修正，以及状态索引；独立验证这些产物不需要 SP-01 的生产修复或二进制发布。继续保留 no-code / no-config、no-release、版本递增 N/A，不 bump、不安装、不创建 tag/Release。
- 本卡自行承担文档验收：四项 AC、两项 Verification、文档结构/内部链接与变更范围检查、Codex review PASS、最终文档状态下的 `cargo +nightly fmt --all --check` 和 `cargo clippy --all-targets --all-features -- -D warnings`；不以本决策免除任何现有文档判据或推送前静态门。
- 本卡 D 门为 PR #652 最终 head 上 `.github/workflows/base.yml`（Check, Build and Test）及 `.github/workflows/codeql.yml`（CodeQL Advanced）的全部适用检查成功；`neutral` 的汇总检查不替代底层 CodeQL 成功。随后合并 PR，核验文档进入上游 main，才可登记 `done / complete` 并关闭 #639。检查未完成时保留 `in-progress / locally-accepted`；失败则修复后重验，不以 mergeable 代替 CI 通过。
- 本卡不执行 C 组的版本 bump、release build、安装及发布步骤，不继承 SP-01 的全量测试或发布后置门；基准采样不因归属调整而重跑，历史实测与本轮文档核对继续区分。
- SP-01 的 `Dependencies: SP-00, DEP-SP-DOCS`、实现范围、回归测试、独立 patch 发布及完整 C/D 门保持原样。它消费的是本卡已冻结并通过文档验收的基线；不得再以 SP-01 的未来发布反向阻止本卡收口。
- 恢复：如撤销本决策，恢复 SP-00 的 `C/D coverage from: SP-01` 及原状态条件；不能回写历史 CI 或发布结果。

## 实施顺序与发布窗口

核心串行顺序：`SP-00 → SP-01 → SP-02 → SP-03 → SP-05 → SP-06 → SP-07 → SP-08 → SP-09`。

可选：`SP-09 + DEP-SP-OPT → SP-04`。这些顺序边既含产物依赖，也为共享源码/测试写集串行化；不是声称所有相邻卡存在算法上的前置关系。公开行为卡另依赖 DEP-SP-DOCS；SP-00 消费 DEP-SP-DATA 的可用性决策。无多 Agent 并发，发布者待实施授权后指定，任一时刻仅一个发布窗口。

Phase 0 基线：SP-00；Phase 1 正确性与 stat：SP-01..03；Phase 2 核心重复工作：SP-05..08；Phase 3 验收决策：SP-09；后续可选 SP-04。实现卡各自独立发布，禁止将 SP-09 当成替其它卡补做版本/验收的发布点。

## 任务总览

| 卡 | 优先级 | 选择 | Issue | Lifecycle / Acceptance |
|---|---|---|---|---|
| SP-00 冻结 status 性能基线与修正审计口径 | P1 | 必选验收前置 | [#639](https://github.com/libra-tools/libra/issues/639) | done / complete |
| SP-01 status 递归子树加载返回错误而非 panic | P1 | 必选正确性 | [#640](https://github.com/libra-tools/libra/issues/640) | done / complete |
| SP-02 restore 区分 decoded size 与对象加载内存成本 | P1 | 必选正确性 | [#641](https://github.com/libra-tools/libra/issues/641) | done / complete |
| SP-03 materialization 后安全写入真实 index stat | P1 | 本轮核心提速 | [#642](https://github.com/libra-tools/libra/issues/642) | done / complete |
| SP-04 单次 status 复用同一 index 快照 | P2 | 可选建议项（已实施） | [#643](https://github.com/libra-tools/libra/issues/643) | done / locally-accepted |
| SP-05 status 共享一次 HEAD tree 展开结果 | P2 | 本轮核心提速：第一梯队 | [#644](https://github.com/libra-tools/libra/issues/644) | done / complete |
| SP-06 对象读取复用请求级 storage scope | P2 | 本轮核心提速：第二梯队 | [#645](https://github.com/libra-tools/libra/issues/645) | done / complete |
| SP-07 pack index 整块 fanout 与二分查找 | P2 | 本轮核心提速：第一梯队 | [#646](https://github.com/libra-tools/libra/issues/646) | done / complete（EX-SP-07-CLOSE-CI-01；PR #937 已合并、最终 PR CI 全绿；独立发布延期） |
| SP-08 walk 级 ignore 上下文与 tracked 短路 | P2 | 本轮核心提速：第二梯队 | [#648](https://github.com/libra-tools/libra/issues/648) | done / complete（EX-SP-08-CLOSE-01；PR #1023 已合并、最终 PR CI 全绿、#648 已关闭；独立发布延期） |
| SP-09 核心优化复测、全量收口与可选项决策 | P2 | 必选验收收口 | [#647](https://github.com/libra-tools/libra/issues/647) | done / complete（EX-SP-09-CLOSE-01：本次审计记录交付；定向/评审/远端全量与原发布继承缺口待） |

## 任务卡

### Task SP-00: 冻结 status 性能基线与修正审计口径

**Task type:** audit

**Lifecycle / Acceptance:** done / complete

**Priority / Selection:** P1；必选验收前置

**Issue:** [#639](https://github.com/libra-tools/libra/issues/639)

**Description:** 建立可重放的性能与语义对照协议；纠正旧审计的过强结论，不把文档中的历史统计当作本轮实测。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** LIBRA_STATUS_PERFORMANCE_REVIEW.md:72；LIBRA_STATUS_PERFORMANCE_REVIEW_AUDIT.md:168,221,228；benchmark/run.sh；benchmark/README.md（基线 380c262，开工刷新锚点）。

**Acceptance criteria:**

- [x] 在本计划记录实际基线源码修订、Git/Libra 二进制标识、操作系统、测试数据形状与样本协议。

- [x] 记录默认/刷新索引 × 显示/不显示未跟踪文件 × 默认重命名/关闭重命名 × 机器可读 v1/v2 的 Git/Libra 对照命令矩阵。

- [x] 逐项修正审计中的 242/206 次发现混用、线程切换下界与零风险预热结论。

- [x] 记录每个已采样格子的输出、退出状态与索引不变量；缺失格子明确标未测。


**Verification:**

- [x] 人工核对：本计划基线表的每格均有准确命令、源码修订、样本数及 measured/not-run 状态。

- [x] 人工核对：两份报告的历史统计与本轮实测分栏，未访问的外部归档不标独立复算。


**Full-suite trigger:** N/A：纯文档 audit；按 EX-SP-00-AUDIT-01 独立验收，不执行版本/二进制发布 C 组

**Dependencies:** DEP-SP-DATA

**Deliverables:** 本计划正文与 plan-status.md；不产生新证据文件

**Implementation write set:** `docs/development/plan/plan-20261028-status-performance.md`, `docs/development/plan/plan-status.md`

**Release write set:** N/A

**Docs and compatibility impact:** N/A：仅规划/审计记录，不改变产品行为。

**Rollback mode:** revert

**Migration and rollback:** 无 schema 迁移；撤销本卡文档变更即可；远端 Issue 保留讨论历史，不自动删除。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** S

**Version increment:** N/A

**Release boundary:** no-release；本卡文档随 PR #652 独立合入上游 main，不等待 SP-01 发版

**C/D coverage from:** self（EX-SP-00-AUDIT-01）；自行通过文档、评审、fmt/Clippy 与 PR #652 最终 head 的 base/CodeQL 门，不继承 SP-01 发布。PR #652 最终 head `5e395e0` 的全部检查成功；2026-10-29T15:47:49Z 合并为 `d0578dbe6dd3d484521db4cf60daff736256dc59`，文档已进入上游 main。Issue #639 仍 open，状态关闭未同步。

**Granularity:** type=audit; axis=冻结 status 性能基线与修正审计口径; recovery=回退文档; complete=yes; self-contained=yes; AC=4/20; VER=2/20; landing=0; prod-files=0; scope=S; deps=DEP-SP-DATA; writeset=按实施顺序串行; release=no-release; split-from=N/A; exception=EX-SP-00-AUDIT-01

### Task SP-01: status 递归子树加载返回错误而非 panic

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete

**Priority / Selection:** P1；必选正确性

**Issue:** [#640](https://github.com/libra-tools/libra/issues/640)

**Description:** 为 status 的 HEAD 递归展开提供可失败的读取路径，缺失或损坏子树返回上下文错误，禁止退化为空树或 clean。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** src/utils/object_ext.rs:54,111；src/command/status.rs:1030-1039；src/command/status/scan.rs:1327；src/command/status/output.rs:1361（基线 380c262，开工刷新锚点）。

**Acceptance criteria:**

- [x] 缺失子树返回 LBR-REPO-002 而非 panic。

- [x] 损坏子树返回包含受影响 OID 的可操作错误。

- [x] human/JSON/porcelain 错误输出遵守现有格式与退出契约。

- [x] 合法含 gitlink 的 tree 不被当成缺失子树。

- [x] ER-06a：本仓库 EN/zh-CN status、COMPATIBILITY 与错误码文档同步并验收；网站按用户决定登记 DEFER-SP-DOCS-01，仍未执行，依 EX-SP-01-CLOSE-01 不计本次修复卡完成门。


**Verification:**

- [x] `cargo test --test command_test status_error_test::`

- [x] `cargo test --test command_test status_error_test::status_nested_tree_ -- --nocapture` — `(new)` 测试前缀；须非零命中。


**Full-suite trigger:** T-1：共享 tree 读取辅助逻辑

**Dependencies:** SP-00（已验收）；DEP-SP-DOCS 的网站交付按 EX-SP-01-CLOSE-01 转 DEFER-SP-DOCS-01，仍未执行、不阻塞本次修复卡收口

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/utils/object_ext.rs`, `src/command/status.rs`, `src/command/status/scan.rs`, `src/command/status/output.rs`, `tests/command/status_error_test.rs`, `docs/commands/status.md`, `docs/commands/zh-CN/status.md`, `COMPATIBILITY.md`, `docs/error-codes.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/status.en.md`

**Release write set:** Inherited

**Docs and compatibility impact:** `docs/commands/status.md`；`docs/commands/zh-CN/status.md`；`COMPATIBILITY.md`；`docs/error-codes.md`；`../libra-backend/apps/tanstack-app/content/docs/commands/status.en.md`。网站路径仍待核实，后续交付由 DEFER-SP-DOCS-01 跟踪；本仓库四份文档已验收。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** M

**Version increment:** patch（DEFER-SP-REL-01：后续独立发布时执行；本次修复卡收口不 bump）

**Release boundary:** independent（发布交付在 DEFER-SP-REL-01 单独跟踪；本次修复卡按 EX-SP-01-CLOSE-01 收口）

**C/D coverage from:** self（EX-SP-01-CLOSE-01 的修复/PR CI 完成口径）；本地 18 个不同用例、fmt/严格 Clippy 与本仓库文档检查通过；bb88db3 的 PR base/CodeQL 全绿，全量 nextest 10841 passed、23 skipped。后续 d9b5eee 的合并基线全量因已知上游架构守卫失败，按 EX-SP-01-UPSTREAM-CI-01 / #656 单独披露并获用户合并授权；不记作全绿。PR #655 已于 2026-10-30T01:23:41Z 合并为 `e4eb85061af79b4deff37e569265f1c6b82787d4`，Issue #640 已于 2026-10-30T01:23:43Z 关闭。发布构建/安装/tag/Release/CDN 等仍未执行，登记 DEFER-SP-REL-01，不称完整发布 C/D 通过。

**Granularity:** type=implementation; axis=status 递归子树加载返回错误而非 panic; recovery=前滚修复版; complete=yes; self-contained=yes; AC=4/8; VER=2/8; landing=3; prod-files=4; scope=M; deps=SP-00,DEP-SP-DOCS; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=EX-SP-01-CLOSE-01

### Task SP-02: restore 区分 decoded size 与对象加载内存成本

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete

**Priority / Selection:** P1；必选正确性

**Issue:** [#641](https://github.com/libra-tools/libra/issues/641)

**Description:** 补充语义明确的 decoded-size 查询用于 restore index size；保留原 object_size(s) 的保守加载预算语义，避免预览安全限额被削弱。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** src/command/restore.rs:737-770,1839；src/utils/storage/mod.rs:241,254；src/utils/storage/local.rs:640,1277；src/utils/storage/tiered.rs:202；src/utils/client_storage.rs:647；src/utils/storage/load_cost/loose.rs:109；src/utils/storage/load_cost/pack.rs:297,388（原始基线 380c262；2026-10-30 刷新至 main `e4eb85061af79b4deff37e569265f1c6b82787d4`）。

**Acceptance criteria:**

- [x] 普通与 OFS/REF delta 对象产生真实 decoded size。

- [x] 多层 delta 查询不把 peak_bytes 写入 index size。

- [x] 查询失败或缓存未命中的 fallback 保留原错误语义。

- [x] 原有 preview load-cost 限额仍能拒绝超预算重建。

- [x] staged-only 不读取工作区 stat 来伪造 clean。

- [x] ER-06a：本仓库 `docs/commands/restore.md` 与 `docs/commands/zh-CN/restore.md` 已同步并验收；网站 `../libra-backend` 未挂载，登记 DEFER-SP-DOCS-02，仍未执行，依 EX-SP-02-CLOSE-01 不计本次修复卡收口门。


**Verification:**

- [x] `cargo test --lib utils::storage::`

- [x] `cargo test --test command_test restore_test::`

- [x] `cargo test --test command_test restore_test::restore_delta_index_size_ -- --nocapture` — `(new)` 测试前缀；须非零命中。


**Full-suite trigger:** T-1：共享存储接口及预算逻辑

**Dependencies:** SP-01（已验收合并 `e4eb850`）；DEP-SP-DOCS 的网站交付按 EX-SP-02-CLOSE-01 转 DEFER-SP-DOCS-02，仍未执行、不阻塞本次修复卡收口

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/command/restore.rs`, `src/utils/client_storage.rs`, `src/utils/storage/mod.rs`, `src/utils/storage/local.rs`, `src/utils/storage/tiered.rs`, `src/utils/storage/load_cost/mod.rs`, `src/utils/storage/load_cost/loose.rs`, `src/utils/storage/load_cost/pack.rs`, `tests/command/restore_test.rs`, `docs/commands/restore.md`, `docs/commands/zh-CN/restore.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/restore.en.md`

**Release write set:** Inherited

**Docs and compatibility impact:** `docs/commands/restore.md`；`docs/commands/zh-CN/restore.md`；`../libra-backend/apps/tanstack-app/content/docs/commands/restore.en.md`。本仓库 EN/zh-CN 两份文档已同步并验收；网站路径待核实，后续交付由 DEFER-SP-DOCS-02 跟踪。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** M

**Version increment:** patch（DEFER-SP-REL-02：后续独立发布时执行；本次按用户“版本不变”指令保持 `0.30.101` 不 bump）

**Release boundary:** independent（发布交付在 DEFER-SP-REL-02 单独跟踪；本次修复卡按 EX-SP-02-CLOSE-01 收口）

**C/D coverage from:** self（EX-SP-02-CLOSE-01 本仓修复收口口径）；本仓库单元/集成/守卫（`utils::storage::` 84/84、`storage_config_hold` 11/11、`command::restore::tests::` 9/9、`restore_test::` 50/50、新增 `restore_delta_index_size_` 4/4、`compat_serial_registry` 26/26、两项生产 unwrap 守卫各 1/1）与 `cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings` 均通过（上游依赖 `block v0.1.6` future-incompat 提示保留）；本机 16 GiB 内存硬门槛下 T-1 全量 nextest 为 not-run。PR CI（base.yml/CodeQL）随本次推送建 PR 触发，不在提交前预称远端全绿；网站与独立版本发布分别登记 DEFER-SP-DOCS-02 / DEFER-SP-REL-02，均未执行，不称完整发布 C/D 通过。

**Granularity:** type=implementation; axis=restore 区分 decoded size 与对象加载内存成本; recovery=前滚修复版; complete=yes; self-contained=yes; AC=5/8; VER=3/8; landing=4; prod-files=8; scope=M; deps=SP-01,DEP-SP-DOCS; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=EX-SP-02-CLOSE-01

### Task SP-03: materialization 后安全写入真实 index stat

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete（最终 PR head CI 全绿并按 EX-SP-03-CLOSE-01 收口；网站与独立发布仍按延期/未执行跟踪）

**Priority / Selection:** P1；本轮核心提速

**Issue:** [#642](https://github.com/libra-tools/libra/issues/642)

**Description:** 仅在实际写入 worktree 并更新 index 的受控路径建立可信 stat 缓存，减少 fresh clone 的无效 hash；不把 staged-only index 与工作区内容混为一谈。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** PR #661 最终 head `dbd21ed8eaf6d0eaf42239ad1f928e60e663d32a` 的 base run `41227810790` 与 CodeQL run `41227810789` 全部适用检查 SUCCESS；PR 已于 2026-10-31T19:37:49Z 合并为 `b1b9c32259d5e2d972521e1cc30129e5319488d2`。源码 manifest 与两轮完整矩阵见下。

**Acceptance criteria:**

- [x] worktree+staged 落盘后普通文件 size/stat 与可靠文件快照一致。

- [x] staged-only 后的未暂存修改仍能被 status 检出。

- [x] hash/写入期间的并发修改不能形成错误 clean 缓存；发布后/匹配 hash 后两个确定性窗口及真实 status 均通过。

- [x] racy-clean 文件仍触发必要的内容校验。

- [x] LFS smudge 后 index size 使用实际工作区长度。

- [x] symlink 使用 no-follow 元数据语义。

- [x] 既有 mode 与 flags 的合法语义保持不变；不处理 CE_VALID 策略。

- [x] ER-06a：本仓库四份 clone/restore 文档已随 PR #661 同步并验收；网站交付按 DEFER-SP-DOCS-03 保留且不计完成，本卡按 EX-SP-03-CLOSE-01 收口（全局必需门，不计入特有 AC）。


**合并集成后当前验收摘要（2026-10-31 02:23:54 UTC；本节取代下方原候选历史摘要）：**

- PR #661首个head bb8e2c3与主线的唯一文本冲突为SRC_SERIAL_REGISTRY追加行；已完整保留双方登记，合入上游98aa6be6da28646effbc2879959805c0b326547c，继承其Storage/Tree Result传播，不回退上游错误处理。版本随主线0.30.118，SP-03没有额外bump。当前修复diff仍为同一stat信任/失效轴与原13个文件，非引入其它业务改动。
- 合并后实测：stat_diff2/2、restore lib12/12、restore58/58、clone43/43、worktree65/65、isolation119/119、doctor13/13、checkpoint3/3、bridge VCS8/8、bridge checkpoint3/3、registry26/26；三个racy过滤各1/1，均0failed/0ignored。fmt、严格全特性Clippy、cargo check及候选/主线同profile nightly release均exit0。nightly Cargo的manual_readme/redundant_homepage两条主线清单提示保留；Clippy没有因而放宽-D warnings。
- 新候选binary SHA256 `557625f321697abd9f98a085aedb25a1670b8afc8ed44c1c9359e19e4d408808`，主线父binary `c6561f91e1e4929ea8c72e3dcd8269720c07c8978896120610114aa2c07c160a`；Git `6210287b8021b25eea03b1866f8bbb775c02ac1185f0d69f2a70c01e73b1ab9c`。直接对照基线为98aa6be，而非旧bbfb4ef。生产源码manifest `8185f969254e2550eab24b1ec01015dbe8d9313f129e3803f256278c8fe2de58`，采样前后源码及三工具binary不变，独立核验时仍匹配当前源码。
- 严格SP-00完整16格、fixture d0a5c28、2125路径，每边每格5预热+20正式；共1200次调用、960正式样本，ABC/CBA逐对交替、新CLI/热页面缓存。所有exit0、stderr空、各工具原始输出稳定、index SHA不变；跨工具/索引规范化记录一致，独立重算median及nearest-rank p95通过。
- 默认索引8格倍率下降30.03%–51.86%；refreshed8格倍率下降范围-4.15%至1.56%，不将小幅波动包装成确定收益。clone成本仍不列验收阻断。完整结果如下。
- 原始临时证据 `/tmp/libra-sp03-full-matrix-fvrq4x63`；result.json SHA256 `7437da264ecc103b35fad52fc0afc3f0c826d75ebaacac5625a38b04f2de4c91`，samples.jsonl `a46838f6c1f702ebb0626054b3e053b5bf22b4dacff2c33757d8d894327b82e6`，sampler `9d9795644de7cb438c762e61c929968eb0a76fcc40b282e0a578378353e6c6ef`。主线ZIP `c48df74e925ce3804e6f938594eb3dc3c8ebb7236e580607e7c400ab5e9c9d03`，校验/构建日志 `/tmp/libra-sp03-merged-final-7dovzozl`。关键计数、hash及完整表已入本计划，临时文件不承诺永久保存。
- 本地 nextest 历史仍为 not-run（16 GiB 及两份 env 缺失）；最终 PR head `dbd21ed8` 的 base run `41227810790`（含 compat-offline-core 全量门）与 CodeQL run `41227810789` 全部适用检查 SUCCESS，满足 EX-SP-03-CLOSE-01。PR #661 已于 2026-10-31T19:37:49Z 合并为 `b1b9c32259d5e2d972521e1cc30129e5319488d2`；现按用户收口指令登记 done/complete。网站与独立发布仍未执行，不计完成。

| 索引 | 未跟踪 | 重命名 | 输出 | Git median/p95 ms | 父版本 median/p95 ms | 候选 median/p95 ms | 父/Git | 候选/Git | 倍率下降 | 候选更快配对数 |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| default | no | default | v1 | 11.297/12.512 | 650.894/664.990 | 369.545/381.692 | 57.615× | 32.711× | 43.23% | 20/20 |
| default | no | default | v2 | 11.362/12.329 | 748.948/762.897 | 463.892/475.187 | 65.918× | 40.829× | 38.06% | 20/20 |
| default | no | no-renames | v1 | 10.926/12.383 | 551.115/567.697 | 265.319/277.440 | 50.442× | 24.284× | 51.86% | 20/20 |
| default | no | no-renames | v2 | 11.059/12.016 | 649.618/662.361 | 368.440/376.707 | 58.744× | 33.317× | 43.28% | 20/20 |
| default | normal | default | v1 | 17.152/17.857 | 876.176/892.002 | 585.053/599.109 | 51.084× | 34.111× | 33.23% | 20/20 |
| default | normal | default | v2 | 16.186/18.425 | 976.619/986.463 | 683.292/698.963 | 60.336× | 42.214× | 30.03% | 20/20 |
| default | normal | no-renames | v1 | 16.073/17.347 | 777.079/784.921 | 487.279/504.275 | 48.348× | 30.317× | 37.29% | 20/20 |
| default | normal | no-renames | v2 | 16.567/17.821 | 876.482/898.635 | 585.854/596.900 | 52.906× | 35.363× | 33.16% | 20/20 |
| refreshed | no | default | v1 | 11.231/12.690 | 386.322/499.812 | 383.827/400.224 | 34.397× | 34.175× | 0.65% | 14/20 |
| refreshed | no | default | v2 | 12.345/13.800 | 544.560/588.749 | 567.134/588.605 | 44.110× | 45.939× | -4.15% | 6/20 |
| refreshed | no | no-renames | v1 | 12.729/14.525 | 350.730/373.490 | 346.665/365.395 | 27.553× | 27.233× | 1.16% | 11/20 |
| refreshed | no | no-renames | v2 | 13.334/14.221 | 492.118/527.165 | 484.445/493.261 | 36.907× | 36.332× | 1.56% | 18/20 |
| refreshed | normal | default | v1 | 20.319/30.404 | 783.379/848.559 | 784.063/1108.152 | 38.554× | 38.588× | -0.09% | 8/20 |
| refreshed | normal | default | v2 | 22.071/29.787 | 947.019/1331.211 | 941.310/1374.843 | 42.908× | 42.650× | 0.60% | 11/20 |
| refreshed | normal | no-renames | v1 | 21.175/27.448 | 688.210/734.506 | 690.657/775.251 | 32.500× | 32.616× | -0.36% | 9/20 |
| refreshed | normal | no-renames | v2 | 23.152/51.988 | 926.091/1047.449 | 937.693/1175.663 | 40.001× | 40.502× | -1.25% | 7/20 |

**完整16格复测（同一源码/二进制/原夹具，不重置index）：** 首轮后半段三工具的绝对耗时与p95同时升高，refreshed/no/default/v2中位数观察到慢4.15%、6/20配对更快，因此追加完整16格复测，而非只挑该格或只挑有利结果。原夹具的六份index SHA与首轮一致，HEAD仍为d0a5c28；每格重新5预热+20正式，完整1200调用/960正式样本。复测的源码、三二进制、全部输出记录与首轮一致，index仍未改变，两轮都独立重算median/p95通过。

复测默认8格下降29.87%–51.74%，每格20/20更快；refreshed8格下降范围-0.48%至0.80%。首轮慢4.15%的同格复测为快0.08%、10/20配对更快，未稳定复现；不能据此证明任何环境下绝无回归。当前证据支持default收益稳定，refreshed没有可复现的一致收益/回归，保留不确定性。两轮分别报告，未筛除首轮，不把它们混为一轮n=20。

复测临时证据 `/tmp/libra-sp03-matrix-replication-atk55x1v`：result.json SHA256 `760ef3f2b911ba30f664ac7468fb3b1e8d47d6f5a0aeb602e618f4509f026575`、samples.jsonl `20597e8573948259058c204fb8986a1b4d64dbee60be5d9e5c7839a3aa25171d`、replicator `049d094a226c810851817fcebd8583d971965bdd1099c776e181a84463e380ae`。合计2400调用/1920正式样本，每轮完整16格。

| 索引 | 未跟踪 | 重命名 | 输出 | Git median/p95 ms | 父版本 median/p95 ms | 候选 median/p95 ms | 父/Git | 候选/Git | 倍率下降 | 候选更快配对数 |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| default | no | default | v1 | 11.371/11.710 | 650.234/663.544 | 365.574/372.950 | 57.185× | 32.151× | 43.78% | 20/20 |
| default | no | default | v2 | 10.881/11.515 | 743.553/758.481 | 460.026/474.177 | 68.337× | 42.279× | 38.13% | 20/20 |
| default | no | no-renames | v1 | 10.683/11.497 | 549.422/567.875 | 265.141/275.076 | 51.429× | 24.819× | 51.74% | 20/20 |
| default | no | no-renames | v2 | 10.746/11.728 | 645.425/649.342 | 364.882/371.789 | 60.061× | 33.955× | 43.47% | 20/20 |
| default | normal | default | v1 | 16.411/17.536 | 869.398/891.529 | 580.111/594.469 | 52.975× | 35.348× | 33.27% | 20/20 |
| default | normal | default | v2 | 16.177/16.952 | 963.610/974.307 | 675.824/685.283 | 59.565× | 41.776× | 29.87% | 20/20 |
| default | normal | no-renames | v1 | 16.329/18.559 | 771.424/790.861 | 482.178/495.529 | 47.242× | 29.529× | 37.50% | 20/20 |
| default | normal | no-renames | v2 | 16.268/18.578 | 865.629/882.641 | 577.733/590.409 | 53.211× | 35.514× | 33.26% | 20/20 |
| refreshed | no | default | v1 | 10.982/12.146 | 365.711/380.775 | 366.988/395.135 | 33.302× | 33.419× | -0.35% | 8/20 |
| refreshed | no | default | v2 | 10.900/11.608 | 461.520/469.972 | 461.160/477.557 | 42.341× | 42.308× | 0.08% | 10/20 |
| refreshed | no | no-renames | v1 | 10.831/12.117 | 266.753/277.944 | 266.220/276.247 | 24.629× | 24.580× | 0.20% | 11/20 |
| refreshed | no | no-renames | v2 | 11.450/12.969 | 364.197/376.219 | 364.444/375.310 | 31.808× | 31.829× | -0.07% | 9/20 |
| refreshed | normal | default | v1 | 15.961/17.897 | 576.496/589.612 | 578.669/596.519 | 36.119× | 36.255× | -0.38% | 8/20 |
| refreshed | normal | default | v2 | 15.805/16.131 | 672.646/685.118 | 672.934/688.708 | 42.560× | 42.578× | -0.04% | 12/20 |
| refreshed | normal | no-renames | v1 | 15.894/18.271 | 479.152/492.352 | 481.458/501.678 | 30.147× | 30.292× | -0.48% | 8/20 |
| refreshed | normal | no-renames | v2 | 16.016/18.002 | 578.983/603.962 | 574.359/592.854 | 36.149× | 35.861× | 0.80% | 12/20 |

**Verification:**

执行回执共19行已取得、1行全量未运行；其中racy一行含3条独立命令。G-03按下方逐项分类保守计为15个本卡指定验证门，超过implementation上限8；用户现按EX-SP-03-VER-01批准本卡数量例外。19/20不再用于粒度字段，也不通过合并命令隐藏独立门。

- [x] `cargo test --lib utils::stat_diff::tests::` — 2 passed；任一零时间戳均禁止stat信任。

- [x] `cargo test --lib command::restore::tests::` — 12 passed。

- [x] `cargo test --test command_test restore_test::` — 58 passed。

- [x] `cargo test --test command_test clone_test::` — 43 passed。

- [x] `restore_stat_snapshot_`八项 — 包含于合并后restore58项中，未额外重复运行该过滤命令。

- [x] `cargo test --test command_test worktree_test::` — 65 passed。

- [x] `cargo test --test command_test worktree_isolation_test::` — 119 passed。

- [x] `cargo test --test command_test worktree_doctor_test::` — 13 passed。

- [x] `cargo test --test command_test agent_checkpoint_test::` — 3 passed。

- [x] `cargo test --test agent_bridge_vcs_test` — 8 passed。

- [x] `cargo test --test agent_bridge_checkpoint_test` — 3 passed。

- [x] `racy_edit_between_read_and_stat_smudges_the_entry / stat_short_circuit_rehashes_racy_files / racily_clean_entry_is_content_compared_not_trusted` — 两项 lib 与一项 command_test 各 1 passed。

- [x] `cargo test --test compat_serial_registry` — 26 passed。

- [x] `cargo check --locked --bin libra` — exit 0。

- [x] `cargo +nightly fmt --all --check` — exit 0。

- [x] `cargo clippy --all-targets --all-features -- -D warnings` — exit 0；既有 block v0.1.6 future-incompat 提示保留。

- [x] `cargo +nightly build --release --locked --bin libra` — candidate 与直接父版本均 exit 0；同一工具链/profile。

- [x] `SP-00 完整三边矩阵` — 16 格 / 1200 调用 / 960 正式样本；独立核验通过。

- [x] `临时源码副本的仓库发现调用计数` — 历史 f42 实现：父15334→候选13211，三次一致；根路径复用实现未再变动，此计数不计作最终候选重新插桩或release耗时证据。

- [x] T-1 全量门：最终 PR head `dbd21ed8` 的 base run `41227810790` / `compat-offline-core` SUCCESS，满足 EX-SP-03-CLOSE-01；本机 nextest 历史仍 not-run（16 GiB <32 GiB 且两份 env 缺失），不以 focused 或旧 CI 冒充本机全量。

**Full-suite trigger:** T-1: restore 物化/index helper 被 clone、worktree 和 agent bridge 共用。

**Dependencies:** SP-02（已完成）；DEP-SP-DOCS 暂由用户批准延后，登记为 DEFER-SP-DOCS-03；网站文档同步、验证与部署未执行且不计完成。

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/command/restore.rs`, `src/utils/stat_diff.rs`, `tests/command/restore_test.rs`, `tests/command/clone_test.rs`, `tests/command/worktree_test.rs`, `tests/agent_bridge_vcs_test.rs`, `tests/SRC_SERIAL_REGISTRY.tsv`, `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, `docs/commands/restore.md`, `docs/commands/zh-CN/restore.md`；协调文件为本计划与 `plan-status.md`；网站原写集仍由 DEFER-SP-DOCS-03 跟踪。

**Release write set:** Inherited

**Docs and compatibility impact:** `docs/commands/clone.md`；`docs/commands/zh-CN/clone.md`；`docs/commands/restore.md`；`docs/commands/zh-CN/restore.md`；`../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`；`../libra-backend/apps/tanstack-app/content/docs/commands/restore.en.md`。网站候选路径待 DEP-SP-DOCS 核实。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 性能验收严格针对 SP-00 完整 16 场景；报告中位数、p95、Git 倍率与工作量；语义退化即失败，噪声内变化记不确定。clone 增加耗时为预期缓存建立成本，不作为性能验收阻断项。

**Estimated scope:** M

**Version increment:** patch

**Release boundary:** independent

**C/D coverage from:** self；本仓库定向、静态、release 构建、SP-00 三边矩阵及最终 PR head 全量 CI/CodeQL 均已验证，PR #661 已合并；网站门 DEFER-SP-DOCS-03 与独立发布仍未执行，不影响本次按 EX-SP-03-CLOSE-01 收口。

**原候选历史验收摘要（ee598 / bb8e2c3，合并前；当前以本卡合并集成后摘要为准）：**

- 最终源码生产写集为 restore.rs 与 stat_diff.rs。发布后内容复核、最终stat复核、干净路径不误报 restored_files、无skip-worktree的clean→dirty、可信路径跳过fallback blob、旧API传递快照及每pass复用workdir均已实现并定向验证。
- 非Unix缺少可靠ctime证据时保守smudge；任一零时间戳不能授权stat短路；LFS epoch路径保留实际32768字节而非pointer的130字节。后两项均有实际RED→GREEN。没有原生Windows执行环境，不能据此宣称Windows原生测试通过。未改变CE_VALID或生产签名默认。
- 最新定向/静态流水14741通过：stat_diff2、restore lib12、restore58、clone43、racy各1、fmt、严格全特性Clippy。最终源码另重验worktree65、isolation119、doctor13、agent checkpoint3、bridge VCS8/checkpoint3、registry26与cargo check，均通过。stat前缀8项包含在restore58项中。全量nextest未运行，网站仍延期，整卡保持in-progress；未提交/推送/发布。
- 最终release candidate `ee59861c2e557ebf0f478ad27ca2df3a808f442299d2ec1661783ee127095cd5`；直接父提交 `bbfb4ef5460da91bddb415c55a9a832bb9701104`（含SP-02），父binary `8675f71605d05a86c65cc1607aa1ae3e91a84453c9ba18d8bfc41bc95718660a`；Git 2.56.0 binary `6210287b8021b25eea03b1866f8bbb775c02ac1185f0d69f2a70c01e73b1ab9c`；相同nightly release工具链/profile。三者采样前后SHA及生产源码manifest均不变。
- 严格沿用SP-00公开fixture `d0a5c28a6b236421c14a38339b592fe37137585e`、2125 tracked paths及完整16格；每工具每格5预热+20正式，新CLI进程/热页面缓存；Git/候选/父及反序交替。1200调用/960正式样本，退出0、stderr空、输出稳定及index SHA不变；独立重算median/nearest-rank p95，并检查输出hash、跨工具/索引规范化语义与当前源码manifest，全部通过。夹具准备及clone不计入status计时，两个既有PowerShell EOL例外保留。
- 默认索引8格：耗时与对Git倍率均下降29.50%–51.68%，每格20/20配对更快；refreshed8格倍率下降在-0.66%至+0.64%，视为约持平，不宣称明确收益。不能将SP-00历史版本到当前全部差异归因于SP-03。clone增加为预期成本，不设clone+首次status阻断门。
- 最终证据 `/tmp/libra-sp03-full-matrix-010cyo8g`：samples.jsonl SHA256 `8e1ec2bfe67c76d2c208bf0eee98cc661aa4c44caa6bfd5213339a93193cebb0`；result.json SHA256 `6961a4fda26ff92a2be0b58703238c14af05397b9831e1264e8584203bfe6dda`；sampler SHA256 `b953f6adf904c756cb3af425f850b5b84ed0a8596fa07b122a438fcc3fdbceca`。调用方复验日志位于 `/tmp/libra-sp03-zero-final-81ogrkt1/recheck-*.log`。临时产物不承诺永久保留，完整矩阵在下表登记。

| 索引 | 未跟踪 | 重命名 | 输出 | Git median/p95 ms | 父版本 median/p95 ms | 候选 median/p95 ms | 父/Git | 候选/Git | 倍率下降 | 候选更快配对数 |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| default | no | default | v1 | 12.334/14.032 | 650.670/658.958 | 372.329/379.741 | 52.753× | 30.187× | 42.78% | 20/20 |
| default | no | default | v2 | 12.365/14.056 | 747.231/758.495 | 462.623/471.189 | 60.432× | 37.415× | 38.09% | 20/20 |
| default | no | no-renames | v1 | 12.790/13.797 | 550.751/565.763 | 266.120/279.669 | 43.060× | 20.806× | 51.68% | 20/20 |
| default | no | no-renames | v2 | 12.396/13.657 | 645.454/659.471 | 371.954/382.693 | 52.072× | 30.007× | 42.37% | 20/20 |
| default | normal | default | v1 | 17.513/20.164 | 868.413/878.435 | 583.508/591.651 | 49.586× | 33.318× | 32.81% | 20/20 |
| default | normal | default | v2 | 17.640/20.484 | 966.963/987.128 | 681.704/694.866 | 54.818× | 38.646× | 29.50% | 20/20 |
| default | normal | no-renames | v1 | 17.960/20.304 | 774.241/792.003 | 485.093/505.061 | 43.109× | 27.009× | 37.35% | 20/20 |
| default | normal | no-renames | v2 | 18.520/19.333 | 865.871/881.726 | 584.262/596.316 | 46.754× | 31.548× | 32.52% | 20/20 |
| refreshed | no | default | v1 | 12.698/14.091 | 366.291/380.368 | 368.643/384.494 | 28.847× | 29.032× | -0.64% | 7/20 |
| refreshed | no | default | v2 | 12.320/13.925 | 462.421/469.415 | 460.389/470.576 | 37.534× | 37.369× | 0.44% | 12/20 |
| refreshed | no | no-renames | v1 | 13.722/14.569 | 265.758/268.931 | 266.490/275.628 | 19.368× | 19.421× | -0.28% | 10/20 |
| refreshed | no | no-renames | v2 | 12.789/14.809 | 364.335/374.091 | 363.703/372.997 | 28.488× | 28.438× | 0.17% | 10/20 |
| refreshed | normal | default | v1 | 17.166/19.053 | 582.166/679.988 | 578.430/589.085 | 33.915× | 33.697× | 0.64% | 13/20 |
| refreshed | normal | default | v2 | 17.324/19.184 | 669.526/684.007 | 673.960/731.263 | 38.646× | 38.902× | -0.66% | 7/20 |
| refreshed | normal | no-renames | v1 | 17.030/19.154 | 472.158/482.204 | 472.915/488.959 | 27.725× | 27.770× | -0.16% | 8/20 |
| refreshed | normal | no-renames | v2 | 16.980/18.109 | 568.269/577.446 | 567.667/581.885 | 33.467× | 33.432× | 0.11% | 9/20 |

**EX-SP-03-PERF-01 对比协议：** 用户于 2026-10-30 要求本卡验收前加入对比测试。以 SP-00 同一公开仓库提交 `d0a5c28a6b236421c14a38339b592fe37137585e`（2,125 tracked paths）构造固定的本地 Libra source fixture；比较基线 `main` 与本卡最终候选的相同 release toolchain / build profile。每边 5 次预热 + 20 次正式样本，按配对交替顺序，每次均克隆到全新目标目录；clone、首次 status、两者合计分别计时。夹具准备、build 与校验不计入命令耗时；确认每边所有 status 都为空输出且 exit 0，tracked path 集相同，并且每次 status 前后 index hash 不变；另外记录样本环境、fixture 文件数、退出码、hash 与 size/stat trust 覆盖数。报告中位数与 p95；只对状态命令的前后差异解释 SP-03 效果，同时披露 clone 成本及总耗时，不将成本转移包装为总收益。

**EX-SP-03-PERF-01 实测（2026-10-30）：** macOS 27.0.1（26A434），Apple M1 arm64，16 GiB RAM；`rustc 1.100.0-nightly (574ff7d98 2026-09-14)`，`--release --locked`。基线 `main` commit `bbfb4ef5460da91bddb415c55a9a832bb9701104`，binary SHA-256 `39d0fa9ea09a4ad6d32c8d9f4750e0dc00918fdcaa3eee77b38169c8972aec99`；候选 binary SHA-256 `1178520d08b85e41e8b7d5f83f61d413adc77b10790b891553697880b360fdf3`。fixture HEAD `80147b265ada48ff75825eef815935aa073e765a`，来自要求的 SP-00 fixture commit；2,125 entries，未包含 LFS pointer 文件。每边 warmup=5、正式 n=20，AB/BA 逐对交替：

| 指标 | main median / p95 (ms) | SP-03 median / p95 (ms) | 中位数变化 |
|---|---:|---:|---:|
| clone | 4,916.769 / 5,138.167 | 5,471.021 / 5,664.479 | +11.27% |
| 首次 status | 802.446 / 820.868 | 512.197 / 540.674 | -36.17% |
| clone + 首次 status | 5,722.835 / 5,927.623 | 5,984.622 / 6,180.898 | +4.57% |

逐对 median delta：clone +504.304 ms（候选 19/20 对较慢），status -286.649 ms（候选 20/20 对较快），合计 +228.177 ms（候选 18/20 对较慢）。所有 status 均 exit 0、空 stdout（SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`）；两边各 20/20 次 index hash 稳定，path 集均为 2,125；main 初始有效 stat 0/2,125，候选 2,125/2,125。结论：首次 status 明显变快，但 clone 成本增长后，本夹具的端到端中位耗时慢 4.57%；不宣称整体性能收益。该对比验收项指验证协议已完成，不代表总耗时无回归；网站文档门仍延后，整卡保持 in-progress。

**Granularity:** type=implementation; axis=materialization 后安全写入真实 index stat; recovery=前滚修复版; complete=yes; self-contained=yes; AC=7/8; VER=15/8@EX-SP-03-VER-01; landing=2; prod-files=2; scope=M; deps=SP-02,DEFER-SP-DOCS-03; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=EX-SP-03-DOCS-01,EX-SP-03-PERF-01,EX-SP-03-VER-01,EX-SP-03-CLOSE-01

**三模型整改启动（2026-10-30 17:53:44 UTC）：** 用户授权完成当前 TODO；继续在 codex/SP-03，保留原有 9 文件修改。SP-02 #641 已核为 CLOSED；#642 OPEN，远端旧 pending 正文待同步。此前 AC/VER 数字为整改前历史结果，不代表当前候选通过。性能验收仅针对 SP-00 完整 16 场景，clone 耗时增加为预期成本，不列阻断项。新 clean-combined CLI 回归已实际 RED（1 failed，输出 Updated 1 path(s) from HEAD）；已分离内部 stat 刷新和用户可见恢复列表，GREEN 与普通无 skip-worktree 场景验证进行中。剩余：并发测试及安全修复、延迟 fallback size、旧 API 快照传递、workdir 复用、双语文档、相关 focused/fmt/clippy、全量门、父版本/Git 完整矩阵、Issue/状态汇总。网站继续 DEFER-SP-DOCS-03，不计完成。本轮不提交、推送或发布。

**整改定向验证（2026-10-30 17:54:01 UTC）：** clean-combined 回归 RED 1 failed → GREEN 1 passed；`cargo test --test command_test restore_stat_snapshot_ -- --nocapture` 实际 6 passed/0 failed/0 ignored（含新增 clean CLI/JSON 与无 skip-worktree clean→dirty）。已执行格式化，最终 fmt check 待本轮回执；严格 Clippy、其余 affected suites、并发修复及修复后矩阵均未完成。

**并发整改（2026-10-30 17:58:53 UTC）：** 新增 cfg(test) 同步点及 `command::restore::tests::restore_races_do_not_certify_modified_content_as_clean`，覆盖 publication 后等长原位修改并保留 mtime、已有匹配文件 hash 后修改两个窗口，并检查最终 index stat 及真实 status 输出。第一轮 fixture vault 签名失败不算目标 RED；fixture 显式禁签后实际 RED 1 failed：published 分支错误保留非零 mtime。生产修复在 publication 后重新读取内容 hash，返回读取前 metadata 供最终 verified_index_entry 检查。EN/zh-CN clone/restore 文档同步。GREEN、serial registry 守卫运行中，不计通过。新 serial 注解已登记 registry 并重生 nextest 配置；未启动 nextest。

**并发 GREEN 回执（2026-10-30 18:01:20 UTC）：** `RUST_BACKTRACE=0 cargo test --lib restore_races_do_not_certify_modified_content_as_clean -- --nocapture` 实际 1 passed/0 failed/0 ignored，单例内部两个同步窗口均执行，均检查 smudged index 及真实 status 输出。`cargo +nightly fmt --all --check` exit 0。serial registry target 已进入 26 项运行，终态未取得；不提前计通过。其余 TODO 继续待办，未复用修复前性能矩阵作最终验收。

**registry 修正（2026-10-30 18:02:27 UTC）：** 守卫首轮实际 25 passed/1 failed，唯一失败是新增 src 单测误填 tests/SERIAL_REGISTRY.tsv 的 dangling row。已移至 tests/SRC_SERIAL_REGISTRY.tsv（lane:cwd+env），按生成器重生配置；未改 classifier 或断言。重跑进程进行中，终态待验。

**registry GREEN（2026-10-30 18:03:11 UTC）：** 修正后 `RUST_BACKTRACE=0 cargo test --test compat_serial_registry` 实际 26 passed/0 failed/0 ignored。并发新回归 1/1、fmt check exit0 均为本轮实测；剩余 size/API/workdir、相关套件/Clippy/全量与最终完整矩阵未完成。

**重复读取整改（2026-10-30 18:09:22 UTC）：** 新回归 restore_trusted_stat_does_not_load_fallback_blob 实际 RED（多余 blob load）→ GREEN 1/1。实现先建立 verified_entries，可信路径跳过 decoded-size 查询；仅其余实际更新路径批量预取，失败按旧语义回退，staged-only 仍用 decoded size；保留未变化 gitlink 原 stat。index workdir 单次解析。旧 API 新回归 restore_legacy_api_reuses_published_snapshot 实际 RED（丢弃快照导致 fallback hash）；已传递 snapshots，并缓存 worktree pass 根路径，lib restore 全组验证运行中，尚未计 GREEN。新增测试登记 SRC_SERIAL_REGISTRY；不修改 classifier。

**restore lib 整组 GREEN（2026-10-30 18:11:12 UTC）：** `RUST_BACKTRACE=0 cargo test --lib command::restore::tests:: -- --nocapture` 实际 12 passed/0 failed/0 ignored，包含 3 个新增整改单测（两个竞态窗口、跳过无效 fallback blob、旧 API 复用发布快照）及原有显式目的地/size/error 守卫。旧 API 单独 RED 1 failed 后由整组确认 GREEN。命令 restore/clone/worktree 和 agent_bridge_vcs 定向验证进程已启动，终态待；最终矩阵、严格 Clippy、全量与网站门仍未完成。

**命令组回执（2026-10-30 18:15:00 UTC）：** restore 56/56、clone 43/43 实际通过。worktree 首轮 60 passed/5 failed，backtrace=0 复跑确认五项均在 fixture 初始 commit 因 vault 无 unseal key 失败，未到 restore；只修改 tests/command/worktree_test.rs 的本地 exec_commit helper，加 --no-gpg-sign，未改生产签名或断言。65 项重跑运行中。原串行进程因 worktree 失败终止，未执行 bridge；另启动 bridge_vcs/checkpoint 两 target，终态待。此处扩写集仅 worktree fixture helper。实际宿主 17179869184 bytes（16 GiB），memory free 68%，禁止 nextest；.env.test/.env.live-test、../libra-backend 和 Claude CLI 当前均不可用；不声称全量或网站验收完成。

**worktree GREEN（2026-10-30 18:15:25 UTC）：** 局部 fixture 禁签后 `RUST_BACKTRACE=0 cargo test --test command_test worktree_test::` 实际 65 passed/0 failed/0 ignored，含五个先前前置失败的分支，不再因宿主 vault 条件阻止 restore 断言。restore lib 12/12、命令 restore 56/56、clone 43/43 均保留。bridge_vcs/checkpoint 两 target 仍在运行（exec session 59046），未重启或提前记通过。

**bridge 与静态门进度（2026-10-30 18:16:37 UTC）：** checkpoint target 3/3 PASS；vcs target 首轮 0/8，全部 fixture commit vault 前置失败。局部 fixture commit 禁签后 7/8 PASS，唯一剩余为被测 commit.create 同样缺 unseal key；该 target 不测签名，现将其 repo_with_initial_commit 的临时仓库 commit.gpgSign=false，保留 VCS 全部断言及生产默认，重跑 session 3253。扩写集 tests/agent_bridge_vcs_test.rs 仅 fixture 设置。严格全特性 Clippy session 51316 在跑；因 fixture 后续调整，最终候选还需确认静态输入一致性。上述过程不记全绿。

**补充验证（2026-10-30 18:22:33 UTC）：** bridge VCS fixture 的临时仓库 commit.gpgSign=false 后 8/8 PASS（保留所有 VCS 断言，不改生产默认）；bridge checkpoint 3/3、agent_checkpoint_test 3/3、worktree_isolation_test 119/119 均实际通过。严格全特性 Clippy exit0，既有 block v0.1.6 future-incompat 提示保留；最终静态输入复核待末次 fmt/clippy。父提交 bbfb4ef 导出 TAR 因现有长路径限制失败，部分 TAR 不用；ZIP 完整导出/安全解包成功且无 symlink，父基线源码不含 SP-03 未提交变更。修复后 candidate release build 与新增 serial 守卫仍在运行，不提前计通过。

**final-source registry（2026-10-30 18:25:01 UTC）：** 新增源单测后的 compat_serial_registry 26/26 PASS（137.66s），包括 src lane 与 nextest generator 一致性。候选 release session87659 仍活跃，rustc 实际在运行而非锁文件推断；父源码 ZIP 位于 task-owned /tmp/libra-sp03-final-facg4634，TAR 失败产物不参与。追加 doctor 定向验证运行中。三边矩阵脚本已按完整16格与逐对AB/BA准备，尚未启动计时、不记性能通过。

**候选冻结与最终静态门（2026-10-30 18:29:26 UTC）：** candidate release 实际构建通过（7m58s），SHA256 f42f131662da0b0dac48342a687f1695382d013ec405baf4788907e5a4df0c66，冻结在 /tmp/libra-sp03-final-facg4634/candidate/libra；父源码来自直接父提交 bbfb4ef（包含 SP-02），ZIP hash/上下文记录于 task 临时目录，父 release 同工具链构建运行中 session88130。最终 fmt check 与严格全特性 Clippy 再验 exit0；stat 前缀当前6/6 PASS；两项lib racy与真实status racily-clean各1/1 PASS；doctor13/13 PASS。三边完整矩阵尚未开始，未将修复前矩阵当作新候选结果；父 build 完成后需冻结 parent/libra，并恢复 root target/release/libra 为 candidate，然后运行 /tmp/sp03-final-matrix.py。仍待性能计数/最终矩阵、Issue同步与全量/网站外部门；不标完成。

**路径发现计数与矩阵启动（2026-10-30 18:49:50 UTC）：** 父 release 构建成功（6m15s），SHA256 8675f71605d05a86c65cc1607aa1ae3e91a84453c9ba18d8bfc41bc95718660a；candidate f42f1316 已恢复至 root target/release/libra，两份冻结二进制用于 /tmp/sp03-final-matrix.py，进程36217、产物/tmp/libra-sp03-full-matrix-o29ac28n，当前准备三份完整克隆，尚未计性能通过。辅助计数仅在临时源码副本的 try_get_paths_full_with_storage_lookup 入口打印 marker，debug rustc1.96.0、同一 d0a5c28/2125路径干净组合restore，父三次[15334,15334,15334]、候选[13211,13211,13211]，减少2123次约13.85%；不作release耗时声明。计数bin SHA分别 fae0689ad79ff811f3dba4274583fb21cde9dff04b8562a96ed6ececb981b50c / be1e64b2096d79504f535a9fb7febc6a0bd256449512cf1917a52bd78a6d9afe。早期引用已消失旧夹具失败及copy2旧mtime导致相同二进制的计数均作废；修正为显式检出冻结提交、2125路径断言、touch强制重编译、不同SHA硬断言后才开启计时门。profile前debug二进制已按SHA核验恢复；插桩未进入仓库源码，正式计时与插桩任务不重叠。

**三边矩阵完成（2026-10-30 18:55:39 UTC）：** 36217实际exit0，16格/1200调用/960正式样本，独立 /tmp/sp03-final-report.py 逐条重算样本数、median/p95、exit/stderr/output/index不变量通过。f42f1316候选默认索引8格相对bbfb父版本中位数下降29.77%–51.79%，每格20/20配对更快；refreshed8格变化在-0.93%至+0.70%，不宣称明确收益，既有状态输出语义一致。原始产物/tmp/libra-sp03-full-matrix-o29ac28n/result.json、samples.jsonl、final-matrix.md，正式计时未与profiling重叠。收尾新增 restore_stat_snapshot_unreadable_source_keeps_read_error，将既有 unreadable-source 契约扩至组合restore，验证中session55894；若暴露回归，f42矩阵仅作为该候选历史结果，不替代修复后验收。

**非 Unix stat 证据补充（2026-10-30 19:18:04 UTC）：** 收尾跨平台审查确认共享 verified_index_entry 的非Unix时钟来自 created()/modified()，不足以证明等长保留mtime改写未发生。restore_index_entry 在非Unix传None给既有smudge机制，保留观测size并强制清零ctime/mtime/identity字段，不授予stat短路信任；Unix仍传入hash前metadata。测试预期及四份EN/zh文档同步；没有Windows执行环境，不能声称native Windows通过。新源Unix lib验证14263运行/待终态。此前f42f1316矩阵为该冻结二进制的历史有效结果；生产源码现有补充变更，最终release/矩阵绑定须重新核验，不以旧结果替代新候选。Issue642上一轮已实际同步且readback OPEN，bodySHA3892ea3cdeda961889be08952f7224856a008f97efac2ad18227491708ef2846；现阶段继续in-progress。

**零stat与LFS补充回执（2026-10-30 19:47:31 UTC）：** pure zero_stat_fields_never_authorize_short_circuit 实际RED后，共享stat_diff显式拒绝零ctime/mtime，utils::stat_diff::tests 2/2 GREEN。非Unix把None交verified_index_entry以smudge，保留实际size；Unix沿用pre-read metadata。LFS新增epoch mtime阶段实际RED（size130而非32768），修复restore_index_entry保留shared helper已smudged条目的实际size后单例GREEN 1/1。该零stat必被共享比较函数拒绝，不会被当成clean缓存。原始7/8 AC与18/19 VER计数为f42历史候选；当前新源最终矩阵/静态门待刷新。35223为最终release构建进程；新9组pipeline另起，未提前记通过。7038完成的过渡构建不绑定最终源码，也未用于验收矩阵。

**最终新源绑定（2026-10-30 19:57:54 UTC）：** LFS epoch修复后9组14741实际exit0：stat_diff2/2、restore lib12/12、命令restore58/58、clone43/43、三项racy各1/1、fmt与严格Clippy exit0。最终release35223 exit0（6m27s），SHA256 ee59861c2e557ebf0f478ad27ca2df3a808f442299d2ec1661783ee127095cd5，冻结/tmp/libra-sp03-zero-final-81ogrkt1/candidate/libra。新一轮严格完整三边矩阵71571，产物/tmp/libra-sp03-full-matrix-010cyo8g；使用三份新完整克隆/固定d0a5c28/2125路径，计时门仅在14741终态0及源码manifest/二进制SHA核验后打开。旧f42矩阵是历史，不混入新样本。新矩阵尚在准备，不提前记性能通过；native Windows、T-1全量及网站门未完成。


**最终回执与TODO复核（2026-10-30 20:10:41 UTC）：** Issue #642 已按授权更新并回读OPEN；updatedAt `2026-10-30T20:10:19Z`，正文SHA256 `af92a3bee6df36d2bfcf27765e4af8c1b74db070258501cd0f09ed634604449c`。最终文档状态fmt检查与libra diff --check均exit0；生产源码manifest继续等于采样版本 `7e924054f11c48fcffcf4c658198edec99ed4db2c09d5386971687b5cdecd872`。TODO1–8本地实现/文档与定向证据已完成；TODO9受影响定向检查通过、T-1全量未运行；TODO10最终16格三边矩阵及独立审计完成；TODO11当前结果与远端同步已完成，但G-03粒度计数需单独核对，不把19/20执行回执冒充粒度上限；TODO12按用户批准继续延期。未提交、推送、发布；无Windows原生执行证据。


**G-03计数核对（2026-10-30 20:12:48 UTC，未批准的新例外不生效）：**

| 类别 | 独立门数 | 逐项归属 |
|---|---:|---|
| 当前指定lib门 | 4 | stat_diff全组、restore全组、racy_edit_between_read_and_stat_smudges_the_entry、stat_short_circuit_rehashes_racy_files |
| 当前指定集成门 | 10 | restore、clone、worktree、isolation、doctor、agent_checkpoint、bridge_vcs、bridge_checkpoint、serial_registry、racily_clean_entry_is_content_compared_not_trusted；每个target/filter各计一门，不以同属command_test合并 |
| 当前性能判据 | 1 | SP-00完整16格三边矩阵；16格为同一矩阵协议内的场景，不合并其它独立命令 |
| 重复/历史回执，不另计当前必需门 | 0 | restore_stat_snapshot_八项已包含于最终restore58项，无另增验收要求；仓库发现次数为历史f42辅助计数，不作为最终候选新插桩验收门 |
| 全局强制门，不计特有条目 | 0 | fmt、严格Clippy、编译检查、release构建、T-1全量nextest及ER-06网站文档；其通过状态仍逐项登记，不因不计数而豁免 |

本卡指定验证门合计15，15/8超限。模板G-03要求按独立门计数并禁止私自修改分母；现有EX-SP-03-DOCS-01与EX-SP-03-PERF-01均未豁免此列。

**供用户审阅的处理方案（草案，非已批准决策）：** 建议具名例外 `EX-SP-03-VER-01` 仅豁免SP-03的Verification列至15/8，保留全部15个门、T-1全量与网站门。理由：三模型整改直接涉及同一stat信任/失效轴，物化与index共享入口必须由多个调用方回归证明；将已经执行的必要验证拆到另一张卡会割裂本卡正确性证据。评审输入为sol/k3.1/opus三份报告及本轮计数核对；审批人和正式review PASS尚未取得，不预填。未经用户批准，不激活例外、不标粒度通过或整卡完成。若用户选择拆卡，则先按G-09提出具体拆分与依赖，获得授权后实施，不删除任何已要求的验证。

资源规则复核：本计划已明确32GiB门槛只限制本机nextest，GitHub Actions CI不受该门槛约束；Full Access不改变物理内存。CI结果仍需绑定本次候选提交；当前未获本次提交/推送/建PR授权，不能自动触发新PR流水线，也不能复用旧head的CI回执。


**G-03同步回执（2026-10-30 20:13:39 UTC）：** #642仍OPEN，updatedAt `2026-10-30T20:13:20Z`，正文SHA256 `3797a471abc5edfaa9d4f9c5520d69aee6baed6c827db64ff11d22b1cc336d10`；与库内15/8未获例外及待审草案一致。此次仅两份计划文档记账，生产manifest与最终矩阵一致，fmt检查exit0。用户已切换Full Access，不据此扩大提交/推送、远程执行授权；等待G-03处理决定与全量执行途径，不新增生产代码变更。


**当前生效的用户决策与交付预登记（2026-10-31 01:12:32 UTC）：** 用户明确采用“1→3→2”，以避免CI通过后再专门提交卡片进度触发第二轮CI。先登记以下例外、本地整改结果和后置判据，再将当前候选统一提交/推送并创建PR。此前“未授权提交/推送”与“粒度待批准”仅为历史，不再代表当前授权。此次不合并PR、不发布tag/Release；独立版本发布及网站继续单独跟踪，不将其伪称完成。

本卡具名例外白名单见全局执行约束下的“SP-03 验证数量与CI收口决策”；以下判据为该决策的执行预登记。

**预登记的完成判据：** 本地整改及定向/静态/矩阵已通过。提交包含本卡全部当前源、测试、文档和进度；推送origin/codex/SP-03后创建libra-tools/libra的PR。只有同一最终PR head上的base.yml（Check, Build and Test，包含全量nextest）和codeql.yml全部适用检查成功，且无未关闭P0/P1时，本次修复交付才完成；此前保持remote-pending。失败时按实际错误前滚修复并在新head重跑，不复用旧head结果。没有任何CI成功预登记。

**避免记账触发循环：** 本次CI的head SHA、run ID、计数、结论与UTC观察时间先留在PR/Actions与本次交付答复；按模板v2.14随下一次plan-status.md例行同步登记，不为本次成功回执单独新建提交。卡片的后置判据已在本提交中写明，CI全绿即可满足该条件，不需要再推一笔“设置完成”的提交。

**R-SP03-FINAL / Codex自审：PASS（当前源码与上述用户例外；不冒充三模型再次运行review）。** 发布后hash+pre-read快照与最终stat复核闭环；两个竞态窗口及真实status回归已GREEN；clean CLI/JSON无误报、可信条目避免fallback blob、旧API快照复用、gitlink与flags保留、非Unix保守smudge、零stat拒绝信任、LFS实际size保持均有当前证据。共享调用方与serial守卫重验通过，源码manifest与最终16格矩阵一致。未发现当前未关闭P0/P1；Windows原生执行与全量测试留待PR CI，不用macOS定向结果替代。网站延期及CI待验保持显式。

**合并后R-SP03-FINAL复核（2026-10-31 02:23:54 UTC）：PASS。** 复核SP-03相对98aa6be的实际diff、上游Result处理保留、双方serial登记、当前定向/静态与新16格矩阵证据；无新增未关闭P0/P1。不是对全部上游改动的重新评审，也不是未运行CI的通过证明。

### Task SP-04: 单次 status 复用同一 index 快照

**Task type:** implementation

**Lifecycle / Acceptance:** done / locally-accepted（2026-12-01 09:10:26 UTC；SQLite 默认特性与 Redb `--no-default-features --features storage-redb` 双后端定向测试全绿；`plan-status.md` 状态同步交由协调者统一维护。）

**Priority / Selection:** P2；可选建议项（已实施）

**Issue:** [#643](https://github.com/libra-tools/libra/issues/643)

**Description:** 在 status 入口获取一致的 index 内容与文件版本信息，供 staged/unstaged 和输出共同消费；循环复用 entry 引用。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** `src/command/status/scan.rs`（`StatusIndexSnapshot`、`load_index_snapshot_from_path`、`load_status_index_snapshot` 复用单一快照贯穿 staged/unstaged/unmerged/rename/merge-state/porcelain-v2）；`src/command/status_untracked.rs`（`collect_status_worktree_changes_with_snapshot`、`entry_stat_differs` 与循环内单次 `stage0_entry = index.get(file_str, 0)` 复用）；`src/command/status.rs`（`changes_to_be_staged_split_with_index_mtime` 与循环内 entry 引用复用）；`tests/command/status_test.rs:5328-5536`（4 项 `status_index_snapshot_*` 回归）。

**Acceptance criteria:**

- [x] 单次 status 的 staged 与 unstaged 使用同一 index 快照。

- [x] racy 判定使用与该 index 版本对应的 mtime，不在读盘后另取可能已替换路径的 mtime。

- [x] 并发原子替换 index 不产生两份 index 混合的 staged/unstaged 结果。

- [x] 损坏 index 仍保留既有错误行为。


**Verification:**

- [x] `NO_COLOR=1 cargo test -p libra --test command_test command::status_test::` — SQLite 默认特性 89/89 passed；Redb（`--no-default-features --features storage-redb`）89/89 passed（2026-12-01 09:10:26 UTC）。

- [x] `NO_COLOR=1 cargo test -p libra --test command_test command::status_test::status_index_snapshot_ -- --nocapture` — `(new)` 4/4 非零命中全部通过（SQLite & Redb：`status_index_snapshot_single_load_across_staged_and_unstaged`、`status_index_snapshot_atomic_replace_does_not_mix_staged_and_unstaged`、`status_index_snapshot_racy_uses_loaded_version_mtime_after_atomic_swap`、`status_index_snapshot_corrupt_index_preserves_error_contract`）。


**Full-suite trigger:** none

**Dependencies:** SP-09, DEP-SP-OPT

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/command/status.rs`, `src/command/status_untracked.rs`, `src/command/status/scan.rs`, `src/command/status/output.rs`, `tests/command/status_test.rs`

**Release write set:** Inherited

**Docs and compatibility impact:** N/A：保持现有 CLI 参数、输出、错误、配置及存储格式，仅消除内部重复工作；若实现改变契约必须先更新本字段和逐文件写集。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** M

**Version increment:** patch

**Release boundary:** independent

**C/D coverage from:** self；尚未运行。

**Granularity:** type=implementation; axis=单次 status 复用同一 index 快照; recovery=前滚修复版; complete=yes; self-contained=yes; AC=4/8; VER=2/8; landing=2; prod-files=4; scope=M; deps=SP-09,DEP-SP-OPT; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=N/A

### Task SP-05: status 共享一次 HEAD tree 展开结果

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete

**Priority / Selection:** P2；本轮核心提速：第一梯队

**Issue:** [#644](https://github.com/libra-tools/libra/issues/644)

**Description:** 在单次 status 中将 HEAD tree 展开结果共享给 staged 比较、rename 及 porcelain v2 构造，避免干净仓库默认多次展开。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** `src/command/status.rs:1015`；`src/command/status/scan.rs:100,182,373`；`src/command/status/output.rs:1385`；`tests/command/status_test.rs:4325`（开工基线 `e1e853e3d18c793e93edc06791081482650da7d1`）。

**Acceptance criteria:**

- [x] 有 HEAD 时单次 status 最多展开一次 HEAD tree。

- [x] 默认 rename 与 --no-renames 的原分类行为保持一致。

- [x] porcelain v1/v2 与 JSON 输出保持既有语义。

- [x] unborn HEAD 和子树读取失败遵循既有错误处理。

- [x] 在相同 packed fixture 上记录前后对象读取次数和无插桩墙钟。


**Verification:**

- [x] `cargo test --test command_test status_test::` — 最终源码 70 passed；隔离测试 HOME，未读取宿主签名配置。

- [x] `cargo test --test command_test status_wave0::` — 最终源码 175 passed；原卡 `status_wave0_test::` 与当前注册模块名不符且实测零命中，已按 `tests/command/mod.rs` 的实际模块名修正，零命中未计通过。

- [x] `cargo test --test command_test status_test::status_head_expansion_ -- --nocapture` — `(new)` 非零命中，2 passed。

- [x] `cargo test --test command_test status_error_test::` — 14 passed，覆盖缺失、损坏及非法子树和 unborn 相关错误边界。

- [x] `cargo +nightly fmt --all --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` — exit 0；仅保留依赖 future-incompat 提示。

- [x] SP-00 完整三方 16 格矩阵与临时插桩对象读取计数 — 1200 次无插桩调用、960 个正式样本及 16 格计数均通过独立复算。

- [ ] 最终全量 nextest：not-run；本机 16 GiB <32 GiB，且 `.env.test` / `.env.live-test` 均缺失。不得以 focused 或矩阵冒充全量；后续以同一最终 PR head 的适用 CI 为远端门。


**Full-suite trigger:** none；最终收口的本机资源限制与远端 CI 门如上保留

**Dependencies:** SP-03

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/command/status.rs`, `src/command/status/scan.rs`, `src/command/status/output.rs`, `tests/command/status_test.rs`, `tests/command/status_wave0_test.rs`（实际无需修改最后一项）；协调文件为本计划与 `plan-status.md`

**Release write set:** Inherited

**Docs and compatibility impact:** N/A：保持现有 CLI 参数、输出、错误、配置及存储格式，仅消除内部重复工作；若实现改变契约必须先更新本字段和逐文件写集。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** M

**Version increment:** patch

**Release boundary:** independent

**C/D coverage from:** self（EX-SP-05-CLOSE-01 修复卡收口口径）；本地实现、定向回归、fmt、严格 Clippy、双方 release 构建和完整矩阵已验收，用户已授权关闭卡片并提交、推送、创建 PR。PR CI 在推送后单独观察；独立 patch 发布由 `DEFER-SP-REL-05` 跟踪，不称完整发布 C/D 通过。

**Granularity:** type=implementation; axis=status 共享一次 HEAD tree 展开结果; recovery=前滚修复版; complete=yes; self-contained=yes; AC=5/8; VER=3/8; landing=2; prod-files=3; scope=M; deps=SP-03; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=EX-SP-05-CLOSE-01

**SP-05 本地验收证据（2026-11-01T01:27:20Z）：**

- macOS 27.0.1 (26A434) arm64、16 GiB；`rustc 1.100.0-nightly (574ff7d98 2026-09-14)`，双方均为 `cargo +nightly build --release --locked --bin libra`。父版本 `e1e853e3d18c793e93edc06791081482650da7d1` binary SHA-256 `7456bfe9b5fe59c10dd3e2d2930234dc28ae1802dbe132434fff672576a49ec2`；候选 binary SHA-256 `2910314db449eaa2cc2f02a6153fdcfed7be2235958334ea2f68bed5dac4ffdb`；Git 2.56.0。
- 严格使用 SP-00 公开 packed fixture `d0a5c28a6b236421c14a38339b592fe37137585e`：2125 tracked paths、10 个暂存重命名、10 个未暂存修改、100 个未跟踪文件；pack SHA-256 `bf97acde98b4d9030bfe1f300b3eb44a6f82bfbd89add0a1fa3e991826350a25`。Git/父/候选按 ABC/CBA 交替，每边每格 5 预热 +20 正式，新 CLI 进程、热页面缓存；共 1200 次调用和 960 个正式样本。
- 全部调用 exit 0、stderr 为空、各工具原始输出稳定、index SHA-256 不变；三方及默认/refreshed 的规范化记录集合一致，untracked 与 rename/no-renames 记录断言通过。独立脚本复算 median、nearest-rank p95、样本数和对象读取比例通过。
- 临时 debug 插桩只统计 `try_get_plain_items_with_mode` 的 HEAD tree 对象展开，墙钟测量时未启用；探针已从最终源码移除并重新构建、重跑回归。每次展开为 205 个 tree 对象，父版本 staged/rename/v2 的重复路径精确呈现 205/410/615，候选全部为 205。
- 临时结果 `matrix-result.json` SHA-256 `aaa5ef9bfe4b0ff92d1502fbf57d9a8ea78961820be5d42479e0bce77d0e952b`，`samples.jsonl` `a212715782829f104d37c5565df5b478be238afaeb5f5e7ef23733c152301382`，`object-result.json` `b5e36b63d58481df24e9c469a314ca8cd2373a7170e1e4d9ef5e2a9f82deb10c`；临时文件不承诺永久保留，关键结果在下表自包含登记。

| 索引 | 未跟踪 | 重命名 | 输出 | 父 median/p95 ms | 候选 median/p95 ms | 中位数下降 | 候选更快配对 | HEAD tree reads 父→候选 |
|---|---|---|---|---:|---:|---:|---:|---:|
| default | no | default | v1 | 430.395/436.415 | 323.478/328.861 | 24.84% | 20/20 | 410→205 |
| default | no | default | v2 | 542.163/547.991 | 327.419/333.810 | 39.61% | 20/20 | 615→205 |
| default | no | no-renames | v1 | 310.784/316.649 | 310.687/320.763 | 0.03% | 10/20 | 205→205 |
| default | no | no-renames | v2 | 423.137/428.079 | 316.780/324.583 | 25.14% | 20/20 | 410→205 |
| default | normal | default | v1 | 718.479/731.032 | 611.902/618.840 | 14.83% | 20/20 | 410→205 |
| default | normal | default | v2 | 829.759/835.353 | 616.405/622.440 | 25.71% | 20/20 | 615→205 |
| default | normal | no-renames | v1 | 599.536/605.563 | 599.439/612.623 | 0.02% | 9/20 | 205→205 |
| default | normal | no-renames | v2 | 714.046/737.853 | 606.054/621.905 | 15.12% | 20/20 | 410→205 |
| refreshed | no | default | v1 | 429.830/434.618 | 323.181/331.650 | 24.81% | 20/20 | 410→205 |
| refreshed | no | default | v2 | 541.087/547.259 | 327.498/334.073 | 39.47% | 20/20 | 615→205 |
| refreshed | no | no-renames | v1 | 310.987/315.663 | 311.153/320.720 | -0.05% | 7/20 | 205→205 |
| refreshed | no | no-renames | v2 | 423.883/432.058 | 316.314/321.352 | 25.38% | 20/20 | 410→205 |
| refreshed | normal | default | v1 | 718.748/726.934 | 612.328/621.069 | 14.81% | 20/20 | 410→205 |
| refreshed | normal | default | v2 | 831.275/840.288 | 616.932/625.768 | 25.78% | 20/20 | 615→205 |
| refreshed | normal | no-renames | v1 | 601.022/608.142 | 600.623/609.131 | 0.07% | 10/20 | 205→205 |
| refreshed | normal | no-renames | v2 | 713.748/720.952 | 607.529/614.724 | 14.88% | 20/20 | 410→205 |

结论限于本机该 fixture：默认 rename 的 v1/v2 均减少重复展开并稳定提速；`--no-renames` v1 本来就只展开一次，-0.05%–0.07% 为噪声内基本持平，不宣称额外收益。未将 Git 倍率设为通过目标，也未把单次矩阵外推为所有环境的绝对收益。

### Task SP-06: 对象读取复用请求级 storage scope

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete

**Priority / Selection:** P2；本轮核心提速：第二梯队

**Issue:** [#645](https://github.com/libra-tools/libra/issues/645)

**Description:** 让 status 对象读取消费已 pin 的仓库身份，避免每个子树读取前重新从 cwd 发现仓库；优先显式传递 storage，不顺带重写 database/hooks 全局路径。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** src/utils/path.rs:46；src/utils/util.rs:1148,1385；src/utils/object_ext.rs:48,63；src/command/status.rs:1024（2026-11-01 本地验收锚点）。2026-11-01T12:55:56Z 开工核对：HEAD `9a92e42`，`path::objects`/`try_objects` 仍走 ambient discovery，`try_objects_storage` 直接 `try_get_storage_path`，`load_head_tree_snapshot` 已在 `src/command/status.rs`（SP-05 后 `status/scan.rs` 不再是展开入口）。

**开工写集调整（2026-11-01T12:55:56Z）：** 实现写集把过期的 `src/command/status/scan.rs` 替换为 `src/command/status.rs`。未 pin fallback 测试使用 `ChangeDirGuard`，因此增加 `tests/SERIAL_REGISTRY.tsv` 与由 `sh tests/NEXTEST_GROUPS.sh` 生成的 `.config/nextest.toml`。调整后仍是 4 个生产文件、2 个落点，规模保持 M。DEP-SP-STORAGE 资格计划卡仍登记 in-progress，但其 storage/status 行为已发布在当前 main，工作区干净，与本卡无未提交文件重叠；配置失败不降级的回归 `storage_config_hold_cache_does_not_keep_rejection` 保留并在本卡验证中重跑。

**实现写集再调整（2026-11-01 本地验收）：** 同进程并发隔离不能依赖进程全局 pin，测试线程通过 `with_request_scope_sync` 重绑定 task-local scope。因此实际生产写集增加 `src/internal/worktree_scope.rs` 与 `src/internal/worktree_scope/context.rs`。调整后为 6 个生产文件，规模保持 M。`.config/nextest.toml` 已由 `sh tests/NEXTEST_GROUPS.sh` 生成；相对开工基线无额外 diff。

**评审修复写集调整（2026-11-02 01:50:15 UTC）：** 实际复现 `LocalClient` 在源仓库 cwd 下仍消费目标 request pin，新增 `src/internal/protocol/local_client.rs` 与 `tests/command/fetch_test.rs`，在同一 storage scope 行为轴内恢复源/目标隔离。并发测试迁回 crate 内，`with_request_scope_sync` 恢复 `pub(crate)`，不保留新增公开 Rust API。调整后为 7 个生产文件、2 个落点，规模保持 M；完整 `utils::` focused 门必须重新取得通过证据。

**Acceptance criteria:**

- [x] 同一请求子树数量增长不再线性增加仓库发现次数。`status_storage_scope_discovery_does_not_grow_with_subtrees` 通过。

- [x] linked worktree 对象读取仍指向正确 common storage。`status_storage_scope_linked_worktree_uses_common_objects` 通过。

- [x] 并发不同仓库请求不串用 storage。`status_storage_scope_concurrent_requests_are_isolated` 通过。

- [x] 无 pinned scope 的合法调用保留明确 fallback 行为。`status_storage_scope_unpinned_fallback_reads_cwd` 通过。

- [x] 配置/后端读取失败不被缓存成成功或静默回退。`status_storage_scope_config_rejection_is_not_success` 与 `storage_config_hold_cache_does_not_keep_rejection` 通过。


**Verification:**

- [x] `cargo +1.99.0 test --lib utils::` — 隔离配置环境中 527 passed、0 failed、2 ignored，不以单用例替代。

- [x] `cargo +1.99.0 test --test command_test status_test::status_storage_scope_ -- --nocapture` — 4/4 通过，非零命中。

- [x] `cargo +1.99.0 test --test command_test fetch_test::test_fetch_local_libra_source_reads_new_objects -- --nocapture` — `(new)` 1/1 通过，覆盖本地源新增提交。

- [x] `cargo +1.99.0 test --test command_test deps_travel_test::fetch_notes_travels_from_local_libra_source_and_is_default_off -- --nocapture` — 既有源 notes 回归 1/1 通过。


**Full-suite trigger:** T-1：共享路径与对象读取上下文

**Dependencies:** SP-05, DEP-SP-STORAGE

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/utils/path.rs`, `src/utils/util.rs`, `src/utils/object_ext.rs`, `src/command/status.rs`, `src/internal/worktree_scope.rs`, `src/internal/worktree_scope/context.rs`, `src/internal/protocol/local_client.rs`, `tests/command/status_test.rs`, `tests/command/fetch_test.rs`, `tests/SERIAL_REGISTRY.tsv`, `tests/SRC_SERIAL_REGISTRY.tsv`, `tests/SRC_SERIAL_CENSUS.tsv`, `.config/nextest.toml`

**Release write set:** Inherited

**Docs and compatibility impact:** N/A：保持现有 CLI 参数、输出、错误、配置及存储格式，仅消除内部重复工作；若实现改变契约必须先更新本字段和逐文件写集。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** M

**Version increment:** patch

**Release boundary:** independent

**C/D coverage from:** self（EX-SP-06-CLOSE-01 修复卡收口口径）。本轮 A/B、fmt、严格 Clippy、release 构建及 release 真实 fetch 场景均通过；原 SP-00 16 格矩阵为评审前历史证据。T-1 全量 nextest 仍 not-run（本机资源与环境门槛未满足）；PR #868 的远端 CI 于 2026-11-02 09:53:52 UTC 全部 11 项通过，随后按用户授权于 09:54 UTC 合并为 `dffa63a6dc317dc2f1c61523d0e14c5dd4cfd8a3`。独立发布由 `DEFER-SP-REL-06` 跟踪，不纳入本次卡片完成条件。

**Granularity:** type=implementation; axis=对象读取复用请求级 storage scope; recovery=前滚修复版; complete=yes; self-contained=yes; AC=5/8; VER=4/8; landing=2; prod-files=7; scope=M; deps=SP-05,DEP-SP-STORAGE; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=EX-SP-06-CLOSE-01

**SP-06 评审修复证据（2026-11-02）：**

- 修复前真实 CLI 复现：clone 后源仓库新增提交，目标 `fetch origin` 以 `LBR-NET-001` 报告源提交对象不存在；`fetch --notes` 跳过源 dependency note，目标邻居为空。根因是源操作在 cwd 已切换后仍消费目标请求 pin。
- `LocalClient::with_repo_current_dir` 在完整源操作期间使用 `override_scope` 并在返回前恢复调用者 scope；`with_request_scope_sync` 恢复 `pub(crate)`，并发验证迁入 crate 内并使用隔离配置夹具及 `serial(cwd, env)`。
- `fetch_test::test_fetch_local_libra_source_reads_new_objects` 1/1 通过；既有 `deps_travel_test::fetch_notes_travels_from_local_libra_source_and_is_default_off` 1/1 通过。
- `status_test::status_storage_scope_` 4/4 通过；crate 内 `status_storage_scope_concurrent_requests_are_isolated` 1/1 通过；`compat_serial_registry` 26/26 通过；SRC 与 tests 两套 serial 分类器均 exit 0。
- 隔离 HOME/全局与系统配置库后，完整 `cargo +1.99.0 test --lib utils::` 527 passed、0 failed、2 ignored。首轮 15 分钟超时仅发生在依赖编译阶段，未进入测试执行，未计通过或失败；最终运行使用最终源码与更长窗口。
- `cargo +nightly fmt --all --check` 与 `libra diff --check` 通过。
- `cargo +1.99.0 clippy --all-targets --all-features -- -D warnings` 通过；`cargo +1.99.0 build --release` 通过（14 分 54 秒）。使用所得 release 二进制重放原始失败场景：源仓库新增提交后目标 `fetch origin` 成功，`origin/main` 与源 HEAD 一致，目标可读取该 commit 对象。

**SP-06 本地验收证据（2026-11-01）：**

- 分支 `codex/SP-06`，基线 HEAD `9a92e42`；实现与证据仍未提交。macOS arm64、16 GiB；`rustc 1.99.0`，fmt 使用 nightly。
- `cargo +nightly fmt --all --check` 通过。
- `cargo +1.99.0 clippy --all-targets --all-features -- -D warnings` 通过。
- `status_storage_scope_` 5/5 通过；`compat_serial_registry` 26/26 通过；`storage_config_hold_cache_does_not_keep_rejection` 1/1 通过。
- `cargo +1.99.0 build --release` 通过（19 分 39 秒）。这只是本地构建，不是版本 bump 或发布。
- T-1 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`：**not-run**。本机内存 17179869184 字节，低于计划 32 GiB 门槛；`.env.test` 与 `.env.live-test` 不存在。未降并发，也未用 `cargo test --all` 替代。
- SP-00 同环境性能配对复测（2026-11-02）：16/16 格通过。父版本为 HEAD `9a92e42` 的 release 二进制，候选为当前未提交 SP-06 源码的 release 二进制，对照为 Git 2.56.0。fixture `d0a5c28a6b236421c14a38339b592fe37137585e`，2125 个跟踪路径、10 个暂存重命名、10 个未暂存修改、100 个未跟踪文件。Git/父/候选按 ABC/CBA 交替，每边每格 5 次预热 + 20 次正式样本，新 CLI 进程、热页面缓存；共 1200 次调用、960 个正式样本。全部 exit 0、stderr 为空、各工具原始输出稳定、index SHA-256 不变；三方规范化记录一致。独立重算 median 与 nearest-rank p95 通过。父二进制 SHA-256 `49a4767f47a38acc4047f650f5d91c4764bf0a2aa077f6c6147263e1df0e10d1`，候选 `54ededf6ec0266efac98cac540d844a577eb0caaf6ced6aa1e5d57ae9af9b892`，Git `6210287b8021b25eea03b1866f8bbb775c02ac1185f0d69f2a70c01e73b1ab9c`。临时 `result.json` SHA-256 `e6140498507bf44b83f917112bb1ee3ce3b3511407389cb8ad9cd2dddc0f1d32`，`samples.jsonl` `c04610568118d60e76b5cce0f273c90bdfa5d7958e24980be3a23a0bf3ec3736`；临时文件不承诺保留。

| 索引 | 未跟踪 | 重命名 | 输出 | Git median/p95 ms | 父 median/p95 ms | 候选 median/p95 ms | 中位数下降 | 候选更快配对 |
|---|---|---|---|---:|---:|---:|---:|---:|
| default | no | default | v1 | 11.675/13.116 | 333.031/343.306 | 292.076/303.423 | 12.30% | 20/20 |
| default | no | default | v2 | 11.859/13.429 | 336.903/357.598 | 295.943/306.591 | 12.16% | 20/20 |
| default | no | no-renames | v1 | 12.016/14.207 | 326.035/395.877 | 287.700/337.023 | 11.76% | 18/20 |
| default | no | no-renames | v2 | 11.904/14.352 | 332.988/388.287 | 292.609/354.413 | 12.13% | 15/20 |
| default | normal | default | v1 | 18.569/21.084 | 634.927/660.308 | 597.657/611.255 | 5.87% | 20/20 |
| default | normal | default | v2 | 18.752/22.441 | 641.215/668.675 | 600.857/617.174 | 6.29% | 20/20 |
| default | normal | no-renames | v1 | 20.655/24.918 | 650.477/787.277 | 606.588/679.404 | 6.75% | 19/20 |
| default | normal | no-renames | v2 | 20.670/25.663 | 692.349/726.996 | 639.672/682.666 | 7.61% | 19/20 |
| refreshed | no | default | v1 | 12.957/15.448 | 380.748/399.885 | 325.133/359.849 | 14.61% | 19/20 |
| refreshed | no | default | v2 | 12.751/15.214 | 385.073/400.538 | 333.427/368.735 | 13.41% | 20/20 |
| refreshed | no | no-renames | v1 | 13.872/16.902 | 392.561/459.973 | 338.376/432.956 | 13.80% | 18/20 |
| refreshed | no | no-renames | v2 | 12.628/15.771 | 385.413/467.576 | 335.766/370.399 | 12.88% | 19/20 |
| refreshed | normal | default | v1 | 19.164/23.552 | 725.190/808.952 | 651.953/708.356 | 10.10% | 17/20 |
| refreshed | normal | default | v2 | 18.907/23.118 | 684.441/786.849 | 629.815/733.547 | 7.98% | 17/20 |
| refreshed | normal | no-renames | v1 | 18.745/22.640 | 626.890/647.892 | 591.097/634.989 | 5.71% | 18/20 |
| refreshed | normal | no-renames | v2 | 18.381/22.905 | 634.655/662.405 | 591.238/612.416 | 6.84% | 20/20 |

结论限于本机该 fixture：16 格中位数下降 5.71%–14.61%，候选更快配对为 15/20–20/20；输出与错误语义未退化。不把该区间外推为其它环境的绝对收益，也不把 Git 倍率设为通过目标。对象存储 ambient discovery 次数由既有 `status_storage_scope_discovery_does_not_grow_with_subtrees` 覆盖；本轮 release 计时未启用该 debug 探针。

**已记录的跨卡 Git 倍数（2026-11-02）：** 只收录各卡正文实际留下的 Libra/Git 中位数倍数。SP-03 有历史、收口、复测三轮；SP-05 的 Git 倍数未记录，不回填。各列来自不同时间、工具链和负载，不能连成同一基线。

| 索引 | 未跟踪 | 重命名 | 输出 | SP-00 | SP-03 历史父 | SP-03 历史候选 | SP-03 收口父 | SP-03 收口候选 | SP-03 复测父 | SP-03 复测候选 | SP-06 父 | SP-06 候选 |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| default | no | default | v1 | 68.863× | 52.753× | 30.187× | 57.615× | 32.711× | 57.185× | 32.151× | 28.525× | 25.017× |
| default | no | default | v2 | 79.119× | 60.432× | 37.415× | 65.918× | 40.829× | 68.337× | 42.279× | 28.408× | 24.954× |
| default | no | no-renames | v1 | 56.466× | 43.060× | 20.806× | 50.442× | 24.284× | 51.429× | 24.819× | 27.132× | 23.942× |
| default | no | no-renames | v2 | 70.029× | 52.072× | 30.007× | 58.744× | 33.317× | 60.061× | 33.955× | 27.973× | 24.581× |
| default | normal | default | v1 | 58.055× | 49.586× | 33.318× | 51.084× | 34.111× | 52.975× | 35.348× | 34.193× | 32.186× |
| default | normal | default | v2 | 64.296× | 54.818× | 38.646× | 60.336× | 42.214× | 59.565× | 41.776× | 34.195× | 32.042× |
| default | normal | no-renames | v1 | 52.113× | 43.109× | 27.009× | 48.348× | 30.317× | 47.242× | 29.529× | 31.493× | 29.368× |
| default | normal | no-renames | v2 | 59.862× | 46.754× | 31.548× | 52.906× | 35.363× | 53.211× | 35.514× | 33.495× | 30.946× |
| refreshed | no | default | v1 | 42.543× | 28.847× | 29.032× | 34.397× | 34.175× | 33.302× | 33.419× | 29.386× | 25.093× |
| refreshed | no | default | v2 | 53.196× | 37.534× | 37.369× | 44.110× | 45.939× | 42.341× | 42.308× | 30.199× | 26.149× |
| refreshed | no | no-renames | v1 | 30.672× | 19.368× | 19.421× | 27.553× | 27.233× | 24.629× | 24.580× | 28.299× | 24.393× |
| refreshed | no | no-renames | v2 | 41.291× | 28.488× | 28.438× | 36.907× | 36.332× | 31.808× | 31.829× | 30.520× | 26.588× |
| refreshed | normal | default | v1 | 41.802× | 33.915× | 33.697× | 38.554× | 38.588× | 36.119× | 36.255× | 37.842× | 34.020× |
| refreshed | normal | default | v2 | 47.498× | 38.646× | 38.902× | 42.908× | 42.650× | 42.560× | 42.578× | 36.201× | 33.311× |
| refreshed | normal | no-renames | v1 | 35.105× | 27.725× | 27.770× | 32.500× | 32.616× | 30.147× | 30.292× | 33.443× | 31.533× |
| refreshed | normal | no-renames | v2 | 40.166× | 33.467× | 33.432× | 40.001× | 40.502× | 36.149× | 35.861× | 34.528× | 32.166× |

### Task SP-07: pack index 整块 fanout 与二分查找

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete（2026-11-03，依 EX-SP-07-CLOSE-CI-01；前置 SP-06 done / complete 且 #645 CLOSED；A/B、fmt、严格 Clippy、release build、SP-00 完整矩阵、Codex review 与 PR #937 最终 head base/CodeQL 全部通过；PR 已合并，Issue #646 关闭。主机 dual-env nextest 保持 not-run，由 base.yml attempt 2 全量 L1+L2+L3 CI 验收；独立 patch 发布继续由 DEFER-SP-REL-07 跟踪。）

**Priority / Selection:** P2；本轮核心提速：第一梯队

**Issue:** [#646](https://github.com/libra-tools/libra/issues/646)

**Description:** 将普通单对象 pack index 查询改为整块 fanout 读取与有界二分查找，先减少小 read 与线性扫描，不在本卡增加跨请求缓存。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** src/utils/storage/local.rs:1440,1465,1535,1827（基线 380c262，开工刷新锚点）。

**Acceptance criteria:**

- [x] v1/v2 查询返回与原实现相同的对象 offset。

- [x] SHA-1/SHA-256 的对象名与 offset 解码正确。

- [x] 截断或损坏索引返回错误而非 panic 或错误对象（覆盖截断 header/fanout/对象表、倒退 fanout 及大 offset 指向尾部校验和）。

- [x] repack/索引替换不读取已失效的复用状态（同路径替换空/非空索引，普通路径每次重新打开）。

- [x] 固定 packed fixture 的 read 次数显著低于旧逐项/线性读取且报告真实墙钟（完整入口配对测量与 read/seek 回归已通过）。


**Verification:**

- [x] `cargo +1.99.0 test --lib utils::storage::local:: -- --nocapture`：最终源码 33/33 PASS。

- [x] `cargo +1.99.0 test --lib utils::storage::local::status_pack_lookup_ -- --nocapture`：3/3 PASS；随后最终源码的完整 `local::` 亦包含同 3 例并通过。默认 rustc 1.96 受 ely 依赖 MSRV 1.98 阻挡，改用已安装 1.99。

**本地证据（2026-11-02，审查修正前）：** 固定 1024 名 v2 索引、21 次文件读取样本，暖缓存且不含打开文件时间；内部 fanout/二分 helper 读取 ≤15 次，旧逐项 fanout 加线性扫描及命中 offset 读取 1283 次，中位墙钟 32.417 µs 对 1.108541 ms，p95 为 46.75 µs 对 1.329667 ms。该轮新侧未包含普通入口的长度校验 seek，故仅保留为 helper 微基准历史，不作为完整入口的严格前后对照。该轮完整 local:: 33/33 PASS（新前缀 3/3）、严格 Clippy 与 release build 已通过；审查修正后的结果见下。本机物理内存 16 GiB、低于 32 GiB 硬门槛，T-1 双环境 nextest `not-run`；不得以 focused PASS 替代。

**静态审查处置（2026-11-02）：** 用户提供的静态审查记录提出 P1×2/P2×2。共享二分 helper 的无条件末尾 seek 已移回普通入口；只有 v2 大 offset 的安全边界检查需要末尾 seek，新回归检查同索引 32 次普通 hit/空桶 miss 不产生末尾 seek。哈希串行问题不采纳：Cargo.toml 固定 git-internal 0.10.4，其 hash.rs 使用 thread_local!，同步测试通过 guard 恢复线程状态，并非进程全局可变状态，不新增无效 serial lane。性能对照已改为完整普通入口（含长度校验）对旧 v2 完整 reference lookup，两侧记录 read/seek，实测见下。上述处置已按最终源码复核。

**ER-05 Codex review（2026-11-02）：PASS。** 复核最终 `src/utils/storage/local.rs` diff 的 v1/v2 布局、SHA-1/SHA-256 分支、fanout 单调性、完整表长度、large-offset 索引与尾部校验和边界、普通 lookup 与批量入口的 seek 行为，以及新增损坏索引/索引替换/命中与 miss 回归。未发现未关闭 P0/P1；既有审查提出的问题均有对应修复或具名不采纳依据及测试。T-1 后由最终 PR CI 独立验收，见 EX-SP-07-CLOSE-CI-01。

**审查修正后实测（2026-11-02）：** `cargo +1.99.0 test --lib utils::storage::local:: -- --nocapture` 33/33 PASS，包含新前缀 3/3 和批量 seek 回归。固定 1024 名索引、21 次完整查询，暖缓存且不含文件打开时间；新路径读取 ≤15 次、seek 13 次（含一次长度校验），旧 reference 读取 1283 次、seek 3 次。中位墙钟 62.167 µs 对 2.042334 ms，p95 为 387.625 µs 对 3.632625 ms；不外推冷缓存或整条 status 的收益。同一已打开索引的 32 次普通 hit 加 32 次空桶 miss，末尾 seek 为 0、读取和 seek 各 352 次，空桶 miss 不增加 I/O。最终 fmt、`cargo +1.99.0 clippy --all-targets --all-features -- -D warnings` 与 `cargo +1.99.0 build --release` 均 PASS。依赖 block/proc-macro-error2 的 future-incompat 提示仍存在，定向测试链接器提示 __eh_frame 较大；不将这些提示记作本卡失败或已修复。远端验收、PR 合并与本机 nextest 事实按 EX-SP-07-CLOSE-CI-01 记录；独立 patch 发布仍 deferred。

**SP-00 完整矩阵（2026-11-02）：** 使用 SP-00 fixture commit `d0a5c28a6b236421c14a38339b592fe37137585e`，比较 Git 2.56.0、父版 `f9a1c87a5bd9f3953b2ac4793210c7368c06a5cc` 与 SP-07 候选；父版/候选/Git SHA-256 分别为 `9812718c8801e4a32c22baed4f7bb19b8a2bd63f8d8048e2992c09a0ef0c7921`、`140ac66f5d03f3aee637a6c69200157c797a658e169ecb836b8350df47aebfe4`、`6210287b8021b25eea03b1866f8bbb775c02ac1185f0d69f2a70c01e73b1ab9c`。16 格全部完成，每格每工具 5 次预热 + 20 个正式样本，共 1,200 次调用、960 个计时样本；执行顺序 ABC/CBA 交替，暖 page cache、新 CLI 进程。所有调用 exit 0、stderr 为空、各自输出稳定、index SHA-256 前后相同；跨工具规范化机器可读记录语义一致，未跟踪及重命名断言通过。v2 原始字节顺序存在 Git/Libra 差异，因此保留各自 stdout hash 并以 SP-00 规定的排序记录比较语义。候选相对父版中位数每格均下降 6.23%–21.01%，配对样本胜出 307/320；逐格中位数、nearest-rank p95 和倍率如下（时间 ms，Git 倍数为候选/对应 Git 中位数）：

| 索引 | 未跟踪 | 重命名 | 输出 | 父版中位数 | 父版 p95 | 候选中位数 | 候选 p95 | 中位数下降 | 配对胜出 | 候选/Git |
|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| 默认 | no | 默认 | v1 | 765.148 | 1100.612 | 604.368 | 1005.875 | 21.01% | 18/20 | 23.75× |
| 默认 | no | 默认 | v2 | 723.736 | 1115.208 | 617.386 | 927.912 | 14.69% | 19/20 | 23.57× |
| 默认 | no | no-renames | v1 | 551.136 | 655.149 | 442.937 | 504.703 | 19.63% | 20/20 | 23.07× |
| 默认 | no | no-renames | v2 | 323.642 | 355.595 | 257.992 | 291.582 | 20.28% | 20/20 | 19.86× |
| 默认 | normal | 默认 | v1 | 691.504 | 939.249 | 648.452 | 894.861 | 6.23% | 17/20 | 32.23× |
| 默认 | normal | 默认 | v2 | 616.685 | 667.066 | 561.021 | 592.353 | 9.03% | 20/20 | 29.42× |
| 默认 | normal | no-renames | v1 | 596.855 | 647.639 | 540.198 | 572.604 | 9.49% | 20/20 | 28.82× |
| 默认 | normal | no-renames | v2 | 620.671 | 826.092 | 551.230 | 611.117 | 11.19% | 19/20 | 28.74× |
| 已刷新 | no | 默认 | v1 | 299.677 | 323.795 | 249.651 | 277.543 | 16.69% | 20/20 | 20.74× |
| 已刷新 | no | 默认 | v2 | 307.191 | 324.450 | 261.708 | 270.154 | 14.81% | 20/20 | 21.17× |
| 已刷新 | no | no-renames | v1 | 343.223 | 381.991 | 280.034 | 315.007 | 18.41% | 20/20 | 20.51× |
| 已刷新 | no | no-renames | v2 | 334.128 | 370.280 | 279.617 | 316.142 | 16.31% | 20/20 | 20.30× |
| 已刷新 | normal | 默认 | v1 | 807.313 | 1925.389 | 754.876 | 1028.146 | 6.50% | 16/20 | 30.33× |
| 已刷新 | normal | 默认 | v2 | 740.528 | 817.012 | 674.499 | 731.974 | 8.92% | 20/20 | 31.49× |
| 已刷新 | normal | no-renames | v1 | 599.887 | 630.513 | 546.696 | 595.016 | 8.87% | 18/20 | 29.42× |
| 已刷新 | normal | no-renames | v2 | 611.992 | 657.031 | 542.324 | 568.280 | 11.38% | 20/20 | 29.20× |

以上是该 arm64 Darwin 27.0.0 主机、既定本地 fixture 与暖缓存条件下的进程级 status 结果；不能外推为冷缓存或其他仓库规模的绝对耗时。完整原始样本、每次 stderr 长度/index 哈希及 stdout 文件保存在仓外 `/private/var/folders/v_/r_k62gtx7mb3033193mg3xwr0000gn/T/opencode/sp07-matrix-final/`，不纳入仓库。


**Full-suite trigger:** T-1：共享对象读取路径

**Dependencies:** SP-06

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/utils/storage/local.rs`

**Release write set:** Inherited

**Docs and compatibility impact:** N/A：保持现有 CLI 参数、输出、错误、配置及存储格式，仅消除内部重复工作；若实现改变契约必须先更新本字段和逐文件写集。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** S

**Version increment:** patch

**Release boundary:** independent

**C/D coverage from:** self（EX-SP-07-CLOSE-CI-01：代码验收由 PR #937 最终 head 的 base.yml `41473911251` attempt 2 与 CodeQL `41473911247` 覆盖并通过；版本化发布仍由 DEFER-SP-REL-07 跟踪）。

**Granularity:** type=implementation; axis=pack index 整块 fanout 与二分查找; recovery=前滚修复版; complete=yes; self-contained=yes; AC=5/8; VER=2/8; landing=1; prod-files=1; scope=S; deps=SP-06; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=N/A

### Task SP-08: walk 级 ignore 上下文与 tracked 短路

**Task type:** implementation

**Lifecycle / Acceptance:** done / complete（EX-SP-08-CLOSE-01；本地修复/评审验收及 PR #1023 最终 11 项检查已完成，PR 已合并、Issue #648 已关闭；独立发布由 DEFER-SP-REL-08 跟踪）

**执行记录（2026-11-03 02:44:11 UTC）：** 用户明确授权 SP-08。当前干净的 `main` 工作区开展本地实现，尚未提交/推送/发布；交付前建议切换 `codex/SP-08`。SP-07 卡片与 Issue #646 完成评论均已核实，其最终 PR CI 已通过。锁定下列四文件实现写集及本计划、plan-status.md 的协调记录；资格计划的 util 改动属于存储配置区域，本卡仅改 ignore 区域，当前工作区无其它未提交改动。本机物理内存 17179869184 bytes（16 GiB），低于 32 GiB，本机 nextest not-run；不降低并发绕过。先建立回归，再实现逐目录的安全 ignore 上下文和 tracked 短路，保留 deadline、beneath 和目录 marker 重新验证。

**Priority / Selection:** P2；本轮核心提速：第二梯队

**Issue:** [#648](https://github.com/libra-tools/libra/issues/648)

**分支纠正（2026-11-03）：** 开工时未先创建分支，用户指出后已用系统 Libra 将本卡五文件精确 stash、创建并切换 `codex/SP-08`、apply 回放；五文件 SHA-256 与切换前备份逐项一致，保留恢复用 stash。当前实现分支为 `codex/SP-08`，main 无本卡提交。默认 rustc 1.96 低于现有依赖最低版本，后续验证使用已安装 1.99。首轮新增 CLI 三例通过；扩大 util 验证 59 passed / 12 failed，失败均在需要提交的 fixture（vault 签名无解封钥匙），后续隔离配置重验；未将该失败记为生产回归或通过。

**验收进度（2026-11-03）：** 在仓外隔离 HOME、全局/系统配置库中关闭 fixture 签名后，`cargo +1.99.0 test --lib utils::util::` 实际 71/71 passed（0 failed、0 ignored）；包含新增上下文单测。完整 `status_test::` 已完成编译，测试进程仍在运行，尚无终态；后续 Wave-0/check-ignore/严格 Clippy/release 构建未取得结果。新增 CLI 回归现为五例，首次三例 PASS 不替代五例最终源码的整组验收。SP-00 固定 Git fixture 与准确 HEAD 父源码归档已准备；16 格三方计时与工作量采样尚未运行，不声明性能收益。两份 `.env.test` / `.env.live-test` 本机缺失；本机 nextest 仍受 16 GiB 资源门约束，未启动。未提交/推送/发布。

**扩大验证回执（2026-11-03）：** 上述隔离配置流水线实际结束：util 71/71、`status_test::` 过滤组 79/79（含 sandbox_status_test 的五项）、check-ignore 12/12 均通过；新增五项 CLI 回归在 status 组中逐名通过。`cargo +1.99.0 clippy --all-targets --all-features -- -D warnings` exit 0，`cargo +1.99.0 build --release` exit 0（12m41s）。lib test 链接器提示 `__eh_frame` 超过 16 MiB，以及 block/proc-macro-error2 的依赖 future-incompat 提示原样披露，不称绝对零警告。Wave-0 原过滤为零命中，仅是命令失配，已按实际模块名补跑；终态尚未取得。候选 release 已冻结，父源码取自准确开工 HEAD `7e39a8e07178f2b7d3fec1887d7f50bc49494141` 的系统 Libra ZIP archive（SHA-256 `fffa6cf14d5f9bcf635b8dea76b5c147c6efa0f7b0593c320b83842332ae7f36`），同一 1.99 工具链父 release 构建已启动。旧 v0.30.132 release 不能作为本卡父基线，不参与性能计时。矩阵、工作量证据、最终 review、C/D 仍待。

**父基线缓存校验：** 首次仓外父构建 3.59s 且哈希与候选相同（`ba9042e72f11cb99d0d39bb6a96f8ab7f85f6993980c93a8f27c13ed288cd88e`），判断为 ZIP 时间戳早于共享 target 指纹导致复用；该父产物作废，未进入任何计时。已在仓外归档源码上刷新所有 Rust 文件与 manifest 的 mtime，强制重编本包，并加入父/候选二进制哈希不得相同的硬断言。候选生产源码 SHA-256：util `950ddb55e91a174b1b2915bfe4484442d6154dc5bb18b82a25401583103d20a3`；status_untracked `11cbef238f40d4b6fc812ef1b527b3edb4aaf5596e15e5c8b5f4e0096aff52d3`。正式计时不得与编译、测试或插桩重叠。

**Wave-0 回执与最终测试补充：** 正确过滤 `command::status_wave0::` 实际 175/175 passed（283.04s），新增前缀组随后 5/5 passed。之后仅将不可读来源用例扩展为根/深层两种情况（生产源码未变），fmt 检查报告一处断行差异，已按 rustfmt 建议修正；最终前缀组、严格 Clippy、fmt 重验正在运行，不把旧测试结果冒充新增根场景已通过。父构建与夹具准备运行中，矩阵仍 not-run。

**最终定向/静态回执：** 根/深层补充后的 `command::status_test::status_ignore_context_` 5/5 passed（7.67s）；`cargo +1.99.0 clippy --all-targets --all-features -- -D warnings` exit 0（18.45s）；`cargo +nightly fmt --all --check` exit 0。两生产文件与候选 manifest 哈希仍一致，未因测试补充重写生产代码。矩阵、工作量证据与最终 ER-05 仍待，不标本地验收完成。

**修复后最终验收与性能（2026-11-03 05:53:53 UTC）：** 错误分类整改后，prefix 5/5、Wave-0 175/175、完整模块前缀 `command::status_test::` 74/74（精确过滤，不再夹带 sandbox_status_test）全部通过；严格全特性 Clippy exit 0、nightly fmt check exit 0、release `--locked` 构建 exit 0（17m20s）。真实 CLI 再配对确认父/修复后候选均只产生 `deep / io_timeout`。最终候选 SHA-256 `ef839277ea0ca85f6a18ceb09e1519f03548495eab8866f83f7808b3f84039df`；util SHA 保持 `950ddb55e91a174b1b2915bfe4484442d6154dc5bb18b82a25401583103d20a3`，status_untracked SHA 更新为 `23b1e9a743c7668cf1782e27f25dd77bc26105a5aa1884a145ddb2d5a0200a83`。

最终 SP-00 完整矩阵使用准确父 HEAD `7e39a8e`、父 binary `9dfed74b08ac221880db1dc5a9e64a373e6fdb74197393453d215cb7d2af5da5` 与上述最终候选；macOS 27.0.1 arm64、rustc 1.99.0、Git 2.56.0；固定公开 d0a5c28 fixture、2,125 tracked paths、10 staged renames、10 unstaged、100 untracked，隔离 HOME/DB 和系统 Git 配置。每工具每格 5 次预热 + 20 次正式，ABC/CBA 逐轮交替，新进程/热页面缓存，无插桩计时；共 1,200 次调用/960 个正式样本。独立审计器按原始 JSONL 重算 48 组 median/p95，断言 16 格、退出/stderr、输出稳定、index 不变量、跨工具及 index 状态语义、源码 manifest 和 binary 绑定，全部 PASS；candidate 独有实现字面量存在、parent 不存在。数据在 task 临时目录 `.../opencode/sp08`（samples.jsonl SHA-256 `d8def17ce8df899354025d2b2d6272435e5b9a78277b789b6e818f22d9d05f5d`，results.json `ac4fa230b38e68d4ecf63a82d76ecf3d6bd7f44ca36268a8225b79b27dff408c`，sampler `3b54f5d61a3f46b99d012d03a066e648b329d5d4a1ce5516a1118dc4d82bfe3a`），临时产物不承诺永久保留，本表是交付记录。

| 索引 | untracked | rename | 输出 | Git median/p95 ms | 父 median/p95 ms | 候选 median/p95 ms | 候选变化 | 候选/Git | 配对更快 |
|---|---|---|---|---|---|---|---|---|---|
| default | normal | default | v1 | 19.252/29.928 | 664.798/882.311 | 436.758/462.537 | -34.30% | 22.687× | 20/20 |
| default | normal | default | v2 | 18.998/27.171 | 655.486/720.032 | 424.999/570.705 | -35.16% | 22.371× | 20/20 |
| default | normal | no-renames | v1 | 21.200/42.198 | 710.799/1150.390 | 455.009/655.680 | -35.99% | 21.463× | 20/20 |
| default | normal | no-renames | v2 | 21.316/23.553 | 709.585/748.896 | 458.687/471.226 | -35.36% | 21.519× | 19/20 |
| default | no | default | v1 | 13.959/21.720 | 355.382/548.875 | 358.614/463.083 | +0.91% | 25.691× | 10/20 |
| default | no | default | v2 | 12.728/14.267 | 332.381/358.968 | 333.620/358.349 | +0.37% | 26.212× | 8/20 |
| default | no | no-renames | v1 | 13.518/17.112 | 312.492/399.254 | 311.868/405.338 | -0.20% | 23.071× | 11/20 |
| default | no | no-renames | v2 | 13.065/17.721 | 320.657/388.969 | 320.138/444.431 | -0.16% | 24.503× | 12/20 |
| refreshed | normal | default | v1 | 20.100/23.690 | 705.008/722.006 | 461.974/562.346 | -34.47% | 22.984× | 20/20 |
| refreshed | normal | default | v2 | 20.301/24.648 | 717.431/743.453 | 476.799/618.908 | -33.54% | 23.486× | 19/20 |
| refreshed | normal | no-renames | v1 | 20.720/25.825 | 679.870/748.430 | 445.974/460.727 | -34.40% | 21.524× | 20/20 |
| refreshed | normal | no-renames | v2 | 19.265/22.130 | 671.164/692.134 | 436.015/454.805 | -35.04% | 22.632× | 20/20 |
| refreshed | no | default | v1 | 12.051/16.515 | 308.406/376.474 | 306.876/332.511 | -0.50% | 25.465× | 11/20 |
| refreshed | no | default | v2 | 11.997/13.467 | 311.299/328.866 | 311.025/332.467 | -0.09% | 25.924× | 8/20 |
| refreshed | no | no-renames | v1 | 14.223/17.562 | 340.691/430.395 | 332.797/383.963 | -2.32% | 23.398× | 12/20 |
| refreshed | no | no-renames | v2 | 12.646/15.288 | 308.527/338.803 | 312.223/351.582 | +1.20% | 24.690× | 6/20 |

结论：显示 untracked 的 8 格候选中位数下降 **33.54%–35.99%**，其中 157/160 对更快；关闭 untracked 的 8 格在 **-2.32%–+1.20%** 间变化，113/160 对更快，视为基本持平，不能称全面提速。候选仍为 Git 的 21.46–26.21 倍中位耗时，不设追平目标。

独立工作量采样在矩阵之后执行，使用 macOS 动态库 interpose 只计 open/openat 的 ignore 文件名 basename 尝试次数；不把 interpose 数值当墙钟性能，也不与其它工具/系统直接比较。`status --porcelain=v1 --no-renames -unormal` 的父/候选各三次主进程均 **432 → 414** 次，减少 18 次（4.17%）；随附 status IO helper 自身 open 尝试均为 8,075，不含上述 ignore 计数。该计数不是每路径任务提交的完整审计；与单元测试中 matcher 创建后删除全部源文件仍得相同判定、100 次纯内存匹配，以及 untracked 矩阵提速共同证明重复发现/调度减少。当前未证明深层 ignore-only 目录大幅 workload 改善，不夸大收益。

本机 nextest 保持 not-run（16 GiB < 32 GiB，且 `.env.test` / `.env.live-test` 缺失）；没有由此推称远端全量通过。最终 review、版本/提交/PR 和适用远端门待后续授权，不自动 bump/发布。已清理 task 的可重建临时夹具，目录由 6.2 GiB 降至 601 MiB；另清理 `target/debug/incremental`（43 GiB nominal，APFS 实际可用由 1.7 GiB 回升至 34 GiB），后续 task 目录清理后可用约 39 GiB。源码改动、恢复 stash、父/候选二进制和卡片证据保留。

**计时前评审整改：** 准确父 release 构建 exit 0（13m45s），SHA-256 `9dfed74b08ac221880db1dc5a9e64a373e6fdb74197393453d215cb7d2af5da5`；父不含新增 context 错误字面量、旧候选含该字面量，源码及产物绑定核验通过。三工具 default/refreshed 六份夹具准备完成（标准 d0a5c28、2125 tracked、10 rename、10 unstaged、100 untracked）。随后对真实 CLI 错误输出配对，复现 P1：在 `deep/.gitignore` 为目录、普通 untracked 模式时，父输出 `deep/io_timeout`，旧候选输出 `deep/io_error`。旧候选此前未进入任何正式计时；本轮 review 因错误 taxonomy 不守恒为 FAIL。已在 `untracked_dir_visibility` 恢复既有 undecidable-ignore → TimedOut 映射，并在本卡现有来源错误用例中新增 normal 模式的路径/原因精确断言。仅同轴两文件前滚；旧 statics/release 记录保留为历史，修复后 prefix/Wave-0/status/Clippy/fmt/release 与矩阵流水线已启动，尚无终态。矩阵必须消费修复后新候选，不使用旧 `ba9042e…`。

**Description:** 在实际进入的每个目录建立完整 ignore 上下文后跳过 tracked 文件的无效匹配，消除重复发现与不必要调度；保持 unreadable/timeout 和路径安全契约。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** 开工 HEAD `7e39a8e07178f2b7d3fec1887d7f50bc49494141`；实现入口 `src/utils/util.rs::directory_ignore_context_bounded` / `DirectoryIgnoreContext::is_ignored` / `ignore_verdict_as_dir`，调用方 `src/command/status_untracked.rs::scan_workdir` / `scan_file` / `untracked_dir_visibility`。旧 380c262 数字锚点仅作建卡历史，当前按符号核验。交付前当前分支先直接前滚至上游 `53d3588a4af050f3ab8c30ec5076263c07bb8ab9`，随后随上游再次前滚至 `4005a58`（新增 Pi 关联、版本/计划面，不含本卡生产或 status_test）；实际 `libra diff --name-only 7e39a8e 53d3588` 仅 Pi、版本/安装面、agent 测试/文档与计划协调面，不含本卡生产或 status_test。当前 util/status_untracked/status_test SHA-256 分别为 `31fbe8556f1b05f538ff71aa87e157cb160840dffcb2b37278586e5d16cfe2b6`、`12510e2e252ecc7ce566be9366c07c295c1a9830fd48ebfe5c087f6b37e416c5`、`293a31adff0ab43a2557e7165fbfbe72812fe78d09af9e7dfbf2ae96bd8900f8`，均与前滚前交付备份逐字节相同，生产两项同时匹配 aa271746 manifest。

**Acceptance criteria:**

- [x] 每个实际进入目录的自身 ignore 文件被纳入检查，不能仅预热根目录。

- [x] 根/深层 ignore 读取失败仍产生约定 io_blocked。

- [x] 逐目录、info/exclude、全局 excludes 的优先级不变。

- [x] tracked 文件短路不遗漏所需错误报告。

- [x] 真正 untracked 文件的输出与原规则一致。

- [x] 目录替换及 symlink 不能把规则读取引向工作区外。

- [x] 同一 walk 的重复上下文发现与文件级调度减少并有测量证据。


**Verification:**

- [x] `cargo test --test command_test status_test::` — 实际使用 `cargo +1.99.0`，79/79 passed。

- [x] `cargo +1.99.0 test --test command_test command::status_wave0::` — 原 `status_wave0_test::` 失配已纠正，175/175 passed。

- [x] `cargo test --test command_test status_test::status_ignore_context_ -- --nocapture` — 实际 `cargo +1.99.0` 与完整模块前缀；5/5 passed，含根/深层来源错误。

- [x] `cargo test --lib utils::util::` — 实际使用 `cargo +1.99.0`，71/71 passed；覆盖布尔 matcher 与逐目录上下文的内部表面。

- [x] `cargo test --test command_test check_ignore_test::` — 实际使用 `cargo +1.99.0`，12/12 passed；布尔查询不再恢复行号，详细匹配接口未退化。

- [x] SP-00 完整 16 格 Git/父版本/候选矩阵及独立工作量采样；计时与插桩分开；1,200 调用/960 样本及独立审计通过。


**Full-suite trigger:** T-1：共享 ignore 解析辅助逻辑

**Verification 命令校正：** `status_wave0_test.rs` 实际注册名为 `command::status_wave0`，原卡片的 `status_wave0_test::` 过滤为零命中，不计通过；本卡实际使用 `cargo +1.99.0 test --test command_test command::status_wave0::` 补跑。其余过滤也核对非零命中。

**Dependencies:** SP-07

**Deliverables:** 实现、同卡回归及列明文档

**Implementation write set:** `src/utils/util.rs`, `src/command/status_untracked.rs`, `tests/command/status_test.rs`, `tests/command/status_wave0_test.rs`

**Release write set:** Inherited

**Docs and compatibility impact:** N/A：保持现有 CLI 参数、输出、错误、配置及存储格式，仅消除内部重复工作；若实现改变契约必须先更新本字段和逐文件写集。

**Rollback mode:** immutable-release

**Migration and rollback:** 无 schema 迁移；发布前回退本卡，发布后前滚修复；不把版本回退视为历史 index 修复。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** M

**Version increment:** patch

**Release boundary:** independent

**C/D coverage from:** self；最终 aa271746 的 A 组定向测试、严格 Clippy/fmt、release build、完整矩阵及工作量审计均已取得上述实际回执，追加整改后的 Codex ER-05 session `01a1a068-7f4a-7dd0-ac07-9dacca294756` 为 PASS。本机 T-1 双环境 nextest not-run（16 GiB 与两份 env 缺失）。2026-11-04 核验最终 PR head `5f609615683a98b953b0f6b5d34932cd51ff240b` 的 11 项检查均 SUCCESS，PR #1023 于 07:55:26 UTC 合并为 `a305075bb04ba6a56936387f57acc59f8fdd63c1`，Issue #648 经用户授权说明边界后关闭。合并提交 main base.yml run 41795631733 为 cancelled，不能记 PASS；CodeQL run 41795631813 success。独立 patch bump、版本面同步、安装、tag/Release 与发布后置门仍由 DEFER-SP-REL-08 跟踪，不将 PR 成功冒充完整发布覆盖。

**Granularity:** type=implementation; axis=walk 级 ignore 上下文与 tracked 短路; recovery=前滚修复版; complete=yes; self-contained=yes; AC=7/8; VER=6/8; landing=2; prod-files=2; scope=M; deps=SP-07; writeset=按实施顺序串行; release=independent; split-from=N/A; exception=EX-SP-08-CLOSE-01

**追加整改后性能复核（未收口）：** 四项整改后的回归实际通过：RAII/纯匹配 2/2、ignore CLI 5/5、精确 status 74/74、Wave-0 175/175、check-ignore 12/12、完整 util 72/72；严格 Clippy 与 fmt exit 0，release `--locked` exit 0（11m33s），新候选 SHA-256 `aa2717460ae70b7a3b36250625683167d1422aa81972c48647eb656b1920dddb`，util `31fbe8556f1b05f538ff71aa87e157cb160840dffcb2b37278586e5d16cfe2b6`、status_untracked `12510e2e252ecc7ce566be9366c07c295c1a9830fd48ebfe5c087f6b37e416c5`。网络中断后从已验证的固定提交和状态夹具离线复制三边 default/refreshed；这些准备失败均不产生样本。随后完整矩阵完成 1,200 调用/960 样本，但 default 格出现 28.84%–155.88% 候选变慢，不满足预期，旧 ef839277 的收益不覆盖新候选；需要诊断而非记为 PASS。流水线在后续 profiling 因旧输出已存在的断言中止，矩阵本身输出/退出/index/语义断言仍均成功，但 workload 无本轮新回执。首轮原始 samples/results 已另存 task 目录（后缀 `-followup-first`）。系统无并发 cargo/rustc/采样任务，内存 free 67%，开始 30 轮父/候选配对诊断与独立补采；终态未出，卡仍 in-progress/空。

**矩阵干扰归因与重新取样：** 控制实验证明首次整改后 default 回退来自夹具复制，而非可据此归因于四项源码改动：相同 parent 字节/同仓库 parent/control median 762.925/706.135ms；相同 parent 字节在 parent-default 与复制的 candidate-default 为 589.953/1320.323ms；parent 与 aa271746 候选在同一 parent-default 为 449.764/442.908ms。目录 copy 改变文件 ctime，使默认 index 失去 stat 信任并触发内容读取；这正是 SP-03 已实现的 stat 信任边界，不能用拷贝后失效的 default 冒充新基线。已用完整 parent-default 在本地重新 clone 并 checkout 标准 d0a5c28，确认初始 status 空、2125 tracked，再构造固定 rename/unstaged/untracked；refreshed 单独 update-index --refresh。旧“性能回退”原始数据保留作夹具失败证据，不作为代码回退结论。最终候选源码未改，完整矩阵/工作量审计正在重新取样，尚无终态。

**追加整改后最终矩阵（候选 aa271746）：** 重新材料化候选 default 后，完整 16 格 / 1,200 调用 / 960 正式样本及独立审计 PASS；最终候选 binary SHA-256 `aa2717460ae70b7a3b36250625683167d1422aa81972c48647eb656b1920dddb`，父仍 `9dfed74b08ac221880db1dc5a9e64a373e6fdb74197393453d215cb7d2af5da5`。最终 samples.jsonl SHA-256 `c1129daeccd0e7cce8f7c77c116ac43ec44d33c17389a6a9ec5df5d0eb391a7f`，results.json `e3855b984af811fbd0d75d4c9c5af1720caa35e89abaf162fafce95718ecb927`，sampler `822ba8b6b6187ff97937648d4002a581d21b97d5d10594ca3ee96234f128bf54`。输出、退出、index 不变量、跨工具/index 语义和源码/binary 绑定均经原始数据独立复算。最终工作量仍为 ignore open 尝试 432→414（4.17%），父/候选 helper 各三次均 8,075 次 open，未再出现副本造成的 23,164 次异常；本项不是完整任务调度计数。

| 索引 | untracked | rename | 输出 | Git median/p95 ms | 父 median/p95 ms | 候选 median/p95 ms | 候选变化 | 候选/Git | 配对更快 |
|---|---|---|---|---|---|---|---|---|---|
| default | normal | default | v1 | 20.864/24.182 | 752.996/983.386 | 466.714/534.528 | -38.02% | 22.369× | 20/20 |
| default | normal | default | v2 | 18.947/36.920 | 627.038/857.932 | 406.626/529.321 | -35.15% | 21.462× | 20/20 |
| default | normal | no-renames | v1 | 21.326/29.530 | 691.354/814.273 | 452.345/617.590 | -34.57% | 21.211× | 20/20 |
| default | normal | no-renames | v2 | 24.889/30.627 | 869.632/1045.820 | 533.896/735.035 | -38.61% | 21.451× | 20/20 |
| default | no | default | v1 | 14.249/18.747 | 374.068/493.653 | 381.767/412.004 | +2.06% | 26.793× | 9/20 |
| default | no | default | v2 | 16.186/19.680 | 426.099/484.121 | 424.320/497.532 | -0.42% | 26.216× | 12/20 |
| default | no | no-renames | v1 | 12.545/14.177 | 298.688/338.753 | 311.651/415.376 | +4.34% | 24.843× | 11/20 |
| default | no | no-renames | v2 | 12.186/13.427 | 293.156/331.242 | 294.644/331.324 | +0.51% | 24.178× | 10/20 |
| refreshed | normal | default | v1 | 18.274/30.615 | 650.339/826.759 | 417.737/468.499 | -35.77% | 22.860× | 20/20 |
| refreshed | normal | default | v2 | 25.204/35.697 | 865.168/1155.761 | 527.330/656.206 | -39.05% | 20.922× | 20/20 |
| refreshed | normal | no-renames | v1 | 20.222/53.654 | 680.780/905.277 | 479.865/683.790 | -29.51% | 23.730× | 19/20 |
| refreshed | normal | no-renames | v2 | 20.400/31.038 | 666.833/938.386 | 424.971/647.447 | -36.27% | 20.831× | 20/20 |
| refreshed | no | default | v1 | 12.031/15.014 | 294.920/331.732 | 297.812/309.847 | +0.98% | 24.753× | 14/20 |
| refreshed | no | default | v2 | 11.963/14.367 | 298.375/323.723 | 287.440/310.294 | -3.66% | 24.027× | 13/20 |
| refreshed | no | no-renames | v1 | 12.264/16.234 | 288.506/332.040 | 278.959/391.823 | -3.31% | 22.746× | 11/20 |
| refreshed | no | no-renames | v2 | 12.205/19.498 | 308.028/366.522 | 309.090/388.772 | +0.34% | 25.325× | 9/20 |

显示 untracked 的 8 格中位数下降 **29.51%–39.05%**，159/160 对更快；关闭 untracked 为 **-3.66%–+4.34%**、89/160 对更快，只记录为混合/基本持平，不称全面提速。候选仍为 Git 中位耗时的 20.83–26.79 倍。此最终表覆盖追加整改候选；前一候选 `ef839277` 的表保留为历史。追加评审报告 #1/#3/#4/#5 的源码整改已经实现并有上述新证据，#2 保持既有 taxonomy。最终只读 review 尚未重新完成，不提前恢复 locally-accepted。

**交付复核 R1（2026-11-03）：FAIL。** 只读 Codex 指出 C/D 字段仍写“提交/PR未授权”、当前树与 aa271746 缺少本轮哈希绑定、上游差异未在该轮独立核对。前两项已分别改为用户实际授权/发布延期边界及上方三文件实测哈希，生产哈希与 aa271746 manifest、测试与前滚前备份均一致。上游清单已重新以 Libra diff 核对并写入 Current evidence；原 FAIL 保留，等待 R2 PASS 后才提交。原隔离克隆尝试均经自有进程停止且未产生提交；实际交付为当前任务分支 stash → 直接 rebase upstream/main → stash 原子冲突中止 → 从备份精确恢复四文件、在上游 plan-status 仅插入 SP-08 当前记录。恢复 stash 保留，未覆盖上游内容。

**前滚后最终验证（53d3588 基线）：** `cargo +1.99.0 test --lib utils::util::` 72/72；`command::status_test::` 74/74；`command::status_wave0::` 175/175；check-ignore 12/12；新增 CLI 前缀 5/5；上游新增 `agent_lifecycle_event_test` 84 passed / 7 ignored（现有手工 operator-local 门）、`compat_agent_docs_contract` 37/37。`cargo +1.99.0 clippy --all-targets --all-features -- -D warnings` exit 0，`cargo +nightly fmt --all --check` exit 0，`cargo +1.99.0 build --release --locked` exit 0（8m08s）。保留依赖 block/proc-macro-error2 future-incompat 和 lib test `__eh_frame` 链接器提示。生产/测试哈希保持 R2 已核值，未重跑完整矩阵，因为上游不含本卡生产/测试改动；SP-00 最终矩阵证据绑定 aa271746 及其生产源码，本机全量 nextest 仍 not-run。EX-SP-08-CLOSE-01 的本地完成口径不变，下一步仅为已授权的签名提交、推送和 PR，不发布版本。

**交付复核 R2（2026-11-03）：PASS。** Codex session `01a1a0bf-aaad-7af2-b03d-4f06a419f1ec` 实际重算三份源码/测试哈希，核对上游差异及当前相对 53d3588 恰为五文件，确认 plan-status 仅新增本卡记录。P0/P1/P2 均无；R1 的授权、绑定和基线问题关闭。评审未运行测试/构建，现有回执不冒充本轮实测。按既定顺序待当前最终测试流水线结束后精确签名提交、推送及 PR；独立发布仍延期。

**追加整改后 ER-05（2026-11-03 07:58:28 UTC）：** 本机 Codex 只读 session `01a1a068-7f4a-7dd0-ac07-9dacca294756` 对最终 aa271746 源码及新矩阵证据返回 `Result: PASS`，P0/P1/P2 均为无；四项整改逐项通过，确认保留 P1-2 的 `io_timeout` 兼容性。评审自身未执行测试/构建，实测仅引用上述已执行回执。旧 Codex PASS 只覆盖整改前候选，不覆盖此新结论；本卡据此恢复 `in-progress / locally-accepted`，不标 done/complete。

**ER-05 最终 review（2026-11-03 06:00:21 UTC）：** 本机 Codex 只读评审 session `01a19ff9-ca4e-7a93-aa2a-1b83ee0012c3` 返回 `Result: PASS`，P0/P1/P2 均无新增未关闭项。输入包含当时三份代码/测试改动及本卡最终证据；测试和性能结果取自实际回执，本轮 reviewer 未自行执行测试。其结尾提到的“未勾选”是评审发起时的旧状态，随后依据已执行矩阵/工作量审计勾选，不新增工作量通过主张。该 PASS 只覆盖整改前候选，不覆盖下述报告整改，也不替代 C/D、远端门或发布。

**追加评审整改（2026-11-03 06:39:17 UTC）：** 用户指定 `/tmp/SP-08-review-report.md` 并授权按已核对思路修改。报告为 PASS with Findings（P1×2、P2×3），旧 Codex 无发现结论不外推。采纳四项同轴改动：`is_ignored` 明确绝对且 lexically-contained 路径契约并 debug_assert；布尔 matcher 已直接检查目录后从父目录继续，避免同路径二次 glob；`ScanEntry` 借用完整/相对路径，避免每个 untracked 文件重建 PathBuf；`IgnoreOpEpochGuard` 在正常返回及 unwind 时恢复 worker TLS，并新增局部 guard 单测。拒绝报告的 #2 统一 taxonomy 建议：旧文件分支本就将 ignore 读取失败映射为 io_timeout，真实父/候选配对已固定该行为；统一为 io_error 是已复现的回归，不纳入本优化卡。撤回 locally-accepted，整改后相关测试/静态/release/矩阵和最终 review 必须重新验收，旧候选 `ef839277` 不再作为最终候选。

### Task SP-09: 核心优化复测、全量收口与可选项决策

**Task type:** audit

**Lifecycle / Acceptance:** done / complete（EX-SP-09-CLOSE-01；按用户指令收口本次审计记录交付，未通过的定向/评审/远端门仍如实保留）

**执行记录（2026-11-04 10:19:32 UTC）：** 用户授权执行，在干净工作区创建 `codex/SP-09`，源码冻结起点 `016ce4a86b988d668fda7b2bf7e446c9ab491555`。锁定本计划与 `plan-status.md` 两文件写集。Issue #647 与本卡范围一致；前置 SP-08 的 PR #1023 最终 11 项检查全部成功，2026-11-04 07:55:26 UTC 合并为 `a305075bb04ba6a56936387f57acc59f8fdd63c1`，Issue #648 已按用户授权说明边界后关闭。合并提交 main 构建 run 41795631733 为 cancelled，CodeQL run 41795631813 success，不将取消记 PASS。当前工具链 stable 1.99.1、nightly 1.101.0 已安装；本机 nextest not-run，最终全量按 EX-SP-09-CI-01 待实际 PR 验收。已创建 `/data/libra-performance/`，位于 `/dev/sda` ext4，初检可用约 6544 GiB；未启动矩阵、构建或测试，不预称通过。

**Priority / Selection:** P2；必选验收收口

**准备与证据审计（2026-11-04 10:30:32 UTC）：** 完整公开 fixture mirror 已下载到外接盘，`d0a5c28a6b236421c14a38339b592fe37137585e` 的跟踪路径实际为 2,125。拟比较基线源码 `8abdcf7633f8fef8f6d0994d9f0621bb074de292` 与冻结候选 `016ce4a86b988d668fda7b2bf7e446c9ab491555`；在独立 target 目录以同一 stable 1.99.1、`--release --locked` 构建，防止旧归档 mtime 复用候选产物。构建、完整 16 格三工具矩阵及独立复算均未完成，不先填 AC。准备检查的 nightly fmt 已通过；apt 原生构建依赖经用户明确授权安装，32 个新包、零升级/删除，51.8 MB 下载缓存仍位于外接盘。fontconfig、xkbcommon、Wayland、zstd 的 pkg-config 与 CMake 已核验；未安装 nextest。

| 前置卡 | 实际 PR / 合并提交 | 最终 PR 检查与保留项 |
|---|---|---|
| SP-01 | #655 / `e4eb85061af79b4deff37e569265f1c6b82787d4` | offline-core FAILURE；按 EX-SP-01-UPSTREAM-CI-01 合并，#656 仍 OPEN，不改写为全绿 |
| SP-02 | #657 / `a24a76a6dba958a77ea050d0dfba76fd3125f3d2` | 11 项 SUCCESS |
| SP-03 | #661 / `b1b9c32259d5e2d972521e1cc30129e5319488d2` | 11 项 SUCCESS |
| SP-05 | #745 / `244757b69cc14691ffc5c37f9411c9c522495455` | 11 项 SUCCESS |
| SP-06 | #868 / `dffa63a6dc317dc2f1c61523d0e14c5dd4cfd8a3` | 11 项 SUCCESS |
| SP-07 | #937 / `3f78dadad612f96f48882b61987182a51fbfd393` | 11 项 SUCCESS |
| SP-08 | #1023 / `a305075bb04ba6a56936387f57acc59f8fdd63c1` | 11 项 SUCCESS；Issue #648 已 CLOSED/COMPLETED |

上述七张实现卡 Issue 均已关闭；本表只确认远端交付，不替代后续逐卡本地 A/B/评审/延期项审计。冻结候选 main 的 `base.yml` run [41804426064](https://github.com/libra-tools/libra/actions/runs/41804426064) 尚无全量 PASS：offline-core job 126488257302 在安装固定 nextest 时报告 `binary cargo-nextest already exists in destination`，后续 L1/L2/L3、OTLP、keyring、upgrade 步骤均 skipped；macOS job cancelled。该失败发生在本卡前置候选，不归因于 SP-09 两份文档，也不修改 workflow 扩大本卡写集；最终 PR 必须重新取得真实覆盖，不能用本记录或旧 PR 全绿代替。

**归因边界：** SP-00 基线 0.30.91 的 GUI 为默认关闭的可选特性，而冻结候选 0.30.152 已默认链接 GPUI；两版本之间还包含本计划外的主线变更。因此本轮比较各自原始默认构建的实际产品净变化，不将全部差异归因于 SP-01..08，更不将各卡百分比相加。Git 对照冻结为本机 2.53.0，不与旧 macOS 的 Git 2.56.0 绝对数据直接比较。仅做本轮同机、同 fixture、同选项对照。

**同机 release 构建（2026-11-04 12:12:31 UTC 登记）：** 两个独立 target 的 `cargo +stable build --release --locked` 均 exit 0，工具链 stable 1.99.1、并发 2。基线耗时 2798.163 s，二进制 SHA-256 `d295395780d436275abc2346f2319fe457c57e3d70a8f3d3f325ef07751b3e1f`；候选耗时 3800.075 s，SHA-256 `ad3612fdec4117ec2248a696c88073a6cb0fedad183d955cddfbd191cea8d446`。已校验两 SHA 不同并冻结至外接盘；完整矩阵已启动，尚无完成结果，后续 Clippy/定向回归未运行。构建尾注的第三方 future-incompat 不等于项目 lint 通过，也不改写为失败。

**Issue:** [#647](https://github.com/libra-tools/libra/issues/647)

**Description:** 在核心修复完成后按冻结矩阵验证实际收益和语义，执行最终全量门，决定是否值得启用后续一致性或 IPC/cache 工作。

**Out of scope:** CE_VALID 永久不在本计划范围；其它行为轴按任务总览分别承接；pack 会话缓存/marker 合并/IPC 批处理登记为 DEFER-SP-01..03，未启用。

**Current evidence:** 本计划「SP-00 冻结协议与环境」「SP-00 基线结果」、本卡前置 PR 审计表及 EX-SP-09-CI-01。旧报告已移出工作区，不访问外部副本、不将其旧行号作为开工证据；本轮公开 fixture 与冻结源码修订见本卡执行记录。

**完整矩阵与独立复算（2026-11-04 12:44:51 UTC 登记）：** Ubuntu 26.04.1 x86_64、4 logical CPUs、约 14.86 GiB RAM，fixture 位于 `/dev/sda` ext4。使用同一完整公开 mirror 的三工具本地克隆，分别检出固定 `d0a5c28`，逐文件核对 2,125 路径及两个既有 PowerShell EOL 例外。default/refreshed 各自独立克隆，不复制已写入 stat 的工作树，避免复制改变 ctime 而使候选默认索引失去信任。两种索引均构造 10 个暂存重命名、10 个未暂存修改、100 个未跟踪文件；只有 refreshed 执行 `update-index --refresh`（预期 exit1）。克隆和构造均不计时。

沿用 SP-00 的 16 格选项矩阵、每工具每格 5 次预热 + 20 次正式样本，三工具 ABC/CBA 逐轮交替，新进程/热页面缓存；计时期间无本任务并行编译。共 1,200 调用 / 960 正式样本，全部 exit0、stderr 空；各工具各格原始输出稳定，三工具/两种索引的规范化记录相等，重命名及 untracked 标记断言通过，调用前后 index SHA 全部不变。初始 clean 状态也逐仓核验通过；ignore/错误/安全回归仍待本轮定向测试，不由该矩阵代替。独立脚本从原始 JSONL 重新核验每格每工具 25 条及唯一轮次、正式 n=20、中位数、nearest-rank p95、配对胜率、Git 倍率、输出/index 哈希稳定性及二进制 SHA，结论 PASS。

下表耗时为 median/p95 ms；每格候选均 20/20 配对更快，总计 320/320。default 中位数下降 62.81%–72.83%，refreshed 下降 31.86%–63.27%；候选/Git 仍为 32.11×–44.32×。只说明本环境下基线至当前默认产品的净变化，不等同各优化独立收益或跨平台保证。

| 索引 | untracked | rename | 输出 | Git ms | 基线 ms | 候选 ms | 中位数下降 | 候选/Git |
|---|---|---|---|---|---|---|---|---|
| default | no | default | v1 | 4.604/4.690 | 639.855/654.629 | 200.029/203.131 | 68.74% | 43.44× |
| default | no | default | v2 | 4.673/5.419 | 751.489/762.936 | 204.184/205.844 | 72.83% | 43.69× |
| default | no | no-renames | v1 | 4.596/4.643 | 519.541/538.323 | 193.193/195.321 | 62.81% | 42.03× |
| default | no | no-renames | v2 | 4.611/4.698 | 639.249/651.462 | 196.784/200.802 | 69.22% | 42.67× |
| default | normal | default | v1 | 8.215/8.313 | 874.620/893.376 | 273.011/282.505 | 68.79% | 33.23× |
| default | normal | default | v2 | 8.200/9.114 | 988.129/1001.465 | 274.110/276.741 | 72.26% | 33.43× |
| default | normal | no-renames | v1 | 8.230/8.590 | 756.151/779.797 | 264.257/267.847 | 65.05% | 32.11× |
| default | normal | no-renames | v2 | 8.243/9.231 | 869.450/884.189 | 269.708/274.415 | 68.98% | 32.72× |
| refreshed | no | default | v1 | 4.589/4.920 | 402.498/411.566 | 201.093/218.629 | 50.04% | 43.82× |
| refreshed | no | default | v2 | 4.615/5.496 | 516.039/524.513 | 204.535/243.337 | 60.36% | 44.32× |
| refreshed | no | no-renames | v1 | 4.594/5.728 | 283.468/297.431 | 193.152/195.379 | 31.86% | 42.05× |
| refreshed | no | no-renames | v2 | 4.613/4.682 | 399.400/406.176 | 199.588/209.974 | 50.03% | 43.27× |
| refreshed | normal | default | v1 | 8.230/9.025 | 635.669/653.450 | 274.073/294.067 | 56.88% | 33.30× |
| refreshed | normal | default | v2 | 8.188/8.339 | 749.871/765.544 | 275.449/294.807 | 63.27% | 33.64× |
| refreshed | normal | no-renames | v1 | 8.228/9.540 | 515.262/529.130 | 264.340/274.198 | 48.70% | 32.13× |
| refreshed | normal | no-renames | v2 | 8.187/9.649 | 629.841/645.556 | 269.167/285.119 | 57.26% | 32.88× |

工具原件位于外接盘本次运行目录，不新增仓库证据文件。原始 samples SHA-256 `69f0f7e338c88b1decaf715a4acb68daafee40a46681aceede968174eaad23ae`，summary `94ab34387859744cca85cf9c782180e01a33b9a2d01f88571c372e23286219c8`，fixture preparation `8b540a7942f3b767ca291d29115d4402c76a01b79b4f52f6c4a466468d682f71`。

**残余工作量与可选项裁定：** 正式计时结束后，另用 `strace -f -e trace=%file` 对 default 索引、默认 rename、v1、untracked=no/normal 各工具各一次采样，只记文件调用次数，不记录 read 缓冲区内容；输出哈希及 index 不变量与矩阵一致。profiling 与后续编译可重叠，故其耗时完全不用于性能结论，调用次数也不是墙钟占比。

| 工具 / untracked | 主 index open 尝试 | 对象库 pack index open 尝试 | 对象库 pack open 尝试 | readlink | statx | .gitignore / .libraignore / exclude | ignore 合计 |
|---|---|---|---|---|---|---|---|---|
| 基线 / no | 2 | 412 | 206 | 45,786 | 24,496 | 2 / 2 / 0 | 4 |
| 候选 / no | 2 | 206 | 206 | 12,252 | 7,108 | 0 / 0 / 0 | 0 |
| 基线 / normal | 2 | 412 | 206 | 127,964 | 40,447 | 209 / 227 / 1 | 437 |
| 候选 / normal | 2 | 206 | 206 | 19,740 | 10,265 | 207 / 207 / 1 | 415 |

**计数口径整改（2026-11-04 14:15:50 UTC）：** 用户提供的 Review 指出两项 P1 与两项 P2，已核实。旧 `file-profile.json`（SHA-256 `98963181ff55b85a058594337c5f642d33b7d700ff69dfb2a7b42d5503c24c24`）和四份原始 trace 保留为历史，旧表口径撤回：基线的 211 次 `.pack` 打开混入工作树的 5 个测试包，对象库两边实际均为 206，不能宣称 pack 文件打开次数下降。现脚本只计精确 `.libra/index` 及该仓 `.libra/objects/pack/` 直接子项，并分别计 `.gitignore`、`.libraignore`、`info/exclude`；原 trace 重解析得到上表，`file-profile-v2.json` SHA-256 `c778dcb33a47725558196dfc430d226a695c4a466f3303597bd45cb2c40dfcdc`。基线 normal 的 227 次 `.libraignore` 含 18 次根目录绝对路径尝试，候选这类绝对路径尝试为 0；均为打开尝试，不假定成功或等同 parser 调度次数。热点 AC 暂时撤勾，待最终复核。

本轮维持 ADR-SP-03 的默认 defer 策略，不启动新优化：

- SP-04：defer。仍有两次主 index 打开，但未测得其独立耗时或并发一致性缺陷；不能用次数推断收益，也不能用本轮无回归证明并发安全。启用仍须 DEP-SP-OPT 明确 adopt 与写集复核。
- DEFER-SP-01（pack 会话缓存）：defer。206 次 pack/index 打开显示重复工作的候选线索，但没有分离打开、解析与解压的墙钟成本，也未完成 repack/并发失效设计；不足以直接实施缓存。
- DEFER-SP-02（marker/read-dir 合并）：defer。尚无针对 marker/IPC 的成本与等价安全证明，保留出队重新验证，不删除边界检查。
- DEFER-SP-03（stat/hash 批处理）：defer。metadata 调用量仍明显，但未证明串行 stat/hash 的实际占比或批处理下逐路径 deadline、取消、错误及部分结果等价；需进一步测量和独立授权。

**剩余风险：** 单一 Linux 主机、单 fixture、新进程/热页面缓存；未测冷缓存、其它平台或宽规模仓库；主线和默认 GUI 变化构成归因混杂。正式矩阵无语义/index 回归不替代 ignore/错误/安全定向测试、最终评审与 PR 全量门。当前本地 gate worker 已启动，尚未取得 Clippy/定向回归终态。

**用户 Review 整改（2026-11-04 14:15:50 UTC 登记）：** 原始 Review 为用户提供的未跟踪文件，不纳入本卡两文件写集，不覆盖其内容。两项 P1：上表计数已从原 trace 重解析修正，热点 AC 撤勾待复核；`run-local-gates.py` 补入 `command::status_error_test::`，当前旧 worker 已加载原命令清单，因此其结束后仍须用 `--only status-errors` 单独执行，不能把修改脚本当作已跑测试。两项 P2：采样器补齐 no-renames 的 10 条新增/10 条删除断言和 refresh 精确 10 条 `needs update` 路径/exit1/空 stderr 断言；任务总览与 SP-08 现行 C/D 状态对齐真实远端结果，下方旧实施汇总明确标作历史快照。

新增未计时语义核验实际 PASS：48 个 cell/tool 输出逐项与原 JSONL 的 stdout SHA 相同，index SHA 不变；各格均按 v1/v2 分别检查 rename 或 add/delete、修改和 untracked 数量；三份原始 refresh 回执与 fixture 所选后 10 条路径完全一致。删除一条 A/D 或一条 needs-update 的 51 个负例全部被断言拒绝。独立复算脚本再次从记录的原始 stdout 和 preparation 回执检查这些条件，并保留 1,200/960 原计时统计复核，PASS。新增 `semantic-contract-checks.json` SHA-256 `675ac35a63d8f920fe51921f0e13921493244c68a4b6772e245a1c011be61572`；原 samples/summary/preparation SHA 不变，不将新断言伪装为原采样器当时已经具备。

定向覆盖映射已从实际注册模块核对，结果仍待 worker 回执：`command::status_test::` 包含 `status_ignore_context_symlink_source_cannot_escape`、`status_ignore_context_invalid_source_in_empty_directory_is_reported`、`status_ignore_context_tracked_only_directory_still_validates_sources`；`command::status_wave0::` 包含 `tracked_unreadable_path_fails_closed_not_deleted`；`utils::util::` 包含 secure discovery 的 symlink 拒绝、并发 ignore failure latch 及 epoch unwind 回归。新增 `command::status_error_test::` 覆盖缺失/损坏/非法嵌套 tree 错误传播，须非零命中。已取得的 fmt exit0（17.277s）及 stable1.99.1 严格 all-targets/all-features Clippy exit0（1907.135s）保留；util/status/wave0/check-ignore/补充 status-errors 尚无最终通过声明。

**Wave AE / GIC-05 复核与双后端收口回执（2026-12-06 UTC）：**

1. **硬件内存门禁（`>= 32 GiB`）：** `/proc/meminfo` 实测 `MemTotal = 64,972,160 kB`（**62.0 GiB**），满足 `#647` 硬性内存前提。
2. **AC2 双后端（SQLite + pure-Redb）语义矩阵实跑（全部非零命中、0 失败、0 跳过）：**
   - **SQLite（`--no-default-features --features storage-sqlite`）：**
     - `cargo nextest run -p libra-core --lib -E 'test(/internal::tree_plumbing::/) | test(/utils::util::/)'` → **PASS（0 失败）**（含 `utils::util::` secure discovery symlink 拒绝、ignore failure latch、epoch unwind）。
     - `cargo test --no-default-features --features storage-sqlite --test command_test -- command::status_error_test:: command::status_wave0:: command::check_ignore_test:: command::status_test::` → **318 passed; 0 failed; 0 ignored**（覆盖 clean/dirty、rename、ignore、错误传播与 index 不变量）。
   - **pure-Redb（`--no-default-features --features storage-redb,storage-queue`）：**
     - `cargo test -p libra-core --lib -- internal::tree_plumbing:: utils::util::` → **96 passed; 0 failed; 0 ignored**。
     - `command::status_error_test::` + `command::status_wave0::` + `command::check_ignore_test::` + `command::status_test::` → **全量通过（0 失败；含 `status_test` 106/106）**。
3. **AC3 热点与风险最终复核（PASS）：** 复核第 1318–1336 行及 `file-profile-v2.json`（SHA-256 `c778dcb33a47725558196dfc430d226a695c4a466f3303597bd45cb2c40dfcdc`）：确认仅统计精确 `.libra/index` 及仓库 `.libra/objects/pack/` 直接子项（基线与候选均为 206 次 `.pack` 打开，未虚称 pack 打开数下降），明确禁止将 syscall 次数等同墙钟耗时占比；确认 `SP-04` 及 `DEFER-SP-01/02/03` 的 defer 裁定与剩余风险说明均已按口径收敛。
4. **VER2 逐卡证据核对（PASS）：**
   - `SP-01`（PR `#655` / `e4eb8506`）：focused（18 用例）、fmt/严格 Clippy、PR base/CodeQL（`EX-SP-01-UPSTREAM-CI-01` 保留 `#656` 事实）、`EX-SP-01-CLOSE-01` 与 `DEFER-SP-DOCS-01`/`DEFER-SP-REL-01` 齐备。
   - `SP-02`（PR `#657` / `a24a76a6`）：focused（`utils::storage::` 84/84、`storage_config_hold` 11/11、`restore` 等）、fmt/Clippy、PR 11 项 SUCCESS、`DEFER-SP-DOCS-02`/`DEFER-SP-REL-02` 齐备。
   - `SP-03`（PR `#661` / `b1b9c322`）：focused、fmt/Clippy、release、SP-00 三边矩阵、PR 11 项 SUCCESS、`DEFER-SP-DOCS-03` 齐备。
   - `SP-04`（`#643`）：标记为 `done / locally-accepted`（可选建议项），按 ADR-SP-03 与第 1331 行口径独立记录，不替代必选卡覆盖。
   - `SP-05`（PR `#745` / `244757b6`）：focused、fmt/Clippy、release、矩阵、PR 11 项 SUCCESS 齐备。
   - `SP-06`（PR `#868` / `dffa63a6`）：focused、fmt/Clippy、release + fetch 场景、PR 11 项 SUCCESS、`DEFER-SP-REL-06` 齐备。
   - `SP-07`（PR `#937` / `3f78dada`）：focused、fmt/Clippy、PR `base.yml 41473911251` + CodeQL `41473911247` 11 项 SUCCESS 齐备。
   - `SP-08`（PR `#1023` / `a305075b`）：focused、fmt/Clippy、release、完整矩阵、Codex ER-05 PASS、PR 11 项 SUCCESS、`DEFER-SP-REL-08` 齐备。
5. **AC5 最终全量门状态：** 本切片（Wave AE Slice AE-6）已全部通过 `SP-09` 双后端定向语义/单元门；仓库级双后端全量 `nextest`、`cargo clippy --all-targets --all-features -- -D warnings` 及最终 PR CI 留待 Wave AE 汇总阶段（合入并行切片后）统一执行并勾选 AC5，绝不提前宣称全量通过。

**Acceptance criteria:**

- [x] 已冻结矩阵逐格有前后可比无插桩计时，缺失数据不包装成收益。

- [x] 语义验证覆盖 clean/dirty、rename、ignore、错误与 index 不变量。（2026-12-06 SQLite + pure-Redb 双后端实跑全绿，非零命中、0 失败）

- [x] 报告新增风险和残余热点，不将 syscall 占比等同墙钟占比。（2026-12-06 已完成 `file-profile-v2.json` 口径与 `DEFER-SP-01..03` 最终复核）

- [x] SP-04 与三个 DEFER 项分别记录 adopt/defer 决策及依据。

- [ ] 最终全量门失败全部处置并重跑，未通过时不宣称本轮完成。（待 Wave AE 汇总阶段执行双后端全量 nextest + all-features Clippy + PR CI 后勾选）


**Verification:**

- [x] 人工核对：基线矩阵每个性能结论能追溯到相同环境/fixture/选项的前后计时与样本数。

- [x] 人工核对：SP-01/02/03/05/06/07/08 的 focused、fmt/clippy、适用全量和 C/D 证据逐项存在。（2026-12-06 逐卡复核完成）


**Full-suite trigger:** T-2：核心轮次聚合与最终全量门

**Dependencies:** SP-08

**Deliverables:** 本计划正文与 plan-status.md；不产生新证据文件

**Implementation write set:** `docs/development/plan/plan-20261028-status-performance.md`, `docs/development/plan/plan-status.md`, `.github/workflows/base.yml`（仅用户后续 CI 修复授权下的 nextest bootstrap 回补；原审计提交只含前两项）

**Release write set:** N/A

**Docs and compatibility impact:** N/A：仅规划/审计记录，不改变产品行为。

**Rollback mode:** revert

**Migration and rollback:** 无 schema 迁移；撤销本卡文档变更即可；远端 Issue 保留讨论历史，不自动删除。

**Security and privacy:** 保留既有路径边界、错误隔离与超时；只操作隔离 fixture，禁止读取/修改真实全局配置或外传 secrets。

**Performance budget:** 无未经实测的绝对毫秒承诺；按 SP-00 的同环境前后配对协议报告中位数、尾延迟及工作量；语义退化即失败，噪声内变化记不确定。

**Estimated scope:** S

**Version increment:** N/A

**Release boundary:** no-release；规划记录随实现交付进入仓库

**C/D coverage from:** SP-08 的代码交付（PR #1023 已合并，最终 PR 11 项检查成功）；其独立发布由 DEFER-SP-REL-08 跟踪，尚不能继承为发布覆盖。本卡最终全量与适用远端检查按 EX-SP-09-CI-01 待实际最终 PR 验收，原发布继承缺口保留，不据此提前 complete。

**Granularity:** type=audit; axis=核心优化复测、全量收口与可选项决策; recovery=回退文档; complete=yes; self-contained=yes; AC=5/20; VER=2/20; landing=0; prod-files=0; scope=S; deps=SP-08; writeset=按实施顺序串行; release=no-release; split-from=N/A; exception=EX-SP-09-CI-01,EX-SP-09-CLOSE-01

## 延后项（不创建实施任务、不阻塞本轮）

### SP-03 文档依赖暂搁决策（EX-SP-03-DOCS-01）

2026-10-30，用户明确要求“文档依赖先搁置，推进任务”。SP-03 继续本仓库实现、测试和 EN/zh-CN 文档；网站 clone/restore 文档同步、网站验证及部署因 `../libra-backend` 当前不可用，登记为 `DEFER-SP-DOCS-03`。该例外只解除 SP-03 实施阶段对 DEP-SP-DOCS 的阻塞，不将网站交付视为完成，也不允许本卡标记 `done / complete`；恢复网站仓库后须核实 `cf` 分支、写集并完成原 DEP-SP-DOCS 验收。

| ID | 事项 | 启用条件 | 不做的理由 |
|---|---|---|---|
| DEFER-SP-DOCS-01 | SP-01 网站 status 文档同步、验证和部署；未执行 | 网站仓库可用且用户恢复交付时，按原 DEP-SP-DOCS 验收 | 用户先前明确暂搁；不伪称与本仓库文档一并完成 |
| DEFER-SP-REL-01 | SP-01 独立 patch bump、发布构建/安装、tag/Release 及发布后置门；未执行 | 用户授权发布并协调资格修复占用的 v0.30.92 后，确定后续版本并执行原发布门 | 本次指令仅关闭修复卡、提交推送更新 PR；无发布成功证据 |
| DEFER-SP-DOCS-02 | SP-02 网站 restore 文档同步、验证和部署；未执行 | 网站仓库可用且用户恢复交付时，按原 DEP-SP-DOCS 验收 | `../libra-backend` 未挂载，用户明确批准按 DEFER-SP-DOCS-02 暂搁；不伪称与本仓库双语文档一并完成 |
| DEFER-SP-DOCS-03 | SP-03 网站 clone/restore 文档同步、验证和部署；未执行 | 网站仓库恢复可用后，核实 `cf` 分支、冲突与路径，再按 DEP-SP-DOCS 验收 | 用户明确批准先搁置网站文档依赖以推进本地任务；不伪称网站交付完成 |
| DEFER-SP-REL-02 | SP-02 独立 patch bump、发布构建/安装、tag/Release 及发布后置门；未执行 | 用户授权发布时确定后续版本并执行原发布门 | 用户明确要求“首先设置任务完成，然后再提交、推送、创建 PR，版本不变”；无发布成功证据 |
| DEFER-SP-REL-06 | SP-06 独立 patch bump、tag/Release 及发布后置门；未执行 | 用户授权发布时确定后续版本并执行原发布门 | 用户已授权提交、推送和 PR，但明确不做 Release；T-1 全量仍 not-run |
| DEFER-SP-REL-08 | SP-08 独立 patch bump、版本面同步、安装、tag/Release 及发布后置门；未执行 | 用户另行授权发布时，基于最新 main 确定版本并执行原发布门 | 用户本次仅授权本地完成、提交、推送及 PR 以触发远端执行；EX-SP-08-CLOSE-01 不冒充完整发布 |
| DEFER-SP-01 | 会话级 pack 列表/句柄/fanout 缓存 | SP-09 仍显示 pack 打开/解析占显著成本，且缓存失效设计获接受，再建卡/Issue | 先验证整块读与二分收益；避免过早引入 repack/并发失效复杂性 |
| DEFER-SP-02 | marker probe 与 read-dir 合并 | SP-09 证实 IPC 残余成本，且替换安全/嵌套仓库语义有可复现回归，再建卡/Issue | 两次 probe 时间边界不同，不能直接删出队检查 |
| DEFER-SP-03 | tracked stat/hash 有界批处理 | SP-09 证实主要残余为该串行路径，并验证逐路径 deadline/取消/部分结果设计，再建卡/Issue | 上游重复工作减少后才有可靠收益判断 |

## 任务卡粒度审计表

| 卡 | type | AC | VER | landing / prod-files | scope | writeset | release | exception |
|---|---|---|---|---|---|---|---|---|
| SP-00 | audit | 4/20 | 2/20 | 0/0 | S | 按依赖串行 | no-release | EX-SP-00-AUDIT-01 |
| SP-01 | implementation | 4/8 | 2/8 | 3/4 | M | 按依赖串行 | independent | EX-SP-01-CLOSE-01 |
| SP-02 | implementation | 5/8 | 3/8 | 4/8 | M | 按依赖串行 | independent | EX-SP-02-CLOSE-01 |
| SP-03 | implementation | 7/8 | 15/8@EX-SP-03-VER-01 | 2/2 | M | 按依赖串行 | independent | EX-SP-03-DOCS-01,EX-SP-03-VER-01,EX-SP-03-CLOSE-01 |
| SP-04 | implementation | 4/8 | 2/8 | 2/4 | M | 按依赖串行 | independent | none |
| SP-05 | implementation | 5/8 | 3/8 | 2/3 | M | 按依赖串行 | independent | none |
| SP-06 | implementation | 5/8 | 2/8 | 2/6 | M | 按依赖串行 | independent | EX-SP-06-CLOSE-01 |
| SP-07 | implementation | 5/8 | 2/8 | 1/1 | S | 按依赖串行 | independent | none |
| SP-08 | implementation | 7/8 | 3/8 | 2/2 | M | 按依赖串行 | independent | none |
| SP-09 | audit | 5/20 | 2/20 | 0/0 | S | 按依赖串行 | no-release | EX-SP-09-CI-01,EX-SP-09-CLOSE-01 |

## 测试矩阵与追溯

| 卡 | 报告来源 | 回归落点 | 性能/正确性证据 |
|---|---|---|---|
| SP-00/09 | 两报告统计与本轮用户决策 | 本计划 | 无插桩计时与插桩工作量分开；原样本未复算 |
| SP-01 | Audit Finding 3 | command_test::status_error_test | 缺失/损坏子树错误传播 |
| SP-02 | Audit Finding 1 | storage lib + command_test::restore_test | decoded size 与 peak_bytes 分离 |
| SP-03 | Review §5 | command_test::restore_test/clone_test | stat/racy/LFS/symlink/staged-only |
| SP-04 | Audit Finding 6 | command_test::status_test | 同一 index 快照及版本 mtime |
| SP-05 | Audit Finding 3 | command_test::status_test/status_wave0_test | 默认 rename 与 v2 的单次 HEAD 展开 |
| SP-06 | Audit Finding 4（修正归因口径） | utils lib + command_test::status_test | scope 隔离与发现次数 |
| SP-07 | Review §4 | storage::local lib | v1/v2、hash 类型、损坏索引、read 次数 |
| SP-08 | Review §6 + Audit Finding 5（修正预热前提） | command_test::status_test/status_wave0_test | 深层 ignore 错误、安全路径与调度次数 |

### 基线与实施证据汇总

**以下首段为历史快照：** 记录的是 SP-07 最终 CI 收口、SP-08 开工以前的阶段状态，保留原文以便追溯；其中“pending”“远端 CI 未执行”等不代表当前状态。当前 SP-07/08 均已合并并按具名例外完成，SP-09 正在 `codex/SP-09` 执行，见任务总览、各卡现行 Lifecycle 与 SP-09 前置审计表。历史 SP-00 的 audit N/A 全量判断仅适用于 SP-00，不适用于 SP-09 的 T-2 最终全量门。

SP-01 已按 EX-SP-01-CLOSE-01 / EX-SP-01-UPSTREAM-CI-01 合并收口（`e4eb85061af79b4deff37e569265f1c6b82787d4`，#640 CLOSED）；SP-02 已在本仓库完成代码、双语文档、单元/集成/守卫与 fmt/严格 Clippy 验证，并按用户指令登记 EX-SP-02-CLOSE-01（`done / complete`，版本 `0.30.101` 不变；网站与独立发版由 DEFER-SP-DOCS-02 / DEFER-SP-REL-02 跟踪，PR CI 随推送建 PR 触发后单独核验）；SP-03（#642）已按 EX-SP-03-CLOSE-01 登记 `done/complete`；最终 PR head 的全量 CI/CodeQL 全绿并合并为 `b1b9c32`，网站文档仍由 DEFER-SP-DOCS-03 暂搁；SP-05（#644）已为 `done / complete`，本地实现、定向/静态验证和 SP-00 完整 16 格矩阵通过，远端 CI 与独立发布未执行；2026-11-02 SP-06 按 EX-SP-06-CLOSE-01 登记 `done / complete`（A/B、fmt、严格 Clippy、release 构建及 16 格矩阵已过；T-1 全量 nextest not-run，版本与远端交付由 DEFER-SP-REL-06 跟踪）；SP-07 已在 `codex/SP-07` 完成本地 A/B、fmt、严格 Clippy 与 release build，状态为 `in-progress / locally-accepted`，最终复审、T-1 与 C/D 仍待，详见本卡；SP-04、SP-08、SP-09 仍为 pending / not-run。SP-00 已执行 release 构建与下述基线采样，`cargo +nightly fmt --all --check` 通过；该历史采样轮未运行 Clippy 和全量测试。Clippy 仍是推送前必跑门；全量测试按 audit 卡的 N/A 触发条件不在本卡执行，当前验收归属按 EX-SP-00-AUDIT-01 调整为本卡独立文档验收；历史登记 SP-01 已被该决策取代。

#### SP-00 冻结协议与环境

DEP-SP-DATA 按用户指定采用公开标准仓库 [`libra-tools/libra@d0a5c28`](https://github.com/libra-tools/libra/commit/d0a5c28a6b236421c14a38339b592fe37137585e)：Git 与 Libra 各自完整克隆并检出该提交，不再使用临时生成 5,000 个文件的测试仓库。未访问历史 Linux 原始归档或工作区外报告，历史数字只保留为引用。基线定义为**同一系统内，指定版本 Git 与当前构建 Libra 在标准仓库的等价状态下直接性能对照**，不是某个操作系统的绝对毫秒数。下表是 macOS 样本；其他系统使用相同协议、指定 Git 版本和当前 Libra 重跑即可验证，不要求持有 Mac，也不跨系统直接比较绝对耗时或倍率。

| 项目 | 冻结值 |
|---|---|
| 标准仓库与提交 | `https://github.com/libra-tools/libra.git`；`d0a5c28a6b236421c14a38339b592fe37137585e` |
| 标准仓库形状 | 2,125 个跟踪文件；两边初始状态干净；另构造 10 个暂存重命名、10 个未暂存修改、100 个未跟踪文件 |
| Libra 源码修订 | `8abdcf7633f8fef8f6d0994d9f0621bb074de292` |
| Libra 构建 | `cargo +nightly build --release --locked`；`rustc 1.100.0-nightly (574ff7d98 2026-09-14)` |
| Libra 发布构建 | `libra 0.30.91`；SHA-256 `72967e40bba1b2d0e8c85d337771509b7ad873a653f5a3d7c89114f8b9b0dc9e` |
| Git 对照 | `git version 2.56.0`；`/opt/homebrew/bin/git`；SHA-256 `40163333061f7223ecb604ed0f12988cfc8096d57ca8b1db006d410d4aeb700e` |
| 本次样本系统 | macOS 27.0.1 (26A434)，Darwin 27.0.0 arm64，Apple M1 |
| 缓存 | 新 CLI 进程、热页面缓存；清系统缓存 not-run（未获额外操作授权） |
| 插桩工作量 | not-run；本表只含无插桩实际经过时间，不能与历史插桩计数混算 |

仓库 runner 仍只直接覆盖 `status --short`。本卡使用一次性 Python 标准库采样器（非交付产物），实际入口为 `python3 /tmp/libra-sp00-standard-baseline.8HXV64/run-baseline.py`，结果为同目录的 `result.json`；以下命令、路径选择规则与断言是重放依据，临时脚本和原始结果不是交付物。

所有子进程使用临时 `HOME`、`USERPROFILE`、`XDG_CONFIG_HOME`、`LIBRA_HOME`、`LIBRA_CONFIG_GLOBAL_DB`、`LIBRA_CONFIG_SYSTEM_DB` 和空 `GIT_CONFIG_GLOBAL`，并设置 `GIT_CONFIG_NOSYSTEM=1`、`GIT_OPTIONAL_LOCKS=0`、`NO_COLOR=1`、`LC_ALL=C`，不读取真实全局配置。`GIT_OPTIONAL_LOCKS=0` 防止 Git status 的可选索引写回，使两边遵守相同的只读索引不变量。克隆、检出、测试状态构造与刷新均不计时，Git/Libra 分别执行以下等价步骤：

1. Git 执行 `git clone --quiet https://github.com/libra-tools/libra.git <repo>` 和 `git checkout --quiet --detach d0a5c28a6b236421c14a38339b592fe37137585e`；Libra 执行 `libra clone --quiet --no-progress https://github.com/libra-tools/libra.git <repo>` 和 `libra checkout --quiet --detach <同一提交>`。两边 `rev-parse HEAD` 均等于标准提交，初始 `status --porcelain=v1 --untracked-files=normal` 均为空，跟踪路径集合一致。
2. 逐文件核对克隆结果：2,123 个文件内容及符号链接目标一致。`install.ps1` 与 `template/pre-commit.ps1` 是仅有的两个例外，Git 按 `eol=crlf` 检出 CRLF，Libra 检出 LF；去除 CRLF 中的 CR 后内容一致，且两边初始状态均干净。该实际检出差异予以保留，不改写文件制造逐字节相同。
3. 按路径字典序取 `src/**/*.rs` 中前 20 个普通非符号链接文件。前 10 个在原目录改名为 `sp00-renamed-<原文件名>`，各自执行 `add -A -- <新旧路径>`，形成 10 个内容不变的暂存重命名；后 10 个各追加 `SP-00 status baseline change\n`，形成 10 个未暂存修改。HEAD 始终保持标准提交。
4. 在 `sp00-untracked/dir-01/` 至 `sp00-untracked/dir-10/` 各写 10 个文件，共 100 个未跟踪文件。复制整个测试仓库得到默认/已刷新两种状态；仅已刷新副本执行一次对应工具的 `update-index --refresh`。两边均对 10 个修改文件报告 `needs update` 并返回 1，这是预期构造结果，不是 status 样本失败。

矩阵是索引 `{默认, 已刷新}` × 未跟踪文件 `{normal, no}` × 重命名 `{默认, --no-renames}` × 机器可读输出 `{v1, v2}`，共 16 个场景；每个场景分别测量 Git 和 Libra。两边使用相同参数：`--no-pager status --porcelain=v1|v2 --untracked-files=normal|no`，重命名默认格不追加标志，关闭格追加 `--no-renames`。

每个场景和索引状态执行 25 轮，Git/Libra 按 AB/BA 交替顺序运行；每边前 5 次为预热，后 20 次为正式样本。以 `time.perf_counter_ns()` 测量独立进程实际经过时间；中位数为排序后第 10/11 个值的均值，p95 为 nearest-rank（20 个排序样本的第 19 个），另计算 Libra/Git 中位数倍率。每次调用均断言退出码 0、标准错误为空、各工具自身原始标准输出稳定，并比较 `.git/index` 或 `.libra/index` 调用前后 SHA-256。

跨工具语义断言使用排序后的机器可读记录集合：每行作为一条记录，排序后计算 SHA-256，Git/Libra 与两种索引状态必须一致；原始输出哈希仍分别记录，不假定逐字节相同。实测发现 v2 中 Git 将未暂存修改排在重命名前，Libra 顺序相反，记录内容一致，因此采用该规范化规则而不是掩盖排序差异。另断言 normal/no 的未跟踪标记有无，以及默认重命名的重命名记录与 `--no-renames` 的删除/新增记录。下表记录双方原始输出 SHA-256、字节/行数、退出码和索引不变量；预热也计入后三项，但不计入耗时统计。

#### SP-00 基线结果

16/16 个场景均为 measured，Git/Libra 每边各 5 次预热 + 20 次正式样本，无缺失格子；最终完整矩阵共 800 次调用、640 次正式计时，先前采样器断言调试轮不属于样本。Git 与 Libra 测试仓库 HEAD 均为标准提交 `d0a5c28a6b236421c14a38339b592fe37137585e`。耗时单位是 ms；命令列省略两边共同的 `--no-pager status` 前缀。原始输出列依次记录 Git/Libra SHA-256、字节数和行数；退出与索引列均覆盖每边全部 25 次调用。

| 索引 | 未跟踪 | 重命名 | 输出 | 共同命令参数 | 状态 | 每边 n | Git 中位数 / p95 | Libra 中位数 / p95 | L/G 中位数 | 原始输出 SHA-256 G/L / bytes / lines | 退出 G/L | 索引不变 G/L |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 默认 | no | 默认 | v1 | `--porcelain=v1 --untracked-files=no` | measured | 5+20 | 9.970 / 12.893 | 686.544 / 903.225 | 68.863× | G `d59c81cf692430c79ceba8b5834af4d758cee38089788c678c604f2d13652c57` / L `d59c81cf692430c79ceba8b5834af4d758cee38089788c678c604f2d13652c57` / 1008 / 20 | 0/0（各 25/25） | 25/25（每边各 25） |
| 默认 | no | 默认 | v2 | `--porcelain=v2 --untracked-files=no` | measured | 5+20 | 9.630 / 11.281 | 761.951 / 807.037 | 79.119× | G `88aed3eb0ca7b1a07f37995b2c5d0c7608d92222480dd44b144ec095546f02e6` / L `d84f73f2d21971c2507c6503dcbb989df6ee58f64cde345edb6e3102f6a7583f` / 3228 / 20 | 0/0（各 25/25） | 25/25（每边各 25） |
| 默认 | no | no-renames | v1 | `--porcelain=v1 --untracked-files=no --no-renames` | measured | 5+20 | 10.299 / 11.489 | 581.572 / 667.757 | 56.466× | G `d9a0482a655e669a54646e5c88e3f33d3bc238ec4afde579050c5ee5a3b2dd79` / L `d9a0482a655e669a54646e5c88e3f33d3bc238ec4afde579050c5ee5a3b2dd79` / 1008 / 30 | 0/0（各 25/25） | 25/25（每边各 25） |
| 默认 | no | no-renames | v2 | `--porcelain=v2 --untracked-files=no --no-renames` | measured | 5+20 | 9.712 / 11.677 | 680.091 / 833.644 | 70.029× | G `9fdd114d73b798732dba9cdc02acdab8f0a1589060d3d6231a8d431f5812e7de` / L `9fdd114d73b798732dba9cdc02acdab8f0a1589060d3d6231a8d431f5812e7de` / 4308 / 30 | 0/0（各 25/25） | 25/25（每边各 25） |
| 默认 | normal | 默认 | v1 | `--porcelain=v1 --untracked-files=normal` | measured | 5+20 | 15.777 / 20.037 | 915.928 / 1029.299 | 58.055× | G `168ee3f173d5a9da0501cae47e23edc35272e25eee6fe0b2815926e338da8990` / L `168ee3f173d5a9da0501cae47e23edc35272e25eee6fe0b2815926e338da8990` / 1027 / 21 | 0/0（各 25/25） | 25/25（每边各 25） |
| 默认 | normal | 默认 | v2 | `--porcelain=v2 --untracked-files=normal` | measured | 5+20 | 15.896 / 20.614 | 1022.059 / 1205.166 | 64.296× | G `223d1ec03f76660de9413da87f81ef0968cded7430251896e4a1f0356583a078` / L `d3132dbaa1f635c41561c34c8ce97e689e8582d35600df329e95460d61193f6d` / 3246 / 21 | 0/0（各 25/25） | 25/25（每边各 25） |
| 默认 | normal | no-renames | v1 | `--porcelain=v1 --untracked-files=normal --no-renames` | measured | 5+20 | 15.699 / 22.133 | 818.139 / 1027.019 | 52.113× | G `74beebb3d6cc22253e1cf47d5a4379bc25aab5bd0e99227732365302dde19435` / L `74beebb3d6cc22253e1cf47d5a4379bc25aab5bd0e99227732365302dde19435` / 1027 / 31 | 0/0（各 25/25） | 25/25（每边各 25） |
| 默认 | normal | no-renames | v2 | `--porcelain=v2 --untracked-files=normal --no-renames` | measured | 5+20 | 20.144 / 23.943 | 1205.840 / 1649.260 | 59.862× | G `c810acd9dfed468e286f4c1a91fcfd35c7f44eb7d4cc92a8dd5532bccc2e2a6b` / L `c810acd9dfed468e286f4c1a91fcfd35c7f44eb7d4cc92a8dd5532bccc2e2a6b` / 4326 / 31 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | no | 默认 | v1 | `--porcelain=v1 --untracked-files=no` | measured | 5+20 | 11.773 / 16.355 | 500.876 / 754.638 | 42.543× | G `d59c81cf692430c79ceba8b5834af4d758cee38089788c678c604f2d13652c57` / L `d59c81cf692430c79ceba8b5834af4d758cee38089788c678c604f2d13652c57` / 1008 / 20 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | no | 默认 | v2 | `--porcelain=v2 --untracked-files=no` | measured | 5+20 | 11.442 / 20.081 | 608.665 / 809.822 | 53.196× | G `88aed3eb0ca7b1a07f37995b2c5d0c7608d92222480dd44b144ec095546f02e6` / L `d84f73f2d21971c2507c6503dcbb989df6ee58f64cde345edb6e3102f6a7583f` / 3228 / 20 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | no | no-renames | v1 | `--porcelain=v1 --untracked-files=no --no-renames` | measured | 5+20 | 10.848 / 13.265 | 332.737 / 416.497 | 30.672× | G `d9a0482a655e669a54646e5c88e3f33d3bc238ec4afde579050c5ee5a3b2dd79` / L `d9a0482a655e669a54646e5c88e3f33d3bc238ec4afde579050c5ee5a3b2dd79` / 1008 / 30 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | no | no-renames | v2 | `--porcelain=v2 --untracked-files=no --no-renames` | measured | 5+20 | 11.325 / 14.416 | 467.609 / 554.719 | 41.291× | G `9fdd114d73b798732dba9cdc02acdab8f0a1589060d3d6231a8d431f5812e7de` / L `9fdd114d73b798732dba9cdc02acdab8f0a1589060d3d6231a8d431f5812e7de` / 4308 / 30 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | normal | 默认 | v1 | `--porcelain=v1 --untracked-files=normal` | measured | 5+20 | 16.611 / 22.278 | 694.357 / 1073.463 | 41.802× | G `168ee3f173d5a9da0501cae47e23edc35272e25eee6fe0b2815926e338da8990` / L `168ee3f173d5a9da0501cae47e23edc35272e25eee6fe0b2815926e338da8990` / 1027 / 21 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | normal | 默认 | v2 | `--porcelain=v2 --untracked-files=normal` | measured | 5+20 | 18.886 / 26.372 | 897.033 / 1294.295 | 47.498× | G `223d1ec03f76660de9413da87f81ef0968cded7430251896e4a1f0356583a078` / L `d3132dbaa1f635c41561c34c8ce97e689e8582d35600df329e95460d61193f6d` / 3246 / 21 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | normal | no-renames | v1 | `--porcelain=v1 --untracked-files=normal --no-renames` | measured | 5+20 | 18.447 / 28.521 | 647.583 / 975.519 | 35.105× | G `74beebb3d6cc22253e1cf47d5a4379bc25aab5bd0e99227732365302dde19435` / L `74beebb3d6cc22253e1cf47d5a4379bc25aab5bd0e99227732365302dde19435` / 1027 / 31 | 0/0（各 25/25） | 25/25（每边各 25） |
| 已刷新 | normal | no-renames | v2 | `--porcelain=v2 --untracked-files=normal --no-renames` | measured | 5+20 | 19.897 / 32.019 | 799.181 / 1038.466 | 40.166× | G `c810acd9dfed468e286f4c1a91fcfd35c7f44eb7d4cc92a8dd5532bccc2e2a6b` / L `c810acd9dfed468e286f4c1a91fcfd35c7f44eb7d4cc92a8dd5532bccc2e2a6b` / 4326 / 31 | 0/0（各 25/25） | 25/25（每边各 25） |

最终完整矩阵全部 800 次 status 调用的标准错误均为空；16 组 Git/Libra/索引状态的规范化记录集合一致，各工具原始输出稳定，未跟踪与重命名语义断言通过。采样结束后的索引 SHA-256 为：Git 默认 `64ddde456b6812b4c6442fc4980bbce28434b6df54b443531ca2b25bf5e13da9`、Git 已刷新 `eb75558abcd6e37822a75a38e0d1c77402ba14d673bfd7e8b494df07300bdc6f`、Libra 默认 `4c0d8ce6c8c3c2e694a84f0c033c4b9e8795b8208e2059228eea588496d44634`、Libra 已刷新 `1c31c085e4c09ff31ba902c174eda230d00d664f1ee7cef1f38898f5fd45a624`。两边预备刷新均返回预期 1，status 样本自身全部返回 0。当前样本的 Libra/Git 中位数倍率为 30.672–79.119×；不显示未跟踪文件时为 30.672–79.119×，显示时为 35.105–64.296×。该表以 Git 2.56.0 为外部参照，不设未经决策的追平目标，也不把单轮倍率或两种索引状态的差值解释为后续优化收益。

审计口径复核：9,647 次 readlink 属于 242 次总发现，206 次对象读取只是其中的另一归因子集，不能把全部 readlink 算到对象读取；线程池提交次数不能推出固定线程切换下界；`ignore_sources_for_target` 从 target 父目录开始，根预热既未覆盖目录自身 ignore 文件，也不能单独证明 tracked 短路等价，因此“零风险预热”结论不成立。出队 marker probe 仍承担防目录替换的重新验证，本卡不建议删除。

历史报告中的约 733→491 ms、关闭 untracked 约省 200 ms、约 12 万次 idx read 及 242/206 次计数均为未访问原始归档的历史引用，本轮未独立复算；本轮实测仅以上述同机 Git/Libra 16 场景无插桩对照为准。冷缓存、其他 OS 和插桩工作量仍为 not-run；其他系统可按同一协议产生自己的 Git/Libra 对照，不需要复现这份 macOS 绝对数据。

### 里程碑、风险与恢复

| 里程碑 | 完成条件 | 恢复 |
|---|---|---|
| M0 | SP-00 基线与边界确认 | 文档回退，不改代码 |
| M1 | SP-01..03 正确性门通过 | 前滚修复；staged-only 不伪造 stat |
| M2 | SP-05..08 核心重复工作消除 | 各独立切片前滚，保留安全检查 |
| M3 | SP-09 全矩阵与最终全量通过 | 失败留 open，修复后重跑；可选项可保持延后 |

风险：共享 storage/util 与资格计划冲突（DEP-SP-STORAGE）；外部归档不可用（DEP-SP-DATA）；网站落点未核实（DEP-SP-DOCS）；缓存/批处理扩大安全面（DEFER）；多个因素交互导致收益不可加和（SP-00/09 配对复测）。

## 完成判据

- [ ] 必选与本轮核心任务达到 done/complete，所有适用门证据写入本计划；未启用 SP-04 明确保留 optional pending。
- [ ] SP-09 的最终全量、fmt/clippy 通过；发现的缺陷前滚修复并重跑。
- [ ] 默认命令与原 no-renames 基准都被覆盖；未测平台和冷缓存限制明确披露。
- [ ] 适用网站文档、部署及远端 C/D 门完成，或明确保持未完成，不能以局部绿代替。
- [ ] plan-status 同步；Issue 关闭依据为实际验收而非创建任务或合并 PR。

## 自审与修订历史

本轮自审：正确性与性能分卡；无 CE_VALID 重复工作；实现卡均不超过 M/8AC/8VER；重叠写集按顺序串行；网站与外部数据未核实处有显式依赖。正式外部 review 未执行，不宣称 agent-ready。最终纯文档登记提交采用模板 v2.14 终止链协议：推送后 D 组 SHA/run ID/结论/UTC 由下一次 plan-status 例行同步补记，不制造无限自引用提交。

| UTC 时间 | 变更 | 状态 |
|---|---|---|
| 2026-11-03 05:57:37 UTC | 用户授权 SP-08；在 codex/SP-08 实现逐目录 ignore 上下文、tracked 短路及无行号恢复的布尔匹配，补齐安全/优先级/错误回归。完成最终定向/静态/release、SP-00 16 格矩阵与工作量审计；修复计时前发现的错误 taxonomy 回归。 | 本机证据已登记，T-1 nextest not-run；最终 ER-05、版本/提交/PR/发布及远端门待闭合，不标 complete |
| 2026-10-28 01:56:39 UTC | 依据两报告及用户决策建立 SP-00..09；CE_VALID 排除，SP-04 可选，缓存/marker/IPC 延后 | pending；无实施 |

| 2026-10-28 02:18:21 UTC | 用户授权提交并推送两份计划文档；原报告由用户移出工作区。文档路径/任务依赖 DAG 自查通过，`cargo +nightly fmt --all --check` 通过；Clippy 在依赖获取前被 Cargo 缓存写权限阻塞，提升权限两次自动审核超时，未完成代码检查；nextest 未启动 | 仅文档交付，不表示实现卡或 C/D 验收完成 |

| 2026-10-28 09:42:48 UTC | SP-00 在 `codex/SP-00` 冻结 macOS 新基线；16/16 格、400 次调用与 320 次正式样本完成，输出/退出/index 断言全过，审计口径与历史引用边界已复核 | 当时曾标本地 done / complete；后续被 Git 直接对照方案取代 |

| 2026-10-28 10:19:45 UTC | 用户要求以指定 Git 与当前 Libra 直接对照；SP-00 重开并完成 16 场景、800 次调用与 640 次正式计时，双方语义、退出与索引断言全过，v2 排序差异以规范化记录集合处理 | SP-00 本地 done / complete；未提交、未推送，Issue #639 保持 open |

| 2026-10-28 12:30:24 UTC | 用户指定 `libra-tools/libra@d0a5c28a6b236421c14a38339b592fe37137585e` 为标准仓库；Git/Libra 分别完整克隆并检出该提交，在 2,125 个跟踪文件的真实工作区上重跑 16 场景，最终完整矩阵 800 次调用、640 次正式计时及语义/退出/索引断言全过；两个 PowerShell 文件的 CRLF/LF 检出差异已披露，旧合成仓库数据仅保留为历史 | SP-00 本地 done / complete；未提交、未推送，Issue #639 保持 open |

| 2026-10-29 | #639 收口复核：在 `codex/SP-00` 以未提交合并方式合入 main `1e5310c24ef4eaa07575256482490705181c360a`（含 PR #654），保留其全部生产/测试修复；`plan-status.md` 冲突保留本卡基线行及 main 其它最新条目。16 格唯一组合、800/640 样本数及展示精度下倍率一致性检查通过；历史采样原件未读取、基准未重跑，原采样结果按 PR #652 记录引用，非本轮独立实测。修正“audit 可免 Clippy”表述及过早 complete：本卡为 in-progress / locally-accepted，SP-01 的 C/D 覆盖仍待；本轮 fmt 与合并后 `cargo clippy --all-targets --all-features --offline -- -D warnings` 均 exit 0（Clippy 58.85s）；依赖 `block 0.1.6` 的 future-incompat 提示保留，不称零警告。首轮在合并完成前读到旧源码的 Clippy exit 101，仅作失败历史，不用于判断 #654；本轮未启动 nextest。 | PR #652 已提交/推送、仍 open；本轮修复尚未提交/推送，Issue 未关闭；不发布版本、不扩大到 SP-01 |

| 2026-10-29 | 用户批准 EX-SP-00-AUDIT-01：SP-00 取消继承 SP-01 发布验收，改为自行完成文档/评审/静态门及 PR #652 最终 head 的 CI；保留 SP-01 对 SP-00 的执行依赖及其原有 C/D。历史反向继承记录保留为当时事实，以本决策为现行口径。 | Codex 本轮文档复核 PASS（范围、依赖方向、现行/历史分离及验收条件一致）；SP-01 卡逐字未改、4 AC/2 VER 保留、workflow 与变更内链接目标及冲突标记检查通过。fmt 与严格 Clippy（offline，1.88s）均 exit 0，既有 block 0.1.6 future-incompat 提示保留；未重跑基准或 nextest。旧索引中的跨仓链接不在本次变更检查范围。待提交/推送；最终 head CI、合并与 Issue 收口仍未完成，保持 in-progress / locally-accepted |

| 2026-10-29 SP-01 开工 | 实核 #652 已合并 d0578db，最终 head 全部 CI SUCCESS；据 EX-SP-00-AUDIT-01 将 SP-00 登记 done/complete，#639 仍 open 另计。用户授权 SP-01，从 upstream/main d0578db 创建 codex/SP-01；发现根 tree 安全加载后仍有三处使用递归 panic 展开路径。测试边界沿用卡内指定 status CLI 集成测试。 | 第一条缺失第二层子树回归已写，等待 RED；网站 ../libra-backend 不存在，用户明确暂且搁置网站同步，公开文档交付门仍未完成；本机 macOS arm64、物理内存 17179869184 bytes（16 GiB）且资源压力已查，禁止 nextest。两份 .env 测试文件缺失；本轮仅运行使用隔离 HOME/config 的既有 deterministic CLI 测试，不宣称全量通过 |

| SP-01 本仓库 RED → GREEN | 首次短过滤器搭配 --exact 命中 0，不计验收；改为完整 `command::status_error_test::status_nested_tree_missing_returns_repo_error` 后实际 1/1 RED：Tree::load 缺失第二层子树 panic、CLI exit 1 而非 128。加入携带 OID/source 的 TreeExpansionError 和独立 fallible 展开函数，status 三处展开调用改为错误传播；保留 TreeExt 原公开契约与其它命令原路径。首次 missing 1/1 GREEN；扩展四例 4/4 GREEN；独立函数调整后整个 status_error_test 14/14 GREEN（9.43s），包含四例新回归。 | 三类错误各覆盖 human/no-renames/porcelain v1/v2/JSON/machine 六种调用，均 exit 128、LBR-REPO-002、包含 OID 与 fsck 提示、stdout 空、结构化模式单 JSON、index 字节不变；合法嵌套 gitlink 三种输出成功。EN/zh-CN status、错误码表和兼容表已同步；网站按用户决定搁置。严格 Clippy（all-targets/all-features，offline，2m12s）exit 0，既有 block 0.1.6 future-incompat 提示保留；Display 单元 1/1、现有缺失 HEAD 1/1、现有 gitlink 2/2 通过；新增前缀在最终实现再次 4/4 通过（4.26s）。含 status_error_test 14 项共 18 个不同用例，重跑不重复计数。补充回归初次误用文件名 status_wave0_test 作模块过滤命中 0，不计通过；查询测试清单后以实际模块 command::status_wave0 执行以上 1/1 和 2/2。fmt、diff check、双语文档及 TreeExt 契约/三调用点检查通过。代码差异自查未新增生产 panic/unwrap/expect；正式完整验收与 C/D 未取得，仍 in-progress / 验收空 |

| SP-01 当前交付边界 | 本仓库四个生产文件、status_error_test 与四份现有命令/错误/兼容文档已修改；原 TreeExt trait 逐字保持，status 的三处展开均改为 fallible 调用。测试和静态门实证见上一行。 | 网站依用户决定暂搁；16 GiB nextest 硬门槛与缺失双 env 使 T-1 全量 not-run；版本 bump、release build/安装、提交/推送、PR/发布及远端 C/D 均未执行，不将局部绿标为 complete |

| 2026-10-30 用户澄清与 CI 交付 | 用户明确“在本机资源不足时候不触发，CI 不在此列”；32G 门槛仅适用于本机，CI 按现有 base.yml 运行，不修改工作流、不增加资源检查。SP-01 实现已 signed+DCO 提交 aaa2a986be5a6d613749aa78d27f000105a57700 并推送 origin/codex/SP-01；用户已授权创建 PR 和触发全量。 | 本轮同步澄清后推送并创建草稿 PR，触发现有 compat-offline-core 全量；CI 结果待实证，本机 nextest 仍 not-run，网站仍依用户决定搁置；版本发布与完整 C/D 未完成 |

| 2026-10-30 SP-01 修复卡完成 | 用户明确要求设置卡片完成、推送更新 PR。依据 EX-SP-01-CLOSE-01，本仓库修复、文档、18 个不同定向用例、fmt/Clippy，以及 bb88db3 的全量 CI/CodeQL 均通过；nextest 10841/10841 passed、13 slow、23 skipped，577.819s。 | SP-01 done/complete；网站和独立版本发布仍未执行，分别登记 DEFER-SP-DOCS-01 / DEFER-SP-REL-01。PR #655 仍 open，未合并；本次仅文档更新，不回写旧 head 运行结果、不声称新 head CI 已成功 |

| 2026-10-30 SP-01 合并授权与上游问题移交 | 用户授权先建 Issue、再合并 #655 并完成卡片；已创建 #656，登记 EX-SP-01-UPSTREAM-CI-01。新基线全量失败 1 项、2 项 flaky 的事实保留，extraction.rs 基线/merge blob 一致及上游 Hermes 新分支证据已核。 | 本次仅文档记账，SP-01 done/complete；允许带该已知上游失败合并，#656 保持 open。合并 SHA/Issue #640 关闭结果以后续实际回执为准，不在提交前伪造；不新增版本发布或网站部署完成声明 |

| 2026-10-30 03:00:58 UTC | 实核 SP-01 PR #655 已合并为 `e4eb85061af79b4deff37e569265f1c6b82787d4`（2026-10-30T01:23:41Z）、#640 已关闭（01:23:43Z）。用户选定并授权 SP-02（#641），确认：(1) 基于 main `e4eb850` 创建 `codex/SP-02`；(2) `../libra-backend` 未挂载，网站文档按 DEFER-SP-DOCS-02 暂搁；(3) 本机 16 GiB 内存（`17179869184` bytes）低于 32 GiB 硬门槛，本机 nextest 记 not-run、交由 PR CI 执行；(4) 批准实现写集由 5 扩至 8 个生产文件（新增 `src/utils/storage/tiered.rs`、`src/utils/storage/load_cost/mod.rs`、`src/utils/storage/load_cost/loose.rs`，`landing/prod-files` 更新为 `4/8`，仍属 M 范围且与在跑计划无写集冲突）。先复现 RED：`restore_delta_index_size_matches_decoded_length_for_packed_deltas` 在修复前将 `peak_bytes`（`52952`）写入 `.libra/index` `size` 而非真实 decoded 长度（`26400`）。完成 `decoded_object_size(s)` 链路（loose/pack OFS+REF 多层 delta `result_size`、超限对象返回 `None` 交回 fallback、`LocalStorage` alternates、`TieredStorage` 仅本地层、`ClientStorage` 保持配置拒绝 fail-closed），`restore_index_tracked` 改用 `decoded_object_sizes` 并覆盖新增与已跟踪跨版本更新条目；保留 `object_size(s)`/`object_sizes_with_total_limit`/`get_with_limit` 的 `peak_bytes` 预览限额与 staged-only 零 stat 语义；同步 EN/zh-CN `restore.md`。验证：`cargo test --lib utils::storage::` 84/84、`storage_config_hold` 11/11（1 ignored）、`command::restore::tests::` 9/9、`restore_test::` 50/50、新增 `restore_delta_index_size_` 4/4、`compat_serial_registry` 26/26、两项生产 unwrap 守卫各 1/1，`cargo +nightly fmt --all --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` 均 exit 0（依赖 `block v0.1.6` future-incompat 提示保留）。 | SP-02 登记 `in-progress / 空`；本仓库实现、测试、双语文档与静态门已完成，尚未提交/推送/建 PR，远端 CI、DEFER-SP-DOCS-02 网站交付及独立 patch 发布门仍待 |

| 2026-10-30 03:06:14 UTC | 用户明确授权并指示“首先设置任务完成，然后再提交、推送、创建 PR，版本不变”。按用户决策登记具名本卡例外 `EX-SP-02-CLOSE-01` 与独立发版延期项 `DEFER-SP-REL-02`，将 SP-02 置为 `done / complete`，保持 `Cargo.toml` 版本 `0.30.101` 不变；准备精确暂存 13 个本卡文件、PGP+DCO 签名提交、推送 `origin/codex/SP-02` 并创建上游 PR。 | SP-02 `done / complete`（`EX-SP-02-CLOSE-01`）；网站与独立版本发布分别由 `DEFER-SP-DOCS-02` / `DEFER-SP-REL-02` 跟踪（未执行）；PR CI 在推送建 PR 后触发，不在提交前伪称远端通过，Issue #641 由 PR/后续核验闭环 |

| 2026-10-30 19:08:43 UTC | 三模型整改实施与最终定向/静态/三边矩阵回执统一登记：18/19 VER，全量 nextest not-run；clone 为预期成本。 | SP-03 继续 in-progress；Issue 同步待远端回执，不提交/推送/发布；网站 DEFER-SP-DOCS-03 保留 |

| 2026-10-30 20:08:44 UTC | 最终ee598候选：新源定向/静态及16格三边矩阵独立审计PASS，调用方已按最终共享stat helper重验；19/20 VER（含明确标识的历史计数证据）。 | T-1全量和网站门未完成；SP-03仍in-progress，Issue同步待回执，未提交/推送/发布 |

| 2026-10-31 01:12:32 UTC | 用户采用1→3→2，批准SP-03验证数量例外并授权统一提交/推送建PR；本地整改与CI后置判据预登记。 | EX-SP-03-VER-01、EX-SP-03-CLOSE-01生效；本地完成/remote-pending，CI不预记通过，不专建成功记账提交；网站与独立发布保留延期/未执行 |

| 2026-10-31 02:23:54 UTC | PR #661必要的主线集成：合并98aa6be，保留双方serial登记；最终定向/静态、两release、新16格三边矩阵独立核验通过。 | 更新同一PR；最终head CI仍待验，不另建成功记账提交；历史bb8/ee598证据保留且明确版本边界 |

| 2026-10-31 19:59:44 UTC | 用户授权新建 `codex/SP-03-closeout` 并直接完成 SP-03 收口；实核最终 head `dbd21ed8` 的 base run `41227810790` 与 CodeQL run `41227810789` 全部适用检查 SUCCESS，PR #661 已合并为 `b1b9c32259d5e2d972521e1cc30129e5319488d2`。 | SP-03 按 EX-SP-03-CLOSE-01 登记 done/complete；本机 nextest 历史 not-run 保留；网站与独立发布仍未执行，Issue #642 已关闭（completed） |

| 2026-11-02 | 用户要求记录本轮测试结果并完成 SP-06，随后授权提交、推送和 PR，明确不做 Release。16 格三方矩阵及已有 Git 倍数对照写入本卡；按 EX-SP-06-CLOSE-01 登记 done/complete。 | T-1 nextest 仍 not-run；版本与 Release 保持 DEFER-SP-REL-06；PR CI 推送后观察，不预称通过；Issue #645 不手动关闭 |
