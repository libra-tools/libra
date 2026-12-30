# Libra 命令参考

本目录包含所有 Libra CLI 命令的详细文档。每份文档都包含概要、选项参考、人工输出和结构化（JSON）输出示例、设计动机，以及与 Git 和 jj 的参数对比。

兼容性按两层维护：各命令页面描述该命令的用户可见行为，而
[`COMPATIBILITY.md`](../../../COMPATIBILITY.md#sub-face-compatibility-grading-p0p1-touched-commands)
按子面（`common-user-flow`、`porcelain-machine`、`conflict-aware`、
`config-aware`、`plumbing-compatible`）细分 P0/P1 命令表面的兼容等级。脚本依赖
porcelain 输出、冲突处理或 plumbing 语法等特定 Git-compatible 表面时，应以该子面表为准。

仓库级 VCS hook 另见[仓库 hooks](repository-hooks.md)；隐藏的 `libra hooks`
命令是无关的 AI-agent 事件摄入表面。

## 全局标志

每个 Libra 命令都接受以下全局标志：

| 标志 | 短参数 | 说明 |
|------|--------|------|
| `--json` | `-J` | 输出 JSON（格式：`pretty`、`compact`、`ndjson`） |
| `--machine` | | 严格机器模式（隐含 `--json=ndjson --no-pager --color=never --quiet`） |
| `-C <path>` | | 运行命令前按顺序切换到 `<path>`；可重复并位于其它全局标志之后。空路径不切换。 |
| `-c <key>[=<value>]` | | 仅在本次调用中覆盖配置键值（仅限子命令前的根级全局选项，区别于 `diff`/`grep`/`shortlog`/`ls-files`/`commit`/`branch` 的本地 `-c`；可重复、后出现者生效；支持无等号无值键 `-c <key>`；受保护键以 `LBR-CLI-002` 及无值脱敏诊断 fail-closed 拒绝）。 |
| `--bare` | | 本次调用把当前目录视为裸仓库（不写入 `core.bare`）；与 `init` 组合等价于 `init --bare`；未提供 `--work-tree`/`GIT_WORK_TREE` 时在变更前拒绝需要工作树的命令（`diff` 修订对比、`grep` 修订搜索、`reset --soft`、`apply`、`diff-index` 除外）。 |
| `--git-dir=<path>` / `--git-dir <path>` | | 使用 `<path>` 作为仓库存储目录。 |
| `--work-tree=<path>` / `--work-tree <path>` | | 使用 `<path>` 作为工作树（按 Git `setup.c` 优先级覆盖 `core.bare=true` 与全局 `--bare`）。 |
| `--attr-source=<tree-ish>` | | 从 `<tree-ish>`（含有限深度 tag 剥离）读取 `.gitattributes` / `.libra_attributes` 而非工作树；覆盖 `GIT_ATTR_SOURCE`。 |
| `--no-lazy-fetch` | | 本次调用禁用按需 promisor 惰性拉取缺失对象；与 `GIT_NO_LAZY_FETCH` 配套。 |
| `--no-replace-objects` | | 本次调用绕过 `refs/replace/*` 对象替换；与 `GIT_NO_REPLACE_OBJECTS` 和 `GIT_REPLACE_REF_BASE` 配套。 |
| `GIT_DIR` | env | 仓库存储目录；被 `--git-dir` 覆盖。 |
| `GIT_WORK_TREE` | env | 非空工作树根；被 `--work-tree` 覆盖，并覆盖 `core.bare=true` 与全局 `--bare`。 |
| `GIT_ATTR_SOURCE` | env | 默认属性来源 `<tree-ish>`；被 `--attr-source` 覆盖。 |
| `GIT_NO_LAZY_FETCH` | env | 设为真值（`1`/`true`/`yes`/`on`）时禁用 promisor 惰性拉取。 |
| `GIT_REFLOG_ACTION` | env | 覆盖 reflog 写者记录的动作前缀（如 `rebase`）。 |
| `LIBRA_TRACE` / `GIT_TRACE` | env | 启用 Git 兼容的 `trace: built-in:`（含 shell 引号参数与密钥/URL 脱敏）、`trace: run_command:`/`trace: exec:`、子进程环境继承及 `0o600` `O_NOFOLLOW` 文件落盘（`LIBRA_TRACE` 优先于 `GIT_TRACE`）。 |
| `alias.<name>` | config | 未匹配内置子命令时按 `-c`/local/global/system 配置（含只读 Git 布局 `[alias]` 回退）展开，支持 POSIX 风格引号；`!` 前缀 shell 别名在仓库根目录通过平台 shell 执行并设置 `GIT_PREFIX` 与透传退出码。 |
| `--no-pager` | | 禁用分页器（`less`） |
| `--color` | | 何时使用颜色（`auto`、`never`、`always`） |
| `--no-color` | | 禁用颜色；等价于 `--color=never` |
| `--quiet` | `-q` | 抑制 stdout |
| `--exit-code-on-warning` | | 出现警告时返回退出码 9 |
| `--progress` | | 控制进度输出（`json`、`text`、`none`、`auto`） |
| `--sync-data` | | 对对象及父目录执行 fsync；也可用 `LIBRA_SYNC_DATA=1`，会增加写入成本。 |
| `--offline` | | 只读本地对象存储，不从远端层拉取缺失对象。 |
| `--max-connections <N>` | | 远端连接/请求并发上限，默认 16；0 按 1 处理，也可用 `LIBRA_MAX_CONNECTIONS`。 |
| `--literal-pathspecs` | | 把 pathspec 当字面路径（不通配、不解析 `:(magic)`）。也可用 `GIT_LITERAL_PATHSPECS=1`。 |
| `--no-literal-pathspecs` | | 取消 `--literal-pathspecs` / `GIT_LITERAL_PATHSPECS`（后出现的标志生效）。 |

## 命令索引

### 仓库设置

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra init` | | 创建新的 Libra 仓库，带 SQLite 元数据、vault 签名和可选 Git 导入 | [init.md](init.md) |
| `libra clone` | | 克隆远程仓库，支持 vault 引导、浅克隆和单分支 | [clone.md](clone.md) |
| `libra config` | `cfg` | 管理仓库本地和用户全局配置，并用 vault 加密 secret | [config.md](config.md) |
| `libra completions` | | 从实时 CLI 生成 shell completion 脚本（`bash`/`zsh`/`fish`/`powershell`/`elvish`） | [completions.md](completions.md) |

### 暂存与工作树

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra add` | | 将工作树文件更改暂存到索引 | [add.md](add.md) |
| `libra checkout-index` | | 从暂存区（index）复制文件到工作树（`git checkout-index`） | [checkout-index.md](checkout-index.md) |
| `libra rm` | `remove`、`delete` | 从工作树和/或索引移除文件 | [rm.md](rm.md) |
| `libra mv` | | 移动或重命名文件、目录或符号链接 | [mv.md](mv.md) |
| `libra restore` | `unstage` | 恢复工作树文件，或从索引取消暂存 | [restore.md](restore.md) |
| `libra clean` | | 从工作树移除未跟踪文件（要求 `-n` 或 `-f`） | [clean.md](clean.md) |
| `libra stash` | | 用 push/pop/list/apply/drop 子命令保存和恢复临时更改 | [stash.md](stash.md) |
| `libra status` | `st` | 显示工作树、暂存区和上游跟踪状态 | [status.md](status.md) |
| `libra dirty` | | status 缓存的咨询式 dirty-set 标记（Libra 扩展） | [dirty.md](dirty.md) |
| `libra revision` | | first-parent chains 上的 revision ordinal index（Libra 扩展） | [revision.md](revision.md) |
| `libra commit-tree` | `git commit-tree` | 从 tree 创建 commit 对象（plumbing） | [commit-tree.md](commit-tree.md) |
| `libra auth` | | 按 host 作用域管理 HTTP token auth（Libra 扩展） | [auth.md](auth.md) |
| `libra service` | | 无头本地服务：notification bus + dirty-mark ingestion（Libra 扩展） | [service.md](service.md) |

### 提交与历史

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra commit` | `ci` | 将已暂存更改记录为新提交，支持可选 vault 签名和 conventional 格式 | [commit.md](commit.md) |
| `libra am` | | 应用 plain-text format-patch 邮件，支持 continue/skip/abort 恢复 | [am.md](am.md) |
| `libra format-patch` | | 生成可由 Git 消费的 plain 或 MIME mbox patch series | [format-patch.md](format-patch.md) |
| `libra log` | `hist`、`history` | 显示提交历史，支持图形、补丁、统计和自定义格式 | [log.md](log.md) |
| `libra logfile` | | 检查 tracing log-file 配置（路径、rotation、filter、size） | [logfile.md](logfile.md) |
| `libra shortlog` | `slog` | 按作者汇总可达提交 | [shortlog.md](shortlog.md) |
| `libra show` | | 显示提交、标签、树、blob 或 `REV:path` 内容 | [show.md](show.md) |
| `libra diff` | | 比较 HEAD、索引、工作树或两个 revisions 之间的差异 | [diff.md](diff.md) |
| `libra diff-tree` | | 比较两个 trees 或合并提交（`-c`/`--cc`、`--combined-all-paths`、`-z`、`-C`） | [diff-tree.md](diff-tree.md) |
| `libra diff-index` | | 比较一个 tree 与工作树（git diff-index） | [diff-index.md](diff-index.md) |
| `libra diff-files` | | 比较 index 与工作树（git diff-files） | [diff-files.md](diff-files.md) |
| `libra diff-pairs` | | 从 stdin 读取 NUL 分隔原始 diff 文件对并生成 diff 输出（git diff-pairs） | [diff-pairs.md](diff-pairs.md) |
| `libra fast-export` | | 把多 ref/range 历史、tag 与 notes 导出为 Git fast-import 流 | [fast-export.md](fast-export.md) |
| `libra fast-import` | | 原子发布 refs 地导入 quoted/inline/tag/notes fast-import 流 | [fast-import.md](fast-import.md) |
| `libra blame` | | 将文件每一行追溯到引入它的提交 | [blame.md](blame.md) |
| `libra describe` | `desc` | 找到最近的可达标签，并格式化为 `tag-N-g<abbrev>` | [describe.md](describe.md) |
| `libra name-rev` | | 为给定修订查找符号引用相对名称（`git name-rev`） | [name-rev.md](name-rev.md) |
| `libra range-diff` | | 对比两个提交范围（`git range-diff`） | [range-diff.md](range-diff.md) |
| `libra grep` | | 在已跟踪文件中搜索模式，支持正则、revision 和 index | [grep.md](grep.md) |
| `libra reflog` | | 查看、删除或检查引用变更日志是否存在 | [reflog.md](reflog.md) |
| `libra rev-list` | | 列出从 revision 可达的 commit objects | [rev-list.md](rev-list.md) |
| `libra rev-parse` | | 解析 revision names、缩写 refs 并打印仓库路径 | [rev-parse.md](rev-parse.md) |

### 分支与导航

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra branch` | `br` | 创建、删除、重命名、列出和检查分支 | [branch.md](branch.md) |
| `libra metadata` | | Branch/repo metadata key-value store（protect/archive/lineage foundation） | [metadata.md](metadata.md) |
| `libra tag` | | 创建、列出或删除轻量标签和附注标签 | [tag.md](tag.md) |
| `libra switch` | `sw` | 切换分支、创建新分支或分离 HEAD，并提供模糊建议 | [switch.md](switch.md) |
| `libra checkout` | | 分支兼容表面和显式 `--` 路径恢复别名；优先使用 `switch` / `restore` | [checkout.md](checkout.md) |
| `libra show-branch` | | 展示多个分支及其提交祖先矩阵（`git show-branch`） | [show-branch.md](show-branch.md) |

### 历史操作

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra reset` | | 移动 HEAD，并可选择重置索引或工作目录 | [reset.md](reset.md) |
| `libra merge` | | 将分支快进合并到当前分支 | [merge.md](merge.md) |
| `libra mergetool` | | 使用已配置的外部工具解决普通内容冲突 | [mergetool.md](mergetool.md) |
| `libra merge-file` | | 对三个文件做三路合并（git merge-file） | [merge-file.md](merge-file.md) |
| `libra fmt-merge-msg` | | 从 `FETCH_HEAD` 或 stdin 生成合并提交消息 | [fmt-merge-msg.md](fmt-merge-msg.md) |
| `libra merge-base` | | 查找两个提交的最佳共同祖先 | [merge-base.md](merge-base.md) |
| `libra merge-tree` | | 不触碰索引与工作树的纯内存三方合并（`git merge-tree`） | [merge-tree.md](merge-tree.md) |
| `libra rebase` | `rb` | 在另一个基底 tip 上重新应用提交，并支持冲突解决 | [rebase.md](rebase.md) |
| `libra cherry-pick` | `cp` | 将已有提交的更改应用到当前分支 | [cherry-pick.md](cherry-pick.md) |
| `libra revert` | | 创建新提交以撤销指定提交的更改 | [revert.md](revert.md) |
| `libra replace` | | 在读取时用另一个对象替换它（refs/replace） | [replace.md](replace.md) |
| `libra rerere` | | 复用已记录的冲突解决 | [rerere.md](rerere.md) |
| `libra bisect` | | 用二分搜索找到引入 bug 的提交；支持 `start` / `bad` / `good` / `reset` / `skip` / `log` / `run` / `view` | [bisect.md](bisect.md) |
| `libra bundle` | | 创建、校验、检查与 unbundle Git v2 bundle | [bundle.md](bundle.md) |

### 远程操作

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra remote` | | 管理远程仓库：添加、移除、重命名、检查 URL、清理陈旧 refs | [remote.md](remote.md) |
| `libra fetch` | | 从一个或所有 remotes 下载对象并更新 remote-tracking refs | [fetch.md](fetch.md) |
| `libra ls-remote` | | 不获取对象，列出远程仓库公布的 refs | [ls-remote.md](ls-remote.md) |
| `libra push` | | 将本地 commits 和对象发送到远端，集成 LFS | [push.md](push.md) |
| `libra pull` | | Fetch 并快进 merge 到当前分支 | [pull.md](pull.md) |
| `libra open` | | 在系统浏览器中打开仓库 remote URL | [open.md](open.md) |
| `libra lfs` | | 管理 Large File Storage：track、lock、unlock、列出 LFS 文件 | [lfs.md](lfs.md) |
| `libra credential` | | Vault-backed Git credential helper（fill/store/erase） | [credential.md](credential.md) |

### 云与存储

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra cloud` | | 通过 Cloudflare D1/R2 执行云备份和恢复操作 | [cloud.md](cloud.md) |
| `libra cache` | | 检查 tiered-storage / LRU cache 配置（type、threshold、budget） | [cache.md](cache.md) |
| `libra publish` | | 已移除。仓库备份请用 `libra cloud` | [publish.md](publish.md) |
| `libra worktree` | `wt` | 管理附加到仓库的多个工作树 | [worktree.md](worktree.md) |

### AI 与开发

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra code` | | 已移除。外部 agent 捕获请用 `libra agent` | [code.md](code.md) |
| `libra code-control` | | 已随 `libra code` 移除。请用 `libra agent` | [code-control.md](code-control.md) |
| `libra automation` | | 列出、运行和检查 AI automation rules | [automation.md](automation.md) |
| `libra usage` | | 已移除。用量统计只服务已拆除的开发 agent | [usage.md](usage.md) |
| `libra graph` | | 已移除。捕获图请用 `libra --json agent graph <session>` | [graph.md](graph.md) |
| `libra sandbox` | | 检查 AI sandbox diagnostics，包括 OS backend 可用性和 downgrade warnings | [sandbox.md](sandbox.md) |
| `libra agent` | | 管理外部 agent 捕获、checkpoints、hooks 和 RPC adapters | [agent.md](agent.md) |

### 底层与检查

| 命令 | 别名 | 说明 | 文档 |
|------|------|------|------|
| `libra apply` | | 检查 unified-diff patch 能否应用（`--check`） | [apply.md](apply.md) |
| `libra mailinfo` | | 从一封 email patch 提取 metadata、message body 和 patch 文本 | [mailinfo.md](mailinfo.md) |
| `libra cat-file` | | 按类型、大小或漂亮打印内容检查 Git objects 和 AI objects | [cat-file.md](cat-file.md) |
| `libra check-attr` | | 报告 pathnames 的 Git/Libra 属性（例如 `filter`、`diff`、`export-ignore`） | [check-attr.md](check-attr.md) |
| `libra check-mailmap` | | 通过 `.mailmap` 解析 `Name <email>` contacts | [check-mailmap.md](check-mailmap.md) |
| `libra check-ignore` | | 报告哪些 pathnames 被 Git/Libra ignore 规则排除 | [check-ignore.md](check-ignore.md) |
| `libra fsck` | | 校验 Libra 仓库中 objects、refs 和 index 的完整性 | [fsck.md](fsck.md) |
| `libra hash-object` | | 从文件或标准输入计算 Git-compatible blob object IDs | [hash-object.md](hash-object.md) |
| `libra write-tree` | | 把当前 index 写成一个 tree object | [write-tree.md](write-tree.md) |
| `libra mktree` | | 从 stdin 读取 `ls-tree` 格式条目构建树对象（`-z`、`--missing`、`--batch`） | [mktree.md](mktree.md) |
| `libra mktag` | | 对标签对象文本执行额外校验并写入对象库（`git mktag`） | [mktag.md](mktag.md) |
| `libra read-tree` | | 把一个 tree object 读入 index（仅 index） | [read-tree.md](read-tree.md) |
| `libra update-index` | | 直接修改 index（add/remove/cacheinfo） | [update-index.md](update-index.md) |
| `libra update-ref` | | 安全地更新、创建或删除引用、worktree 作用域伪引用及符号引用（支持 `--stdin`） | [update-ref.md](update-ref.md) |
| `libra verify-commit` | | 校验提交的 OpenPGP（GPG / 仓库 Vault）或 SSH 签名 | [verify-commit.md](verify-commit.md) |
| `libra verify-pack` | | 对照 pack archives 验证 pack index files | [verify-pack.md](verify-pack.md) |
| `libra count-objects` | | 清点松散对象及磁盘占用（`-v`、`-H`） | [count-objects.md](count-objects.md) |
| `libra show-ref` | | 列出本地 refs（branches、tags、HEAD）及其 object IDs | [show-ref.md](show-ref.md) |
| `libra symbolic-ref` | | 读取或更新 symbolic HEAD ref | [symbolic-ref.md](symbolic-ref.md) |
| `libra index-pack` | | 为现有 `.pack` archive 构建 `.idx` pack index 文件（隐藏） | [index-pack.md](index-pack.md) |
| `libra hooks` | | Claude Code / Codex hook 入口，保留旧 Gemini 入口（隐藏）；OpenCode 使用 `libra agent hooks opencode` | [hooks.md](hooks.md) |

## 不支持的 Git 邮件传输命令

| Git 命令 | Libra 状态 | 安全工作流 | 文档 |
|----------|------------|------------|------|
| `git send-email` | 没有 `libra send-email`；Libra 不执行 SMTP 投递 | 用 `libra format-patch` 生成，再用 stock Git 或其他 mailer 校验/发送 | [send-email.md](send-email.md) |
| `git fetch-pack` | 明确不支持（`LBR-CLI-001`，退出 129）；协议协商已内嵌 | 直接使用 [`libra fetch`](fetch.md) 或 [`libra clone`](clone.md) | [fetch.md](fetch.md) |
| `git prune` | 明确不支持顶层命令（`LBR-CLI-001`，退出 129） | 使用 [`libra gc`](gc.md) / [`libra repack`](repack.md) / [`libra maintenance`](maintenance.md)（`run --task gc`），或 `libra remote prune` / `worktree prune` / `notes prune` | [prune.md](prune.md) |

### 其它已注册命令

以下补齐当前 CLI 的命令索引；`media` 只在 `fastcdc` feature 构建中提供，隐藏 plumbing 入口不属于常规用户命令。

| 命令 | 可用范围 | 说明 | 文档 |
|---|---|---|---|
| `libra alternates` | 公开命令 | 管理借用对象的替代对象库 | [alternates.md](alternates.md) |
| `libra archive` | 公开命令 | 从指定 tree 创建归档 | [archive.md](archive.md) |
| `libra commit-graph` | 公开命令 | 写入与校验 Git `CGPH` v1 commit-graph 文件及 split 链 | [commit-graph.md](commit-graph.md) |
| `libra deps` | 公开命令 | 管理文件依赖图 | [deps.md](deps.md) |
| `libra file` | 公开命令 | 对象级操作与 payload 清除 | [file.md](file.md) |
| `libra for-each-ref` | 公开命令 | 按格式和筛选条件遍历引用 | [for-each-ref.md](for-each-ref.md) |
| `libra gc` | 公开命令 | 清理不可达对象并维护仓库 | [gc.md](gc.md) |
| `libra hydrate` | 公开命令 | 按需补齐工作区内容 | [hydrate.md](hydrate.md) |
| `libra investigate` | 公开命令 | 运行只读外部 agent 调查 | [investigate.md](investigate.md) |
| `libra layer` | 公开命令 | 管理不提交的本地工作区 overlay | [layer.md](layer.md) |
| `libra login` | 公开命令 | 通过浏览器授权登录 Libra host | [login.md](login.md) |
| `libra logout` | 公开命令 | 撤销并清除 Libra host 会话 | [logout.md](logout.md) |
| `libra ls-files` | 公开命令 | 列出 index 与工作区文件 | [ls-files.md](ls-files.md) |
| `libra ls-tree` | 公开命令 | 列出 tree 对象内容 | [ls-tree.md](ls-tree.md) |
| `libra maintenance` | 公开命令 | 运行仓库维护任务 | [maintenance.md](maintenance.md) |
| `libra media` | 仅 fastcdc feature | FastCDC LFS 媒体分块 | [media.md](media.md) |
| `libra mega2` | 公开命令 | 浏览 Mega2 远端仓库 | [mega2.md](mega2.md) |
| `libra notes` | 公开命令 | 管理提交附注 | [notes.md](notes.md) |
| `libra op` | 公开命令 | 查看与恢复命令级操作历史 | [op.md](op.md) |
| `libra pack-objects` | 隐藏 plumbing | 从 stdin 对象 ID 创建 pack | [pack-objects.md](pack-objects.md) |
| `libra pack-refs` | 公开命令 | 将松散引用原子打包至 `.libra/packed-refs` | [pack-refs.md](pack-refs.md) |
| `libra multi-pack-index` | 隐藏 plumbing | 写入多包索引（`objects/pack/multi-pack-index`） | [multi-pack-index.md](multi-pack-index.md) |
| `libra repack` | 公开命令 | 把仓库对象组合成 pack | [repack.md](repack.md) |
| `libra review` | 公开命令 | 运行只读外部 agent 代码评审 | [review.md](review.md) |
| `libra sparse-checkout` | 公开命令 | 按 cone/non-cone 规则将工作树裁剪为已跟踪文件子集 | [sparse-checkout.md](sparse-checkout.md) |
| `libra sparse-view` | 公开命令 | 管理只读稀疏视图筛选器 | [sparse-view.md](sparse-view.md) |
| `libra submodule` | 公开命令 | 初始化、更新与管理嵌套子模块仓库 | [submodule.md](submodule.md) |
| `libra upgrade` | 公开命令 | 检查签名稳定通道并更新安装 | [upgrade.md](upgrade.md) |
| `libra whoami` | 公开命令 | 查询当前 Libra host 会话身份 | [whoami.md](whoami.md) |

## 移除 `libra memory` 后的升级说明

`libra memory` 及其六个子命令（`status`、`list`、`show`、`recall`、`search`、`rebuild`）已移除。
请从脚本中删除相关调用和对四个已停用错误码（`LBR-MEMORY-001` 至 `LBR-MEMORY-004`）的处理逻辑。
Git 历史和代理记录仍可访问。

现有 SQLite 仓库会保留迁移记录（`2026092901_memory_core` 和 `2026092902_memory_path_search`）
以及已有的 Memory 派生表。导出或迁移到 Redb 时会跳过五张投影表
（`memory_episode`、`memory_episode_evidence`、`memory_projection_state`、
`memory_episode_path`、`memory_episode_search_doc`）以及可选的 `memory_episode_fts*` 索引及其影子表。

## 结构化输出信封

所有支持 `--json` / `--machine` 的命令都会返回一致的 JSON 信封：

```json
{
  "ok": true,
  "command": "<command-name>",
  "data": { ... }
}
```

出错时：

```json
{
  "ok": false,
  "command": "<command-name>",
  "error": {
    "code": "LBR-XXX-NNN",
    "message": "Human-readable error description",
    "hint": "Suggested fix or next step"
  }
}
```

## 错误码命名空间

| 前缀 | 领域 |
|------|------|
| `LBR-REPO-*` | 仓库状态错误（不是仓库、对象损坏、引用缺失） |
| `LBR-CLI-*` | CLI 参数校验错误（无效标志、缺少必需参数） |
| `LBR-NET-*` | 网络和传输错误（超时、DNS、协议失败） |
| `LBR-AUTH-*` | 认证、授权与凭据错误 |
| `LBR-FS-*` | 文件系统错误（权限拒绝、磁盘已满、路径编码） |
| `LBR-IDX-*` | 索引/暂存区错误（索引损坏、锁竞争） |
| `LBR-OBJ-*` | 对象存储错误（对象缺失、哈希不匹配） |
| `LBR-VAULT-*` | Vault 和加密错误（解封失败、密钥生成） |

## 设计理念

Libra 的命令行接口基于以下原则设计：

1. **在合理处保持 Git 兼容** — 大多数命令复用 Git 的标志名和行为，让既有肌肉记忆可以直接迁移。
2. **结构化输出是一等能力** — `--json` 和 `--machine` 是全局标志，并且随着每个命令表面现代化逐步启用结构化输出。各命令页面会记录当前稳定的机器可读契约。
3. **SQLite 优先于扁平文件** — Refs、config 和 metadata 存储在 SQLite 中，以获得事务一致性和原子更新。
4. **默认安全** — 开箱提供 vault-backed secret encryption 与预置的仓库 PGP 密钥（提交签名按需通过 `-S`/`--gpg-sign`、`commit.gpgSign=true` 或 `vault.signing=true` 开启，与 Git 默认不签名对齐）。
5. **显式优先于隐式** — `clean` 等命令要求 `-f` 或 `-n`；`status --exit-code` 是显式 opt-in，而不是 Git 中含糊的退出码行为。
6. **可操作的错误** — 每个错误都包含稳定代码（`LBR-*`）、人类可读消息和解决提示。
7. **AI 原生开发** — 外部 Agent 捕获（`libra agent`）把 Claude/Codex/OpenCode 会话观测为版本化 checkpoint；只读 `review` / `investigate` 运行受监督的 agent（`libra code` Web UI 已于 0.23.0 移除）。
8. **云原生存储** — 内置分层存储（S3/R2）和云备份（D1/R2），服务分布式 monorepo 工作流。
