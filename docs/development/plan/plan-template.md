# Libra 计划模板

本文是 `docs/development/plan/` 下新建计划的标准模板。新计划应复制本文件结构，替换 `<...>` 占位符，并删除不适用的说明性文字；强制章节不得删除，不适用时写 `N/A` 和原因。

**模板版本:** `v2.19`（2026-12-27 修订，合入 `main` 后生效）。新增 [GC-14 源码仓库隔离与测试仓库禁提交](#gc-14-源码仓库隔离与测试仓库禁提交)。保留并行优先、双预审与逐卡验收。

**历史版本 — v2.18**（2026-12-27 修订，合入 `main` 后生效）。[并行优先排程](#并行优先排程)适用于每份新计划和存量计划中重新排程的卡。保留 v2.17 的双预审协议和逐卡验收要求。

**历史版本 — v2.17**（2026-12-26 原稿，合入 `main` 后生效）。本版在 ER-05、ER-12 和「发布分组与并发窗口」新增可选的[多 Agent 并行开发与预审编排协议](#多-agent-并行开发与预审编排协议)，规定隔离开发、双预审、逐卡提交和 Wave 联合验证的边界。

**历史版本 — v2.16**（本次受限修订经本机 Claude `VERDICT: PASS`、签名治理提交进入 `main` 且该提交适用 main D 全绿时供后续卡消费；code-only 模板初稿文件在 2026-10-31 05:18:24 UTC 误以 `v2.15` 编号起草，与上游 04:05:07 UTC 已生效的 v2.15 migration waiver 撞号；原生 rebase 到 `cfa86fa54cf82ea77d4a1d18dd567b7b0426bb8d` 后按本机操作记录于约 05:22:01 UTC 更名为 `v2.16`（该秒级时间仅为本机记录，不作为外部独立时间戳证明）。两计划/status/long 中 05:18/05:20 起草行现显示的 v2.16 是更名后的回填文字，原时间只标起草、不代表当时采纳或生效。用户具名的 `plan-20261015.md` 未完成活动卡和 `plan-20261025-qualification.md` 待闭合来源资格使用受限 `code-only` 交付模式；其它计划保留自身发布合同。签名/DCO、A/B/C、ER-13 全量触发、本机 Claude、提交前最新上游 rebase 与适用 PR/main CI D 不因无 tag 而豁免。）

**历史版本 — v2.15**（2026-10-31 04:05:07 UTC 起生效；相对 v2.14 的规范性变更：waiver 白名单中“G-03 条目上限（门族型验收）”的准入卡类型由 `implementation` 扩展为 `implementation` 或 `migration`——两者的 G-03 上限同为 8，迁移卡的验收同样常是同一恢复轴上的 schema/fixture 机械门族，按门拆卡会违反 G-01/G-02；其余四项准入条件与具名审批要求不变。由计划 owner 在 plan-20260911 PI-01 开工复核中具名批准。）

**历史版本 — v2.14**（2026-10-08 起生效；相对 v2.13 的规范性变更：明确终止链末端提交的 D 组门证据落点——纯文档记账的最终登记提交，其 CI 观察只能在推送后取得，允许不在该提交自身内登记（消除自引用循环）；其 SHA、run ID、结论与观察 UTC 时间由下一次 `plan-status.md` 例行同步补记，该补记即库内证据落点；补记搭车既有的例行同步提交，不为本计划专设新提交（若至下一工作日尚无例行同步，操作者以一笔明确的计划状态例行同步提交补记——该提交属 `plan-status.md` 维护，不属本计划终止链、不重启终止链）；采用该协议的计划须把该协议在执行前写入计划正文（预登记）。）

**历史版本 — v2.13**（2026-10-07 起生效；相对 v2.12 的规范性变更：澄清 G-10 `Release write set` 中 `no-release` 卡「不推送」的语义——指不触发发布面推送（无 tag / artifact / `release.yml` 流水线），而非禁止向 `main` 推送该卡的提交；逐卡直推 `main` 的既定先例（如 plan-20260924 ACF-09）不受影响。）

**历史版本 — v2.12**（2026-09-29 15:35:39 UTC 起生效；相对 v2.11 的规范性变更：执行、验收与评审不得新建证据文件或证据文件夹；测试摘要、计数、SHA-256、run ID、门结果、基线与快照全部写入对应计划文件。）

**历史版本 — v2.11**（2026-09-29 15:32:56 UTC 起生效；相对 v2.10 的规范性变更：状态推进、快照与修订历史改为记录 UTC 时钟时间，格式 `YYYY-MM-DD HH:MM:SS UTC`，精确到秒，便于多个 Agent 区分编辑先后；日期计划与 Issue 计划允许在标识后附加 1 至 5 个小写英语单词作为内容简述，不带后缀的原文件名仍然合法。）

**历史版本 — v2.10**（2026-09-28 起生效；相对 v2.9 的规范性变更：在「使用规则」新增强制条款——计划目录下**不得**再构建 `evidence/`、`baseline/`、`scratch/` 等验收/证据/快照目录，所有此类内容必须写入对应计划文件内的专门小节（如「实施证据汇总」），并把原 `issues/577.md` 的 `evidence/issues-577/` 与 `issues/ci-baseline-20260920.md` 这类独立文件并入计划正文后删除。）

**历史版本 — v2.9**（2026-09-25 起生效；相对 v2.8 的规范性变更：ER-06/ER-06a 同卡必需文档门从 G-03 特有条目计数中排除，但逐文件写集、交付与验收仍强制；ER-06a 为干净且含无关超前提交的后端 Git `cf` 增加隔离克隆交付路径；ER-07 修正签名头与 DCO trailer 的同一提交校验命令。）

**历史版本 — v2.8**（2026-09-21 起生效；相对 v2.7 的规范性变更：**版本面集合改为以 `tests/compat/version_surface_sync.rs` / target `compat_version_surface_sync` 为唯一权威** —— `web/` 与 `worker/` 已在 0.23.x 拆除，当前实际版本面为三处（`Cargo.toml`、`install.sh`、`install.ps1`）；ER-04 C 组、ER-08、G-10、`Release write set` 字段与完成判据同步改用「版本面集合」表述，开工与每次 bump 前以该 target 报告的集合为准。同批删除已失效的 `LIBRA_SKIP_WEB_BUILD=1` 前缀，并补 ER-14 的环境文件提供要求。）

**历史版本 — v2.7**（2026-09-21 起生效；相对 v2.6 的规范性变更：新增 **ER-14 发布集成测试执行器** —— release 的集成测试/全量验收证据必须以 nextest 产生；`cargo test --all` 仅用于诊断，**不得**作为 release 的集成测试或通过证据。）

**历史版本 — v2.6**（2026-09-14 起生效；相对 v2.5 的规范性变更：**全量测试统一使用 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`**。两个环境文件必须同时加载；该多进程执行器是 ER-13 的唯一全量证据入口，保留失败集合并按受控策略重试；`cargo test --all` 仅可用于诊断，不构成全量通过证据。）

**历史版本 — v2.4**（2026-09-10 起生效；相对 v2.3 的规范性变更：新增 **GC-13 数据库迁移作用域与全局配置隔离** —— 任何触及数据库 schema、连接建构、bootstrap、schema top-up、schema 兼容检查或迁移 fixture 的计划，必须声明数据库角色与每类 schema writer 的适用范围；仓库 writer 不得推进全局/系统配置库版本或创建 Repository 表，测试不得触及真实用户/系统配置库；显式 confirmed repair 必须采用一致性备份与原子前滚。）

**历史版本 — v2.3**（2026-09-08 起生效；相对 v2.2 的规范性变更：新增 **ER-06a 命令与网站文档同步** —— 每张任务卡必须判定并记录 `docs/commands/` EN + zh-CN 与相邻 `../libra-backend` 网站文档的影响；存在用户可见命令行为时，三处相关文档必须在同一卡同步更新。更新后端前必须识别其为 Libra 或 Git 仓库，并严格确认/切换到 `cf` 分支。）

**历史版本 — v2.2**（2026-08-27 起生效；相对 v2.1 的规范性变更：新增 **ER-13 测试执行分层** —— 任务卡执行阶段默认只跑本卡相关 focused 测试，只有命中 ER-13 全量触发条件（`T-1` 跨切面表面 / `T-2` 发布点与聚合卡 / `T-3` 删除重命名公开 surface / `T-4` 共享测试基建 / `T-5` 显式要求 / `T-6` 信号不足）的卡才在 C 组第 ④ 步跑 `cargo test --all`；全部任务卡完成后必须跑一次全量收口门并修复其暴露的全部 Bug。fmt 与 clippy 两门不受分层影响，任何会推送的卡都必须跑。本次同批同步 `CLAUDE.md`「Quality Acceptance Criteria」与 `AGENTS.md`「Testing Guidelines」。

**历史版本 — v2.1**（2026-08-21 起生效；相对 v2 的规范性变更：ER-08 / C 组改为「每张会发版任务卡完成后 `patch + 1`（patch 位无上限）、版本面五处同步、禁止手改 `Cargo.lock`、提交后经 `gh` 触发 `release.yml` 发布到 Cloudflare」；G-07a 不得再以「收口时一次 bump」推迟版本号）。

### 模板版本与迁移政策

- GC-14 自生效起约束所有新旧计划的实际执行，包括首卡、未改动卡、在途续作和重跑。工具核验独立于是否运行构建版或发版。增量迁移、旧口径及任何例外均不得豁免或延后 GC-14。已完成的历史记录保留原状。
- 生效日期之后**新建**的计划必须整份符合本版模板。
- 生效日期之前成稿的计划按**增量迁移**：只有本次被新增或做规范性修改的任务卡需要满足本版 `G-*` 与新增字段；未触碰的卡保持原样，不构成违规，也不要求整份回填。
- 存量计划若仍按「批量发布组收口时一次 bump」执行，必须在修订历史登记一行例外，并在下次触碰该 `REL-*` 时迁到本版 ER-08（每卡 `patch + 1` + `gh` 发布）。
- 存量计划整份迁移是一次独立的计划工作，必须单独立卡；不得作为其它任务的附带产物。
- ER-13 的测试分层是**放宽**而不是收紧：存量计划继续每卡跑全量不构成违规，无需回填。一旦某份计划改按 ER-13 只跑 focused，就必须同时具备两件事——每张会推送的卡有 `Full-suite trigger` 字段，且「完成判据」里的全量收口门（含修复全量暴露 Bug 的要求）已写入；缺任一项不得降级。
- v2.6 的全量执行器迁移适用于尚未开工的任务卡：其 ER-13 触发门、计划完成门与重跑要求一律使用 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`。已执行卡的历史命令与结果保留为事实记录，不倒改为 nextest 结果；`cargo test --all` 不得再作为新卡或收口卡的通过替代。
- v2.7 的 ER-14（发布集成测试执行器）自生效日起适用于一切尚未执行发布切片或收口门的计划：其 release 证据一律以 nextest 产生；已完成的 release 保留历史事实，不倒改。
- v2.8 的版本面集合权威切换自生效日起适用于一切尚未执行 C 组的卡：其 `Release write set`、parity 预检与完成判据一律改为「以 `compat_version_surface_sync` 报告的集合为准」；已完成的 release 保留历史事实（当时五处），不倒改。
- v2.9 的 ER-06/ER-06a 逐文件登记与 G-03 计数口径、后端 `cf` 安全交付例外、ER-07 同一提交签名/DCO 校验适用于自生效日起尚未执行的任务卡；已执行卡和历史发布的提交、文档及验收记录保持事实原状，不倒改。
- v2.11 的时钟时间与可选文件名后缀自 `2026-09-29 15:32:56 UTC` 起适用于此后写入的状态推进、快照、修订历史，以及新建的计划文件。此前已经写下的纯日期记录保持原样，不补写时钟时间；已经存在的计划文件不改名，包括生效前不符合新模式的文件名（例如原 `issues/477b.md`，2026-10-07 已并入 `issues/477.md`）。存量计划里尚未改写的旧文件名句子，在该计划下次做规范性修改之前不构成违规。
- v2.12 自 `2026-09-29 15:35:39 UTC` 起禁止为计划新建证据文件或证据文件夹，验收内容写入对应计划文件。此前已经存在的证据目录保持历史事实，不在本次回改；之后再写该计划的验收记录时，新证据进入计划文件，不再追加独立证据文件或文件夹。
- v2.13 的 G-10「不推送」澄清自 `2026-10-07` 起生效：属语义澄清而非规则变更，采用 v2.12 的存量计划不因该澄清被追认为违规；引用 G-10 该句的计划按澄清后口径理解。
- v2.14 的终止链末端提交 D 组门证据落点自 `2026-10-08` 起生效：采用该例外的计划须已把预登记协议写入计划正文；存量计划的既有终止链表述（如已把最终提交 CI 登记到下一次 `plan-status.md` 例行同步）按此口径理解，不回改。
- v2.15 的门族型 waiver 准入扩展自 `2026-10-31 04:05:07 UTC` 起生效：只扩大可申请的卡类型，不追认此前未经具名审批的超限卡；此前已登记且具名批准的 migration 卡门族 waiver（如 plan-20260819 `EX-M2-01`）按此口径理解，不回改。
- 除 GC-14 外，若某份存量计划因迁移成本暂时保留与本版冲突的口径（例如旧的 clippy 命令行、L/XL 卡），在该计划的「修订历史」登记一行例外与预期迁移时机即可。
- v2.16 的受限 `code-only` 仅对下节列明的用户具名计划未完成部分生效；已发布版本与 v2.15 waiver 规则保留，未具名计划不得沿用。
- v2.16 的 ER-07 `-S` / `--gpg-sign` 本机 CLI 与源码事实纠正适用于自本版生效后执行的所有计划；这是对命令能力的前滚校正，不放宽既有 PGP 签名、DCO 或同一提交验签，也不倒改已执行卡的历史结果。

### v2.16 受限代码交付模式（`code-only`）

`code-only` 只适用于用户明确具名、在本计划「修订历史」及 `plan-status.md` 同步登记的尚未完成任务卡。目前具名范围仅 `plan-20261015.md` 的未完成活动卡，以及 `plan-20261025-qualification.md` 在 2026-10-31 尚未闭合的来源资格与终态登记；其它计划仍按各自原发布合同。已经发布的 v0.30.87～v0.30.92、原 FAIL/STOP/预算及适用 D 结果是历史事实，不倒改。以下条款在此具名范围内优先于下文 ER-04/05/06a/08/12/14、G-07/08/10 和任务卡示例的版本发布及审查文字；其余条款仍适用。

- `Release boundary = code-only independent` 的实现卡、非家族最终聚合 `release` 卡及 `code-only integration point` 的家族点自行执行 C 组：A/B 与 ER-05 本地 Claude `VERDICT: PASS` 后，原判定的 ER-13 测试面在最终提交树运行；任何将推送的卡均须 `cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo build --release`，卡片明确要求的 doc、network、安装、live 门继续累加。ER-13 的 T-2 对 `code-only integration point` 及非家族聚合 `release` 卡均强制双环境完整 nextest；最终计划全量门不变。不得以 focused PASS 替代卡片要求的全量。
- 本模式的 `Version increment=N/A`，`Release write set=N/A`，不编辑版本面或仅为 bump 编辑 `Cargo.lock`，不建 tag、不建 GitHub Release、不触发 `release.yml`、Docker tag 或渠道 artifact。版本面自然随上游可变；开工及提交前仍核当前版本面 parity，发现上游不一致先按 ER-03 归属，不在本卡夹带修复。`code-only` 与 `no-release` 不同：实现卡自行取得 C 组和适用 D 组；家族子卡精确本地签名提交，继承唯一 `code-only integration point` 最终合树 C/D；纯文档卡承载关系仍须具名。
- 每次精确 `libra add <相关路径>` 与 `libra commit -s` 之前，从实际 origin 获取最新 `main`，在隔离 clone 用原生 Libra rebase 当前工作分支到它；记录前/后 SHA、merge base、改动路径和相交写者。已存在未提交修改先精确保存并保护，不让 rebase 覆盖；有冲突即 STOP 并前滚归属，不 reset/force。rebase 后对最终源码/测试/文档树复核 ER-01/02/03、受影响 A/B/C 与 Claude 输入；原审查未覆盖新树时重审，不借旧 PASS。家族子卡本地提交若被 rebase 改写，逐个对新 SHA 重验 ER-07 实际 `gpgsig`、DCO、作者身份、tree 与原验收绑定关系；签名或来源无法证明即 STOP。提交后若远端再次前进，按相同程序重核后再推；禁止把旧 WIP main 或其它计划带入本卡提交。
- 由计划声明的唯一交付者串行推送；本模式的 C 截止于精确签名+DCO提交、受控 feature branch/PR、适用 PR checks 全绿、受控 merge/main ref 已核（计划选择直推时必须有同等远端审查及 main fast-forward 保护）。合并前审计实际策略：若 squash 会丢掉已签名子卡提交，则不得把未签名或无 DCO 的新主分支提交当作 ER-07 PASS；使用受保护分支允许且保留已验签提交的合并方式，或使最终主分支提交自身完成签名、DCO 与最终树等价核验，否则 STOP。D 只取当前 workflow 的实际 `event/ref/path/if/job` 适用项，尤其 PR/main 的 `base.yml`、`codeql.yml`；记录 run/job/head SHA 与结论。`cancel-superseded-main.yml` 取消的 run 不算 PASS，只有按实际同树/同 SHA 和 workflow 适用性复核的后续成功收据才可承接；否则 `remote-pending` 或 STOP。无 tag 时 `release.yml`/Docker tag/渠道发布 D 为不适用，不能记作 PASS。任何适用 D 失败须保留 FAIL/STOP 并按 ER-03/10 前滚，不得标 `done/complete`。
- **唯一治理启用例外：** `plan-20261015.md` 的 `GOV-LTR-CO-01` 是独立 `Task type=docs`、`Release boundary=code-only independent`、C/D=`self` 的七文件治理卡，不计 26 张 LTR 产品卡。该卡在本版生效前直接依据用户 2026-10-31 具名 code-only 指令执行，不以自己未来生效为前驱；完整执行文档 B、T-5 双环境完整 nextest、nightly fmt、严格 Clippy、release build、最终本机 Claude、最新上游 rebase 与签名+DCO，再由唯一发布者串行取得 PR/main D；旧 `cargo test --all` 在已登记 `DEFER-QUAL-INPROCESS-ISOLATION` 下仅可诊断，不替代 nextest，也不作为本计划驱动卡额外必过门。适用 main D 未通过不得供后续卡消费 v2.16。这是用户具名的单卡交付前提，不向其它 docs/no-release 卡扩权，也不替来源资格/H1/产品卡取得门结果。
- `plan-20260827.md` 的 ADR-NP-04/DEFER-NP-04 与 `plan-20260917.md` 的 DEP-NP-04 保留各自历史记录；从 v2.6 起，计划内全量验收由 ER-14 的 nextest 执行，故其「计划内仍以 `cargo test --all` 作正式全量」旧口径已由本模板前滚取代。计划外工作的 `cargo test --all` 本地质量门继续按 `CLAUDE.md` 执行；本条不把既有失败记为通过，也不免除具名任务卡的额外门。
- 本模式依旧遵守 G-01～G-11（含 G-07a）粒度、I–I 相交与单一交付者；家族内部未完成可写入口不得被子卡推向 main。ER-14 的 nextest 约束继续用于本模式的 C 组集成/全量测试；`cargo test --all` 只作诊断。用户指令只改变版本发布动作，不授权扩大跨计划/旧 WIP/共享协议写集，也不替代跨仓 H0～H6、资格交接或产品验收。
- 本条仅在具名范围内优先于 ER-06a 的网站提交与推送时序；ER-06a 的同卡网站文档内容、双语及本地 typecheck/build 门仍由行为卡完成。若本计划家族 child 的网站页面会公开尚未集成的可写入口，则其网站提交、`cf` push 与部署 HTTP 由唯一 `code-only integration point` 串行承载；该延后仅改变公开时序，不将文档工作或本地验收移出原 child，也不解除网站远端 D。

## 使用规则

- 日期计划用于可执行的实现、迁移、发布或文档收敛任务，命名为 `plan-YYYYMMDD.md`，或 `plan-YYYYMMDD-<word>[-<word>]{0,4}.md`。`<word>` 是一个或多个小写英文字母（`[a-z]+`），词与词用单个 `-` 连接，共 1 至 5 个词，用来简短说明这份计划的内容。不带后缀的 `plan-YYYYMMDD.md` 仍然合法。同一日历日可以并存多份后缀不同的日期计划；后缀只作简述，不代替日期，也不使用大写、数字、下划线或空格。
- Issue 计划放在 `docs/development/plan/issues/`，命名为 `<number>.md`，或 `<number>-<word>[-<word>]{0,4}.md`。`<number>` 是 GitHub Issue 的正整数；`<word>` 与日期计划相同，1 至 5 个，用来简短说明这份计划的内容。不带后缀的 `issues/<number>.md` 仍然合法。
- **更新时间（强制，v2.11）：** 状态推进、`plan-status.md` 的当前快照，以及计划「修订历史」的每一新行，都记录这次写入时的 UTC 时钟时间，格式 `YYYY-MM-DD HH:MM:SS UTC`（24 小时制，精确到秒），便于多个 Agent 区分先后。已经写下的纯日期记录保持原样，不补写时间。
- **计划执行状况单一视图（强制）：** 仓库根的计划目录下存在 [`plan-status.md`](plan-status.md)，是全仓计划的单一执行状况视图，按任务卡粒度汇总每份计划的状态，并登记计划内延后决策/实施项（`DEFER-*`）与跨计划依赖。**任何执行计划的 Agent 在完成或推进一张任务卡时，必须在同一变更中同步更新 `plan-status.md`**（状态、发布版本/commit、`YYYY-MM-DD HH:MM:SS UTC`）；新建计划时必须在 `plan-status.md`「计划一览」登记一行，并把本文件更新义务写入新计划的「使用规则」或修订历史。`plan-status.md` 的「计划一览」表是跨计划状态的权威视图，冲突时以任务卡自身 `Lifecycle / Acceptance` 与 `plan-long.md` 日期索引交叉核对。
- **证据只写入计划文件（强制，v2.12）：** 执行、验收或评审计划时，不得新建证据文件，也不得新建证据文件夹。计划目录 `docs/development/plan/`（含 `issues/`）只承载计划正文、`plan-status.md` 与 `plan-template.md`。禁止在计划目录内或仓库其它位置新建 `evidence/`、`baseline/`、`scratch/`、`umask-diagnosis/`、`*.review/` 等目录，也禁止新建 JUnit XML、逐文件 hash 清单、截图、日志摘录或其它证据文件。测试运行摘要与计数、SHA-256、run ID、C/D 组门结果、浏览器与网站部署记录、基线与快照，全部写入**对应计划文件**的专门小节（「实施证据汇总」，或该卡的 `Current evidence` / `Verification`），并在该计划的修订历史登记。原始输出过长时，在计划文件内写成表格、计数或代码块。**终止链末端提交（纯文档记账的最终登记提交）例外（v2.14）：** 其 D 组门结果只能在推送后观察取得，允许不在该提交自身内登记（消除自引用循环）；其 SHA、run ID、结论与观察 UTC 时间由下一次 `plan-status.md` 例行同步补记——该补记即库内证据落点；补记搭车既有的例行同步提交，不为本计划专设新提交（若至下一工作日尚无例行同步，操作者以一笔明确的计划状态例行同步提交补记——该提交属 `plan-status.md` 维护，不属本计划终止链、不重启终止链）；采用该例外的计划须在执行前把该协议写入计划正文（预登记）。仓库外已经存在的 release asset、CI artifact URL 或站点 URL，只在计划文件里引用，不另存一份文件。
- 长期能力只进入 `plan-long.md`。日期计划可以链接长期能力编号，但不得把长期路线图复制成重复任务表。
- 每个计划必须以当前 checkout 的源码、测试、用户文档和兼容矩阵为事实基线。历史计划、截图、会议记录或竞品描述只能作为线索，不能作为已实现证据。
- 每个任务卡必须能交给 Agent 独立执行：范围明确、依赖明确、文件落点明确、验收标准明确、验证命令明确。
- 每个任务卡必须满足「任务卡粒度规则」全部 `G-*` 条款：单一可独立恢复的行为轴、条目与规模在上限内、默认一张卡一个发布切片。粒度不合格的卡不得进入开工态，必须先拆分或合并。
- 涉及公开命令、配置、schema、错误码、存储格式、网络协议、Agent 数据、迁移、权限或安全边界的计划，必须包含测试、文档、回滚和兼容处理；命令行为的文档处理必须遵守 ER-06a。
- 任何触及 SQLite schema、连接建构、bootstrap、idempotent top-up、schema 兼容检查或 migration fixture 的计划，必须遵守 GC-13：按数据库角色列出每类 schema writer 的适用范围、独立兼容版本和 global/system 隔离测试；不得把仓库 writer 隐式施加给 `GlobalConfig` / `SystemConfig`。
- 测试成本按阶段分层（ER-13）：任务卡执行阶段默认只跑与本卡相关的 focused 测试，命中 ER-13 全量触发条件或另有特定要求时才跑全量；全部任务卡完成后必须跑一次全量收口门，并修复该次全量暴露的全部 Bug。
- 若计划使用外部项目或竞品作为参照，必须 pin 具体 revision、文件路径和核对日期；不得把浮动 `main` 当作规范。
- 新增或重命名 `--test` target 时必须更新 `tests/INDEX.md`；`tests/compat/*` 下的文件还必须在 `Cargo.toml` 注册 `[[test]]` 并更新 `tests/compat/README.md`（未注册的 compat 文件根本不会运行）。只改动既有用例时，仅当索引行的描述失真才更新。
- 生产代码不得新增未解释的 `unwrap()`、`expect()` 或 `panic!()`；如确属不可失败逻辑，必须有 `// INVARIANT:` 注释并在任务验收中说明。

- 所有计划须在全局工程约束、测试矩阵和风险登记中落实 GC-14，派发时区分开发、测试和交付仓库。未运行构建版只可据实免填对应测试仓记录。

### 规范性 ID 与术语

计划正文引用规范条款时一律用具体 ID（例如「按 G-03 拆卡」），不要用「上一节」「前面那条」或会随条款增删失效的范围表述。新增条款时必须同步下表。

| 前缀 | 含义 | 定义位置 |
|---|---|---|
| `ER-*` | 执行检查必备需求（开工、验收、发布、证据） | 「执行检查必备需求」 |
| `GC-*` | 全局工程约束（对全部任务生效） | 「全局工程约束」 |
| `G-*` | 任务卡粒度规则 | 「任务卡粒度规则」 |
| `ADR-*` | 已决议设计决策 | 「已决议设计决策」 |
| `GAP-*` | 事实基线缺口 | 「当前缺口」 |
| `DEP-*` | 依赖登记项（含跨计划与外部前置） | 「依赖登记表」 |
| `REL-*` | 发布分组（含家族卡窗口） | 「发布分组与并发窗口」 |
| `EX-*` | 白名单内的规则 waiver（需具名审批） | 「字段全局默认与例外」 |
| `FIX-*` | 执行期发现的越界修复卡（ER-10） | 对应 Phase 末尾 |
| `DEFER-*` | 延后项 | 「非目标与延后项」 |
| `M-*` | 里程碑 | 「里程碑验收与回滚」 |

术语（全文统一，不要混用同义词）：

- **行为轴**：一个可独立恢复、对外语义自洽的变化方向（例如「SSE 协议版本协商」是一个轴，「SSE 背压阈值」是另一个轴）。
- **落点**：一个可枚举的代码或文档归属域，粒度为**一个具体目录**（如 `src/internal/ai/runtime/`）或**一组同名文档**（如 `docs/commands/<cmd>.md` EN+zh）。仓库根、`src/`、`tests/`、`docs/` 这类顶层目录**不算**一个落点。
- **写集**：会被修改的文件/目录集合，分三类（G-10）——**实现写集 I**（每卡字段，决定能否并发）、**发布写集 R**（每卡字段，版本面集合（以 `compat_version_surface_sync` 为权威；当前三处）+ `Cargo.lock` + artifact；不用于实现阶段的并发分组，但进入发布窗口后按 I–R / R–R 规则串行化）、**协调写集 C**（计划级，发布顺序与窗口记录，不进任务卡字段、不参与并发判定；「禁止多 Agent 并发发布」是 ER-12 的仓库级规则，不是 C 的状态）。
- **发布切片**：一次独立的 review + 验收 + **本卡版本 bump（默认 `patch + 1`）** + 提交 + 推送 + **`gh` 触发 release（Cloudflare）**。
- **focused 测试**：只覆盖本卡行为的测试集合 —— ER-04 A 组按本卡实际改动表面选出的命令，加上本卡 `Verification` 登记的指定用例。
- **全量测试**：`source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`（两个环境文件必须同时加载；L1 全量及已配置的 L2/L3 测试，`--no-fail-fast` 确保保留完整失败集合，`--retries 2` 只按 nextest 报告的 retry/flake 语义记录，不得掩盖最终失败）。`cargo test --all` 仅用于诊断 nextest 自身问题，不能构成通过证据。改动 `web/` / `worker/` 时并入各自 `package.json` scripts（`web/` 於 0.23.x 已拆除，保留僅為歷史口徑） 的 lint / test / build。fmt 与 clippy 是独立的静态门，不计入「测试」，任何会推送的卡都必须跑（ER-13）。
- **家族卡**：共用唯一发布点的一组子卡（G-08）。
- **恢复模式（字段名 `Rollback mode`）**：`revert` / `forward-only` / `compensating` / `immutable-release` 四种之一（G-01）。不可逆变更用后三种表达，不要求「一次 revert 撤销」。

## 标题

`# <主题>计划（<YYYY-MM-DD>）`

## 文档职责

本文解决 `<问题/能力>`，目标是 `<可交付结果>`。

本文只规划任务，不宣称实现完成。落地时每个任务都必须先刷新源码锚点，再按任务卡验收。

### 适用范围

- `<包含的命令/模块/用户工作流>`
- `<包含的存储、schema、协议或 UI 表面>`
- `<包含的测试、文档、兼容矩阵或发布动作>`

### 非目标

- `<明确不做的能力>`
- `<延后到其它计划/RFC/ADR 的范围>`
- `<容易被误解但本计划不承诺的行为>`

### 成功定义

- `<用户或系统行为变化>`
- `<机器接口或数据状态变化>`
- `<文档、测试、发布证据>`
- `<何时可标记计划完成>`

## 事实基线

> 所有行号和源码锚点必须在开工当天刷新。过期锚点只能作为历史线索。

| 类别 | 当前事实 | 证据 |
|---|---|---|
| 代码入口 | `<src/...>` | `<file:line>` |
| 数据/状态 | `<SQLite table/ref/object/path>` | `<file:line>` |
| 用户命令 | `<libra ...>` | `<src/cli.rs:line>` |
| 机器输出 | `<--json/--machine/schema>` | `<file:line>` |
| 错误码 | `<LBR-...>` | `<src/utils/error.rs:line>` |
| 文档 | `<docs/...>` | `<file:line>` |
| 测试 | `<tests/...>` | `<target::test_fn>` |
| 外部参照 | `<repo@sha>` | `<path + date>` |

### 当前缺口

| ID | 缺口 | 影响 | 证据 | 计划动作 |
|---|---|---|---|---|
| GAP-01 | `<问题>` | `<用户/生产影响>` | `<file:line 或外部证据>` | `<任务 ID>` |

## 与其它计划的关系

| 计划/文档 | 关系 | 本计划处理 |
|---|---|---|
| `plan-long.md` | `<关联 LR/SB/UP 编号>` | `<链接、消费、更新状态或不触碰>` |
| `plan-YYYYMMDD[-<words>].md` 或 `issues/<number>[-<words>].md` | `<前置/并行/替代/冲突>` | `<复用、不重做、迁移、关闭>` |
| `docs/development/...` | `<事实源或契约>` | `<同步方式>` |

## 评审结论与修订记录

计划成稿前必须从以下维度做一次自审；如果有阻断项，先修计划再开工。

| 维度 | 结论 | 修订动作 |
|---|---|---|
| 合理性 | `<目标是否值得做>` | `<调整>` |
| 可行性 | `<任务是否可拆、可交付>` | `<调整>` |
| 任务卡粒度 | `<是否存在多轴卡、L/XL 卡、碎片卡、未登记的合并发布>` | `<按 G-* 拆分/合并/登记例外>` |
| 依赖与顺序 | `<DAG 是否无环、是否缺边、发布顺序是否可执行>` | `<调整>` |
| 完整性 | `<测试/文档/迁移/回滚是否齐全>` | `<调整>` |
| 安全性 | `<权限、secret、路径、网络、模型输入>` | `<调整>` |
| 功能正确性 | `<状态机、边界条件、错误路径>` | `<调整>` |
| 接口兼容 | `<CLI/API/schema/JSON/错误码>` | `<调整>` |
| 数据流与控制流 | `<事务、CAS、幂等、并发>` | `<调整>` |
| 性能与容量 | `<热路径、复杂度、存储增长>` | `<调整>` |
| 可靠性与容错 | `<崩溃恢复、重试、资源释放>` | `<调整>` |
| 可维护性 | `<事实源、抽象边界、重复实现>` | `<调整>` |

### 修订历史

计划成稿后的每次规范性变更（任务卡拆分/合并、依赖调整、发布边界变化、决策反转）都必须在此登记一行，时间用 `YYYY-MM-DD HH:MM:SS UTC`；G-09 的拆分同步以本表为闭环凭证。生效前已经写下的纯日期行保持原样。

| 时间 | 触发 | 变更内容 | 原卡 → 新卡 | 受影响的引用 |
|---|---|---|---|---|
| `<YYYY-MM-DD HH:MM:SS UTC>` | `<自审 / Codex R<n> / 现状核对>` | `<做了什么规范性修改>` | `<TASK-ID> → <TASK-ID>, <TASK-ID>` | `<实施顺序、依赖登记表、REL-*、追溯表、测试矩阵、里程碑、风险表>` |

## 已决议设计决策

实现时若需偏离本节，必须先修改计划并说明原因，不得在代码中静默改语义。

### ADR-<PREFIX>-01: <决策标题>

- **Status:** Accepted
- **Context:** `<为什么需要这个决策>`
- **Decision:** `<选定方案>`
- **Alternatives considered:** `<备选方案及拒绝理由>`
- **Consequences:** `<带来的约束、风险、后续工作>`
- **Revisit when:** `<何时应重审>`

## 全局工程约束

以下约束对本文所有任务生效。任务条目不再逐条重复，违反任一项即视为任务未完成。

- **GC-01 现状核实前置:** 每个任务开工前重新核对计划、相关开发文档、用户文档、当前代码和测试。如果已实现，则任务改为补测试、补文档、更新状态或关闭，不重复实现。
- **GC-02 单一事实源:** 状态机、schema、输出结构、权限策略、配置解析和共享 helper 必须有单一事实源。禁止 CLI、Web、Agent adapter 或测试 fixture 各自复制逻辑。
- **GC-03 Git 互操作与 Libra 扩展边界:** Git 兼容表面必须说明与 Git 的一致点和有意差异；Libra-only 表面必须说明替代工作流、用户影响和机器接口。
- **GC-04 输出与错误契约:** 用户可见错误使用稳定 `LBR-*` 码并同步 `docs/error-codes.md`。`--json`、`--machine`、退出码和人读输出必须分别验收。
- **GC-05 文档同步:** 命令或公开行为变化必须同步 `docs/commands/<cmd>.md`、`docs/commands/zh-CN/<cmd>.md`、相关 `docs/development/commands/*.md`、`COMPATIBILITY.md` 和测试索引。
- **GC-06 测试索引:** 新增或重命名 `--test` target 必须更新 `tests/INDEX.md`；`tests/compat/*` 新文件还必须在 `Cargo.toml` 注册 `[[test]]` 并更新 `tests/compat/README.md`。
- **GC-07 安全默认值:** 未满足认证、授权、路径归属、schema 版本、对象闭包、sandbox 或 secret redaction 前置时默认 fail-closed。任何 fail-open 必须有显式用户选择、日志和测试。
- **GC-08 原子性与恢复:** 修改 HEAD、refs、index、worktree registry、SQLite、D1/R2、对象库、Agent session/checkpoint 或发布状态时，必须定义事务边界、幂等键、崩溃窗口和回滚/前滚策略。
- **GC-09 并发与资源生命周期:** 锁顺序、CAS、lease、队列、子进程、连接池、临时目录和 watcher 必须有释放/恢复语义；测试不得依赖未隔离的全局状态。
- **GC-10 性能预算:** `status`、`diff`、`add`、`commit`、fetch/push、Agent hot path 和 Web/SSE 热路径不得引入无界扫描、无界内存或 N+1 网络/DB 调用。需要时写出数据规模和断言。
- **GC-11 生产 panic 禁止:** 生产路径不得新增裸 `unwrap()`、`expect()`、`panic!()`；必须用 `Result`、`anyhow::Context` 或领域错误返回可操作信息。
- **GC-12 精确暂存:** 提交前只 `libra add <相关路径>`，不得使用 `commit -a`。发现无关脏状态时保留并报告，不得清理、重置或混入提交。
- **GC-13 数据库迁移作用域与全局配置隔离:** 任何触及 SQLite schema、连接建构、建库 bootstrap DDL、非 migration 的幂等 schema top-up、schema 兼容检查或 migration fixture 的计划与任务卡，都必须列出受影响的数据库角色（至少从 `Repository`、`GlobalConfig`、`SystemConfig`、`Derived` 中判定）及每项 migration、bootstrap 和 top-up 的显式 allowlist；schema 版本、兼容检查和 pending-migration runner 必须按角色使用对应的 migration 集/ledger，禁止以全局 `builtin_migrations()` 或其最高版本隐式判定所有库。`Repository`-only migration、bootstrap 或 top-up 不得创建、写入或推进 `GlobalConfig` / `SystemConfig` 的 schema receipt，也不得在其库中创建 Repository 表；配置库 schema 实际变化时才可由显式配置 migration、bootstrap 或 top-up 推进其自身版本。测试必须使用临时 `LIBRA_CONFIG_GLOBAL_DB`、`LIBRA_CONFIG_SYSTEM_DB`（及需要时临时 HOME/XDG），以作用域守卫恢复原进程环境，并断言 repo-only migration 不改变隔离 global-config/system-config 库的版本 receipt 与配置表语义；任何测试或普通工具不得**隐式回落**读写真实 `~/.libra/config.db` 或 `/etc/libra/config.db`。唯一例外是显式 operator-confirmed 的 GlobalConfig repair：它必须先只读分类、在锁定目标下重新核验资格、创建可重开验证的 SQLite 一致性备份，并以原子、可审计、fail-closed 的前滚步骤处理。禁止手改版本 receipt、无备份覆盖、自动降级用户库或通过路径猜测 database role。

### GC-14 源码仓库隔离与测试仓库禁提交

Libra 的源码仓库可能由 Libra 自身管理。**禁止以真实源码仓、集成仓或其关联工作树作为构建版的测试目标。测试仓库禁止创建任何本地提交，禁止推送。** 适用于主控、实现者、审查者、自动化、子 Agent 与外部 Agent，包括本地 debug、release、历史版、候选版及其子进程。

1. **单独准备测试仓库。** 用系统 PATH 中核验过的安装版 `libra`，在所有开发和交付仓库目录之外，从可信只读来源独立 clone 一份预先选定版本的 Libra 仓库。也可使用满足同等隔离条件的预制独立仓库。核对预期提交 OID 与实际 HEAD，记录测试基线和构建源码版本，两者分别核对。禁止本地共享对象、硬链接、指回原仓的 `.libra`、`commondir`、挂载或路径别名。只换分支、另建关联工作树、在源码目录下新建子目录均不满足隔离要求。
2. **物理阻断写回。** 在独立开发副本构建，产物输出到测试仓之外。测试进程使用绝对路径调用待测程序，逐次显式设置 cwd 与目标仓。无仓命令用独立空目录，不继承源码目录。测试身份对测试仓的工作文件、元数据和对象存储只读，对真实源码及交付仓无写权。在只读测试环境禁用写凭据、远端推送能力、真实 hook、自动升级及后台维护，隔离 HOME、全局与系统配置、临时目录和缓存。用文件系统权限或只读挂载及独立运行身份落实，核实父目录也不能被替换。分离 HEAD 或移除远端不能独自防止本地提交。每个并行执行者各用隔离环境，不能让子进程通过路径覆盖或继承配置返回真实仓库。
3. **禁止以测试仓交付。** 禁止在测试仓暂存、commit、amend、合并、rebase、打标签、改引用，或通过底层 API、其他工具和 hook 创建提交、写入对象或推送。禁止把该仓转为集成仓、从中提取提交用于交付，或在其中执行 ER-07、ER-08 发布动作。需要历史的用例使用预制提交。必须验证写入、迁移、故障恢复或提交命令本身时，由自动化测试框架在仓外临时目录独立生成一次性合成夹具，隔离运行并销毁。夹具不得复用或解锁指定测试仓，也不得接入真实交付远端。只读运行失败须如实登记，不能改为在源码仓重试。
4. **前后核验。** 启动前核对仓库物理身份、运行身份、只读边界、二进制来源和外部连接限制。结束后由独立检查者核对 HEAD、全部引用、对象清单、索引、工作文件和存储未变化，确认零新提交、零推送。拒绝执行也须检查。若边界不明、发生写入或不能核验，立即停止受影响的任务，保留现场，先核实影响和修复归属，解除风险后用全新隔离仓重验。不得 reset、清理或覆盖原仓来消除差异。只把脱敏结果记入计划正文。
5. **交付隔离。** 日常版本管理只使用系统 PATH 中事先核准的安装版 `libra`。每个执行环境（含发布者）在首次调用前（含首卡、clone、status 和版本查询）由独立可信工具解析干净系统 PATH，对照预先核准的安装清单核验物理路径、文件身份、版本与 SHA-256，禁止先运行待核程序自证。

   从核验前到末次调用及全部后代退出，使用独立受控运行器的只读系统镜像或等效外部强制隔离。安装文件、父目录链、挂载和启动配置对发布者、候选、升级器及其他并发写者均不可改写或替换，无可写别名。每次只执行核准的绝对路径，不经别名、代理或二次 PATH 查找，核验到执行之间也不得解除保护。

   外部锁定实际生效的升级配置为关闭，禁止手动和后台升级。启动前从外部核实无在途升级（含脱离父进程的 worker）、无待恢复事务或残留候选与备份。普通命令分派前即可自动恢复安装，单设 `upgrade.mode=off` 不足。发现异常或无法证明时禁止调用和交付写入，不得借启动自恢复或删除现场放行。

   C 门安装及其他候选安装必须使用独立身份和仓外专用前缀，该身份对发布者的可信程序、工具目录、启动配置及交付仓无写权。不得覆盖可信版本或把候选前缀加入发布者 PATH。候选安装前后及每次调用前均从外部复核实际解析结果、上述基线与保护状态。身份变化、证据缺失或发现路径遮蔽立即停工，禁止由候选接管交付。正式提交与推送只能由授权发布者在确认过的交付仓按原有流程执行。以上规则不减免既有测试、预审和发布门。

6. **远端同样执行。** 在第一次运行构建版前落实本机和 CI 的隔离环境。每个实际运行构建版的任务及重试均绑定执行身份、提交 SHA、程序摘要、测试仓基线及前后核验。无权写回源码或获取发布凭据的测试进程只能接触分配给它的资源。签发和上传在独立受信作业执行。无法证明隔离则阻断，不以作业成功代替核验。

## 执行检查必备需求（强制）

任一要求未满足，对应任务不得标记完成。条目使用稳定 ID，正文引用时用 ID 而不是序号，便于后续插入条目而不破坏交叉引用。

1. **ER-01 开工前安全检查:** 先从外部确认当前目录是开发或交付仓，按 GC-14 第 5 条核准系统安装版并落实全程保护，未通过不得调用任何安装版命令。运行构建版前按 GC-14 核验独立测试仓及禁止提交的强制措施，未通过不得启动。在开发或交付仓运行 `libra status --short --branch`（`--branch` 才会输出 `## <branch>...<upstream>` 行；不带它只有文件状态），确认当前分支与计划指定分支一致、工作区脏状态、目标文件是否已有无关改动。若目标文件已有未确认用户改动，先报告并避免覆盖。
2. **ER-02 先核对后实现:** 刷新本任务相关源码锚点、文档锚点、测试 target 和外部参照 revision，再决定实现、补测、补文档、关闭或降级。
3. **ER-03 粒度门禁:** 开工前按粒度规则 `G-*` 逐条复核本任务卡，并逐字段核对该卡的 `Granularity` 摘要行。若核对后发现范围已扩大（新增行为轴、AC/Verification 超限、scope 升到 L、写集与其它在跑任务重叠），先修改计划拆卡再开工，不得在实现中静默扩张任务范围。
4. **ER-04 每卡验收门:** 门由 **A 表面 focused 门**（按实际改动的表面）+ **B 类型门**（按 `Task type`）+ **C 发布收口门**（覆盖要求对所有非延后卡生效，执行归属见下）+ **D 远端后置门**（有不可本地复现的 CI 语义时）四组组成，**所有适用行累加**，全部通过才算验收。权威口径分层：`CLAUDE.md`「Quality Acceptance Criteria」中的 `cargo +nightly fmt --all --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` 两门是**任何会推送的改动**的完成契约，模板不得削弱、任何卡不得跳过；第三门 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2` 在**计划驱动的多任务卡工作**中按 **ER-13** 分层执行 —— 执行阶段默认由本卡 A 组 focused 用例承担，只有命中 ER-13 全量触发条件的卡才在 C 组第 ④ 步跑全量，全部任务卡完成后由「完成判据」的全量收口门统一兜底并修复其暴露的 Bug。计划之外的独立改动仍按 `CLAUDE.md` 三门执行。任务卡指定的 focused 用例用来证明本卡行为；在需要跑全量的卡上它是**附加**门，不是全量的替代品。`web/`、`worker/` 的命令以各自 `package.json` 的 `scripts` 为权威（本表按当前 scripts 列出，scripts 变更时以 `package.json` 为准并同批更新本表）。权威口径变更时必须同批同步 `CLAUDE.md`、`AGENTS.md`，以及**采用本模板当前版本的计划**（存量计划按「模板版本与迁移政策」处理，不因本条被追认为违规）。（`web/`/`worker/` 於 0.23.x 已拆除，保留僅為歷史口徑）

   **门不计入条目上限：** 本条列出的门是全局强制门，**不计入**任务卡 `Verification` 的 G-03 条目计数；`Verification` 只登记本卡特有的判据（指定用例、新增守卫、手工证据）。

   **两个正交状态字段（都在任务卡登记）:**
   - `Lifecycle`（执行生命周期）：`pending` | `in-progress` | `blocked`（ER-10 的越界故障置此值）| `done`。
   - `Acceptance`（验收状态）：空 | `locally-accepted` | `remote-pending`（仅当本卡有适用的 D 组远端后置门）| `complete`。与 `CLAUDE.md` 的完成契约对齐 —— `CLAUDE.md` 规定任何 change 只有三门全绿才算 done，因此：
     - `locally-accepted` = 本卡适用的 **A 组 + B 组**门已过，但本卡的 **C 组覆盖**（自行执行或从承接卡继承，见下）尚未取得。此状态下**不得**对外报告「完成 / done」。
     - `remote-pending` = A/B 已过且 C 组覆盖已取得（含一次 C 组第 ④ 步收口测试门全绿的运行 —— 按 ER-13 判定为全量或 fmt + clippy + 本卡 focused —— 其被测树状态包含本卡最终变更），但本卡适用或继承的 **D 组**远端后置门尚未全绿。此状态同样**不得**报告完成。
     - `complete` = 本卡的 **A + B** 已过、**C 组覆盖**已取得、且适用或继承的 **D 组**已全绿。无 D 时 C 覆盖到手即可 `complete`；有 D（含继承的 D）时必须先经 `remote-pending`。
     - 唯一状态转移路径：A/B 通过 → `locally-accepted` → ER-05 review PASS → 取得 C 组覆盖 →（无 D：`complete`；有 D：`remote-pending` → D 全绿 → `complete`）。
   - 两者独立取值：`blocked` 卡的 `Acceptance` 可以已是 `locally-accepted` 甚至 `complete`（例如变更已被三门覆盖，但仍卡在外部前置）。`Lifecycle=done` 必须以 `Acceptance=complete` 为前提；`blocked` 必须先回到 `in-progress` 并完成剩余动作才能进入 `done`，**不允许**从 `blocked` 直接标 `done`。计划完成门另要求所有非延后任务都到 `done`（见「完成判据」）。`Granularity` 里的 `complete=yes` 是 G-02 的结构完整性判据，与本字段无关，不可混用。

   **C 组覆盖与执行归属（每张非延后卡都必须取得 C 覆盖，但不都自己执行）:**
   - **独立发布卡（`Release boundary = independent`）与发布点卡（`release` / `family release point`）**：自行执行完整 C 组门。
   - **`family child`**：不 bump、不构建、不推送，**继承**其家族唯一发布点的 C 覆盖——前提是该发布点的收口测试门运行（按 ER-13 判定为全量或 fmt + clippy + focused；家族发布点按 ER-13 `T-2` 恒定跑全量）其被测树状态包含本子卡的最终变更；同时继承该发布点适用的 D 组。家族发布点卡完成时按 ER-08 做一次 `patch + 1`（或 ADR 规定的 `minor`/`major`）并走完整 C/D。
   - **`no-release` 卡（`docs` / `audit` / `spike` / `handoff`）**：**继承**任务卡显式声明的承载发布点（或计划收口点）的 C 覆盖与其 D 组；该承载点必须在卡内写明 ID，不得留空。`no-release` 卡本身不 bump。
   - **`batch-release child`（任意 `Task type`，含 `implementation`）**：历史「推送但不发版、收口时一次 bump」形态**已被 ER-08 废止**。自 v2.1 起，凡会独立完成并推送的成员卡必须与 `independent` 一样：自行执行完整 C 组（含本卡 `patch + 1`、版本面同步、`Cargo.lock` 工具链刷新、提交、`gh` 触发 `release.yml`）；不得把版本号推迟到发布点。若一组卡仍需协调窗口，可继续登记 `REL-*`，但**不得**用 `batch-release child` 免除 bump/发布。存量计划的旧 `batch-release child` 在触碰时必须改写为 `independent` 或按上句执行完整 C 组。
   - 继承 D 组的卡同样要经过 `remote-pending`，直到被继承的 D 组证据全绿。
   - **不存在「用零命中守卫替代收口门」的通道**——零命中守卫只用于证明这类卡未改代码，不改变其在取得 C 覆盖前仍是 `locally-accepted` 的事实。

   门分四组，全部适用者累加：**A 表面 focused 门**（按实际改动的表面，每个表面唯一命中一行，命中几行加几行）+ **B 类型门**（按 `Task type` 取一行）+ **C 发布收口门**（由会推送的卡执行，其覆盖可被 `family child` / `no-release` 卡继承）+ **D 远端后置门**（只在存在不可本地复现的 CI 语义时适用）。A/B/C 是本地可完成的门；D 只能在推送之后取得证据，因此**不阻塞** `locally-accepted` 与 ER-05 的 review 顺序。

   **A 表面 focused 门**（覆盖全部合法生产表面；`family child` 复用同一映射）：

   | 实际改动的表面 | focused 门 |
   |---|---|
   | Rust 内部单元逻辑（测试写在 `src/**` 的 `#[cfg(test)]` 里） | `source .env.test && cargo test --lib <filter>` |
   | Rust 集成 / CLI 行为（测试在 `tests/**`） | `source .env.test && cargo test --test <target> [<filter>]` |
   | Rust 二进制入口（测试挂在 bin target 上） | `source .env.test && cargo test --bin <name> [<filter>]` |
   | `web/`（0.23.x 已拆除；保留仅供历史计划） | `pnpm --dir web lint`、`pnpm --dir web test`（可加 `-- <file>` 收窄）、`pnpm --dir web build` |
   | `worker/`（0.23.x 已拆除；保留仅供历史计划），**不触及** Cloudflare 运行时绑定（纯逻辑 / UI） | `pnpm --dir worker lint`、`pnpm --dir worker test`、`pnpm --dir worker build` |
   | `worker/`（0.23.x 已拆除；保留仅供历史计划），**触及** D1 / R2 / Cloudflare 运行时绑定 | 上一行全部 + `pnpm --dir worker test:miniflare`（判据：改动涉及绑定、查询或运行时行为即必须加） |
   | `sql/migrations/**`（运行时迁移） | forward 幂等重放、`*_down.sql`（若有）回滚、旧二进制读新库的兼容判定，各自有指定用例 |
   | `sql/sqlite_*.sql`（bootstrap） | 新建库（bootstrap 路径）与既有库（迁移路径）最终 schema 一致的断言用例 |
   | `sql/publish/**`（Worker D1；0.23.x 已拆除；保留仅供历史计划） | 迁移在 D1 上 forward 可应用 + `pnpm --dir worker test:miniflare` 覆盖受影响查询 |
   | `install.sh` / 打包脚本 | `bash -n install.sh` + 关键路径 dry-run 或安装冒烟证据 |
   | 仓库配置与 CI（`Cargo.toml` 非版本行、`rustfmt.toml`、`.github/workflows/**`） | 受影响 CI job 的本地等价命令，按下文「仓库配置与 CI 展开规则」现场提取；不可本地复现的部分归 D 组 |
   | 只改文档 / 索引（无代码、无配置） | 无表面 focused 门，只走 B 组的结构与链接门 |

   **Rust 行的修饰规则（不是第四行）:** feature gate 与 env/线程约束是上面三条 Rust 行的**修饰条件**，不构成独立表面：先按测试归属唯一选中 `--lib` / `--test` / `--bin` 中的一行，再把该 target 实际需要的 `--features`、env 变量与线程约束**并入同一条命令**，例如 `source .env.test && cargo test --features test-network --test network_remotes_test -- --test-threads=1`（`source .env.test &&` 前缀不可省略；示例必须是当前仓库实际注册的 feature/target）。不得另跑一条不带 feature 的裸命令充当「集成行」，也不得留未替换占位符。

   **不得**为了凑一条 Rust 命令而制造与本卡无关的用例；也不得因为「C 组已有全量测试」就跳过 A 组某个表面的行。

   **仓库配置与 CI 展开规则:** 受影响 job 必须**从本卡实际改动的那个 workflow 文件现场提取**（不限于 `base.yml`；仓库当前还有 `release.yml`、`codeql.yml`、`live-compat.yml` 及 nightly workflows）。模板不保存 job→命令的映射快照（必然漂移）。两步：

   ① 列出 job，且必须限定在 `jobs:` 节点内（裸 `rg "^  [a-z...]:"` 会把 `on:` 下的 `push`/`schedule`、`permissions:` 下的 `contents`、`concurrency:` 下的 `group` 误报为 job）：

   ```bash
   awk '/^jobs:/{in_jobs=1; next} in_jobs && /^[^[:space:]]/{exit} in_jobs && /^  [A-Za-z0-9_-]+:/{print FNR ":" $0}' .github/workflows/<file>.yml
   ```

   ② 读取受影响 job 的**完整定义**——`permissions`、`strategy` / `matrix`（含 `fail-fast`）、job 与 step 级 `env`、`if`、`shell`、`run`、`uses`、`with`——再据此写判据。只看 `run:` 不够：`codeql.yml` 当前**没有任何 `run:` 步骤**，其执行步骤主要由 action 定义并同时受上述完整 job/step 字段约束；`release.yml` 也有大量语义性 `uses:` 步骤。分流：
   - **可本地复现**的步骤 → 抄成命令进 A 组，保留其 `env`、shell、`--features`、`--test-threads` 等全部约束。**依赖 GitHub checkout 的 Git 命令不得照抄**（本仓库无 `.git`，见 ER-07）：写出保持同一判据的 Libra-native 等价实现，例如 GitHub checkout 下的生成产物漂移检查用 `libra status --porcelain=v1 <artifact>`（输出非空即失败）替代 `git status --porcelain -- <artifact>`。（`web-check`/`web/` 於 0.23.x 已拆除，原示例保留僅為歷史口徑。）
   - **不可本地复现**的 action-only 语义（CodeQL 扫描、artifact 上传、Homebrew tap 更新等）→ 不得凭空造命令，归入下文 **D 组远端后置门**。

   参考：`base.yml` 在 2026-07-28 的 job 集合为 `format` / `clippy` / `web-check` / `redundancy` / `test` / `network-remotes`（仅核对日快照，判定一律以现场读取的 workflow 文件为准）。

   **B 类型门**（按 `Task type` 取一行）：

   | Task type | 类型门 |
   |---|---|
   | `implementation` / `migration` / `removal` | 无额外类型门（由 A 组 + C 组构成完整验收；`family child` 自跑 A 组 + fmt/clippy，C 覆盖继承自家族唯一发布点） |
   | `docs` / `audit` / `handoff` | 结构与链接门：本卡产物文件存在且章节完整、内部链接与 `file:line` 锚点可解析、`libra status --short --branch` 无越界改动；涉及命令文档时另加 EN/zh 双份存在性检查。这三类**必须保持 no-code / no-config**：一旦发现需要改动代码或配置，不得「就地升级门」，必须先按 ER-03 把卡重分类为 `implementation` / `migration` / `removal`，同步 `Release boundary`、`Version increment`、`Release write set`，重跑粒度门后再执行 |
   | `spike` | 产物门：结论文档或 ADR 已落盘、go/no-go 已判定、承接卡已登记；**allowlist diff 门**——`libra status --short --branch` 的全部变更必须落在本卡 `Deliverables` 声明的产物内，且生产表面零改动（至少覆盖 `src/**`、`sql/**`（`web/src/**`、`worker/src/**` 於 0.23.x 已拆除，保留僅為歷史口徑）、`build.rs`、`install.sh`、`Cargo.toml`/`Cargo.lock`、CI 与仓库配置），用「Verification 判定口径」的退出码模板逐条守卫 |
   | `release` | 聚合守卫（本组引入的全部新守卫用例）+ 兼容证据；版本化计划另有 release note，v2.16 具名 code-only 卡改为代码交付说明，不建 GitHub Release note |

   **版本化默认路径：** 下列 C 步骤适用于未具名 `code-only` 的计划；v2.16 受限范围按本模板顶部专节跳过版本 bump/tag/Release，但保留本地门、签名提交、串行代码推送及适用 D。

   **C 发布收口门（由会推送的卡执行，顺序强制）:** ① 版本面集合 parity 预检（ER-08）→ ② 按 ER-08 对本卡做版本 bump（默认 `patch + 1`；patch 位**无上限**，可为任意非负整数，如 `0.20.10`、`0.20.100`、`0.20.1000`）并按权威集合同步全部版本面 → ③ **禁止手改 `Cargo.lock`**：在已改 `Cargo.toml` 后执行 `cargo build`（或本卡所需的等价 `cargo check`），由 Rust 工具链刷新 `Cargo.lock`；若 lockfile 未因 bump 产生 diff，保留工具链产物即可，不得手工写入版本字符串 → ④ 在**已 bump 的状态**上跑本卡**收口测试门**：`cargo +nightly fmt --all --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` **恒定必跑**；测试面按 **ER-13** 判定 —— 命中全量触发条件时跑 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`，未命中时跑本卡 A 组全部 focused 命令（同样必须在 bump 后重跑），并在卡内 `Full-suite trigger` 字段登记判定结果 → ⑤ `cargo build --release` → ⑥ 按 GC-14 仅安装到独立候选前缀，核验发布者可信程序未受影响 → ⑦ `libra add <相关路径>`（含权威集合内的版本面与工具链更新后的 `Cargo.lock`）+ `libra commit -s -m`（ER-07 的签名预检与提交后校验）→ ⑧ 推送 feature branch（`libra push origin <branch>` 成功且远端 ref 已更新）→ `gh pr create` → 等 `base.yml` + CodeQL 在同一 PR head SHA 全绿 → `gh pr merge --squash`，取得 merge commit SHA → ⑨ **发布步（默认强制，不可省略为 `N/A`，除非本卡 `Release boundary = no-release` 或 `family child`）**：在该 merge SHA 上用 `gh` 创建与 `Cargo.toml` 一致的版本 tag / Release，从而触发 `.github/workflows/release.yml`（`on.push.tags: v*`）在 GitHub Actions 中编译最新版本并上传到 Cloudflare R2（`download.libra.tools`）。推荐命令（`VERSION` 为无 `v` 前缀的 semver，与 `Cargo.toml` 一致）：

   ```bash
   VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
   MERGE_SHA="$(gh pr view --json mergeCommit --jq .mergeCommit.oid)"
   gh release create "v${VERSION}" --target "$MERGE_SHA" --title "v${VERSION}" --generate-notes
   ```

   若当前环境必须先建 tag 再补 Release 元数据，等价路径是先在 merge SHA 上 `libra tag "v${VERSION}" "$MERGE_SHA"` + `libra push origin "v${VERSION}"`，再 `gh release create "v${VERSION}" --target "$MERGE_SHA"`（或 `--verify-tag` 仅在远端 tag 已存在時使用）；随后仍用 `gh release view "v${VERSION}"` / `gh run list --workflow=release.yml` 核对流水线；**不得**只 push `main` 就宣称已发布（`release.yml` 不由 branch push 触发）。

   收口测试门必须覆盖 bump 后的最终状态——bump 与 `Cargo.lock` 工具链刷新本身可能引入格式、lint 或编译回归，`cargo build --release` 不能替代 clippy 与测试门（无论本卡按 ER-13 跑的是全量还是 focused）。

   **C / D 边界（唯一口径）:** C 组**截止到已验证的 branch 推送 + 已用 `gh`（或等价 tag push）触发 release 的 ref**；推送之后由远端流水线产生的一切证据——`release.yml` 多平台编译、artifact 上传到 Cloudflare R2、CDN/`download.libra.tools` 可获取性、Homebrew tap 更新、CodeQL 结果——全部归 **D 组**。任务卡必须为每个 D 组项登记：workflow 文件、job 名、**触发事件与 ref**（例如 `release.yml` = `push` `v*` tag，由 `gh release create v<version>` 触发）、以及判据。

   **D 远端后置门（post-push，仅在有不可本地复现的 CI 语义时适用）:** CodeQL 扫描、`release.yml` 编译与 Cloudflare 上传、Homebrew tap 更新这类步骤只能由 push / PR / tag 触发（例如 `codeql.yml` 由 push 与 PR 触发，`release.yml` 需要 `v*` tag），本地无法产出证据。因此：
   - D 组**不属于**本地验收，不阻塞 `locally-accepted`，也不改变 ER-05「先本地验收再 review」与 C 组「review 通过后才提交推送 / `gh` 发布」的顺序。
   - 任务卡必须写明要看哪个 workflow 的哪个 job、**触发事件与 ref**（哪条命令触发的：`libra push origin main` 还是 `gh release create v<version>` / `libra push origin v<version>`）、判据是什么，并在推送后取得结果。release artifact 上传到 Cloudflare 与 CDN 可获取性、Homebrew tap 更新均属本组；可用 `gh run list --workflow=release.yml --branch "v<version>"` / `gh run watch` 取证。
   - 只有当适用的 D 组门也全绿，该卡的 `Acceptance` 才能到 `complete`；此前停在新增的中间态 `remote-pending`。
   - D 组失败一律**前滚修复**（新提交 / 新版本），不得回退已推送提交或已发布 artifact；修复卡按 ER-10 的越界规则处理。

   「完成判据」的计划级门是最后一次总检查，不替代每张会推送的卡各自跑过的发布收口门。
5. **ER-05 review 闭环:** 实现和本地验收完成后进行代码 review；review 问题修复后重跑相关验收，直到 review 明确给出 PASS。P0/P1 必须关闭，不得以「residual risk 已接受」替代 PASS（仅 P2 可由具名责任人书面接受）。本条历史默认审查者为 Codex；v2.16 顶部具名计划按用户单审指令改为真实本机 Claude，最终输入绑定实际树与门结果；其它计划原审查要求不变。采用[并行双预审](#多-agent-并行开发与预审编排协议)时，预审轮次与本条正式评审分别记录。预审提前通过或达限收口均不能替代本条要求的明确 `PASS`。
6. **ER-06 文档与兼容同步:** 涉及公开行为的任务必须同步用户文档 EN + zh、开发文档、兼容矩阵、错误码、help/examples、测试索引。
   - **ER-06a 命令与网站文档同步（每张任务卡必判定）：** 每张卡的 `Docs and compatibility impact` 与 `Implementation write set` 必须逐文件列出受影响的命令、网站、兼容及错误码文档，或在 `Docs and compatibility impact` 写 `N/A` 并给出基于当前源码/用户表面的理由；`Acceptance criteria` 可以引用这份逐文件清单的同卡完成门，不必重复列出每个文件。不得因任务是内部实现、测试或文档卡而省略该判定。凡新增、删除或改变用户可见命令行为、参数、输出、错误、配置或示例，必须在**同一张任务卡**同步更新 `docs/commands/<cmd>.md`（EN）与 `docs/commands/zh-CN/<cmd>.md`（zh-CN），并同步更新相邻仓库 `../libra-backend/apps/tanstack-app/content/docs/` 下对应的网站文档（通常为 `commands/<cmd>.en.md`；以该仓库现有信息架构与语言文件为准）。每个受影响文件必须有逐文件交付和验收证据；不得用后续「补文档」卡拆开同一行为轴。
   - **ER-06/ER-06a 同卡文档门的计数：** 由本卡公开行为变更触发的必需文档与兼容同步，是所有适用卡的全局强制门；与 ER-04 的强制门一样，不计入 G-03 的任务卡特有 `Acceptance criteria` / `Verification` 条目上限。此计数口径只适用于必需同步，不豁免逐文件列写集、逐文件验收、同卡交付或本卡特有的文档语义判据；独立文档任务与本卡特有的判据仍按独立谓词计数。
   - **后端仓库与分支前置条件：** 默认交付工作区是 Libra checkout 同级的 `../libra-backend`。在写入任何后端网站文档前，先检查其工作区与 VCS 类型：若存在 `.libra/`，使用 `cd ../libra-backend && libra status --short --branch`；若存在 `.git`（目录或文件），使用 `git -C ../libra-backend status --short --branch` 和 `git -C ../libra-backend branch --show-current`。两种元数据同时存在或两种元数据都不存在时，停止并报告，禁止猜测或写入。当前分支必须严格为 `cf`：Libra 仓库不是 `cf` 时执行 `cd ../libra-backend && libra switch cf`，Git 仓库不是 `cf` 时执行 `git -C ../libra-backend switch cf`，随后重新运行对应状态检查并记录 `cf` 证据；切换被脏工作区、缺失分支或其它状态阻止时，不得绕过、覆盖或写入，先报告。后端文档只允许在已验证的 `cf` 分支上更新。
   - **干净但超前的 Git `cf` 安全例外：** 仅当上述检查确认相邻仓库是 Git、工作区干净、位于 `cf`，且本地 `cf` 相对远端 `cf` 含有与本卡无关、不得随本卡推送的未发布提交时，允许改用单独路径中的全新克隆；不得改写、重置、暂存、提交或推送原相邻工作区。先记录相邻仓库的 `origin` 地址（证据中遮蔽凭据）与 `git -C ../libra-backend rev-parse HEAD`；执行 `git -C ../libra-backend fetch origin cf` 刷新远端跟踪引用，再核对 `git -C ../libra-backend ls-remote origin refs/heads/cf` 返回的远端 SHA 等于 `git -C ../libra-backend rev-parse refs/remotes/origin/cf`，不等则停止；随后执行 `git -C ../libra-backend log --oneline origin/cf..cf`，确认超前提交与本卡无关。用该已验证的 `origin` 地址在单独路径执行 `git clone --branch cf --single-branch`；复核新克隆的 `origin` 地址、干净状态、分支 `cf` 与 `HEAD`，且 `HEAD` 必须等于刚记录的远端 SHA（远端已变化则停止、重新取证）。仅在新克隆修改对应网站文档，精确暂存该路径并核对 `git diff --cached --name-only`；按后端仓库 `AGENTS.md` 执行 typecheck/build 和签名要求，以 DCO 签名提交并验证提交签名及 `Signed-off-by`。推送前再次读取远端 `cf` SHA，必须仍等于克隆时的基线 SHA；确认其为本地提交祖先后，使用普通 `git push origin HEAD:refs/heads/cf`（禁止 force），再读取远端 SHA，必须等于本次提交 SHA。记录推送前后 SHA；任何检查失败均停止并报告，不得把原相邻工作区的无关提交混入交付。
7. **ER-07 Libra-native 工作流与提交签名:** 以下提交与推送流程仅适用于授权交付仓，严禁在 GC-14 测试仓执行。本仓库使用 Libra 工作流：`libra status`、`libra add <相关路径>`、`libra commit -s -m "<scope>: <summary>"`、`libra push origin main`。不要把仓库当普通 Git 仓库处理。签名口径按 `AGENTS.md`「Commit & Pull Request Guidelines」执行 —— 提交需同时带 DCO 与 PGP 签名，并按仓库事实落地：`-s` 只添加 `Signed-off-by`；当前 `libra commit` 同时支持 `-S` / `--gpg-sign[=<KEYID>]`，用仓库 vault key 强制签名（可选 KEYID 被忽略），与 `--no-gpg-sign` 的最后一个显式标志生效。未显式指定时，`commit.gpgSign`（Git 级联；`false` 关闭、`true` 强制）优先于 `vault.signing` 默认（为 `true` 且 vault unseal key 可用时签名）；见当前 `src/command/commit.rs:242-278,1145-1149`、`src/command/history_config.rs:71-82`。因此：
   - 预检必须**先读 `commit.gpgSign`**（`libra config get commit.gpgSign`），未设置时再回退 `libra config get vault.signing`；若本次显式 `-S`，记录强制签名覆盖配置的事实。`commit.gpgSign=false` 且未显式 `-S` 时不得当作「已启用签名」；严禁以 `--no-gpg-sign` 绕过本卡要求。
   - 每次提交后先用 `COMMIT_SHA="$(libra rev-parse HEAD)"` 固定一次提交 SHA，再用 `libra log -1 --pretty=raw "$COMMIT_SHA" | rg -q '^gpgsig '` 检查签名头，并用 `libra log -1 --only-trailers --trailer Signed-off-by "$COMMIT_SHA" | rg -q '^    Signed-off-by: '` 检查同一提交的 DCO trailer（`libra log` 不支持 `--show-signature`，也没有 `verify-commit` 子命令）。任一校验失败不得推送。
   - 只有在「字段全局默认与例外」的 waiver 表中存在 `豁免项 = ER-07 签名要求` 的 `EX-*`（含 Approver、Review round、证据、有效期）时，才允许以 sign-off-only 方式提交；「事实基线」最多链接该 `EX-*`，不构成独立授权路径。
   - **AGENTS.md 同步入口（v2.16）：** `AGENTS.md` 已改为精确 `libra add <相关路径>`、`libra commit -s -m` 并核签名/DCO，禁止 `commit -a`；旧 `git commit -S -s` 与 `libra commit -a -s` 仅属修订前历史示例，不得再执行。计划执行仍以 ER-07 + GC-12 为准。
8. **ER-08 版本与发布（每卡 patch bump + 版本面同步 + 工具链 lockfile + `gh` 发布）:** 版本权威源是 `Cargo.toml` 的 `[package].version`（形如 `MAJOR.MINOR.PATCH`）。

   **每卡 bump（强制）:** 计划文件内每一张会独立完成并走 C 组的任务卡（`implementation` / `migration` / `removal` / `release`，以及按 v2.1 执行完整 C 组的原 `batch-release child`）在**本卡行为验收通过、准备提交之前**必须把 `PATCH` **加 1**。不论当前 patch 是 `9`、`99`、`999` 还是更大，都继续 `+ 1`；**patch 位没有个位/十位上限**，合法值为任意非负整数（例如 `0.20.3` → `0.20.4` → … → `0.20.10` → … → `0.20.100` → … → `0.20.1000`）。不得为了「好看」把 patch 归零或改写 minor/major，除非本卡 `Version increment` 按下方例外显式声明 `minor` / `major`（须有 ADR + 兼容窗口证据）。

   **版本面集合同步（强制）:** bump 时必须同步修改 `tests/compat/version_surface_sync.rs` / target `compat_version_surface_sync` 报告的全部表面，使数字 semver 一致（`install.sh` / `install.ps1` 允许保留 `v` 前缀）。**该 target 是版本面集合的唯一权威**；截至 v2.8（2026-09-21，0.23.x 拆除 `web/` 与 `worker/` 之后）集合为三处：
   1. `Cargo.toml` → `version = "…"`
   2. `install.sh` → `DEFAULT_VERSION="v…"`
   3. `install.ps1` → `$DefaultVersion = "v…"`

   发布前先做 parity 预检：目标集合内全部表面必须一致；**不一致时先建立修复卡对齐，禁止直接 bump**。开工与每次 bump 前都必须现场运行 `source .env.test && cargo test --test compat_version_surface_sync`（或读取该 target 的断言）重新核对集合，发现集合变化先更新本模板的版本面清单与受影响计划，再按新集合发布。

   **`Cargo.lock`（禁止手改）:** 不得手工编辑 `Cargo.lock` 中的 package 版本或 checksum。流程是：先改 `Cargo.toml`（及其余两处权威版本面）→ 再执行 `cargo build`（或本卡等价的 `cargo check`）→ 由 Rust 工具链更新 `Cargo.lock` → 把工具链产生的 lockfile diff 一并 `libra add`。若工具链未改动 lockfile，不得为「看起来同步」而手写一行。

   **提交后发布（强制）:** 本卡代码与版本面提交、推送 feature branch、PR checks（base.yml+CodeQL 同一 head SHA）全绿并 squash merge 后，必须调用 `gh` 触发 GitHub Actions 的 release 流水线（`.github/workflows/release.yml`），由 CI 编译最新版本并发布到 Cloudflare R2 / `download.libra.tools`。默认命令见 ER-04 C 组第 ⑨ 步（`gh release create "v${VERSION}" …`）。只推 `main`、不创建 `v*` tag/Release，**不算**完成本卡发布义务。

   **`Version increment` 取值:**
   - `patch`（**默认，且对会发版卡几乎总是这个值**）：`PATCH + 1`，无上限（可到 `10` / `100` / `1000` …）。
   - `minor` / `major`：仅用于删除公开 surface 或破坏兼容的 schema/协议变更；级别由 ADR + 兼容窗口证据决定，**不得**用 patch 夹带破坏性变更。递增后仍须同步版本面集合、工具链刷新 lockfile，并走 `gh` 发布。
   - `N/A`：`code-only independent` / `code-only integration point` 的具名未完成卡，以及 `docs` / `audit` / `spike` / `handoff`（`no-release`）与 `family child`；必须写明产物随哪次代码提交进入 `main`，或在版本化计划中随哪次发布进入用户渠道。家族卡（G-08）的递增写在唯一发布点卡上，子卡为 `N/A`；v2.16 具名家族点本身也为 `N/A`，以代码提交承载。

   其余步骤与顺序按 ER-04 的「发布收口门」执行（bump 后必须重跑三门），并记录安装/发布与 `gh run` 证据。
9. **ER-09 push 失败策略:** 非 fast-forward 需要 pull/merge 后重新验收再推；认证、权限、网络或服务端失败不 blind retry，记录原因，待下一次修复/发布窗口处理。
10. **ER-10 内部服务错误（有界重试）:** AI provider、MCP、R2/D1、GitHub API、release/download 等错误不得直接把任务宣告完成。先分类：确定性错误（4xx 参数/权限、schema 不符、编译或配置缺陷）不重试，按范围决定归属——只有当修复落在**本卡行为轴内**，且先更新本卡 `Acceptance criteria` / `Verification` / `Implementation write set` / `Granularity` 后**重跑 ER-03 的全部 `G-*` 仍然通过**（含 G-10 写集不与在跑卡新冲突）时，才作为本卡修复项就地修；任一条不满足就新建修复卡 `FIX-*`、加一条 `FIX-* -> 当前卡` 的依赖边，并把当前卡置为 `blocked`，不得为了「顺手修完」突破粒度；暂时性错误（超时、5xx、限流、网络中断）按指数退避重试，并写明**最大尝试次数与总时间预算**（计划未另行规定时默认 ≤ 5 次、总计 ≤ 30 分钟）。超预算后把任务置为 `blocked` 并记录 sanitized 证据与升级对象，不得静默空转。发布类动作（push、release、安装）不自动重试，按 ER-09 处理。
11. **ER-11 证据卫生:** 验收证据不得保存 secret、API key、token、PII、未脱敏 transcript、绝对私有路径或原始 tool payload。需要留存时只写 sanitized summary。
12. **ER-12 并发边界与串行发布:** 并发只适用于**实现与 review 阶段**：只有 `Implementation write set` 不相交（G-10）的卡可以并发推进。**发布动作一律串行，且由单一发布者执行**：
    - 计划必须在「发布分组与并发窗口」声明发布者（哪个 Agent/人负责 C 组的 bump、构建、安装、提交、branch 推送、`gh release create`，以及推送后跟踪 D 组远端证据）。同一时刻只允许一个卡处于「已 bump 未完成推送 / 未触发 release」状态。
    - 进入发布前重新读取 `Cargo.toml` 权威版本（ER-08 的 parity 预检），按顺序做完整套发布动作（含本卡 `patch + 1` 与 `gh` 发布）后才轮到下一张卡。
    - **禁止多 Agent 并发发布。** 本仓库当前**没有**仓库级发布锁：`libra push origin main` 推送的是本地 `main` 的整个 ref tip，无法只发布一条协调记录，也无法在 push 之外提供 CAS 仲裁；靠纯文档约定实现的 lease 无法验证，属于未经实现验证的协议。若某计划确实需要并发发布，必须先用独立 ADR + 独立计划落地一个仓库级发布锁（含原子认领、fence 校验、超时回收、崩溃恢复与测试），并在本计划以 `DEFER-*` 登记；在该机制落地并通过验收之前，一律按本条串行执行。
    - 并发实现期间仍受 I–R 约束（G-10）：发布者持有发布窗口时，其它卡不得修改 `Release write set` 内的文件。
    - 采用[多 Agent 并行开发与预审编排协议](#多-agent-并行开发与预审编排协议)时，在「并发声明」中列明每批（Wave）的成员、依赖顺序、联合验证范围和终审节点。主工作区合入、索引更新、签名提交及获授权的发布动作均由上述唯一发布者串行执行。

13. **ER-13 测试执行分层（执行阶段 focused，收口阶段全量）:** 计划的测试成本按阶段分层，默认**不**在每张任务卡上跑全量套件。

    **执行阶段（本卡开工到本卡推送）默认口径:** 只跑与本任务相关的测试 —— ER-04 A 组按本卡实际改动表面选出的 focused 命令，加上本卡 `Verification` 登记的指定用例。`cargo +nightly fmt --all --check` 与 `cargo clippy --all-targets --all-features -- -D warnings` 不属于「测试」，**任何会推送的卡都必须跑**，不受本条豁免。不得为了省时间而缩减 A 组已命中的表面行（ER-04）。

    **必须跑全量的触发条件（命中任一条，本卡 C 组第 ④ 步就跑 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`）:**
    - `T-1` **跨切面表面**：`sql/**`、`src/cli.rs` 的命令注册或全局 flag、稳定错误码与 `docs/error-codes.md`、GC-02 意义上的单一事实源 / 共享 helper、`build.rs`、`Cargo.toml` 非版本行、`rustfmt.toml`、`.github/workflows/**`、`install.sh` / `install.ps1`。
    - `T-2` **发布点与聚合卡**：`Task type = release`，或 `Release boundary` 为 `family release point` / `batch-release point`。
    - `T-3` **删除或重命名公开 surface**：公开命令 / flag / schema / 错误码 / `--test` target 的删除或重命名（含 `Task type = removal` / `migration`）。
    - `T-4` **共享测试基建**：改动 `tests/harness/`、`tests/helpers/`、`tests/command/mod.rs`，或任何被 3 个及以上 `--test` target 复用的 fixture / helper。
    - `T-5` **显式要求**：计划正文、任务卡或用户明确要求本卡跑全量（即「特定要求」）。
    - `T-6` **信号不足**：focused 门出现无法归因的失败，或本卡改动影响面无法用 A 组命令圈定时，先跑全量再判定。

    **登记要求:** 每张会推送的卡在 `Full-suite trigger` 字段写 `none`（未命中，执行阶段只跑 focused）或 `T-<n>: <一句话依据>`；字段缺失按 `none` 处理。`T-1`–`T-4` 客观命中却写 `none`，视为验收造假，该卡验收无效。

    **收口阶段（全部任务卡完成后，强制）:** 计划必须跑一次「完成判据」的**全量收口门**（fmt + clippy + `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`；改动 `web/` / `worker/` 时并入各自命令；两者已于 0.23.x 删除，此分支仅为历史口径），并**修复该次全量暴露的全部 Bug**：
    - 定位到本计划改动的失败 → **前滚修复**（已推送的提交与已发布的 artifact 不得回退，按 ER-10 与 D 组失败口径处理）；修复落在某张已完成卡的行为轴内可就地补记，否则新建 `FIX-*` 卡并加一条依赖边。
    - 判定为与本计划无关的既有失败 → 必须给出**在计划基线 commit 上同样失败**的复现证据，并登记 `FIX-*` 或 `DEFER-*`，不得以「本来就红」口头带过。
    - 修复后必须**重跑全量直至全绿**；只重跑修复用例不算收口。
    - 全量收口门未全绿之前，计划不得标记完成（见「完成判据」）。

    **风险归属（必须知情后再采用）:** 执行阶段跳过全量意味着单卡推送与（版本化计划的）`gh` 发布可能带入未被本地全量覆盖的回归。`.github/workflows/base.yml` 当前由 `pull_request` 与 `push` 到 `main`、`release/**` 触发，须按实际 event/ref/job 取证，不能把远端成功代替本地强制全量，也不能把取消或未触发写成 PASS。回归按来源前滚修复。若某计划不接受 focused 阶段的风险（例如涉及数据安全、迁移或发布通道），可在「全局工程约束」登记计划级全量例外。

14. **ER-14 发布集成测试执行器（nextest，强制）:** 发布切片（`gh` 触发 `release.yml`）之前，其**集成测试 / 全量验收证据只能由 nextest 产生**。测试面按 ER-13 判定：`T-2` 发布点/聚合卡恒定在 bump 树上跑 `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2`；未命中全量触发的独立发版卡跑本卡 A 组全部 focused 命令，但这些命令也必须以 nextest 执行（`source .env.test && cargo nextest run <本卡 A 组 filters>`）。

    **执行器唯一性:** `cargo test --all`（同一测试二进制内线程并行、进程内共享全局状态，例如 `WorktreeScope` 的进程级 fallback）**不得**充当 release 的集成测试，也不得作为其通过证据；它只允许用于诊断 nextest 自身问题。任何以 `cargo test --all` 绿色结果代替 nextest 全绿的发布一律视为该发布切片验收无效。

    **环境文件提供（强制）:** 执行该命令前必须有可 `source` 的 `.env.test` 与 `.env.live-test`。干净 worktree 先 `cp .env.test.example .env.test`；`.env.live-test` 由 operator 或 L3 live 环境提供（其变量缺席时 L2/L3 测试按各 target 的 gate helper 语义记为 skipped，而不是失败）。两个文件都不入库。`source` 失败时该发布切片的收口门即 fail-closed，不得改用 `cargo test --all` 或跳过该门。

    **与 ER-13 的关系:** ER-14 就是 ER-13 收口阶段全量门在发布切片上的落地形态——`T-2` 发布点卡恒定命中全量；发布切片必须在**已 bump 的树**上取得这次 nextest 全绿（fmt 与 clippy 照常前置）。`--retries 2` 只按 nextest 报告的 retry/flake 语义记录（出现 `FLAKY` 必须写明），不得掩盖最终失败；`--no-fail-fast` 保留完整失败集合。

    **不得替代:** 不得用 `cargo test --all`、`cargo build --release`、本地单测抽样、或 D 组远端流水线（`release.yml` 的产物编译 / R2 上传 / Homebrew）替代本门；D 组证据在推送之后取得，不能反过来充当 C 组的发布集成测试。

## 实施顺序

### 并行优先排程

制定计划时，先找出可以独立验收、独立恢复的工作，**在依赖、写集与资源约束内尽量让更多任务同时执行**。每份计划都要给出下表，即使全串行也要逐边说明理由。

1. 先画有向无环图（DAG）。每条边写明消费的具体产物、互斥写集或必须等待的安全与验收条件。相同 Phase、卡号顺序、共用发布者或暂时缺少执行槽位都不能单独作为依赖。优先冻结共享接口、数据样本与验收口径，让各实现能对独立快照开发。按 G-02 保持行为、测试、文档同卡交付。
2. 按 G-10 核对所有可能同时运行的卡。优先消除不必要的共写；确有重叠时只串行化冲突链，列出具体文件及最近前驱。标注关键路径、首批可派卡、资源充足时最大可并行卡数及一组可行卡号，另列实现、预审、实机资源的实际限制。
3. 每张就绪卡分配独立执行者，按本仓调度顺序使用获准的外部受控 Agent 和内建子 Agent（subagent）。优先派发能解锁更多下游的卡和关键路径上的卡，再用其他就绪卡填满可用槽位。单卡完成、解阻或释放资源时立即重算就绪集，可跨 Phase / Wave 补位。不得为增加并发数拆出不能独立交付的碎片卡。
4. 交接时核验基线、写集、变更摘要和验收结果。失败或基线失效时暂停受影响的卡、传递依赖及对应集成或发布，独立工作继续。并行开发不自动授权外发数据、修改共享环境、推送或发布；逐卡验收、指定审查者与单一发布者规则保持不变。

| 卡 / 责任角色 | 必需产物与解锁条件 | 写集冲突及串行原因 | 可并行伙伴 / 槽位 | 完成后可解锁的卡 |
|---|---|---|---|---|
| `<ID / 角色>` | `<前驱产物或无>` | `<路径 / 最近写者或无>` | `<ID / 资源上限>` | `<ID / 交接内容>` |

依赖边格式：`A -> B` 表示 A 必须先于 B。依赖图必须无环，且每条边都指向具体任务卡而不是整个 Phase（G-06）；任务卡拆分后本节必须同步更新。

- `<TASK-01> -> <TASK-02>`
- `<TASK-02> -> <TASK-03>`

### 依赖登记表

本计划外的一切依赖关系（其它日期计划、外部服务、人工审批、上游 release），以及本计划向外移交的范围，都必须在此登记后才能被任务卡引用（G-06）。计划内任务之间的依赖直接写任务 ID，不进本表。

`direction` 区分方向：`incoming` = 本计划等待外部产物；`outgoing` = 本计划把范围移交给别的计划（此时 Owner 是接收方，「超时与失败策略」写接收方未接手时的回落处理）。

| ID | direction | 类型 | 对象 | Owner | 产物与可用性判据 | 证据 | 超时与失败策略 |
|---|---|---|---|---|---|---|---|
| DEP-01 | `<incoming / outgoing>` | `<跨计划 / 外部服务 / 审批 / 上游 release>` | `<plan-YYYYMMDD[-<words>]#TASK-ID`、`issues/<number>[-<words>]#TASK-ID` 或外部对象>` | `<负责人/系统/接收方计划>` | `<交付什么、如何判定可用>` | `<file:line / commit / URL + 核对日期>` | `<等待上限、超时后降级或回落路径>` |

### 发布分组与并发窗口

默认每张卡独立发布（G-07）。只有需要合并发布或需要显式并发/串行窗口时才登记本表；登记项必须在任务卡 `Release boundary` 中被引用。

| ID | 成员 | 唯一发布点 | 窗口规则 | 失败回滚顺序 | 理由 |
|---|---|---|---|---|---|
| REL-01 | `<TASK-ID 列表>` | `<TASK-ID>` | `<例如：R 写集串行窗口——成员仍各自 patch + 1 并 gh 发布；窗口期禁止插入其它切片>` | `<按依赖逆序前滚修复或 abort 未完成的 release run>` | `<为何需要协调窗口（不得用于推迟每卡 bump）>` |

**并发声明:** `<全串行 / 实现写集互不相交的并行卡组；启用多 Agent 协议时，逐批列明 Wave 成员、依赖顺序、联合验证范围和终审节点>`（G-10、ER-12）

**发布者:** `<负责 C 组 bump/构建/安装/提交/branch 推送/gh release create，并跟踪 D 组远端证据的唯一 Agent/人>`（ER-12：发布一律串行，禁止多 Agent 并发发布）

**发布窗口顺序:** `<按依赖与 REL-* 分组列出发布顺序；同一时刻只允许一张卡处于「已 bump 未完成推送 / 未触发 release」状态>`

并发执行时另需满足：实现写集不相交（G-10）。

#### 多 Agent 并行开发与预审编排协议

多卡计划可在「并发声明」中启用本协议。已有具名审查要求（含 v2.16 的本机 Claude 单审）继续适用。Wave 只划分开发和验证批次，不改变任务卡的 `Release boundary` 或 `REL-*` 登记。

1. **角色分工与同一会话优先调度（Rex-First）**
   - 主控协调者兼任唯一发布者，负责拆批、独立复验和串行合入。并行 Agent 不得修改主工作区或向主分支提交。
   - 实现与修复优先使用同一会话中可用的外部 Agent（如 Pi、Grok、Hermes、OpenCode），外部槽位不足或不可用时由内建子 Agent 补位。
   - 每卡合入前，由两名独立于实现者、使用不同模型或工具的审查者并行预审同一份只读快照。另预留至少一个独立串行审查席位，负责实机验证后的终审，避免排队等待并行预审资源。

2. **隔离开发与独立复验**
   - 启动构建版验证时，每个 Agent 按 GC-14 分配独立的只读测试仓，交接记录必须标明禁止提交和推送。主控另行复验，不接收测试仓产生的提交、数据库或元数据。
   - 每个 Agent 在仓库外的独立临时目录中，基于同一不可变基线的副本工作。实现、修复与预审均不得共享可写目录。
   - 只有前置依赖均已满足且 `Implementation write set` 互不相交的卡可并行。写集重叠时先按 G-10 补顺序依赖边，或把相交部分移入唯一集成卡。连续单链可由同一 Agent 逐卡交付独立快照。分叉后将各就绪分支分派给不同 Agent，汇合卡只等待自己消费的产物和必需的验证结果。
   - Agent 在沙箱内交付改动、交接说明（`.md`）和完成标记（`.done`）。主控核对基线与实际写集，独立复跑适用的编译、语法、静态检查和隔离单测，检查零命中、静默跳过及临时文件残留。通过后才交付预审，修复后对新快照重验。临时交接文件随沙箱清理，脱敏验收摘要按 ER-11 和 v2.12 只写入计划正文。

3. **双预审轮次与强制延期（`P0-EXTENSION`）**
   - 普通卡默认上限为 **10 轮**。高风险卡可由计划或用户预先指定更高上限。每轮记录快照标识、双方结论及各自的 P0/P1 计数。达限前双方对同一快照均给出 `PASS` 且 P0、P1 均为零，即可提前结束预审。
   - 从达到上限的当轮起，任一方报告 `P0 > 0` 或缺少可解析的 P0 计数，必须自动延长预审，直至双方对同一快照均确认 `P0 == 0`。审查服务异常按 ER-10 处理，重试超出预算时将该卡置为 `blocked`，不得按零计数放行。
   - 达限且双方 P0 已清零后，修复该轮剩余 P1/P2，由主控独立复跑本卡全部单测、静态检查和构建，复核写集。通过后按实际轮次记为 `R<N>-Final`（如 `R10-Final`），进入串行集成队列。该标记仅记录预审结束，保留原始 `FAIL`，正式复审仍须按 ER-05 在修复后的实际树上关闭问题。

4. **逐卡提交与 Wave 联合验证**
   - 主控按依赖顺序将候选改动集成到本地。每卡单独完成 ER-04 的适用 A/B 门、卡内 Verification 和 ER-05 评审，按 GC-12 精确暂存、按 ER-07 逐卡签名提交并核验签名与 DCO。会推送的卡遵守 C 组规定的提交顺序。
   - 在预先声明的批次末端（Wave Tip），可对本地组合树统一执行跨卡重型实机集成、容器或端到端冒烟及组合终审。记录成员、组合树标识和结果。失败时在本批修复，重跑受影响的逐卡检查和联合验证。依赖该组合结果的任务须等终审明确 `PASS`；无依赖且写集互斥的卡可继续。
   - 联合验证不得延后或替代逐卡必跑项、ER-13/ER-14 的 nextest 全量门、适用的 C/D 门或 G-07/G-08 发布要求。若某卡提交或推送前必须取得相应结果，须在该节点前完成验证，必要时拆分 Wave。

5. **环境、任务状态与发布权限**
   - 各沙箱使用权限为 `0700` 的独立临时 `HOME` 和 `TMPDIR`，隔离缓存、禁写字节码、严格处理警告。提交前核对工作区，按 GC-12 保留并报告无关改动。
   - 向外部终端或会话派发后，确认任务已开始执行。若停在登录提示或已退回空 shell，立即报告。优先通过事件通知跟踪进度，必要时定期核验执行状态。
   - 未进入已授权的正式发布窗口前，主控仅可按逐卡要求进行本地签名提交，禁止自动 `push`、打 `tag` 或触发外部发布。

### Phase 0: <基线冻结和消歧>

**目标:** `<本阶段目标>`

**进入条件:**

- `<前置条件>`

**退出条件:**

- `<阶段完成判据>`

### Phase 1: <实现第一个可发布切片>

**目标:** `<本阶段目标>`

**进入条件:**

- `<前置条件>`

**退出条件:**

- `<阶段完成判据>`

## 任务卡

任务 ID 使用稳定前缀，例如 `A0-01`、`DR-01`、`W1-02`、`P0-03`。编号被引用后不重排；拆分出的新卡在所属 Phase 末尾追加新编号，因此**编号顺序 ≠ 执行顺序**，执行以「实施顺序」的依赖边和各卡 `Dependencies` 为准。废弃的编号保留并标记替代关系。

### 任务卡粒度规则（强制）

粒度是任务卡质量的第一判据：卡过大则无法 review、无法回滚、无法交给单个 Agent 完成；卡过碎则实现、测试与文档脱节，且每片都要付一次发布成本。新增或修改任务卡时必须逐条满足下列 `G-*` 规则。任一条不满足即为「粒度不合格」，必须在开工前拆分或合并，并同步实施顺序、依赖登记表、发布分组、追溯表、测试矩阵、里程碑、风险表的任务归属和修订历史。

- **G-01 单一行为轴与恢复模式（上限）:** 一张卡只承担一个**可独立恢复**的行为轴——该卡失败或需要撤回时，存在**单一已声明的恢复动作**，执行后系统停在一个自洽状态，不留半吊子中间态。这里的「恢复」不等于「一次 `libra revert`」：不可逆变更同样合格，只要恢复路径是单一且已写明的。禁止把「协议变更 + 容量门 + 前端接入」「删 A + 删 B + 删 C」「新增能力 + 顺带重构既有实现」压进同一张卡。快速判据：`Description` 中出现两个以上并列的「并且 / 同时 / 顺带 / 以及」，先按「推荐拆分维度」拆。恢复形式必须在 `Rollback mode` 字段声明为四种模式之一：
  - `revert`：纯本地代码/文档变更，一次 revert 即完整撤销（默认）。
  - `forward-only`：已产生不可逆数据或迁移（SQLite/D1/R2/对象库），只能前滚修复；必须写出数据不变量、恢复验证命令和用户影响，**不得**为了凑「可 revert」而设计不安全的 down migration。
  - `compensating`：对外部服务已有副作用（发布、删除、远端写入），撤销靠补偿动作；必须写出补偿命令与幂等键。
  - `immutable-release`：已发布 artifact 不可撤回，只能发新版本；必须写出降级指引与兼容窗口。
- **G-02 完整可交付（下限）:** 一张卡必须是一个自洽的可验收增量。同一行为轴的实现、测试、文档、兼容矩阵与索引同步是**同一张卡**的验收内容，禁止拆成「实现卡 / 补测试卡 / 补文档卡」。只有当被拆出的部分本身就是独立可恢复的行为轴（G-01 意义上：有单一已声明的恢复动作——独立迁移、独立 deprecation 收口、独立性能门、独立 UI 切面、跨计划移交）时才允许单独成卡。
- **G-03 条目上限与计数口径:** 上限按 `Task type` 取值，计数按**独立判据**而非行数。ER-04 的强制门（fmt / clippy / 全量测试 / 表面门）和 ER-06/ER-06a 由本卡公开行为变更触发的同卡必需文档同步门**不计入**本条的任务卡特有 `Acceptance criteria` / `Verification` 计数；每个受影响文件仍须在 `Docs and compatibility impact` 与 `Implementation write set` 逐文件列明并留下逐文件验收证据，独立文档任务与本卡特有的文档语义判据仍计数。`Verification` 的 G-03 计数只登记本卡特有的判据：

  | Task type | AC 上限 | Verification 上限 |
  |---|---|---|
  | `implementation` / `migration` / `removal` | 8 | 8 |
  | `spike` | 8 | 8 |
  | `docs` / `audit` / `handoff` | 20 | 20 |
  | `release` | 12 | 12（只计聚合守卫、release note、兼容证据等本卡特有项） |

  计数细则：
  - AC 按「独立 pass/fail 谓词」计。一条 checklist 内用「且 / 并且 / 以及 / 同时」连接的多个可分别失败的断言按多条计；嵌套子列表逐项计；表格行逐行计。
  - Verification 按「独立验证门」计。判据是「是否构成一次独立的通过/失败判定」：环境准备前缀（`source .env.test`、`LIBRA_*=1` 赋值、`cd`、`export`）与其后的命令合计为**一门**；一条命令中的多个 `--test` target 分别计；`&&` 串联两个都会独立判定的验收命令按两门计；手工证据按项计。
  - 超限视为多轴信号，必须拆卡，**不得**通过合并长句、塞进表格或改写成「等等」来规避。
  - 文档 / 审计 / 索引-only 卡的条目是清单项、不构成独立行为轴，故适用 20 条上限；这类卡仍受 G-01 约束，且必须在任务卡 `Deliverables` 字段登记产物范围（具体文件清单）——这是常规登记，不是例外，无需进 waiver 表。需要突破本表上限时，只能在 waiver 白名单登记 `EX-*`（具名审批），不得私自改写分母。
- **G-04 规模上限（可计数）:** `Estimated scope` 的开工态只允许 `S` 或 `M`。`L`/`XL` 只能作为「必须再拆」的中间标注，计划成稿后不得存在 L/XL 卡。计数**只统计行为实现落点与生产文件**，不统计「随附同步集」：
  - **计入**：承载本卡行为变更的生产代码落点与文件（`src/**`、`sql/migrations/**` 等；`web/src/**`、`worker/src/**` 於 0.23.x 已拆除，保留僅為歷史口徑）。
  - **不计入（随附同步集）**：本卡自己的测试文件、按 GC-05/ER-06 强制同步的文档集（`docs/commands/<cmd>.md` EN+zh、`docs/development/**`、`COMPATIBILITY.md`、`docs/error-codes.md`）、测试索引（`tests/INDEX.md`、`tests/compat/README.md`、`Cargo.toml` 的 `[[test]]`）、以及 ER-08 的版本面集合。这些是每张卡的固定成本，不构成粒度信号；但仍要在写集字段中如实列出（文档/测试进 `Implementation write set`，版本面进 `Release write set`）。
  - **仓库根文件**（`Cargo.toml`、`install.sh`、`COMPATIBILITY.md` 等）按「单个文件」计，不各占一个落点；若某张卡的行为变更**就发生在**根文件本身（例如改 `build.rs` 逻辑），则该文件计为一个落点。
  - `S`：≤ 2 个行为落点、≤ 3 个生产文件，无 schema / 协议 / 公开接口变更。
  - `M`：≤ 4 个行为落点、≤ 12 个生产文件，最多一处公开行为或接口变化，仍是单一行为轴。
  - 超出 `M` 的计数即为 L：默认必须拆分。确实不可拆的机械变更（全仓重命名、批量删除、格式化、编译/类型系统强制的枚举或接口同型接线、跨文件同型 API 机械替换）可在「字段全局默认与例外」的 waiver 白名单中登记 `EX-*`（需具名审批人与 review 轮次），写明为何不可拆、如何 review、如何恢复；此时该卡 `Estimated scope` 写 `L-exception:EX-<n>`，这是全文唯一允许出现 `L` 字样的形式，`XL` 永不允许。
  - 把 `src/`、`tests/`、`docs/` 或仓库根算作「一个落点」是规避行为，按「粒度反模式速查」的「落点注水」处理。
- **G-05 Agent 可独立执行:** 一张卡必须能在不阅读其它卡正文的前提下被执行：`Current evidence` 给出可核对的 `file:line` 锚点，`Acceptance criteria` 自洽可判定，`Verification` 是可直接复制执行的确切命令，`Dependencies` 只引用「依赖登记表」中的 `DEP-*` / 任务 ID。禁止「见上文」「同上一卡」式跨卡隐式约定；确属跨卡共享的约定要提升为全局工程约束或 ADR。
- **G-06 依赖闭合且无环:** 依赖必须有向无环。本计划内依赖直接引用任务 ID；跨计划与外部前置必须先在「依赖登记表」登记为 `DEP-*` 再引用，不得在卡内自由描述。互相等待、循环依赖、以及「等某个 Phase 整体完成」都是拆分错误——把依赖收敛到具体前置卡。「实施顺序」的依赖边与各卡 `Dependencies` 必须一致；不一致时以「实施顺序」为准并当场修正卡片。
- **G-07 发布切片对齐（按任务类型）:** 默认「一张卡 = 一个发布切片」（独立 review + ER-04 门 + **本卡 `patch + 1`** + 提交 + 推送 + **`gh` 触发 `release.yml`**）。适用范围按 `Task type`（G-11）区分：`implementation` / `migration` / `removal` 必须走完整发布切片（含 ER-08）；`docs` / `audit` / `spike` / `handoff` 卡不 bump 版本、不产出 artifact，`Release boundary` 写 `no-release` 并说明其产物随哪次发布进入用户可见渠道；`release` 卡本身就是发布点（家族卡的唯一发布点必须是 `release` 卡，见 G-08）。任何「多卡合并发布」都是例外，必须在「发布分组与并发窗口」登记 `REL-*`：成员、唯一发布点、窗口期禁止插入的内容、失败时的逆序回滚顺序。例外必须先修订计划并通过 Codex review 才可开工，**不得**在开工时凭笔记临时合并；且自 v2.1 起，例外**不得**用来推迟每卡的 `patch + 1`（见 G-07a）。
  **v2.16 限域：** 顶部具名 `code-only` 模式是用户修改后的代码交付合同，仍一张独立实现卡一次完整 C/D、家族仍唯一集成点；它不授予其它计划免版本发布，也不免除本条的行为轴/评审/粒度要求；该具名范围的评审依用户指令仅由本机 Claude 给出 `VERDICT: PASS`，其它计划的评审合同不变。
- **G-07a 批量发布组（`batch-release child`）——版本推迟已废止:** 旧口径允许成员「推送但不 bump、收口时一次发版」。该口径与 ER-08「每卡 `patch + 1` + `gh` 发布」冲突，**自模板 v2.1 起废止**。新计划不得再把 `batch-release child` 写成「不 bump / 不 tag / 不产 artifact」。若仍需 `REL-*` 协调窗口（例如串行化 R 写集），成员卡必须各自执行完整 C 组（含 bump、工具链刷新 `Cargo.lock`、`gh release create`）；发布点卡若存在，只做聚合证据与窗口收口，**不得**替成员补做它们跳过的 patch bump。存量计划触碰旧 `batch-release child` 时必须改写为 `independent` 或按本段执行。
- **G-08 家族卡（不可分割变更的唯一出路）:** 当一次公开 surface 删除、或 schema 与 reader 必须同时上线这类变更确实无法切成可独立发布的切片时，用「家族卡」表达：拆成多张各自 review、各自通过全部适用 ER-04 门、各自本地提交的子卡，共用一个唯一发布点卡；**该发布点卡的 `Task type` 必须是 `release`**（不引入新行为，只做版本、构建、安装、聚合守卫与发布证据），以保证它在 ER-04 的 B 组中唯一命中 `release` 行。家族内子卡仍受除 G-07 外的全部 `G-*` 约束；子卡 `Release boundary` 写 `family child`，发布点卡写 `family release point`，家族边界与「不推送窗口」写进 `REL-*` 登记。
  **v2.16 限域：** 具名计划的 `family child` 不变，唯一点仍是 `Task type=release` 且自行跑 T-2 全量，但其 `Release boundary` 写 `code-only integration point`，以同树代码提交和适用 PR/main D 为 carrier。
- **G-09 拆分协议:** 拆分已被引用的卡时，原编号保留给主轴，新子卡在所属 Phase 末尾追加新编号，不重排既有编号。原卡必须写明「拆出 `<ID>`、`<ID>`」，新卡写明「自 `<ID>` 拆出」，并同步实施顺序、依赖登记表、「发布分组与并发窗口」、追溯表、测试矩阵、里程碑、风险表，以及「修订历史」中的一行（时间、原因、原卡、新卡、受影响引用；时间格式为 `YYYY-MM-DD HH:MM:SS UTC`）。
- **G-10 写集与并发:** 写集分三类，每张卡必须声明前两类（第三类由 ER-12 统一定义，卡内不重复）：
  - **`Implementation write set`（I）**：承载本卡行为的代码、测试、文档文件。
  - **`Release write set`（R）**：ER-08 的版本面集合、由工具链刷新的 `Cargo.lock`、release artifact。对所有会发版卡相同；`family child`、`no-release` 与 v2.16 具名 `code-only` 卡写 `N/A`（它们不 bump、不产版本 artifact、不触发发布面推送——无 tag 或 `release.yml` 流水线；`code-only` 仍须本地 `cargo build --release`，其提交按受控 C 进入 `main`，其它 `no-release` 提交仍可逐卡直推 `main`，先例：plan-20260924 ACF-09）。自 v2.1 起，原 `batch-release child` 若仍保留该 boundary 标签，也必须声明完整 R（与 `independent` 相同），不得再写 `N/A` 以推迟 bump。
  - **协调写集（C）**：计划级的发布顺序与窗口记录，以及随卡同步的纯状态记账（本计划、`plan-status.md`、`plan-long.md` 中的状态、时间、SHA、验收摘要和索引）。调整规范正文、任务边界或用户文档仍须列入 I；协调者在该卡同次变更中完成记账。由 ER-12 的单一发布者串行维护，**不计入**任何卡的 I 或 R，也不参与并发判定。

  冲突规则：
  - **I–I 相交** → **禁止并发，无豁免通道**（G-10 不在 waiver 白名单内）：只有两个合法出路——补一条顺序依赖边，或把相交部分合并到唯一集成卡。
  - **I–R 相交**（某卡把 `Cargo.toml`、`install.sh` 等当行为落点，而它同时属于别的卡的 R）→ 在**已声明的串行发布窗口**内（ER-12），该窗口对 R 内文件是写锁：其它卡不得在此期间修改这些文件，必须等窗口结束或补顺序边。
  - **R–R 相交** → 由 ER-12 的串行发布窗口顺序化，不构成并发禁止条件。
  - `Files likely touched` 是估计值，并发判定以 `Implementation write set` 为准。
- **G-11 任务类型:** 每张卡必须声明 `Task type`，不同类型适用不同粒度口径：
  - `implementation`：默认类型，全部 `G-*` 条款全量适用。
  - `migration`：数据/schema 迁移，`Rollback mode` 通常为 `forward-only`，必须有 up/down 或前滚验证与故障注入用例；另必须按 GC-13 逐项登记数据库角色、migration allowlist、对应 schema ledger 与旧/新二进制兼容判定，并以隔离 global-config fixture 证明 repo-only migration 不会推进配置库 receipt 或改变配置表语义。
  - `removal`：公开 surface 删除，通常进入家族卡（G-08），必须先有 deprecation 窗口证据。
  - `spike`：探索/验证，**不得**改动生产代码。必须写出待回答的问题、时间箱、产物（结论 + ADR 或缺口登记）、go/no-go 退出标准与后续承接卡；不适用 G-04 的文件计数，`Estimated scope` 按时间箱判定：`S` ≤ 0.5 人日、`M` ≤ 2 人日，超出即拆成多个问题或直接转 ADR / `implementation` 卡。
  - `audit` / `docs`：只读核对或文档收敛，按 G-03 的文档-only 口径执行。规模上限按**产物文件数或人日**判定（不适用 G-04 的生产文件计数）：`S` ≤ 5 个产物文件或 ≤ 0.5 人日；`M` ≤ 15 个产物文件或 ≤ 2 人日；超出即拆卡。随代码卡强制同步的文档仍按 G-04 的随附同步集处理，不计入这里。
  - `release`：发布点卡，不引入新行为；未具名计划做版本、构建、安装、聚合守卫与发布证据；v2.16 具名 `code-only integration point` 做最终合树构建、聚合守卫与适用代码 PR/main D；非家族最终聚合 `release` 卡可用 `code-only independent` 并强制 T-2，二者都不做版本发布。
  - `handoff`：跨计划移交，默认 `no-release`。**移入**（本计划承接他人）在「依赖登记表」登记 `direction: incoming`；**移出**（本计划把范围交给别的计划）登记 `direction: outgoing`，并写明接收方计划、移交日期、本计划不再重做的部分，以及接收方未接手时的回落处理。

#### 推荐拆分维度

超限卡按下列维度之一切开；切完每片仍须独立满足 G-01（单一行为轴 + 已声明的恢复模式）。

| 维度 | 切法 | 典型结果 |
|---|---|---|
| 数据 / 状态轴 | schema 扩展 → 写入幂等与持久化 → 读取投影与恢复 | 3 张卡 |
| 协议轴 | 协议版本与协商 → 容量 / 背压与性能门 → 消费端接入 | 3 张卡 |
| 表面轴 | 后端 runtime → 机器接口（JSON / 事件 / 错误码） → 前端或 UI 组件 | 2–3 张卡 |
| 生命周期轴 | 新实现上线 → 默认切换 → deprecation shim → 物理删除 | 按发布窗口分卡 |
| 安全轴 | 身份与请求边界 → 文件 / 进程 posture → 敏感信息 redaction | 每轴一卡 |
| 清理轴 | 公开 surface 删除（家族卡） → 内部模块退场 → 依赖摘除 | 家族卡 + 普通卡 |

#### 粒度反模式速查

| 反模式 | 症状 | 处理 |
|---|---|---|
| 巨型卡 | `Estimated scope` = L；AC > 8；Description 含多个并列目标 | 按「推荐拆分维度」拆分（G-01/G-03/G-04） |
| 碎片卡 | 「补测试」「补文档」「改个字段名」单独成卡 | 合并回所属行为轴（G-02） |
| 多轴伪装 | 把多条 AC 合成一条长句、塞进表格或写「等等」以压到 8 条以内 | 按独立谓词还原计数后重新判定（G-03） |
| 落点注水 | 把 `src/` 或仓库根算作「一个落点」以保住 S/M | 按目录级落点重新计数（G-04） |
| 隐式依赖 | Description 写「按 X 卡的约定」而 X 卡未交付该约定 | 写进本卡，或提升为全局约束 / ADR（G-05） |
| 幽灵验收 | `Verification` 只写全量 nextest，或零命中守卫不区分 `rg` 退出码 `1` 与 `>1` | 指定 target 与 test fn；按「Verification 判定口径」的退出码模板重写（G-05） |
| 悬空依赖 | `Dependencies` 写「Phase N 完成」或自由描述外部前置 | 收敛到具体前置卡 ID / `DEP-*`（G-06） |
| 假回滚 | 已发布或已迁移数据的卡仍写「一次 revert 撤销」 | 按实际选 `forward-only` / `compensating` / `immutable-release`（G-01） |
| 并发冲撞 | 两张无依赖的卡实现写集相交 | 只有两条出路：补顺序边，或合并到唯一集成卡（G-10 不可豁免）。版本面争用不算并发冲突，由 ER-12 的串行发布窗口处理 |
| 顺手合并 | 多张卡凭开工笔记合成一次发布 | 登记为 `REL-*` 家族卡，或拆回独立发布切片（G-07/G-08） |

#### 字段全局默认与例外

计划在本节声明字段的全局默认值后，任务卡中**取默认值的字段可以整行省略**，或写 `Inherited`；只有偏离默认的字段才在卡内展开并在下表登记。`Task type`、`Lifecycle / Acceptance`、`Docs and compatibility impact`、`Rollback mode`、`Implementation write set`、`Version increment`、`C/D coverage from`、`Granularity` 摘要行是每卡必填，不可省略；`Release write set` 可写 `Inherited` 或 `N/A`；`Deliverables` 对 `docs` / `audit` / `spike` / `handoff` 卡必填。

- **Release boundary 默认:** `<每张卡独立发布切片 / 其它>`
- **Task type 默认:** `<implementation / 其它>`
- **Rollback mode 默认:** `<revert / 其它>`
- **Migration and rollback 默认:** `<N/A：无 schema 迁移 / 其它>`
- **Security and privacy 默认:** `<继承 GC-07、GC-11 / 其它>`
- **Performance budget 默认:** `<继承 GC-10 / 其它>`

**默认覆盖**（不是例外，只是取了非默认值，无需审批）：

| 任务 | 偏离的字段 | 取值与理由 |
|---|---|---|
| `<ID>` | `<Rollback mode>` | `<forward-only：SQLite 迁移不可逆，前滚修复 + doctor 校验>` |
| `<ID>` | `<Docs and compatibility impact>` | `<仅内部文档，无用户命令文档变化>` |

**规则 waiver（`EX-*`，需具名审批）**：可豁免的规则是**白名单**，只有下表三项；`G-01`、`G-02`、`G-05`、`G-06`、`G-07`、`G-08`、`G-09`、`G-10`、`G-11` **永不可豁免**（它们是可 review、可恢复、可并发的前提）。

| 可豁免项 | 允许的理由范围 |
|---|---|
| G-03 条目上限 | 清单型产物（文档 / 审计 / 索引）确实需要超过本类上限，且已写明产物文件清单 |
| G-03 条目上限（**门族型验收**，2026-08-06 扩充；v2.15 起含 `migration` 卡） | `implementation` 或 `migration` 卡（v2.15 起；两者上限同为 8）的验收本质是**同一恢复轴上的机械门族/fixture 清单**（净室、schema、绑定、投影、锁等），逐门计数必然超过本类上限，而按门拆卡会违反 G-01/G-02（同一行为轴的实现/测试/文档不得拆散）与「碎片卡」反模式。准入条件（缺一不可）：① 每个门都是**可复制执行的具名命令**，失败即整卡不达标；② 门族清单在卡内「判据规范（非计数正文）」块逐条枚举；③ 分子如实写作 `n/上限@EX-ID`，不得以合并长句掩盖；④ 门族增减时同批更新 waiver 行与粒度审计表 |
| G-04 规模上限（`L-exception`） | 不可拆的机械变更：全仓重命名、批量删除、格式化、编译/类型系统强制的枚举或接口同型接线、跨文件同型 API 机械替换 |
| ER-07 签名要求 | 仓库策略层面的具名豁免（sign-off-only） |

| 例外 ID | 任务（或 `ALL/<作用域>`） | 豁免项 | 理由与补偿措施 | Approver | Review round | 证据 | 有效期 |
|---|---|---|---|---|---|---|---|
| EX-01 | `<ID>` | `<G-03 条目上限>` | `<文档-only 卡，产物范围 = docs/commands/<cmd>.md EN+zh；补偿 = 逐文件 checklist>` | `<具名审批人>` | `<R-n>` | `<file:line / review 结论>` | `<本计划内 / 至 YYYY-MM-DD>` |
| EX-02 | `<ID>` | `<G-04 规模上限>` | `<全仓重命名不可拆；review = 逐目录 diff 抽检 + 守卫用例；恢复 = revert 单提交>` | `<具名审批人>` | `<R-n>` | `<命令与守卫用例>` | `<本计划内>` |

#### 任务卡粒度审计表

计划成稿与每次规范性修订后填一次，逐卡汇总各卡 `Granularity` 行，便于机械核对与脚本校验。判定规则：任一列不达标即不得开工；`AC` / `VER` / `scope` 列超限时必须带 `@EX-ID` 或 `L-exception:EX-n`，且该 `EX-*` 必须同时满足：存在于 waiver 表、`任务` 列等于引用它的卡（或显式写 `ALL/<作用域>` 的计划级豁免）、`豁免项` 等于被超限的那条规则、理由落在白名单、且仍在有效期内。任一条不满足仍判为不达标。

| 任务 | type | axis | recovery | complete | self-contained | AC | VER | landing / prod-files | scope | deps | writeset | release | split-from | exception |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| `<ID>` | `<Task type>` | `<行为轴>` | `<恢复动作>` | `<yes>` | `<yes>` | `<n/上限[@EX-ID]>` | `<n/上限[@EX-ID]>` | `<n>/<n>` | `<S/M/L-exception:EX-n>` | `<TASK-ID/DEP-ID/none>` | `<no-overlap/序列化于 ID>` | `<independent/batch-release child/batch-release point/family child/family release point/code-only independent/code-only integration point/no-release>` | `<ID/N/A>` | `<EX-ID/N/A>` |

#### Verification 判定口径

- **零命中守卫必须区分「无命中」与「命令失败」。** `rg` 的退出码是 `0` = 有命中、`1` = 零命中、`>1` = 执行失败（非法正则、路径不存在、I/O 错误）。`! rg …` 和 `if rg …; then exit 1; fi` 都会把 `>1` 误判为通过，**不得**单独作为证据。裸 `rg …; rc=$?` 也不行——在 `set -e` 下零命中会让脚本在取 `$?` 前就退出。使用下列模板（已在 `bash -e` 与 `zsh -e` 下验证三条分支）：

  ```bash
  if rg -n "<pattern>" <paths>; then
    echo "FAIL: forbidden pattern found"; exit 1
  else
    rc=$?
    if [ "$rc" -ne 1 ]; then echo "ERROR: rg failed with exit $rc"; exit "$rc"; fi
    echo "OK: zero hits"
  fi
  ```

- 「只允许 allowlist 命中」类守卫必须逐条比对固定 allowlist，并在任务记录中附命中 diff。
- 仅用于定位符号的 `rg` 必须注明「锚点定位用，非判据」。
- 本任务新增的 test fn / 场景过滤必须标 `(new)`，并确保其所属 `--test` target 已存在，或在同卡内注册（`tests/compat/*` 还需 `Cargo.toml` `[[test]]`）并同步 `tests/INDEX.md`。
- 全量 nextest 不能替代任务指定用例（ER-04）；反过来，指定用例也不能替代计划完成前的全量 L1 门（见「完成判据」）。
- 本卡执行阶段是否需要跑全量，按 ER-13 判定并写在 `Full-suite trigger` 字段；`Verification` 只登记本卡特有判据，**不要**把 `cargo nextest run --all --no-fail-fast --retries 2` 当作本卡判据行登记（它要么由 ER-13 的触发条件带出，要么由收口阶段的全量门覆盖）。

### Task <ID>: <任务标题>

**Task type:** `<implementation | migration | removal | spike | audit | docs | release | handoff>`（G-11）

**Lifecycle / Acceptance:** `<pending | in-progress | blocked | done>` / `<空 | locally-accepted | remote-pending | complete>`（ER-04；两者正交，`done` 以 `complete` 为前提）

**Description:** `<要做什么、为什么、现实影响。一句话点明本卡唯一的行为轴。>`

**Out of scope:** `<逐项列出本卡明确不做的内容，每项标注状态：「由 <ID> 承接」/「尚未排期，重启条件 …」/「永久非目标，理由 …」。不得为了填表制造虚假承接关系（ER-03）。>`

**Current evidence:**

| 事实 | 证据 |
|---|---|
| `<当前实现或缺口>` | `<file:line / test / external repo@sha>` |

**Acceptance criteria:**

- [ ] `<用户可见或系统行为判据>`
- [ ] `<机器输出/错误码/schema 判据>`
- [ ] `<失败路径/边界条件判据>`
- [ ] `<ER-06/ER-06a 同卡强制门：Docs and compatibility impact 清单中每个受影响文档均已交付并逐文件验收；不计入任务卡特有 AC 上限>`

**Verification:**

- [ ] `<exact command>`
- [ ] `<exact command>`
- [ ] `<manual/sanitized evidence, if required>`

**Full-suite trigger:** `<none（执行阶段只跑本卡 focused 测试）| T-<n>: <命中依据> | N/A（no-release / family child 等不执行 C 组的卡）>`（ER-13；不计入 `Verification` 条目上限）

**Dependencies:** `<无 / 本计划 Task ID + 本卡消费的具体产物（接口、文件、测试） / 「依赖登记表」中的 DEP-ID>`（G-06）

**Deliverables:** `<docs / audit / spike / handoff 卡必填：产物文件清单（G-03 的产物范围登记位置）。代码卡写 N/A 或 Inherited。>`

**Implementation write set:** `<承载本卡行为的代码/测试文件或目录；ER-06/ER-06a 命中的文档须逐文件列出。并发判定只看这一项：与并发在跑的卡不得相交，相交时只能补顺序边或合并到唯一集成卡>`（G-10）

**Release write set:** `<Inherited（= ER-08 版本面集合（以 `compat_version_surface_sync` 为权威；当前三处）+ `Cargo.lock` + release artifact）/ N/A（family child / no-release / v2.16 具名 code-only 卡）>`（不用于实现阶段并发分组；进入发布窗口后按 G-10 的 I–R / R–R 规则串行化）

**Files likely touched:** `<src/...>, <tests/...>, <docs/...>`（估计值；并发判定以 `Implementation write set` 为准）

**Docs and compatibility impact:** `<每卡必填：逐文件列出 docs/commands/<cmd>.md、docs/commands/zh-CN/<cmd>.md、../libra-backend/apps/tanstack-app/content/docs/<对应文件> 及受影响的 COMPATIBILITY.md / docs/error-codes.md 等；或 N/A + 基于当前源码/用户表面的理由；逐文件交付验收证据>`（ER-06a；后端写入前必须记录其 VCS 类型与已验证的 cf 分支）

**Rollback mode:** `<revert | forward-only | compensating | immutable-release>`（G-01）

**Migration and rollback:** `<N/A 或 up/down、前滚步骤、数据不变量、恢复验证命令、用户影响>`

**Security and privacy:** `<N/A 或权限、secret、path、redaction、sandbox 约束>`

**Performance budget:** `<N/A 或数据规模、复杂度、wall-clock/benchmark 断言>`

**Estimated scope:** `<S / M / L-exception:EX-<n>（仅限已登记的不可拆机械变更）>`（G-04；`XL` 永不允许作为开工态）

**Version increment:** `<patch（默认：本卡完成后 PATCH + 1，无上限，可到 10 / 100 / 1000 …）| minor | major | N/A（含 v2.16 具名 code-only）>`（ER-08；会发版卡禁止用批量收口推迟 patch）

**Release boundary:** `<independent（默认：完整 C 组含 patch bump + gh 发布）| batch-release child of REL-<n>（v2.1：不得再免除 bump/发布；触碰时迁到 independent 或按 ER-08 执行完整 C 组）| batch-release point of REL-<n>（仅聚合证据；不得替成员补做它们跳过的 patch）| family child of REL-<n>（k/n；不 bump）| family release point of REL-<n>（G-08 家族卡专用；在此点 bump+gh）| code-only independent / code-only integration point（仅 v2.16 具名范围）| no-release（docs/audit/spike/handoff；仅 GOV-LTR-CO-01 按上方具名例外为 code-only independent）>`（合并发布须先按 G-07/G-07a 登记 `REL-*`）

**C/D coverage from:** `<self（自行执行 C 组）| <TASK-ID>（继承该发布点/收口点的 C 覆盖与其 D 组）>`（ER-04；`family child` 与 `no-release` 卡必填具体 ID，不得留空）

**Granularity:** `type=<Task type>; axis=<本卡唯一的行为轴>; recovery=<失败/撤回时的单一恢复动作与恢复后的自洽状态>; complete=<yes：实现+测试+文档+索引同步都在本卡内>; self-contained=<yes：不读其它卡正文即可执行>; AC=<n>/<上限>[@EX-ID]; VER=<n>/<上限>[@EX-ID]; landing=<n>; prod-files=<n>; scope=<S|M|L-exception:EX-n>; deps=<none|TASK-ID,…|DEP-ID,…>; writeset=<no-overlap|序列化于 TASK-ID>; release=<independent|batch-release child|batch-release point|family child|family release point|code-only independent|code-only integration point|no-release>; split-from=<TASK-ID|N/A>; exception=<EX-ID[,EX-ID…]|N/A>`

字段与规则的对应：`type`→G-11，`axis`/`recovery`→G-01，`complete`→G-02，`AC`/`VER`→G-03（分母按 G-03 的 Task type 上限表取值：代码卡与 spike 为 8，`release` 为 12，docs/audit/handoff 为 20；ER-04 强制门与由本卡公开行为变更触发的 ER-06/ER-06a 同卡必需文档同步门不计入）。**超限只有一种合规写法**：`AC=21/20@EX-01` —— 分子超过分母时必须紧跟豁免该列的 `EX-ID`，否则审计判为不达标；一张卡可同时需要多个豁免，`exception` 用逗号分隔并逐个说明所豁免的列，`landing`/`prod-files`/`scope`→G-04，`self-contained`→G-05，`deps`→G-06，`release`→G-07/G-08，`split-from`→G-09，`writeset`→G-10，`exception`→已登记的 `EX-*`。这一行是 `G-*` 的机器可核对摘要，ER-03 开工前逐字段核对；写不出来就说明卡还没拆干净。计划级汇总见「任务卡粒度审计表」。

## 测试矩阵

本表登记「本计划最终必须被覆盖到什么」，不是「每张卡都要跑完整张表」。执行阶段按 ER-13 只跑与本卡相关的行；整张表由收口阶段的全量门统一覆盖。

| 类别 | 必须覆盖 | Target / command |
|---|---|---|
| 安装版核验（GC-14） | 在独立模拟环境用替身覆盖首卡工具不符、候选覆盖、PATH 遮蔽、核验后替换、发布者自动升级、在途升级和待恢复事务。逐例验证外部控制在放行前拒绝，未核准工具执行数和交付写入计数均为零，另用合规替身验证计数器有效 | `<外部核验、全程保护、替身调用与写入计数>` |
| 构建版隔离（GC-14） | 独立测试仓只读、宿主不可写，结束后历史和存储不变，零新提交、零推送。 | `<基线 OID、构建身份、权限验证、前后对照或不适用理由>` |
| 单元 | `<纯逻辑、parser、state machine>` | `<cargo test ...>` |
| 集成 | `<真实 CLI 工作流>` | `<cargo test --test ...>` |
| 兼容 | `<Git/CLI/schema/文档矩阵>` | `<cargo test --test compat_...>` |
| 迁移 | `<up/down、old/new binary、故障注入>` | `<cargo test ...>` |
| 安全 | `<path traversal、secret、authz、sandbox>` | `<cargo test ...>` |
| 性能 | `<规模与预算>` | `<criterion / wall-clock>` |
| live/gated | `<真实外部服务或 provider>` | `<feature/env gated command>` |

## 追溯表

| 任务 | 来源/证据 | Libra 落点 | 文档/兼容动作 | 指定测试 |
|---|---|---|---|---|
| `<ID>` | `<file:line / issue / repo@sha>` | `<src/tests/sql/docs>` | `<docs/commands, COMPATIBILITY, error-codes>` | `<target::test_fn>` |

## 里程碑验收与回滚

| 里程碑 | 完成条件 | 发布/证据 | 回滚或前滚 |
|---|---|---|---|
| M0 | `<基线冻结>` | `<commit/test/doc>` | `<N/A>` |
| M1 | `<首个可发布切片>` | `<version/test/review>` | `<rollback/forward fix>` |

### 故障恢复矩阵

| 故障点 | 可接受残留 | 恢复动作 | 禁止结果 |
|---|---|---|---|
| `<reservation 后、提交前>` | `<lease/临时对象>` | `<retry/abandon/doctor>` | `<双写/数据丢失/静默成功>` |

## 风险登记

| 风险 | 影响 | 缓解 | 任务 |
|---|---|---|---|
| 交付程序被替换或自动恢复 | 极高，错误程序接管交付 | GC-14 首次调用前外部核准、全程只读和升级隔离 | `<相关卡>` |
| 构建版误写源码仓或从测试仓提交 | 极高，损坏本地历史或误发测试内容 | GC-14 的物理隔离、只读权限和前后核验 | `<相关卡或不适用理由>` |
| `<风险>` | `<高/中/低 + 影响>` | `<测试/设计/门禁>` | `<ID>` |

## 性能与容量摘要

| 操作 | 单次成本 | 累积成本 | 预算/上限 | 验证 |
|---|---|---|---|---|
| `<操作>` | `<O(...)>` | `<O(...)>` | `<阈值>` | `<测试/benchmark>` |

## 兼容与文档收口

- [ ] `COMPATIBILITY.md` 已同步，或说明 `N/A`。
- [ ] `docs/commands/<cmd>.md` 已同步，或说明 `N/A`。
- [ ] `docs/commands/zh-CN/<cmd>.md` 已同步，或说明 `N/A`。
- [ ] `docs/development/commands/<cmd>.md` 已同步，或说明 `N/A`。
- [ ] `docs/error-codes.md` 已同步，或说明 `N/A`。
- [ ] `tests/INDEX.md` 已同步，或说明 `N/A`。
- [ ] `Cargo.toml` `[[test]]` 已同步，或说明 `N/A`。
- [ ] `plan-long.md` 日期计划索引或 LR 状态已同步，或说明 `N/A`。

## Codex review log

Result 只允许 `PASS` 或 `FAIL`。`FAIL` 必须列出 P0/P1 条目并在下一轮复审关闭；P2 可由具名责任人书面接受为 residual risk，但不改变本轮 `FAIL` 记录（ER-05）。

| Round | Scope | Result | P0/P1 | P2 处置 | Evidence |
|---|---|---|---|---|---|
| R1 | `<files/tasks>` | `<PASS / FAIL>` | `<条目与关闭状态>` | `<修复 / 具名接受人>` | `<test commands / 复审轮次>` |

## 非目标与延后项

| ID | 延后内容 | 原因 | 重启条件 | 承接位置 |
|---|---|---|---|---|
| DEFER-01 | `<内容>` | `<原因>` | `<何时重启>` | `<plan/RFC/ADR>` |

## 完成判据

计划只有在以下条件全部满足后才能标记完成：

- [ ] 每次适用的构建版验证均已按 GC-14 记录独立测试仓的只读边界和前后核对结果，未从测试仓创建或推送任何提交。每次候选安装均在独立前缀，已记录首次调用前的外部核验、全程防替换与升级隔离、候选安装前后及各次调用前复核和替身阻断结果，适用 CI 隔离证据齐全。
- [ ] 依赖图、并行排程表与实际串行原因已核对，所有受影响的交接及联合验证已闭环。

- [ ] 所有任务卡满足粒度规则 `G-*`：无未登记的 L 例外、无 XL 卡、无碎片卡、无未登记的合并发布例外、实现写集冲突均已消解；「任务卡粒度审计表」已填齐。
- [ ] 所有非延后任务的 acceptance criteria 已满足，且 `Lifecycle=done` **且** `Acceptance=complete`（ER-04）。任何停在 `remote-pending` 的卡都必须先取得其 D 组远端后置门的绿色证据。任何仍为 `blocked` 的任务都必须先解除阻塞（`blocked` → `in-progress` → 完成剩余动作 → `done`）或按 `DEFER-*` 正式延后，不得带着 `blocked` 通过完成门。
- [ ] 所有任务的 Verification 命令已运行并记录结果。
- [ ] **计划完成门 / 全量收口门（ER-13；区别于每卡 focused gate）**：在全部任务卡完成后运行一次 —— `cargo +nightly fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2` 全绿（L1 全量；L2/L3 未设置 env 时打印 skipped 可接受，失败不可接受）；若本计划改动 `web/`，`pnpm --dir web lint`、`pnpm --dir web test`、`pnpm --dir web build` 已通过；改动 `worker/` 时 `pnpm --dir worker lint`、`pnpm --dir worker test`、`pnpm --dir worker test:miniflare`、`pnpm --dir worker build` 已通过；改动 feature-gated 代码时，写明实际 feature/target/env 的命令已通过（不得留未替换占位符）。（`web/`/`worker/` 於 0.23.x 已拆除，保留僅為歷史口徑）
- [ ] **全量收口门暴露的 Bug 已全部处理（ER-13）**：定位到本计划的失败已前滚修复，并已**重跑全量至全绿**；判定为既有失败的用例已附「计划基线 commit 上同样失败」的复现证据并登记 `FIX-*` 或 `DEFER-*`。不得带着红色全量结果通过完成门。
- [ ] 必要的 docs/compat/error-code/test-index 更新已完成。
- [ ] 必要的 migration、rollback、failure-recovery 验证已完成；每张卡的 `Rollback mode` 都已被实际验证或记录为不可验证的原因。
- [ ] Codex review 最终结论为 `PASS`，P0/P1 全部关闭；仅 P2 residual risk 允许保留，且有具名接受人。
- [ ] 如有发布要求：本卡已 `patch + 1`（或声明的 minor/major）、版本面集合（以 `compat_version_surface_sync` 为权威）一致、`Cargo.lock` 仅由工具链刷新、构建/安装/提交/推送完成，且已用 `gh release create v<version>`（或等价 tag push）触发 `release.yml` 并取得 Cloudflare 发布证据（ER-08）。
- [ ] 「修订历史」已记录成稿后的全部规范性变更（G-09）。
- [ ] 本计划未新建证据文件或证据文件夹；验收摘要、计数、SHA-256、run ID、门结果与快照都写在本计划文件内（v2.12）。
- [ ] `plan-long.md` 相关状态或日期计划索引已同步，或明确 `N/A`。
