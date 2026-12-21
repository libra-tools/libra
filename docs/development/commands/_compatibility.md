# 兼容性治理开发设计

## 命令实现目标

本文件维护 Libra Git 兼容面的开发目标、兼容分级、拒绝/延后决策和参数级治理。它不是 `COMPATIBILITY.md` 的替代品；`COMPATIBILITY.md` 是用户可见承诺，本文件解释这些承诺背后的设计、证据来源和后续工作。

## 对比 Git 与兼容性

- Libra 采用四级兼容模型：`supported`、`partial`、`unsupported`、`intentionally-different`。
- Git 兼容面只覆盖公开命令和公开参数；Libra AI/Cloud/Publish/Agent 等命令是有意扩展。
- `.libra_attributes` 是当前 Libra LFS 属性文件名；文档、代码和测试都必须使用这一拼写。
- 参数级状态由各命令开发文档的“还未实现的功能”、本文件的全局未实现表和 D 编号决策维护；`COMPATIBILITY.md` 维护命令级用户承诺。

## 设计方案

- 入口与分发：本文件不对应单个 CLI 子命令；治理入口是 `COMPATIBILITY.md` 的用户可见命令级承诺、`src/cli.rs::Commands` 的公开 CLI surface、各命令开发文档的参数级缺口，以及本文件的全局 D 编号决策。
- 源码分层：命令级状态来自 `src/cli.rs` 与 `src/command/mod.rs`，参数级状态来自 `docs/development/commands/<cmd>.md`，用户说明来自 `docs/commands/<cmd>.md`，跨命令拒绝/延后决策来自本文件。
- 执行路径：修改兼容状态时，先确认源码行为和测试证据，再同步 `COMPATIBILITY.md`、命令开发文档、用户文档和 compat 测试，最后运行脚本检查闭环。

- 流程图：以下流程图展示兼容性治理如何从源码事实进入矩阵、决策记录、用户承诺和测试验证。

```mermaid
flowchart TD
    A["CLI surface<br/>src/cli.rs::Commands"] --> B["用户可见承诺<br/>COMPATIBILITY.md"]
    A --> C["命令开发文档<br/>docs/development/commands/*.md"]
    C --> D["全局缺口与拒绝/延后决策<br/>_compatibility.md"]
    D --> B
    B --> E["验证闭环<br/>compat_matrix_alignment / integration-runner scenarios"]
    C --> E
```

- 底层操作对象：治理对象包括公开命令 enum、`COMPATIBILITY.md` 顶层矩阵、D 编号决策、用户文档、命令开发文档、Cargo compat 测试和 shell 校验脚本；它们共同决定“代码是否真的支持某项 Git surface”。
- 输出与错误契约：`COMPATIBILITY.md` 必须记录命令级 tier；各命令开发文档必须记录参数级缺口和测试处理方式；任何新增拒绝/延后项都要落到稳定 D 编号，避免未实现项失去解释来源。
- stdout pipeline 契约（plan-20260708 P0-06）：会向 stdout 输出的命令在下游提前关闭管道时必须把 `BrokenPipe` 视为正常终止，不打印 panic/backtrace/`Broken pipe` 噪声；全局入口、`OutputConfig` 输出层和大输出命令由 `compat_broken_pipe_output` 守卫。
- clean amend 契约（plan-20260708 P0-07）：`commit --amend --no-edit` 即使没有 tree/message 变化，也必须重写 `HEAD` 并刷新 committer date；不得打印成功摘要但保持引用不变，由 `compat_commit_amend_no_edit` 守卫。
- identity/date 契约（plan-20260708 P0-08）：`commit` 支持 `--date`、`GIT_AUTHOR_*`/`GIT_COMMITTER_*` 身份与日期覆盖、`-C/-c` 复用来源 author metadata、`--reset-author` amend 重置 author；`cherry-pick` 保留源提交 author metadata；`revert` 使用当前身份并从去签名消息取 subject。由 `compat_commit_identity_date` 与 `compat_sequencer_message_author` 守卫。
- index object integrity 契约（plan-20260708 P0-09）：`write-tree` 与 `commit` 在写 tree/commit 前必须校验 stage-0 index 条目的 blob/tree 对象存在且类型匹配；缺失或错类型以 `LBR-REPO-002` fail-closed，且 `commit` 失败不得移动 `HEAD`。`update-index --cacheinfo` 仍允许暂时登记不存在对象，后续写入路径负责拦截。由 `compat_write_tree_missing_object` 守卫。
- symlink 基础兼容契约（plan-20260708 P0-11）：`add` / `update-index --add` 必须把 symlink 作为 mode `120000` 和 link target blob bytes 暂存；`checkout` / `restore` / `reset --hard` 必须在支持平台恢复真实 symlink，且不跟随目标路径；`status` / `diff` / `ls-files` 必须按 symlink 自身比较 target bytes，dangling symlink 不得误报为删除。不支持 symlink 的平台必须显式 fail-closed/skip 诊断，而不是写普通文件。由 `compat_symlink_basic` 守卫。
- config defaults 契约（plan-20260708 P1-05a）：新仓库的 `init.defaultBranch` 与 `pull` 的 `branch.<name>.rebase`/`pull.rebase`/`pull.ff` 按 local → global → system 读取，section/variable 名按 Git 规则大小写不敏感；local/global 加密值先解密，legacy `config` 行仍可读取，system scope 读取失败或不支持时跳过。空值/非法值在副作用前 fail-closed；`pull.rebase=merges|interactive`（及短写）返回明确 unsupported 的 `LBR-CLI-002`。Git 转换使用并报告源 `HEAD` 分支。显式 `--system`/`--global` 读取在存储缺失时 `--get*` exit 1（无 stderr）、`--list` exit 128 `fatal: unable to read config file '<path>': No such file or directory`；存储不可读（如权限被拒）时 `--get*` 报 warning 并 exit 1、`--list` exit 128 `fatal: unable to access '<path>': Permission denied`（#475 CF-07，ADR-CF-06）。由 `compat_config_defaults_semantics` 与 `compat_config_defaults_edge_cases` 守卫。
- history config defaults 契约（plan-20260708 P1-05b）：`merge.ff`/`merge.log`/`merge.verifySignatures` 与 `commit.gpgSign` 使用同一严格级联；CLI override 优先，无效 local/global 值在任何历史写入前失败。由 `compat_config_history_defaults` 守卫。
- non-interactive merge controls 契约（plan-20260708 P1-07b）：`-s ours` 保留整个 current tree，`-X ours/theirs` 只偏向冲突 region，`--allow-unrelated-histories` 使用虚拟空 base 并跨 restart/continue，`--log[=<n>]`/`--no-log` 覆盖 config 且解析后消息跨 continue。由 `compat_noninteractive_history_controls` 守卫。
- fetch/remote refspec 契约（plan-20260708 P1-06）：显式 `<src>:<dst>` 精确映射并覆盖 `remote.<name>.fetch`，配置支持精确/单通配符映射；多 ref + reflog + remote HEAD 在一个 SQLite 事务内。`remote update` 遵守 `remotes.default`，`remote rename` 同事务迁移配置、tracking refs、remote HEAD 与对应 reflog；`ls-remote --symref` 由真实 Git capability 对照守卫。由 `compat_fetch_remote_refspec` 固定。
- 副作用边界：本文件解释“为什么这样兼容”，不替代 `COMPATIBILITY.md` 的用户承诺；新增命令或参数时必须同时给出 tier、测试证据和未完成项处理方式。

## 当前状态

| 命令 | 当前 tier | 治理结论 | 说明 |
|---|---|---|---|
| merge | partial | partial | fast-forward, single-head three-way, and multi-head octopus merge supported; `-s ours`, `-X ours/theirs`, unrelated-history opt-in, and CLI/config merge shortlogs supported; other strategies/options deferred |
| pull | partial | partial | fetch + fast-forward/three-way merge supported; `pull.rebase`/`branch.<name>.rebase`/`pull.ff` defaults are config-aware with local/global decryption, system-scope skip, and explicit unsupported diagnostics for interactive/rebase-merges modes; advanced strategy flags still partial |
| push | partial | partial | branch/tag update, multi-refspec, delete, `--tags`, and `--mirror` supported; local file remote rejected intentionally |
| checkout | partial | partial | visible branch compatibility surface including worktree-scoped `checkout -` previous-target toggling shared with `switch -`, `-b`/`-B <branch> [<start-point>]` symbolic-HEAD branch creation, `--orphan <branch>` unborn root branch creation (start-point currently rejected), plus explicit `checkout -- <path>` restoration alias; prefer `switch` / `restore` |
| am | partial | partial | P2-01 exposes ordered plain-text patch files plus continue/skip/abort with the P2-02 shared bounded mail parser and rollback; multipart/binary/3-way/hooks and the wider Git option surface remain P2-03 follow-ups |
| mailinfo | partial | partial | P2-02 exposes repo-independent `mailinfo <msg> <patch> < mail`, Git-shaped basic metadata, shared transfer/RFC 2047 cleanup, body/patch split, and JSON/quiet; wider flags, MIME, non-UTF-8, binary, and multi-message mbox remain deferred |
| log | partial | partial | Default and `--date-order` use a committer-date priority walk (newer first; earlier discovery wins same-second ties). Eligible `-n`/`--max-count` stops after `skip + N` commits and abbreviates from the printed set (minimum 7). `--author-date-order` stays a full-history author-date sort. Filtered `log` can disagree with filtered `rev-list` on skewed history (`rev-list` filters stay on global sort) |
| rev-list | partial | partial | Eligible single positive tip (options ⊆ `-n`/`--max-count`, `--skip`, `--first-parent`, `--date-order`) uses the shared committer-date priority walk; limited output is a prefix of unlimited. Filters, ranges, multi-tip, `--count`, `--objects*`, `--boundary`, `--reverse`, `--all`, and pathspecs stay on full collect + global sort (filter-then-limit) |
| mega2 | intentionally-different | intentionally-different（Libra-only） | `libra mega2 browser` 是唯一的 Mega2 远端浏览入口，Git 无等价契约：左侧按需展开目录树（每次展开一次匿名 `GET /api/v1/tree`），右侧只读文件预览（匿名 `GET /api/v1/blob`，同一 path/refs、256 KiB 文本/1 MiB 响应上限）；Tab 切换焦点，方向键及 PageUp/PageDown 导航/滚动；非交互列表仍为单层单请求；交互模式要求 TTY 且退出必还原终端，TUI 的 `a`/`d`/`m`/`e` 键各经一次 `create-entry`/`delete-entry`/`move-entry` POST 加一次重载 GET 建/删/移/改名（`d` 弹出确认框；`m` 对文件或目录固定源项，`Right` 只浏览目标目录、两次 `Enter` 依次选择/确认；文件仅对 `d`/`e` 惰性，跨顶层根目录或目录自身子树在 POST 前拒绝；token 优先序 `--token-file` → `LIBRA_MEGA2_TOKEN` → `--token`，不持久化、不回显）；非交互 `--list`（不需终端、不读 stdin，人读为纯文本、`--json`/`--machine` 为带 `operation:"list"` 的 payload）与不带操作 flag 的 `--json`/`--machine` 恰好一次 GET；非交互 `--create-dir <name>` 在 PATH 下发出一次 `create-entry` POST（有 token 来源时带一个 Bearer token，否则匿名；payload 分 `target`/`receipt`，不重载、不重试）；非交互 `--delete-dir <name>` 在 PATH 下发出一次 `delete-entry` POST（无确认行，文件与缺失目标由服务端回答；payload 分 `target`/`receipt`，不重载、不重试）；非交互 `--move-dir <name> <parent-path>` 发出一次 `move-entry` POST，把 PATH 下的目录移到另一父目录、名称不变（目标父目录按 PATH 的规则校验；payload 的 `target` 分 `from`/`to`，不重载、不重试）；非交互 `--rename-dir <name> <new-name>` 发出一次同父目录的 `move-entry` POST 改名（payload 与 `--move-dir` 同形，不重载、不重试）；非交互 `--list-tags [--page N] [--per-page N]` 发出一次匿名 `GET /api/v1/tags/list` 列出一页 root tag（PATH 只能为 `/`，拒绝 `--ref`；payload 带分页与 `has_next`）；非交互 `--create-tag <name> [--message <text>]` 发出一次 `POST /api/v1/tags` 建 root tag（不带 `--message` 为 lightweight，带非空、有界、无控制字符的 message 为 annotated）；非交互 `--delete-tag <name>` 发出一次 `DELETE /api/v1/tags/{name}?path=/` 删除 root tag（无确认行）；操作 flag 互斥，写操作拒绝 `--ref`；读操作拒绝 token flag，写操作（TUI 与非交互）按 `--token-file` → `LIBRA_MEGA2_TOKEN` → `--token` 至多带一个 Bearer token；`t` 面板以匿名 `GET /api/v1/tags/list`（page/per_page/path，root-only）分页，`a`/`d` 经 `POST /api/v1/tags` / `DELETE /api/v1/tags/{name}` 建删 tag；不读写本地仓库/配置。命令保持 `CommandScope::ReadOnly` 但 `MutationClass::ExternalOrUnknown` 交互文件预览按文件名/shebang 语法高亮并使用终端调色板，遵循全局 --no-color/--color 与自动 NO_COLOR/TERM=dumb 策略；未知类型或高亮超限回退为纯文本，脚本列表 schema 与请求数不变。 |

## 子面兼容分级（CG-01）

CG-01 把粗粒度的命令级 tier 细化为**子面分级**，避免单个 `supported`/`partial`
掩盖冲突、porcelain、config、plumbing 缺陷。规范表（每个被 plan-20260708 的
P0/P1 触达的命令 × 四栏「已支持面 / 部分支持面 / 明确不支持面 / 有意差异面」）
是 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md#sub-face-compatibility-grading-p0p1-touched-commands)
的「Sub-face compatibility grading」小节，并由 `compat_subface_labels` 守卫机器
校验。固定子面枚举（守卫拒绝任何枚举外标签）：`common-user-flow`、
`porcelain-machine`、`conflict-aware`、`config-aware`、`plumbing-compatible`。

**明确不支持面（unsupported）登记**：按验收要求，每个保留/新增的 unsupported
子面必须挂在一个 `D` 编号或本计划编号下（守卫会核对治理编号确实是计划里的任务
或本文的 `D` 决策）。**P0-01 已在 v0.18.35 收口**：`status`/`diff`/`ls-files`
的 `conflict-aware` 子面已从 unsupported 上调到 `COMPATIBILITY.md` 的 partial/supported
列。**P1-02 已在 v0.18.49 收口**：`check-ignore`/`check-attr` 的 `config-aware`
子面已从 unsupported 上调到 supported，Git 标准 ignore/attributes 来源与
`.libraignore`/`.libra_attributes` 并存。当前 CG-01 表不保留 P0/P1 治理的
unsupported 子面。

| 命令 | unsupported 子面 | 治理编号 | 说明 |
|---|---|---|---|

当前无 P0/P1 治理的 unsupported 子面；上表保持空表以便
`compat_subface_labels` 与 `COMPATIBILITY.md` 双向比对。

**有意差异面（intentionally-different）**：`lfs` 的 stock Git-LFS filter/hook bridge
仍不支持（`filter=lfs` attributes 会被读取，但不依赖外部 `git-lfs`，见 **D5**）、`media`/`cloud` 的
`common-user-flow`（Libra 扩展命令）、`hooks` 的 `config-aware`（`.libra/hooks`
而非 `.git/hooks`，见 **D3**）——均为已文档化的刻意分歧，不作为缺口。

## 还未实现的功能

本节是对 `docs/development` 下所有 Markdown 文档中“还未实现的功能”、`BASELINE_GAP-*`、Account/Agent/Web-only 任务卡和 LFS quota 设计的全集整理，并按当前代码做最后核对。这里只保留代码仍未落地、用户面未公开、测试证据未闭合，或文档与代码存在收口风险的项；已经由代码确认落地的旧文档条目不再作为全局未实现项列入。

| 范围 | 全局未实现项 | 代码核对 | 最后确认/处理 |
|---|---|---|---|
| 命令接入治理 | `package`、`stats` 保留为内部未公开资料；`fetch-pack` 与顶层 `prune` 已于 2026-12-09 明确确认为不支持。 | `for-each-ref`、`ls-files`、`ls-tree`、`archive`、`notes`、`gc`（MX-07/#481）、`checkout-index`、`merge-tree`、`mktag`、`name-rev`、`range-diff`、`show-branch`（`R261209-03..05`）均已在 `src/cli.rs::Commands`、`COMPATIBILITY.md` 与命令开发文档中公开；`fetch-pack` 与顶层 `prune`（维护 `grit-gap.md`、`issues/481.md` `DEFER-04` 与 `issues/1052.md` 决策）已在 `COMPATIBILITY.md`、`docs/commands/prune.md`、`docs/development/commands/README.md` 明确登记为 intentionally unsupported（不可达对象清理由 `gc`/`repack`/`maintenance run --task gc` 承担，抓取由 `fetch`/`clone` 承担，专项修剪由 `remote/worktree/notes prune` 承担）。 | `fetch-pack` 与顶层 `prune` 维持明确不支持；仅 `package`/`stats` 仍为内部历史资料（`LBR-CLI-001`）。 |
| 兼容证据治理 | 参数级缺口不能只停留在文字说明；需要在命令开发文档、用户文档和 compat/integration 测试之间闭环。 | 删除独立参数 YAML 后，不再存在 `test_evidence`/`last_verified` 字段；证据必须落到具体测试、脚本或 D 编号说明中。 | 不允许把未验证参数当作完成承诺；新增兼容项时补测试证据，或把状态改为拒绝、延后、有意差异并给出 D 编号。 |
| 拒绝/延后决策 | 三路合并中的 gitlink 内容合并（D24；顶层 `submodule`、`clone --recurse-submodules` 与 `grep --recurse-submodules` 已于 Wave AF `GAW-04` / Wave AG `GAW-01` 重开并交付，见 D1/D4；`checkout --recurse-submodules` 已于 Wave AH `CSR2-09` 交付；顶层 `sparse-checkout` 与 `clone --sparse`/`mv --sparse`/`rm --sparse` 已于 Wave AH `CSR2-01`/`CFP-17` 重开并交付，见 D10）、Git hooks bridge（已修订为有界沙箱级联并导出 `GIT_DIR`/`GIT_WORK_TREE`，见 D3）、Git LFS filter/hooks bridge、bisect replay、stash create/store、剩余未开放 patch mode、empty commit message、跨网/foreign-Git/push 侧 notes travel、依赖过滤克隆的工作树磁盘收窄（本地路径 push 已实现，仅目标侧 `updateInstead`/hook 延后，见 D2）。（clean pathspec 的共享 magic 已随 PD-07 落地，D-clean-pathspec 于 2026-08-08 收口，不再是活跃延后项。） | 对应 D1-D10、D15、D16、D17、D18、D24、D-empty-message；保留项在源码/CLI 未暴露或显式拒绝，已重开项（D1/D3/D4/D7/D10）见对应条目更新。 | 维持 D 编号；只有出现明确需求、设计和测试方案时再重启。 |
| staging/worktree Git surface | `add --intent-to-add`、`clean -i` 以及其余跨命令 patch mode（`checkout -p` 已随 CSR-02 落地；`clean <pathspec>` 已随 PD-07 经共享 `PathspecSet` 落地；`reset --merge/--keep` 与 `restore --overlay`/`--ours`/`--theirs`/`--merge`/`--conflict` 已实现；`restore --progress` 是全局 `--progress` 冲突，DEAD。） | `mv -k` / `--skip-errors` 已实现，`mv --sparse` / `rm --sparse` / `add --sparse` 均已接入真实 `.libra/info/sparse-checkout` 规则校验与放行（Wave AH `CSR2-01`）；`add`、`clean` 的参数结构仍未暴露剩余 flag；其余 patch mode 由 D15 拒绝；`switch --detach` 已实现，不能再把 detached HEAD 作为全局缺口。 | 作为命令级 Git 兼容缺口保留；实现时同步命令文档、`COMPATIBILITY.md` 和 integration scenarios。 |
| commit/rewrite/sequencer | `commit --allow-empty-message`、`rebase -i/--edit-todo/--rebase-merges/--empty=stop|ask`、sequencer strategy 扩展。 | `CommitArgs` 已公开并实现 identity/date/message-source、fixup/squash/cleanup/editor/verbose/porcelain/status/template/trailer 等常用面；`--allow-empty-message` 仍由 D-empty-message 拒绝。`RebaseArgs` 已支持 `--onto`、autosquash、reapply-cherry-picks、empty controls，以及 P1-07a 的 `--autostash`、可重复且 required-sandbox 的 `--exec`、captured-tip/checked-out-safe 的 `--update-refs`、reflog `--fork-point`（均含负向 toggle）；这些不能再列为缺口。`cherry-pick` / `revert` 已有完整非交互 sequencer 基础。注意 `pull --rebase` 已实现。 | 仅保留 interactive/todo/rebase-merges/halt-on-empty 与其余 sequencer strategy 缺口；不能把已实现的 rebase non-interactive controls 或 commit 常用面当作缺失。 |
| merge/pull strategy surface | octopus merge、`ours` 以外 strategy、`ours/theirs` 以外 strategy option。 | `MergeArgs` 已实现 P1-07b 的 `-s ours`、重复 last-wins `-X ours/theirs`、`--allow-unrelated-histories`、`--log[=<n>]`/`--no-log`，以及既有 merge flags；`PullArgs` 不暴露这些 merge-only controls。 | 仅 octopus 和其它 strategy/option 仍为缺口；不能再把已实现的 P1-07b controls 或既有 merge/pull flags 当作缺失。 |
| object/plumbing surface | `cat-file --follow-symlinks` 等（`index-pack --stdin --fix-thin` 已于 Wave AE `PLM-01` 实现真实外部 `REF_DELTA` 基对象递归补全并重算 pack 头/校验和，不再是 no-op 或未实现项；`read-tree --empty` 与 2-way/3-way `-m [-u]` 多树合并已于 `PLM-07` 落地，`cat-file`/`replace`/`update-ref` 已于 `CSN-03` 贯通 `refs/replace/*`、`GIT_REPLACE_REF_BASE` 与全局 `--no-replace-objects`/`GIT_NO_REPLACE_OBJECTS`）。 | `cat-file` 暴露 `-t/-s/-p/-e`，并共用支持 `@`、数字 reflog、typed/recursive peel、完整 tag ref、`REV:path` 与 `refs/replace/*` 替换解析的严格 resolver；batch 对 ref/对象库损坏 fail closed；AI modes、`--batch-check`/`--batch`/`--batch-command`（info/contents，带可选 `=<format>`）、`--batch-all-objects`（loose+packed，按 id 排序）；`verify-pack` 接受一个或多个 idx file、`--pack`（仅单 idx）、`-v` 和 `-s/--stat-only`；`index-pack` 是隐藏 plumbing，接受 pack file、`--stdin`、`-o`、`--keep[=<MSG>]`、Git-style `--progress` / `--no-progress`、`--stdin --fix-thin` 真实外部 delta 补全和 test-only index version；`ls-tree` 已公开基础 tree inspection surface、子目录路径语义、`--full-name`、`--full-tree`、部分 `--format` atom 和 `REV:path` 子树导航，仅缺少完整 Git pathspec magic。 | 保留为 plumbing 兼容缺口；扩展参数时同步用户文档、命令文档、兼容矩阵和测试证据。 |
| inspection/reporting surface | `blame` reverse、`describe --contains`，以及 `shortlog` stdin。 | P1-08a 已实现 `diff --raw`/`--compact-summary`/`--diff-filter`/`--full-index`/`--src-prefix`/`--dst-prefix`；P1-08b 已实现 `-S`/`-G` pickaxe；P1-08c 已实现 bare/regex-valued `--color-words`、`--word-diff-regex`、Myers/MyersMinimal/Patience/Histogram 的 `--algorithm` 值和 `--minimal`/`--patience`/`--histogram` 简写，以及两侧唯一+prefix 匹配的可重复 `--anchored=<text>`（含 Git selector retention/clear 语义），修复 plain mode 在 tty/forced color 下误丢括号，并保持 `run_libra_vcs` GC-03 审批边界，故这些不得再列为缺口。`--binary`/`--ext-diff` 与 `--shortstat`/`--exit-code`/`-s` 也已实现。`grep --untracked`/`--no-index`、`shortlog --format`/`--author`/`--group`/`-w`、`describe --long`/`--dirty`/`--first-parent`/`--match`/`--exclude`/`--candidates`/`--all`、常用 grep context/regex/output flags、`for-each-ref --merged`/`--exclude`、blame 常用显示/空白 flags、`rev-parse --is-inside-git-dir` 与 `archive -v` 均已有实现与证据。 | 保留为低风险兼容增强池；新增时必须补命令级回归和测试证据。 |
| refs/worktree/tag surface | `worktree add <path> <branch>`、`worktree --detach`、per-worktree branch isolation、其余 sort key（如 authordate/object-size）、tag Git-GPG 互通。 | `switch -C/--orphan`、`branch -m`、`branch -c`/`-C`/`--copy`（复制分支及上游配置）、`branch --unset-upstream`、`branch --points-at`、`branch --merged`/`--no-merged`、`branch --format`（含共享 `%(contents:lines=N)` 正例及有分支/零分支非法 `lines=N` 预检，`F553-07`/`F553-08`，以及共享条件块重复 `%(then)`/`%(else)` 输出前预检，`F553-09`）、`branch --sort`（refname/version:refname/committerdate/creatordate）、`branch --ignore-case`、`branch --edit-description`、`tag -m`、`tag -F`、`tag -e`/`--edit`（编辑器撰写/编辑附注消息）、`tag --contains/--no-contains`、`tag --merged/--no-merged`、`tag --sort`、`tag --column`（always/auto/never）与 vault-PGP `tag -s/-v` 已实现，不再列为缺口；`worktree` 注册物理工作树，新布局下每个 linked worktree 拥有隔离的 HEAD/index/HEAD-reflog（真实本地 `.libra` gitdir + `commondir` + `worktree_id`），共享 db/objects/refs/config；sequencer/merge/rebase 等 mutable 状态对 linked worktree 仍 REFUSED（W1/W2 前）。 | 保留剩余 Git surface 缺口；文档中已实现的旧缺口后续要在对应命令文档里清掉。 |
| LFS/account auth | `vault.account.*`、account Bearer credential provider、`libra lfs quota`、uploads 和 account Bearer 接入未落地。（`libra login/logout/whoami` 已落地，不再列入缺口。） | `src/cli.rs` 已公开并 dispatch `Login`/`Logout`/`Whoami`（host-scoped session token，经 `/api/cli/login`+`/api/cli/exchange`/`/api/cli/whoami`/`/api/cli/logout`，`internal::account`，独立于 `cloud`/`publish` 的 D1/R2/Cloudflare 凭据）；`LfsCmds` 只有 track/untrack/locks/lock/unlock/ls-files；`LFSClient` 仍从 remote URL 派生 LFS endpoint；`is_vault_internal_key()` 未纳入 `vault.account.*`（account Bearer credential provider 仍缺）。 | `login/logout/whoami` 已实现，其兼容矩阵登记由 A9 closeout 完成；`vault.account.*` / Bearer provider / `lfs quota` 按 `docs/development/account.md` Track A-E 和 `lfs-quota-service-design.md` 继续推进；Track A website 安全前置未完成前不得宣称生产可用。 |
| Code Web-only / Agent runtime | W4 bake window closed: default Web Code UI is live (W4-01); thread/version graph is in Web Code UI (W4-04); W5-07 removed the deprecated `--web`/`--web-only` aliases and the hidden `LIBRA_CODE_LEGACY_TUI=1` rollback env (old flags now fail with a usage error plus migration hint). W5-06 removed the Code TUI startup path and the bare `--provider codex --resume` legacy TUI resume driver (now a usage error plus migration hint; every `libra code` launch apart from MCP `--stdio` and the `--control stdio` client shim launches the Web Code UI). W5-08 removed the interactive graph TUI entry. **W5-09 shipped the whole W5-01 family as the single breaking release v0.20.0** (last supporting release: v0.19.158); W5-03 retired the `src/internal/tui` module and W5-10 removed the unused ratatui/crossterm dependency graph. W2-03 IntentSpec revision uses Prepared/Active/Claiming/Consuming authority: exact raw `/intent cancel` commits its fixed no-provider effect, while Modify commits only after exactly one successful draft submission and a durable replacement-review marker; malformed order and zero/multiple submissions fail closed without consuming the revision. Fresh explicit-direct input (including padded cancel) is `SESSION_BUSY` while revision authority is active, except exact terminal or matching live `commandId` retries; the 16 KiB Modify limit is checked before Claiming. One linear `ValidatedIntentRevisionReceiptIndex` supplies source/receipt/consumer/marker/status authority for the whole replay; its 5,000-event/700-receipt regression caps relationship visits at four per event. A committed receipt permanently closes exact retry lineage, while restart heals stale cancel/replacement projection without rerunning the provider. W2-03 review contexts keep an exact Execute content fingerprint plus an additive `metadata-v1` resume/pre-write signal token; new bindings use a metadata-before/exact-before/exact-after/metadata-after stable interval, while contexts without that token remain readable and fall back to exact content comparison. Every scan uses 30-second / 1,000,000-traversed-entry / 128-MiB-encoded-path-name cooperative work budgets; directory entries are capped before deterministic sorting, and blocking filesystem calls plus final EOF fail closed after control returns. Path enumeration remains ignore-aware and path-based but is not read authority. Unix authoritative reads use pinned root/parent fds with `openat`/`fstatat`/`readlinkat`, nofollow/nonblock, and identity/reopen checks; Windows uses pinned handles, `FILE_FLAG_OPEN_REPARSE_POINT`, final path/file identity, and `FSCTL_GET_REPARSE_POINT`; unsupported platforms fail closed. Startup rejects sequence gaps/window cuts before gate authority or context GC; the persistent OS append lock is never age-reclaimed/unlinked and refuses symlink or special entries. A distinct process-lifetime Phase 1 writer lease is acquired before reload/fold, binds the exact store/session and permits one persistence claim; it is separate from append/controller locks, with Unix nofollow/nonblock + dev/inode and Windows reparse + volume/file-identity checks. Checkout/workspace signals are recoverable gate state; metadata-only warnings may pass Execute's exact recheck. W2-04 confirmed-plan execution in the default Web runtime is wired through `submit_confirmed_plan_execution`; `WorkflowPattern` and per-workflow budget remain open. | `CodeArgs` no longer exposes `--web/--web-only` (W5-07); default `execute()` is Web-only (`code_uses_web_launch = !stdio`), and bare `--provider codex --resume` is rejected by `validate_mode_args` (W5-06). `validated_intent_revision_consumption_receipts` returns the shared `ValidatedIntentRevisionReceiptIndex`; `source_terminals`/`exact_source_terminal`, `receipts`/`exact_receipt_for_source`, and `committed_consumer_status` consume it. `Phase1CheckoutBinding::{capture,workspace_matches,workspace_change_matches}` separates content authority from the resume/pre-write signal token; stable capture refuses mixed exact/metadata baselines; `prepare_phase1_recovery_authority` consumes one complete committed replay before authority validation and GC; `HeadlessSessionPersistence::acquire_session_lease` precedes resume load/fold; `phase1_workspace_warning`, `PHASE1_WORKSPACE_CHANGED`, `SESSION_BUSY`, `INVALID_QUERY_PARAM`, and `PLAN_REVISION_NOTE_REQUIRED` pin recoverable drift and unconsumed revision behavior. Network Allow currently returns `PLAN_EXECUTION_NOT_AVAILABLE` without starting mutation because the W2-04 confirmed-plan execution handoff is not implemented. `BudgetScope` is still Session/Agent/Goal; no `WorkflowPattern` layer. | W5-01 family deleted the deprecated public surfaces after the 3-patch bake (W5-01 code-control shim, W5-07 web aliases/rollback env, W5-06 TUI startup path, W5-08 graph entry) and shipped them as v0.20.0 (W5-09). W5-03 retired the TUI module; W5-10 removed its unused rendering dependencies without changing public surface. Keep the legacy Phase 1 content-only reader and do not treat a `PHASE1_WORKSPACE_CHANGED` drift 409 as execution parity. W2-04 confirmed-plan execution is implemented and tested; Network Allow admits the serialized runtime queue instead of returning `PLAN_EXECUTION_NOT_AVAILABLE`; remaining AG work is in `docs/development/internal/code-agent-runtime.md`. |
| 集成测试治理 | `BASELINE_GAP-INTEG-001..007` 仍未全部收口：多机调度器、YAML/DSL 驱动、FA-* ID、四节点预算、live test fail-fast、pick-waves、tests/INDEX TODO。 | 辅助脚本目录已移除；Rust integration runner 已有 scenarios，因此缺口是 YAML/DSL 与调度/预算治理，不是“没有 runner”；`tests/INDEX.md` 仍有 TODO section。 | 保留为全局测试治理缺口；修改 Git 兼容命令时仍必须同步 integration scenarios 与集成测试计划。 |

## 拒绝与延后决策

### D1：`submodule` 子命令族

- 状态：**已于 2026-12-07（Wave AF `GAW-04` / `#552`）及 2026-12-08（Wave AG `GAW-01` / `#535`）全量重开并交付**。顶层 `libra submodule` 现已纳入 `Commands` 枚举，支持 `status`/`add`/`init`/`update`/`deinit`/`foreach`/`sync`/`set-url`/`set-branch`/`summary`/`absorbgitdirs` 11 个子命令、`.gitmodules`、`0o160000` gitlink 与浅子模块推荐（`TC-0660`），同时支持 `clone --recurse-submodules`（见 D4）及递归 `grep --recurse-submodules` 贯穿工作树、`--cached`、`<rev>` 与 `--tree <rev>`（支持 `.libra` SQLite/Redb 与 `.git` 子模块、`TC-1640` 模式透传及 `TC-1589` `SKIP_WORKTREE` 索引回退，`DEFER-SM-03`/`DEFER-GP-04` 已关闭）。
- 历史记录：2026-11 曾以 D1 拒绝顶层 `submodule`（`issues/552.md` `SM-01`/`SM-05`）；Wave AF `GAW-04` 与 Wave AG `GAW-01` 已以真实实现替代，见 `docs/commands/submodule.md` 与 `docs/commands/grep.md`。

### D2：本地 Git 目标 push 的 `updateInstead` 与目标侧 hook

- 状态：本地路径 push 本身已实现（issues/480 HP-07/HP-08：Libra 目标按路径打开、对象先写、ref 单事务 CAS；Git 目标写 pack + idx 并以 `<ref>.lock` 更新 ref）。D2 现在只延后**非裸目标上的 `receive.denyCurrentBranch=updateInstead`、`push-to-checkout` 与目标侧服务端 hook**（见 issues/480 DEFER-01）。非裸目标上更新当前检出分支默认拒绝（与 Git `denyCurrentBranch=refuse` 一致）。
- 重启条件：明确本地部署到工作树并需要 updateInstead/目标侧 hook 的场景（见 issues/480 DEFER-01）。

### D3：Git hooks bridge 作为核心特性

- 状态：**已于 2026-12-06（Wave AC `CSN-06`）修订为有界沙箱级联**。仓库钩子按 `core.hooksPath` → `.libra/hooks` → `.git/hooks` 优先级解析（`core.hooksPath` 支持相对路径、绝对路径与 `~/` 展开，空值 `core.hooksPath=""` 显式禁用钩子且不回退；Unix/macOS 上所有目录均受限于 workspace-only、禁网沙箱，Windows 上的边界见下条）。支持 `pre-commit`、`prepare-commit-msg`、`commit-msg`、`post-commit`、`post-checkout`、`pre-rebase`、`pre-merge-commit`、`post-merge` 和 `post-rewrite`；无扩展名 canonical 文件优先于 Unix `.sh` / Windows `.ps1`、`.exe`、`.cmd`、`.bat`，symlink、非普通文件和 Unix 非可执行文件均 fail-closed，不会回落低优先级候选。
- 沙箱与消息边界：hook 从私有副本在强制 workspace-only、禁网 sandbox 中运行；`.git`、`.libra`、`.codex`、`.agents` 受保护，消息钩子通过原子 `$1` 暂存读写提交/合并消息（合并场景下 `prepare-commit-msg` 先于编辑器作用于 `MERGE_MSG`）；透传 `GIT_EDITOR` 及显式 allowlist 变量与 Libra hook/temp 变量，剥离调用方敏感环境。blocking hook 在历史变更前中止，post hook 为 advisory；人类模式重放输出，quiet/JSON/machine 保持静默。`commit --no-verify` 与 `merge --no-verify` 对齐 Git 仅跳过验证类钩子（仍运行 `prepare-commit-msg`），而 `LIBRA_NO_HOOKS=1` 跳过全部钩子。Windows 使用原生 restricted-token + JobObject backend（剥离管理权限、非提升执行、清理环境变量、进程树回收）；它不提供内核级文件系统/网络隔离（需要 AppContainer/WFP），内置原样空操作模板会跳过，自定义 hook 在解释器或 sandbox 启动失败时仍 fail-closed。用户契约见 [`repository-hooks.md`](../../commands/repository-hooks.md)。
- 历史记录：2026-07-22（PD-08）曾暂缓 `.git/hooks` / `core.hooksPath` 桥接；`CSN-06` 在维持同一强沙箱与私有副本执行边界的前提下开放 `core.hooksPath` → `.libra/hooks` → `.git/hooks` 级联，`hooks.gitCompatibility` 保持惰性普通配置键。
- 证据：`compat_libra_hooks_lifecycle` 与 `command_test::commit_test` hooks 矩阵覆盖级联优先级、空 `core.hooksPath`、`GIT_EDITOR`、原子 `$1`、`MERGE_MSG` 与 `--no-verify` / `LIBRA_NO_HOOKS=1`。

### D4：`clone --recurse-submodules`

- 状态：**已于 2026-12-07（Wave AF `GAW-04` / `#552`）及 2026-12-08（Wave AG `CFP-01` / `#530`）随 D1 同步重开并交付**。`clone` 现已支持 `--recurse-submodules[=<pathspec>]` / `--recursive`、`--no-recurse-submodules` / `--no-recursive`（末次生效）、`--shallow-submodules`/`--no-shallow-submodules`、`--remote-submodules`、`--also-filter-submodules`/`--no-also-filter-submodules`（含 `clone.filterSubmodules` 与 `--reference-if-able` 子模块借用查找）与 `-j`/`--jobs`。
- 历史记录：此前 `CLN-08` 曾在 D1 拒绝期间以 `LBR-UNSUPPORTED-001`（退出 128）拒绝。

### D5：Git LFS `.gitattributes` filter / hooks bridge

- 状态：有意差异。Libra LFS 使用内置 pointer/lock/batch client 和 `.libra_attributes`，不依赖外部 `git-lfs` filter 或 hooks。
- 重启条件：出现必须与 stock Git + `git-lfs` 双向共享同一工作树的生产场景，并有冲突处理 RFC。

### D6：`bisect replay`

- 状态：延后。当前 `bisect` 已覆盖 start/bad/good/reset/skip/log/run/view，replay 属低频复盘能力。
- 重启条件：`bisect log` 输出稳定并出现明确用户需求。

### D7：`bisect terms`

- 状态：已实现。`bisect start` 支持 `--term-old`/`--term-good` 与 `--term-new`/`--term-bad`；新增 `bisect terms [--term-good|--term-bad]`，以及 `new`/`old` 与自定义术语作为标记子命令；术语持久化到仓库配置（`config_kv`，按 worktree 作用域键），`bisect log` 与 `bisect view` 显示当前术语。

### D8：`stash create`

- 状态：延后。`stash create` 是 plumbing，当前不暴露。
- 重启条件：出现明确脚本/工具链调用方。

### D9：`stash store`

- 状态：延后。与 D8 配套，单独实现价值有限。
- 重启条件：与 D8 同步。

### D10：`clone --sparse` 与顶层 `sparse-checkout` 命令

- 状态：已重开并交付（2026-12-08 Wave AH `CSR2-01` / `#551` & `CFP-17` / `#756`）：顶层 `libra sparse-checkout` 命令、cone/non-cone `.libra/info/sparse-checkout` 规则引擎、`mv --sparse`/`rm --sparse`/`add --sparse` 越界强制执行，以及 `checkout`/`switch`/`reset`/`restore`/`merge` 稀疏工作树与部分克隆合并物化均已实现并取代历史拒绝策略。
- 进展（2026-09-20，issues/490 SW-01..SW-07）：落地索引 v3 扩展标志字（`CE_SKIP_WORKTREE` / `CE_INTENT_TO_ADD`）、`update-index --skip-worktree`/`--no-skip-worktree`、`ls-files -t`/`-v` `S` 标记、`status`/`diff`/`add --sparse` 尊重语义。
- 补充表面：lore.md 2.2 落地只读显示视图 `libra sparse-view`（不修改磁盘或 `skip-worktree` 位）。
- 进展（2026-11-21，CL-16 / 2026-12-01，SC-01）：曾先交付 `clone --sparse` 初始 cone 物化并临时在 `DECLINED_TOP_LEVEL_COMMANDS` 拒绝顶层 `sparse-checkout`。
- 收口（2026-12-08 Wave AH `CSR2-01` / `#551` + `CFP-17` / `#756`）：移除 `DECLINED_TOP_LEVEL_COMMANDS` 拒绝项，公开 `Commands::SparseCheckout`（`init`/`set`/`add`/`list`/`reapply`/`disable`/`check-rules`），交付共享规则引擎 `crates/libra-core/src/internal/sparse_checkout.rs`（SQLite + pure-Redb），解除 `checkout`/`switch`/`reset`/`restore`/`merge` 稀疏守卫并支持冲突条目在 cone 外物化、广义部分克隆目录重命名合并（`t6421#2/#3`）及 `GIT_TRACE2_PERF` `promisor`/`fetch_count`，升级 `mv --sparse` / `rm --sparse` / `add --sparse` 为真实规则边界保护（`t3705#16`、`t7002`、`t3602`）。仅索引 v4 sparse-directory 折叠条目压缩与 D18 `--deps-of` 磁盘收窄仍保留为后续增强项。

### D15：跨命令 patch mode

- 状态：部分重开。`add -p`/`reset -p`/`restore -p`/`checkout -p`/`commit -p`/`commit --interactive` 已实现（`reset -p` 见 HF-20；`restore -p/--patch` 见 CSR-01；`checkout -p/--patch` 见 CSR-02，复用同一 hunk 交互引擎并支持 `[<tree-ish>] [-- <pathspec>...]`，与分支/创建/orphan 选项及 `--json`/`--machine` 互斥；`checkout --[no-]auto-advance` 见 CSR-27，配合 `-p`/`--patch` 覆盖 `interactive.singleKey` 等自动推进；`commit -p/--patch` 见 CS-15b、`commit --interactive` 见 CS-09/CS-09a/CS-09b/CS-09c，在隔离临时索引上暂存并仅在提交成功前通过 `index_tx` 同步净变更，`-i` 保持 `--include`，与 `-a`/`-i`/`-o`/`--pathspec-from-file`/`--json`/`--machine`/预览模式互斥报 `LBR-CLI-002`）；其余入口（`add -i`、`stash -p`、`stash push --[no-]auto-advance`）仍延后，解析失败时映射为 `LBR-UNSUPPORTED-001`（128），并给出非交互替代写法；表外未知参数仍为 `LBR-CLI-002`。`add --pathspec-from-file` 与 `-i`/`--interactive` 或 `-e`/`--edit` 组合时先返回 Git 选项互斥诊断（`LBR-CLI-002`/129），而独立 `add -i`/`--interactive` 保持 D15 拒绝（`I669-01`）。`add -p` 与 `--json`/`--machine`/`--dry-run` 组合为用法错误（129，`LBR-CLI-002`）。`reset -p` 与 `--json` 或 `--soft/--mixed/--hard/--merge/--keep` 组合同样为用法错误（129）。
- 原因：#477、CSR-01 与 CS-15b/CS-09 交付可测试的 hunk 编辑与交互暂存会话模型、JSON/机器输出边界和端到端回归；其余 patch 入口仍缺会话编排。
- 重启条件：`stash -p` 与 `add -i` 另立计划后再开放。

### D16：交互式 rebase 和 todo 编辑

- 状态：`rebase -i`/`--edit-todo` 及 Wave AD `SAA-08` 的 `rebase -r`/`--rebase-merges[=rebase-cousins|no-rebase-cousins]`（含 `label`/`reset`/`merge` todo 指令、`-s`/`--strategy`、`-X`/`--strategy-option`、`--show-current-patch` 与 `DEFER-SA-08` 签名暂停恢复）已实现；仅余 `-i --update-refs` 与 `update-ref` todo 行（`DEFER-02`）继续延后，`-i --update-refs` 返回用法错误（129）。
- 原因：`#477` 交付线性交互式 rebase，`SAA-08`（`#780`）补齐 merge 拓扑重放与策略参数；`update-ref` todo 行仍待后续 sequencer 扩展。
- 重启条件：`update-ref` todo 行另立计划后再开放。

### D-clean-pathspec：`clean <pathspec>`

- 状态：已实现、已收口。`clean` 已公开位置 pathspec 并接入 P1-01 的共享 pathspec magic（`:(top)` / `:(exclude)` / `:(icase)` / `:(literal)` / `:(glob)`）。
- 原因（历史）：`clean` 会删除工作树文件，shared magic 接入必须同时验证 dry-run 与实际删除、ignore 叠加、目录递归和安全提示一致性，不能只复用只读命令的 matcher。
- 2026-08-08 收口：共享 magic 已随 PD-07 落地（clean 经 `PathspecSet` 编译，magic 错误给出支持列表提示；`compat_pathspec_magic` 18/18 含 6 项 clean 删除保护用例——`-n` 预览集 == `-f` 实删集、`:(exclude)` 仅收窄、子目录相对/`:(top)`、`:(icase)`、bracket literal fallback、tracked/ignored 不删），本决策关闭。

### D-empty-message：`commit --allow-empty-message`

- 状态：已实现（#477 HF-06 / ADR-HF-07）。`commit --allow-empty-message` 同时绕过空消息与模板未编辑检查，适用于 `-m`、`-F`、编辑器、`--amend` 与 `-t`。该参数不隐含 `--allow-empty`。commit-msg hook 仍可拒绝空消息文件；vault 签名与 `log`/`show` 对空主题正常渲染。
- 原因（历史）：Libra 依赖提交信息作为人类和 Agent 的审计线索；允许空消息需要显式产品决策和钩子/签名路径测试。
- 重启条件：已满足。

### D17：跨网 / foreign-Git / push 侧 `refs/notes/deps` travel

- 状态：延后。lore.md 3.2 v1 只在**本地协议 LibraRepo↔LibraRepo** 之间旅行依赖图：`fetch`/`pull --notes` 从本地 Libra 源经专用旁路（`export_deps_notes` → `deps::import_notes` union-merge）导入 `refs/notes/deps`，默认 OFF（Git parity）。跨网远端（`https://`/`ssh://`/`git://`）、本地 **foreign-Git** 源、以及 **push 侧** notes travel 尚未支持——网络/foreign 远端只发一条诚实的 "not supported yet" 警告并不导入任何图。
- 原因：Libra 的 note 不是 Git 的 notes-tree-commit（是 loose blob + SQLite `notes` 行，`refs/notes/deps` 非 reference 表真 ref），故无法直接搭 pack/ref want 集旅行。P1-11 已在**离线 fast stream** 边界实现双向转换：export 写 `N` records，import 同时接受 `N` 与 Git notes-tree commit，并把 branch/tag/note rows 原子发布；这证明格式转换可行，但不等于网络协商、鉴权或 push 原子性已经存在。跨网仍需线协议能力，push 侧还叠加 D2 的原子写/并发语义。
- 重启条件：先冻结 notes 线协议（能力协商 + 双向翻译 + 鉴权），补齐跨网/foreign-Git 往返与 push 侧原子写测试，再逐通道开放。

### D18：依赖过滤克隆的工作树**磁盘**收窄

- 状态：延后。`clone --deps-of`（lore.md 3.2）在**全量、commit-safe 的 checkout** 之后，只把只读 sparse VIEW（2.2）scope 到依赖闭包——**整棵树仍在磁盘上**，对象也从不 wire 过滤（与 `clone --filter` "不排除对象" 同等诚实）。真正按依赖闭包**收窄工作树磁盘占用**（只物化闭包文件）尚未支持。
- 原因：commit-safe 地收窄工作树需要 **skip-worktree/materializing-sparse 机制**（Libra 至今无此索引位——正是 D10 延后的 materializing 形）：HEAD 是完整提交树，任何窄于 HEAD 的索引都会让 `commit` 丢文件，而全索引+窄工作树在没有 skip-worktree 位时会让 `status` 谎报删除。因此磁盘收窄与 D10 绑定，不能在 v1 单独安全交付。
- 重启条件：先落地 D10 的 materializing sparse-checkout / skip-worktree 索引位（含 status/add/commit/checkout 全链一致性与测试），再让 `--deps-of` 复用其物化路径实现磁盘收窄。

### D19：`send-email` SMTP 传输

- 状态：P2-04 明确维持 `unsupported`。`src/cli.rs::Commands` 不暴露 `send-email`，Libra 不读取 `sendemail.*` 配置、不管理 SMTP 凭据，也不联系邮件服务器。
- 原因：仅提供一个 `--dry-run` / `--validate-only` 壳会让用户误以为 Git 的 recipient/config/alias/credential/TLS/SMTP 语义已接入。P2-03 已证明 `libra format-patch` 产物可由 Git 消费，所以安全边界是让 Libra 只生成邮件，将校验和投递交给 stock `git send-email` 或其他专用 mailer。
- 测试证据：`compat_matrix_alignment::send_email_policy_is_explicit_and_non_sending` 钉死 CLI 无此 variant、`LBR-CLI-001` 失败面、用户/开发/兼容文档一致性；P2-03 的 `compat_format_patch_mail_roundtrip` 继续守卫交接产物。
- 重启条件：有明确的内建投递需求，并完成 SMTP/TLS 威胁模型、凭据存储与日志脱敏、Git `sendemail.*`/alias/recipient 语义、timeout/retry/idempotency 边界，以及可控邮件服务器端到端测试后，再以新 RFC 重启。

### D20：本地 Libra remote 的 shallow 协商

- 状态：**已于 2026-12-06（Wave AC `CFP-08`）重开并交付**（解除 2026-07-23 `PD-06` 本地 Libra 源 fail-closed 限制，同时关闭 `DEFER-CL-06`）。本地 Libra 源现已支持 `clone --depth`、`fetch --depth`、`pull --depth`、`fetch --unshallow` 以及 `clone --revision <rev>`（含完整 OID `--revision` 与 Git 精确的 `fatal: remote revision '<rev>' not found` 诊断）：在发布 ref 前计算真实深度截断边界并持久化 `.libra/shallow`，`fetch --unshallow` 补齐完整历史并清理 `.libra/shallow`，`rev-parse --is-shallow-repository` 准确反映边界状态。
- 历史原因：P0-03（v0.18.37）与 PD-06（2026-07-23）曾因旧本地传输会产出缺父提交且无 `.libra/shallow` 的损坏仓库而采用 `UnsupportedShallowLocalLibra` fail-closed；`CFP-08` 落地真实边界计算与 `.libra/shallow` 同步后，数据损坏风险已根除。
- 测试证据：`compat_clone_shallow_integrity` 与 `command_test::clone_test` / `fetch_test` 覆盖本地 Libra `--depth`/`--unshallow`/`--revision` 边界与 `rev-parse --is-shallow-repository`。
- 后续状态：本决策已闭环；保留 `### D20` 标题供历史账本与引文解析。

### D21：上游测试语料中的外部 VCS / 服务桥接族

- 状态：**out-of-scope**（2026-07-29，plan-20260729 CT0-02 裁定）。上游 Git 测试语料中依赖 `git svn`、`git p4`、CVS（`git cvsimport`/`cvsexportcommit`/`cvsserver`）、gitweb、`lib-httpd.sh` 与 `git daemon` 的测试文件不进入 Libra 的兼容证据账本；`tests/compat-ledger/` 中对应场景一律记 `category = "declined"`、`decision_id = "D21"`。
- 原因：这些是 Perl/Python 编写的外部 VCS 与服务桥接，Libra 既无对应命令面，也无对应用户承诺（`src/cli.rs::Commands` 无 `svn`/`p4`/`cvs*`/`daemon`/`gitweb` variant）。为它们建立账本行只会产生大量永远无法转绿的 `blocked`，反而稀释真实缺口信号。以 pinned 语料复算，t9 族 137 个上游文件中 116 个（84.7%）落在本条。
- 测试证据：无需新增守卫——`tests/compat-ledger/` 的 schema 守卫会强制每条 `declined` 绑定可解析的 `D` 编号；范围裁定与复算命令见 [`../gap/grit-suite-scope.md`](../gap/grit-suite-scope.md)。
- 重启条件：Libra 出现任一外部 VCS 桥接的产品需求并完成其命令面与安全边界设计后，按族重新裁定并撤销本条。

### D22：上游 `test-tool` C helper 依赖

- 状态：**out-of-scope**（2026-07-29，plan-20260729 CT0-02 裁定）。凡直接调用上游 `test-tool` 的测试场景不进入迁移范围，账本记 `declined` + `D22`。
- 原因：`test-tool` 是上游 Git 的 C 测试辅助程序（`git/t/helper/`，约 80 个子命令），其中 `ref-store` 等 verb 是对 Git refs 后端的直接 API shim。Libra 的 refs 存在 SQLite 中，复刻这类接口等于把内部存储结构固化成测试契约，与「机器接口先于交互外壳、但不暴露内部存储」的边界冲突。以 pinned 语料复算，162 个上游文件（15.6%）依赖它，并且是 t0/t1/t5 三族暂缓的主要原因。
- 测试证据：同 `D21`，由账本 schema 守卫强制绑定；族级占比与复算命令见 [`../gap/grit-suite-scope.md`](../gap/grit-suite-scope.md)。
- 重启条件：出现必须以 plumbing 级接口验证的兼容需求时，先设计 Libra 自有的等价可观测面（例如以既有 `update-ref`/`show-ref`/`for-each-ref` 覆盖 `ref-store` 的语义），再按 verb 逐条撤销本条，不整体引入 `test-tool`。

### D23：上游 GPG keyring fixture 依赖

- 状态：**out-of-scope**（2026-07-29，plan-20260729 CT0-02 裁定）。依赖上游 `lib-gpg.sh` 及其 keyring fixture 的签名测试场景不进入迁移范围，账本记 `declined` + `D23`。
- 原因：上游这类测试依赖预置 keyring 与可启动的 `gpg-agent`；Libra 的签名模型走 vault（`vault.signing`、`~/.libra/vault-unseal-key`），与 Git 的外部 keyring 互操作本身已是独立议题（见 `plan-long.md`「不进入本长期 Top 10 的兼容增强」中的 GPG 外部 keyring 互操作项）。以 pinned 语料复算，23 个上游文件命中。
- 测试证据：同 `D21`；Libra 侧的签名行为由既有 commit/tag 测试覆盖，不依赖上游 fixture。
- 重启条件：Git GPG 外部 keyring 互操作从「兼容增强清单」升入排期后，连同本条一并重启。

### D24：三路合并中的 gitlink（submodule）内容合并

- 状态：**拒绝（永久非目标）**（2026-09-04，plan-20260903 ADR-MG-01 裁定）。`merge` / `rebase` / `cherry-pick` 的三路合并不解析、不合并 `160000` gitlink 指向的 submodule 内容，与 D1（`submodule` 子命令族）同一产品边界。
- 语义分两档（fail-closed 安全默认值）：① **裁决触及**的 gitlink——任一侧的 object id 与 merge base 不同（含单侧新增/删除）——在写入任何内容之前拒绝，错误码 `LBR-UNSUPPORTED-001`，消息含路径；② 三侧一致的 gitlink 原样带入结果树（不产生任何合并决策）。三个消费者共用 `command::merge::ensure_gitlinks_not_arbitrated` 一个校验入口。
- 原因：此前三处 tree 拍平静默丢弃 gitlink（`merge.rs` / `rebase.rs` / `cherry_pick.rs`），会产出「submodule 被悄悄删掉」的错误合并结果；而「任一输入含 gitlink 即全拒」又会误伤三侧一致这种无需决策的场景。
- 测试证据：`cargo test --test command_test command::merge_test::merge_gitlink`（三消费者的拒绝与放行）、`cargo test --lib merge::` 中的 `ensure_gitlinks_not_arbitrated_*` 单测。
- **已登记残留（同属本条拒绝范围，2026-09-04 逐条评审后确认不修）**：这三项都要求 Libra 真正管理 submodule 工作树内容（即 D1/D24 拒绝的能力本身），且都**先于**本次改动存在、也未被本次改动变得可达——
  ① 目标树把指针替换成真实目录时，`restore` 会把 `vendor/inner.txt` 之类的文件写进已检出的 submodule 里（规则匹配的是指针路径**本身**，不含其下路径）；
  ② `reset --hard` 的全局空目录清理会删掉 Libra 自己建的空 gitlink 占位目录，递归恢复同样可能写入现有 submodule 目录之下；
  ③ `restore --ours/--theirs` 在所选冲突 stage 缺失时会删除工作树路径，而 Libra 的 merge 从不产生 gitlink 冲突 stage（只有外部/手工构造的 unmerged index 才到得了）。
  修这三项等于实现 submodule 内容管理，与 D1 同一条边界；重启条件同下。
- 重启条件：与 D1 相同——产品边界改变、决定支持 submodule 时一并重启。

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 修改 Git 兼容行为时，必须同步 `COMPATIBILITY.md`、本文件、对应 `docs/development/commands/<cmd>.md`、用户命令文档和测试。
- 新增拒绝/延后项必须分配 D 编号，并在对应命令开发文档的未实现表中引用。

## Issue #477 notes

D15 拒绝诊断（HF-14）
D16 拒绝诊断（HF-14）
D-empty-message 已由 HF-06 实现

## Issue #479 notes（plumbing 延后项）

以下四项来自 [`docs/development/plan/issues/479.md`](../plan/issues/479.md) 的「非目标与延后项」表，逐项与 [`update-index`](update-index.md)、[`update-ref`](update-ref.md)、[`symbolic-ref`](symbolic-ref.md)、[`diff-files`](diff-files.md) 的未实现表一致；本节的 `DEFER-*` 编号是 #479 计划内的编号，不与 D 系列共用序列。

- **DEFER-01**（已于 2026-12-06 Wave AD `PLM-05` 收口）`update-index --again` 已由 [`issues/540.md`](../plan/issues/540.md) UX-04 交付，`update-index --unresolve`（含从 resolve-undo 日志或活动合并/sequencer 状态恢复 stage 1/2/3）已由 Wave AD `PLM-05`（`#540`，关闭 `DEFER-UX-03..09`）交付；仅 `--again` 短名 `-g` 保持延后。
- **DEFER-02**（已于 2026-12-06 Wave AD `PLM-05` 交付）`update-index --assume-unchanged` / `--no-assume-unchanged`（`CE_VALID` 位）及 `--really-refresh` 现已端到端贯通 `update-index`、`refresh`、`ls-files`、`grep`（含 `GAW-09` `grep -L` 排除 `intent-to-add` 与 `assume-unchanged`）、`status` 与 `diff`。保留本条作为历史闭环记录。
- **DEFER-03**（已撤销，2026-11-01 起生效）`update-index --skip-worktree` / `--no-skip-worktree`：原判断为需要 index v3 扩展标志位，实测已生效——`ls-files -v` 输出 `S`、`status --porcelain` 与 `diff-files` 忽略该路径、`--no-skip-worktree` 可清除。保留本条只作历史判断更正，不再是延后项。
- **DEFER-04**（已于 2026-12-06 Wave AC `RBT-02` 全量闭环，[`issues/541.md`](../plan/issues/541.md) & [`issues/556.md`](../plan/issues/556.md)）#479 `DEFER-04` 与 `DEFER-UR-01..07` 全部交付：`update-ref` 完整支持 `HEAD`（含 `--no-deref HEAD`、`-d HEAD` 与 unborn `HEAD`）、`refs/heads/*`、`refs/tags/*`（含悬空/畸形但对象存在的 tag ref）、`refs/remotes/<r>/*`、symbolic 与 direct detached `refs/remotes/<r>/HEAD`（含解引用与 `--no-deref` 以及在 `branch`/`show-ref`/`for-each-ref` 中可见）、任意 `refs/*` 命名空间（含 `refs/notes/*` 同步）、worktree 作用域可写伪引用（`ORIG_HEAD`/`CHERRY_PICK_HEAD` 等）以及 `--stdin [-z]` `symref-update`/`symref-create`/`symref-delete`/`symref-verify` 与 C 风格引号解码；`symbolic-ref` 与 `branch` 已完整交付 [`issues/556.md`](../plan/issues/556.md)（`SY-01..SY-14`）。`symbolic-ref` 侧仅余 `DEFER-SY-01..02`（`HEAD` 嵌套符号引用链附着、跨远端/任意目标 `refs/remotes/<r>/HEAD` 写入）。

### 本地 clone/fetch 的混合 Libra 源优先级（Issue #1280）

- **实现口径：** 同一源目录同时含有效 `.libra` worktree storage 与 root bare storage 时，本地 clone/fetch 以 `.libra` 的 refs、HEAD 和对象为准；root bare store 被遮蔽且不被修改。`LocalClient::from_path` 仅在无有效 `.libra` 时进入 root `objects/` 的 bare-source 分支，因此普通 worktree 与纯 bare 控制保持原行为，默认 local-object adoption 与 `--no-local` reachable walk 也使用同一对象库。
- **边界：** 此项不改变 `.git`/gitfile 分支顺序，不扩展 #1264 的 Git-format 源支持，不重开 CFP-07，也不改变远端传输、CLI 参数、输出 schema 或稳定错误码。非仓库源仍为 exit 128 / `LBR-REPO-001`。
- **回归：** `command::clone_test::clone_mixed_libra_worktree_shadows_root_bare_store` 覆盖普通/纯 bare 控制、relative 默认、relative/absolute bare、absolute no-local、第三方 fetch、main/remote-main、HEAD/symbolic HEAD、本地 commit/tree/blob 可读性与源只读性。当前本地切片的 Rust 门因执行限制保持 UNRUN，证据与精确命令只登记于 [`issues/1280.md`](../plan/issues/1280.md)，不得据此宣称验收通过。

### D25: `init` 的 Git 布局与引用存储选项（issue #473 / #550）

- 状态：**已于 2026-12-07（Wave AF `GIC-01`/`CFP-07`/`CFP-13`）与 2026-12-09（`R261209-01` / `#550`）重开并交付**：
  - `init --separate-git-dir <PATH>` 已交付（`CFP-07` / `#740`）：支持非裸仓库初始化 `gitdir:` 指针布局并持久化 `core.worktree`（`--bare --separate-git-dir` 仍拒绝）；`clone --separate-git-dir <DIR>` 同样支持，且 `pointer_layout_permits` 已移除，全部读写命令均可在指针布局下运行。
  - `init` `--ref-format=files|reftable` 与 `GIT_DEFAULT_REF_FORMAT=files|reftable`（含空值 `--ref-format=` 重置）已于 `R261209-01`（`#550`）直接映射并交付对应的 `RefStorageFormat`（持久化 `extensions.refstorage` 与 `core.repositoryformatversion=1`，重初始化不匹配时 fail-closed，与 `--ref-storage-format` 冲突返回 `LBR-CLI-002`），同时保留 `--ref-format=strict|filesystem` 分支名校验向后兼容（`TC-1708` / `TC-1709`）；`snapshot.rs` 同步关闭 `DEFER-IN-03` Windows 重解析点防跟随加固。
  - `init` / `clone` `--ref-storage-format=files|reftable|sqlite|redb` 已交付（`CFP-13` / `#750`）：持久化 `extensions.refstorage` 与 `core.repositoryformatversion=1` 并由 `rev-parse --show-ref-storage-format` 回报，重初始化不匹配时 fail-closed。
  - 仍保留拒绝项（仅 `init`）：Libra 旧版 `--separate-libra-dir` 与 `init --recurse-submodules` 继续在解析层返回 `LBR-CLI-002`（129）并给出可执行的迁移或替代 hint（零写入）。
- 原因：`--separate-git-dir` 与 `--ref-format=files|reftable` / `--ref-storage-format` 均已纳入 Git 兼容表面；仅旧版 `--separate-libra-dir`（已被 `--separate-git-dir` 取代）与 `--recurse-submodules` 保留明确拒绝与迁移提示。
- 迁移：使用 Git `--separate-git-dir` 的仓库可直接转换——`libra init --from-git-repository <worktree>`（或 `<worktree>/.git` 指针文件路径）已支持 `gitdir:` 指针解析。
- 测试证据：`cargo test --test command_test init_separate_libra_dir_test`、`cargo test --test command_test init_from_git_test::test_init_from_git_gitdir_file_matrix`、`cargo test --test command_test init_test::r261209_01_init_ref_format_files_reftable_precedence_conflicts_and_reinit`。

### `clone --separate-git-dir` 指针布局：命令放行清单（CL-28 历史记录；Wave AF `CFP-07` 已全面解除写限制）

> **Wave AF `CFP-07`（2026-12-07）更新**：`src/cli.rs` 中的 `pointer_layout_permits` 护栏已整体移除。现支持 `init --separate-git-dir`、`clone --separate-git-dir`、`clone --reference` gitfile 解析、`core.worktree` 持久化与 `LocalClient::from_path` gitdir 指针解析，**全部公开读写命令均在 `gitdir:` 指针布局下放行**（下表仅保留为 2026-11-20 `CL-28` 历史快照）。

| 子命令 | 指针布局下的判定 |
|---|---|
| `init` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `clone` | 放行 |
| `config` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `status` | 放行 |
| `add` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `rm` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `mv` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `restore` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `clean` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `stash` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `lfs` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `ls-files` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `worktree` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `log` | 放行 |
| `logfile` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `upgrade` | 放行 |
| `ui` | 放行 |
| `cache` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `layer` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `file` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `alternates` | 仅 `list` 放行；`add`/`remove`/`prune` 拒绝 |
| `deps` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `hydrate` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `media` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `sparse-view` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `metadata` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `memory` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `dirty` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `auth` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `login` | 放行 |
| `whoami` | 放行 |
| `logout` | 放行 |
| `revision` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `service` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `shortlog` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `show` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `show-ref` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `format-patch` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `am` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `mailinfo` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `for-each-ref` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `ls-remote` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `ls-tree` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `symbolic-ref` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `rev-parse` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `rev-list` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `diff` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `grep` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `blame` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `describe` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `notes` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `cat-file` | 放行 |
| `check-ignore` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `check-attr` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `check-mailmap` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `fast-export` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `bundle` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `fast-import` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `completions` | 放行 |
| `archive` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `hash-object` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `write-tree` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `mktree` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `commit-tree` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `read-tree` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `update-index` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `update-ref` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `verify-commit` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `verify-pack` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `count-objects` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `commit` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `branch` | 仅无参数列表放行；`newbranch`/`-D`/`-m`/`--set-upstream-to` 等改 ref 形式拒绝 |
| `switch` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `checkout` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `tag` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `merge` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `mergetool` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `merge-file` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `merge-base` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `apply` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `diff-tree` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `diff-index` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `diff-files` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `diff-pairs` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `credential` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `rerere` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `rebase` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `reset` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `cherry-pick` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `push` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `fetch` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `pull` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `fsck` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `gc` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `maintenance` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `repack` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `revert` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `replace` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `reflog` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `op` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `bisect` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `remote` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `open` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `cloud` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `mega2` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `automation` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `sandbox` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `agent` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `review` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `investigate` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `index-pack` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `pack-objects` | 拒绝（`LBR-UNSUPPORTED-001`） |
| `hooks` | 拒绝（`LBR-UNSUPPORTED-001`） |

放行的只读命令允许 JSON/机器输出；`branch` 仅无参数列表、`alternates` 仅 `list` 放行。被拒绝命令的写入能力等待 `DEFER-CL-02` 的真实指针布局适配，不做静默降级。

- **PM-01 / GC-13 `symbolic_ref`**: migration `2026111702_symbolic_ref.sql` adds the Repository-only `symbolic_ref` table and four exclusivity triggers (`symbolic_ref_entity_{insert,update}_guard`, `reference_symbolic_{insert,update}_guard`). `reference` keeps `HEAD`/`refs/remotes/<remote>/HEAD` as `Head` rows; the `reference` UPDATE trigger is declared without an `OF` column list so any-column updates are judged on the updated row. Regression: `db_migration_test::symbolic_ref_migration_upgrade_contract` (AC1, AC7, AC8) and `db_migration_test::symbolic_ref_triggers_enforce_exclusivity` (AC2–AC6).

#475 CF-07 explicit system list on a missing store exits 128.
