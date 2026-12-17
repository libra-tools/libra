# `libra config`

`libra config` 管理存储在 SQLite-backed `config_kv` 中的仓库本地和用户全局配置，包括由 vault 支撑的 secrets 和密钥管理。

**别名：** `cfg`

## 概要

```
libra config <subcommand> [options]
libra config set [--global | --system | --worktree] [--add | --append] [--all] [--value <pattern>] [--fixed-value] [--encrypt] [--plaintext] [--stdin] <key> [<value>]
libra config get [--global | --system | --worktree] [--all] [--reveal] [--regexp] [--value <pattern>] [--fixed-value] [--show-origin] [--show-scope] [-d <default>] <key>
libra config list [--global | --system | --worktree] [--name-only] [--show-origin] [--show-scope] [--vault] [--ssh-keys] [--gpg-keys]
libra config unset [--global | --system | --worktree] [--all] [--value <pattern>] [--fixed-value] <key>
libra config rename-section [--global | --system | --worktree] <old> <new>
libra config remove-section [--global | --system | --worktree] <name>
libra config import [--global]
libra config path [--global | --system | --worktree]
libra config generate-ssh-key --remote <name>
libra config generate-gpg-key [--name <name>] [--email <email>] [--usage <usage>]
libra config import-gpg-key [--list] [--key <fpr>] [--file <path>] [--passphrase-file <path>] [--replace]
libra config export-gpg-key [--fingerprint] [--out <path>]
libra config remove-gpg-key [--force]
```

也支持 Git 兼容的标志风格（从帮助中隐藏）：

```
libra config [--get | --get-all | --unset | --unset-all | -l | --add | --import | --get-regexp | --show-origin] [--local | --global | --system | --worktree] [-z | --null] [--type <t> | --bool | --int | --path] [key] [value] [-d <default>]
libra config --remove-section <name>
libra config --rename-section <old-name> <new-name>
```

## 说明

`libra config` 跨四个 scope 读写配置值：**worktree**（仅当前工作树，存储在该工作树 gitdir 的 `config-worktree/` 下；优先级最高，且各 linked worktree 相互独立）、**local**（仓库级，存储在 `.libra/libra.db`）、**global**（用户级，存储在 `<XDG_CONFIG_HOME 或 ~/.config>/libra/config.db`；既有的 legacy `~/.libra/config.db` 会在首次使用时自动复制过去，并原样保留为备份）和 **system**（机器级，存储在 `/etc/libra/config.db`；级联优先级最低，仅纯配置——无 vault）。各数据库都使用 SQLite 和 `config_kv` 表。

不同于 Git 的明文 INI 文件或 jj 的 TOML 文件，Libra 将配置存储在事务型数据库中，并集成 vault 加密。敏感值（API keys、tokens、SSH 私钥）会使用 AES-256-GCM 自动静态加密。

该命令支持两种调用风格：

1. **子命令风格**（推荐）：`libra config set key value`、`libra config get key`
2. **Git 兼容标志风格**（隐藏）：`libra config --get key`、`libra config key value`

使用 `get` 读取值时，Libra 会按优先级 worktree → local → global → system 级联查找。`list without a scope prints every scope in insertion order`：按 system → global → local → worktree 输出并保留重复 key。第一个匹配项胜出；system 库不可读时会被跳过。

### `core.objectformat` 在 init 时固定

仓库创建后，本地 scope 写操作不能再改 `core.objectformat`（ADR-B3-01）。
所有变更拼写一律以 `LBR-CLI-002`（exit 129）拒绝：`set`、裸位置赋值、
`--add`、`--unset`、`--unset-all`、`--remove-section core`、涉及 `core` 的
`--rename-section`，以及导入的 Git config 含该键时的 `import`（变量名大小写
不敏感，例如 `core.ObjectFormat`）。`import` 的拒绝是原子的——该次导入的其他
键也不会落地。

要用不同格式请重建仓库：`libra init --object-format <sha1|sha256>`
（`blake3` 稍后开门）。`init` / `reinit` 仍经数据库层写入该键；本护栏只卡住
`config` 命令表面。**global** 或 **system** scope 下的 `core.objectformat` 行
不被仓库命令消费，也不受本护栏影响。

### 以连字符开头的值

`<key>` 之后接受以 `-` 开头的值。一旦给出 `<key>`，紧随其后的以 `-` 开头的值（例如 `-trailing-space`、`--no-ff`、`-n`、`--stat`、`-refname`、`--log=3`、`---weird` 等）会按字面值直接接受，包括与顶层选项同名的 token（如 `--get`、`--json=compact`、`--global`）；选项仅在 `<key>` 之前被识别（顶层位置参数模式与 `libra config set <key> <value>` 均适用），唯独在裸 key 之后传入 `-d` / `--default`（含 `--default=<val>` 与 `-d<val>`）时仍保留为默认值选项。传统的 `--` 分隔写法（`libra config <key> -- <value>`）继续保留兼容，但不再必需。

### 裸读 `libra config <key>`

只给一个位置参数、不给值时是**读取**，与 `git config <key>` 一致，且普通裸 key 读取支持 `--default` 默认值回退：把已存储的值写 stdout 并以 0 退出；多值 key 返回**最后一个**值；级联顺序与 `get` 完全相同（worktree → local → global → system）；加密值渲染为 `<REDACTED>`（要明文用 `config get --reveal`）。提供 `--default <val>` / `-d <val>`（放在 `<key>` 前后均可）时，缺失 key 回退到 `<val>`（包含空串 `--default ""`），遵循 `--type` / `-z` / `--json` / `--machine` / `--file`，并在回退时以 `command line:`（`--show-origin`）与 `command`（`--show-scope`）标记来源；仓库外执行裸 key 默认值读取会自动跳过 local scope、无需本地仓库，且归类为只读操作（`MutationClass::ReadOnly`）。未提供 `--default` 且 key 未设置时以 **exit 1** + `LBR-CLI-002` 失败。`-z`/`--null` 与 `get` 上的行为一致：值以 NUL 而非换行结尾。

**与 Git 的有意差异**：对**受保护 key**——即 Libra 判定为机密的 key（`vault.env.*`、`auth.token.*`、`*.privkey`，或末段包含 `secret`、`token`、`password`、`credential`、`apikey`、`accesskey`、`privatekey`、`secretkey`）——裸读形式保留 Libra 的交互式安全赋值路径：它会**无回显地提示输入新值**，而不是打印已存储的值（与 `--default` 组合时同样拒绝提示或写入）。没有终端时报 `missing value for protected key '<key>' (non-interactive environment)` 并以 2 退出。要读取受保护 key 请用 `libra config get <key>`，它返回 `<REDACTED>`。该差异已登记在 `COMPATIBILITY.md`。

### 单次调用 `-c <key>=<value>` 语法与位置

Libra 支持 Git 风格的根选项 `-c <key>=<value>`（支持分离形式 `-c key=value` 与拼接形式 `-ckey=value`，可重复），**仅在子命令之前识别**：

```bash
libra -c <section>[.<subsection>].<variable>=<value> <command> [args...]
```

- **位置、预扫描边界与局部 `-c` 兼容**：根 `-c` 不是 `global` 选项；子命令之后的 `-c` 保持该子命令自身的局部语义（`diff-tree -c`、`grep -c`、`shortlog -c`、`ls-files -c`、`commit -c`、`branch -c`），无局部 `-c` 的子命令（如 `libra status -c ...`）以 `LBR-CLI-002`（exit 129）拒绝。前置 `-c`（分离、拼接、重复形式）与顶层 `--` 之后的预解析 argv 重写（`log -1`、`reflog -1`、`format-patch -1`、`index-pack --progress`、`reset -- <path>`、`show -- <path>`、裸 `stash`）、`status` 参数规范化、telemetry 命令名提取、错误分类、`log` 的选项顺序与冲突规则，以及 legacy `config` 的连字符开头位置值均保持准确识别。启动错误与 tracing 的输出模式扫描（`OutputConfig::resolve_from_argv`）直接在原始 `OsString` token 序列上运行，确保 `-c --machine`、`-c --json`、`-c--machine` 或非 UTF-8 操作数既不会误触发也不会吞掉外部的 `--json`/`--machine`，且子命令局部 `-c` 不会吞掉后续输出旗标。
- **桌面 `libra ui` 前置拒绝（`CO-31`）**：桌面 `libra ui` 不支持根 `-c` 覆盖。无论通过二进制主线程入口还是库 dispatcher，带根 `-c` 的 `ui` 均在进入 GUI 启动分支前以 `LBR-CLI-002`（exit 129）和不含操作数值的固定提示拒绝；独立的 `--json` 仍控制错误输出格式。不带 `-c` 的 `libra ui` 与 `libra ui --help` 行为保持不变。
- **token 与 value 边界（`-c <key>[=<value>]`）**：`-c <key>=<value>` 仅在**第一个 `=`** 处切分；value 可为空串（`-c key=`，在严格标量读取中按 present-empty 保留且不回退到持久作用域）、可包含后续 `=`，也可按字面以 `-` 开头（如 `-c core.flag=-v`，不会被当作选项）。自 Wave AG（`LSD-07` / `#950`）起，无值／仅键名形式 `-c <key>`（以及 `--file`、SQLite 与 Redb 存储中的无值配置键）也按 Git 语义受支持（布尔读取视作隐式 `true`，要求字符串的键如 `log.excludeDecoration` 按缺失值诊断处理）。缺少参数（`libra -c`）、非 UTF-8 参数以及未声明的长别名（`--c`、`--config`）继续通过既有 `OsString`/CLI 错误路径干净拒绝（`LBR-CLI-002`，exit 129）。
- **key 语法与身份**：`<section>` 与 `<variable>` 必须非空，以 ASCII 字母（`A-Z`/`a-z`）开头，后续仅允许 ASCII 字母、数字或 `-`（拒绝下划线、其他标点、空白/控制字符与非 ASCII 字符），两者均按 ASCII 大小写不敏感比较。可选的 `<subsection>` 必须非空，可包含点号与非 ASCII 字符，但不得包含控制字符，按原样保留且大小写敏感。同一 key 身份重复出现时，最后一次生效。
- **受保护／保留键与无值诊断（`CO-14`/`CO-27`/`CO-28`/`CO-15`，Wave AH `GIC-02` 更新）**：受保护与保留键——`core.objectformat`（`libra init` 时固定）、`upgrade.*`（由 `libra config --global` 与 `libra upgrade` 管理）、`auth.token.*`（由 `libra auth` 管理）、vault 类键（`vault.env.*`、`*.privkey`、`vault.unsealkey`、`vault.roottoken*`、`vault.gpg.seckey_enc`）、`core.askpass`，以及通用敏感变量名（`secret`、`token`、`password`、`credential`、`privatekey`、`accesskey`、`apikey`、`secretkey`，保留既有 `pubkey`/`publickey` 豁免）——在别名展开、clap 解析、通用 key 语法校验以及任何持久配置/仓库文件打开之前即于原始 argv 上完成分类，并以规范 key 的固定错误文案 `LBR-CLI-002`（exit 129）拒绝，在 human stderr、`--json`、`--machine`、warning 与 `LIBRA_LOG` tracing 中均绝不泄露 value。自 Wave AH（`GIC-02` / `#557`）起，有界 `-c include.path=<file>` 与 `-c includeIf.{onbranch,gitdir,gitdir/i}:<cond>.path=<file>`（最大深度 10、循环检测、1 MiB 文件上限）已在共享级联与 `init` 重新初始化路径中求值，畸形被包含配置在写入仓库前即 fail-closed。普通非保护键沿用既有诊断行为（包括 history 配置、`config --type` 与非严格读取器对非法明文值的回显）；请勿通过普通键的 `-c` 传递机密值，因为命令行参数会留在 shell 历史与进程列表中。
- **调用级作用域、可撤销 worker 租约与共享读取器（`CO-13`/`CO-20`/`CO-34`/`CO-02`/`CO-30`/`CO-10`/`CO-32`/`CO-33`/`CO-35`/`CO-11`/`CO-03`/`CO-12`）**：解析后的覆盖快照通过严格 Tokio task-local 可撤销租约（`CliConfigOverrideLease`，无进程全局 fallback）绑定到单次 CLI 调用。未绑定的直接库读取器、锁前 capture/upgrade/MCP worker 与未显式传播的 spawned task/线程不会看到其他调用的覆盖；获准的 `tokio::spawn`、`spawn_blocking` 和 `std::thread` worker 必须显式捕获并重绑该租约。在正常返回、报错、help 早退、panic 或 future 取消时租约立即原子撤销，后续读取返回 `None`，等待中的 worker 执行受控退出，保证取消前已复制的字符串不会被输出或持久化。
  - **严格标量级联（`CO-02`）**：`read_cascaded_config_value_strict` 遵守同名最后覆盖优先、保留 present-empty 不回退、不解密被遮蔽的持久密文、未命中逐字委托原级联——覆盖 `init.defaultBranch`（显式 `init -b` 仍优先）、`merge.log`、`status.branch`（仅 short 格式，`--porcelain` 保持既有例外）、`core.quotePath`、`pull.rebase`（`branch.<name>.rebase` 与 CLI 选项仍优先）及 `diff.srcPrefix`/`diff.dstPrefix`。
  - **`switch` 直接读取器（`CO-30`）**：`libra -c checkout.defaultRemote=<remote> switch <branch>` 与 `libra -c checkout.guess=<bool> switch <branch>` 生效并遵守最后覆盖优先（显式 `--no-guess`/`--guess` 仍优先；present-empty `-c checkout.defaultRemote=` 遮蔽持久远端并以歧义退出 128；畸形 `checkout.guess` 保持既有非法配置错误；覆盖不持久化）。普通 `libra checkout <branch>` 未接入远端跟踪猜测，请改用 `libra switch --track <remote>/<branch>`。
  - **非严格、`core.fileMode` 与解密标量（`CO-10`/`CO-32`/`CO-33`/`CO-35`）**：`read_cascaded_config_value`（含 `commit.verbose` 与保持 `GIT_AUTHOR_*`/`GIT_COMMITTER_*` 环境变量优先级的用户身份）与 `read_cascaded_config_value_decrypted` 裁剪空白并在空串／纯空白覆盖时回退到持久作用域；非空解密覆盖不访问 vault。`core_file_mode()` 作为单一共享 helper 覆盖 `add`、`status`（前台校验、全量扫描与 `--check-dirty` 缓存）、`diff`、`commit`（`-a` 与 pathspec）、`stash`（整树与 pathspec `push`）以及 `update-index`：`core.fileMode` 与 `core.filemode` 两种拼写等价，无覆盖时保持平台默认值（Unix `true`、其它平台 `false`），显式 `--chmod`/`--cacheinfo` 仍优先，非法布尔值 fail-closed。
  - **fresh 读取器与路径缓存（`CO-11`）**：`read_cascaded_config_value_fresh_conn` 与 `optional_cascaded_config_path`（`core.excludesFile`）应用非空覆盖、空值回退、保持本地 `Unusable` 隔离（本地损坏时不回退 global）、在 sync worker 线程显式重绑可撤销租约，并在存在活跃覆盖时旁路 `CONFIG_PATH_CACHE` 读写，避免预热缓存遮蔽覆盖或污染后续无覆盖调用。
  - **内部聚合读取器（`CO-03`/`CO-12`）**：`read_cascaded_config_keys_by_prefix_strict`（`mergetool.*`）保持整个 prefix 的 ASCII 大小写不敏感匹配与原始键 `BTreeSet` 去重，使 `libra mergetool` 对未知覆盖键 fail-closed 并可直接使用受支持的 `merge.tool` / `mergetool.<tool>.cmd` 覆盖且不持久化；`read_cascaded_subsection_values_strict`（`merge.<driver>.driver`）按区分大小写（含点号）的 subsection 取最后覆盖、保留 present-empty、在解密前过滤被遮蔽的持久行，并驱动 `libra merge` 自定义 merge driver。
- **`libra config` 精确读取、`--default`、来源显示与不支持组合拒绝（`CO-01`/`CO-08`/`CO-09`）**：未指定显式作用域的精确级联读取（`config get`、隐藏 `config --get`、普通裸读 `config <key>` 及普通裸读 `config --default <val> <key>`）按 `command → worktree → local → global → system` 优先级查找（同名最后覆盖生效；present-empty `-c key=` 算命中且不触发 `--default`；`--type`/`--bool`/`--int`/`--path` 类型规范化一致生效）。显式 `--local`/`--global`/`--system`/`--worktree` 不混入 command 作用域；合法 `config set` 仅写目标持久作用域，绝不持久化 `-c` 覆盖。`--show-origin` 输出 `command line:`、`--show-scope` 输出 `command`，`--json`/`--machine` 报告 `"origin": "command line:"`、`"scope": "command"`、`"default_applied": false`。将任意根 `-c` 与 `config get --all`/`--get-all`、`--get-regexp`/`get --regexp`、`config list`/`--list`/`-l`、带 `value-pattern` 的精确 `config get` 或 `config --file` 组合时，均在访问配置库、文件、提示或写入之前以 `LBR-CLI-002`（exit 129）拒绝——即使同时指定了显式作用域也同样拒绝（请改用持久作用域或去掉 `-c`）。带普通 `-c` 时的裸受保护键加 `--default` 仍以 `LBR-CLI-002` 拒绝，不提示、不写入。
- **Wave AH `-c` 读取器收口（`GIC-02` / `#557` 与 `CSN-04` / `#762`）**：`DEFER-CFG-02` 已闭环（`-c` 在 `config --get-all`、`--get-regexp`、`--list` 中按级联生效）；`trailer.*`、`diff.indentHeuristic`（默认 `true`）、`core.quotePath`（`diff`/`show`/`blame`）、`repack.writeBitmaps`、`status.displayCommentPrefix`、`core.logAllRefUpdates`（`branch --create-reflog`）、`advice.amWorkDir`/`advice.mergeConflict`、`transfer.hideRefs` 与 `i18n.commitEncoding`/`i18n.logOutputEncoding` 均已接入 SQLite/Redb 共享 `-c` 级联。其余窄范围键（`core.editor`、`diff.external`、普通 `checkout` 远端猜测）继续优先使用环境变量、持久配置或显式 CLI 参数。

## 配置 schema 兼容性

GlobalConfig 与 SystemConfig 使用独立的配置 ledger `configuration_schema_versions`。当前 manifest 已知的 Repository-only receipt（包括 `2026090801`）不会使配置库被误判为 future。未知或名称不匹配的 receipt、真正的配置 future schema 仍不受支持；remote/cloud 命令需要该作用域时，以 `LBR-CONFIG-001` fail-closed。

显式的 global/system 配置修改会把 configuration-owned legacy-reader barrier 与配置数据放在同一个事务内。该标记是 legacy ledger 中的保留 receipt，使固定旧版 `0.22.16` 等旧 binary 在写入前拒绝此库；本 build 只有在精确匹配标记且存在有效 configuration base receipt 时才承认它。事务失败时，标记和本次配置修改一起回滚，原有 legacy receipt 不会被覆盖或删除。

scoped get/list、默认值级联与 remote preflight 不写入 barrier；配置级联以只读方式查询，不创建缺失的库。此兼容性迁移只能前滚，旧 binary 必须升级；禁止通过删除 receipt 或手工编辑 SQLite 强行降级。识别受支持的 Repository receipt 不等于允许自动 repair；本版本对未知／不支持的状态仅提供升级路径。

全局路径为 `LIBRA_CONFIG_GLOBAL_DB` 或 XDG 配置目录（`$XDG_CONFIG_HOME/libra/config.db`，默认 `<home>/.config/libra/config.db`，各平台一致）；当只存在 legacy `<home>/.libra/config.db` 时，它仍是活动文件，因此读写不会分裂到两个库；第一条真正读写 global 配置的命令会把它一次性复制到 XDG 路径（见 [legacy global 库的首次使用自动迁移](#legacy-global-库的首次使用自动迁移)）。`LIBRA_CONFIG_GLOBAL_DB` 是逐字覆写，同时禁用 XDG 默认、legacy 回退与自动迁移。系统路径为 `LIBRA_CONFIG_SYSTEM_DB` 或 `/etc/libra/config.db`。完整的进程环境／repo-local 存储配置可以证明无需 GlobalConfig，但不能绕过 remote/cloud 对 SystemConfig 默认值的兼容性检查。只有在明确需要本地对象访问时才使用 `--offline` 或 `LIBRA_READ_POLICY=offline|local`，不能借此绕过远端同步安全检查。

## legacy global 库的首次使用自动迁移

XDG 布局之前的版本把用户级配置存放在 `<home>/.libra/config.db`。当该文件存在
而 `<XDG_CONFIG_HOME 或 ~/.config>/libra/config.db` 不存在时，第一条真正读写
global 配置的命令会执行一次性迁移：

1. 创建配置目录（Unix 下 `0700`），并用 `.config.db.migrate.lock` 咨询锁串行化，
   并发命令最多只迁移一次；
2. 以**只读**方式打开 legacy 文件，用 SQLite 的 `VACUUM INTO` 复制到目标目录下的
   `config.db.migrate.<pid>.<nonce>.tmp` —— 这是合并了 WAL 内容的一致性快照；
3. 快照必须通过 `PRAGMA integrity_check`，且迁移 receipt 与 `config_kv` 行数
   与 legacy 完全一致；
4. 通过同目录 `rename` 原子发布，Unix 下再收紧为 `0600`。

本次迁移不涉及 schema 变更：副本原样携带 legacy 的
`configuration_schema_versions` receipt。

legacy 文件永远不会被重命名、修改或删除 —— 它作为降级备份保留。新路径出现后
Libra 不再读取它；当你不再需要运行旧版本时可以自行删除。`libra config path` 与
`libra config doctor --global-schema` 是诊断命令：它们报告 `migration_pending`，
但自身从不执行迁移。

验证结果：

```bash
libra --json config path --global
# "path": "/home/user/.config/libra/config.db", "source": "home",
# "migration_pending": false, "legacy_exists": true
```

当迁移无法进行（例如配置目录不可写，或 legacy 文件不是 Libra 配置库）时，
legacy 库继续生效：

- **读**照常返回，并打印一条 `warning:`，说明目标路径、失败原因以及
  `LIBRA_CONFIG_GLOBAL_DB` 兜底方案；
- **写** fail-closed 并返回 `LBR-IO-002`，而不是写入一个即将被取代的库。

### 全域 vault 密钥随之迁移

加密 `vault.*` 与 `auth.token.*` 值的全域 unseal key（AES-256-GCM）与它保护的
库同域，位于 `<XDG_CONFIG_HOME 或 ~/.config>/libra/vault-unseal-key`
（文件 `0600`，父目录 `0700`）。XDG 之前的 `~/.libra/vault-unseal-key` 会在首次
使用时复制过去，旧文件原样保留为备份；密钥内容不变，因此迁移前加密的值迁移后
仍可解密。

密钥绝不会为了绕过问题而轮换：

- 两份文件内容**不同**时 fail-closed 并列出两个路径 —— 任选其一都会让用另一把
  密钥加密的值永久不可读；
- 密钥文件不可读或格式非法是错误，而不是生成新密钥的理由。

per-repo 密钥（`~/.libra/vault-keys/<repo-id>`）与 vault 临时目录
（`~/.libra/tmp`）属于仓库状态而非用户配置，保持留在 Libra home。

降级到 XDG 布局之前的版本时，请先把迁移后的库与密钥复制回旧路径（幂等，legacy 文件仍在）：

```bash
cp "${XDG_CONFIG_HOME:-$HOME/.config}/libra/config.db" ~/.libra/config.db
cp "${XDG_CONFIG_HOME:-$HOME/.config}/libra/vault-unseal-key" ~/.libra/vault-unseal-key
```

## 只读 global schema doctor

使用 `libra config doctor --global-schema`，或
`libra --json config doctor --global-schema`，只检查全局 schema 元数据。
路径为解析后的 global 配置路径（env 覆写、XDG 默认或 legacy 回退）；无需仓库，不读取配置值、
vault、System/Repository DB，不运行迁移、写 barrier、创建备份或触发自动升级／恢复。
缺失目标保持缺失。冗余 `--global` 可用；`--local`、`--system` 和值／操作参数拒绝。
成对的 `--repair --confirm` 选择下方独立写入流程；单独使用其中任意选项均失败。

JSON envelope 的 `data.report_version=1`；human 与 JSON 使用同一报告，包含
`scope`、`role`、`path_source`、configured/canonical path、`exists`、`size_bytes`、
UTC `modified_at_utc`、`legacy_path`、`legacy_exists`、`migration_pending` 和
`configuration`／`legacy` ledger。`path_source` 取值为 `LIBRA_CONFIG_GLOBAL_DB`
（env 覆写）、`xdg`（绝对 `XDG_CONFIG_HOME`）、`home`（`<home>/.config/libra` 默认）或
`legacy`（旧的 `<home>/.libra/config.db` 仍在使用；此时 `migration_pending` 为 true，
`legacy_path`／`legacy_exists` 描述回退文件）。doctor 是诊断命令：它报告待迁移状态，
但自身从不执行迁移。迁移完成后，只要备份文件还在磁盘上，`legacy_exists` 仍为 true，
hints 会说明它只是一份未被读取的备份。
每个 ledger 提供 `observed_version`、`latest_version`、`readable`、`verified_name`；
版本使用字符串，避免 `i64::MAX` 的 JSON 数值精度丢失。null 表示缺失或不可用，
不表示健康。仅显示通过 manifest 校验的 receipt 名称，不输出任意 receipt 文本或配置值。

`classification` 包括 `absent`、`compatible`、`upgrade_required`、
`unsupported_future`、`unsupported_receipt`、`unreadable`、`changed_during_inspection`。
成功完成诊断仍以 0 退出，包括不支持的库；自动化必须检查 classification，不能仅看退出码。
`issue` 只报告已证明不支持的 ledger/version；非法参数仍使用现有 CLI usage error。
`producer_disposition` 区分已登记但未归因的 Repository receipt、合法配置 barrier 与未知来源。
当前 manifest 将 `2026090801` 识别为 `operation_v2_branch_convergence`，但 receipt 或 mtime
不能证明历史 writer PID/binary。**默认只读 doctor 的 `repair_eligible` 始终为 `false`**。
不支持状态应升级到 producer-compatible build；禁止手工编辑 SQLite receipt，
doctor 也不是 remote-sync bypass。

使用标准 SQLite 只读 snapshot，不能以 `immutable` 跳过 live DB 的锁和变化检测。
WAL-mode 缺失正常 WAL/SHM 文件时，保守报告 `unreadable`，不打开 SQLite 来创建这些文件。
不要手工创建 sidecar；可在所属应用正常维护这些文件时重试，或诊断另行取得的 SQLite-consistent snapshot。
稳定目标的主 DB/WAL 内容及 mtime 不变；前后检查文件 identity、size、mtime，发现变化时报告
`changed_during_inspection`。检查并非文件系统锁，外部 rotation 可能与它竞态，SQLite 协调文件可能变化；
OS access time 与 SHM 协调状态不保证恒定。即使检查通过也不提供 repair 权限。

## 显式确认的 legacy global schema repair

需要 Libra v0.22.26 或更新版本；v0.22.25 仅提供只读 doctor。

修复与默认只读 doctor 分离，必须显式请求：

```sh
libra --json config doctor --global-schema
libra --json config doctor --global-schema --repair --confirm /absolute/canonical/path/config.db
```

请使用自己报告中的精确 `canonical_path`，不要复制示例路径。确认值必须是逐字节匹配的
绝对规范路径；配置路径中的符号链接／非规范部分、值操作参数及其他 scope 均拒绝。
不运行 Repository preflight、System DB 读取或自动升级。

当前只注册 **v0.22.19 Linux amd64 producer-format cohort**，并非出现 `2026090801`
就能修复。source revision 为 `b94bfe12f2ec2f039b88ddb5c6f8871787d60f17`，producer binary
SHA-256 为 `03447eb983178433425b5afffba351edae4044e7ded5b9e35c956dddb2bb68a6`。
完整 293 个 schema objects（含 SQLite 内部结构）、60 个原始 receipts 和运行时 manifest
都必须通过检查。Repository 数据／存储位置、未知表／trigger／receipt、被改动的 bootstrap
metadata 均不合资格。格式 attestation **不能归因某个真实文件的历史 writer/PID**；未知状态
仍须使用 producer-compatible binary，禁止改 receipt 来伪造匹配。

写入修复目前仅支持 **Unix** 的已验证本地文件系统：Linux ext-family、XFS、Btrfs、tmpfs、
overlayfs，以及 macOS APFS/HFS。Windows、其他／未知文件系统、网络文件系统在任何 repair
副作用之前拒绝。文件及直接父目录须属于当前 effective uid，且不可 group/world-writable；
文件只能有一个 hard link。不安全祖先和 SQLite sidecar 拒绝。私有固定锁
`config.db.schema-repair.lock` 串行化 repair，结束后保留，不自动删除。
这些措施无法抵抗同 uid/root 恶意进程；修复前应停止其他 writer、文件替换和 rotation 工具，
发现替换或并发提交时终止。

先由 SQLite `VACUUM INTO` 在不持有源库写事务的情况下建立一致逻辑备份，flush 后重新只读
打开，检查完整性与格式。目标旁的私有 `.libra-config-repair-<random>/`（0700）保留
`backup.sqlite`（0600）和 `recovery.json`。应用不枚举／解密配置值，由 SQLite 复制其逻辑
内容；备份属于敏感数据。失败或中断的副本保留为 **unverified**，不会自动删除或复用。

备份验证后才取得 SQLite 写锁，重新核对 manifest、attestation 和文件 identity；连接内 TEMP
nonce 配合 `data_version` 拒绝连接替换或其他进程的提交。一个事务初始化
`configuration_schema_versions`，并向 legacy ledger 追加配置拥有的
`configuration_legacy_reader_barrier`。原 receipts、配置行、加密标记及 sequence 高水位均保留；
不运行 Repository migration，不改变 journal mode，不显式 checkpoint。旧版 Repository-only
binary 必须在写入前拒绝 barrier；后续应使用兼容的新 binary，没有自动降级。

成功 JSON 为 `data.action="repair"`、`report_version=1`、`outcome="repaired"`、
`backup_path`、`backup_verified=true`、`committed=true` 及已注册格式／source hashes。
已经保护的配置返回 `outcome="already_protected"`，不创建备份、不写入、不声称 producer
attestation；这也不是完整健康诊断。默认 doctor 的只读报告与 `repair_eligible=false` 不变。

恢复必须显式进行。保留当前 DB 和 recovery directory；只有有效 `recovery.json` 中的
`backup_verified=true` 才能作为考虑恢复 `backup.sqlite` 的前提，缺失／中断／未验证状态
不能证明备份可用。崩溃或 commit 结果不明确时先跑只读 doctor，过时的状态文件不能决定事务
是否提交。停止所有使用该库的进程，核验备份完整性及来源，保存当前 DB 和 sidecars 供分析，
再由维护者将已验证一致备份作为整体恢复并设置正确私有权限。禁止覆盖 live DB、将旧 WAL/SHM
混入恢复后的主库、恢复未验证副本或手工修改 receipt；保留 producer-compatible binary。

非法确认使用 `LBR-CLI-002`，格式／路径／权限资格拒绝使用 `LBR-CONFIG-001`，锁、备份与事务
失败使用 `LBR-IO-002`。错误不包含配置值或原始 SQLite schema 错误。备份存在不代表 repair
已提交；应检查 commit 状态，不确定时重新诊断。

## 选项

### 子命令

#### `set <key> [<value>]`

设置配置值。如果省略 `<value>` 且 key 是敏感 key，Libra 会交互式提示输入（隐藏回显）。在非交互上下文（CI/CD）中，使用 `--stdin` 管道传入值。

配置键按字面匹配：`_`、`%` 和 `\` 不会选中邻近键。例如，设置
`custom.cache%name.value` 不会改动 `custom.cache_name.value`。存在完全相同
拼写的键时原位更新；不带 `--add` 时，该键若有多个值则拒绝写入。没有完全相同
拼写时，`set` 保持原有的 ASCII 大小写不敏感替换行为。完全匹配更新和大小写等价
替换都会保留已有的加密标记。

| 标志 | 说明 |
|------|------|
| `--add` | 将该 key 作为额外值添加，允许重复（类似 Git 的多值 key，如 `remote.origin.fetch`） |
| `--encrypt` | 即使 key 不匹配敏感 key 启发式，也强制 vault 加密 |
| `--plaintext` | 新键即使看起来敏感也以明文存储；拒绝替换已有加密值或 vault 内部／secret 键 |
| `--stdin` | 从 stdin 读取值，而不是位置参数（适合在 CI/CD 中管道传 secrets） |
| `--all` | 替换该 key 的所有既有值（Git `config set --all` / `--replace-all`） |
| `--value <pattern>` | 只替换匹配该模式的值（默认正则；配合 `--fixed-value` 为逐字节比较） |
| `--fixed-value` | 将 value-pattern 视为字面字节串而非正则 |
| `--append` | Git 2.46+ 拼写；`--add` 的别名 |

`rename-section <old> <new>` 与 `remove-section <name>` 也可作为子命令使用，与 legacy
`--rename-section` / `--remove-section` 等价。

`set` 替换普通的已加密键时，会使用所选 local 或 global 作用域的 vault 保持值加密，
包括 ASCII 大小写回退。精确键优先于其他拼写；精确键有多个值时仍需先 `unset-all`
才能单值赋值。`--plaintext` 不能替换已有加密值，会以 `LBR-REPO-003`（exit 128）
拒绝并保持原配置行。若确实要把普通键改为新的明文值，请用已存储的拼写和作用域执行
`libra config unset --all [--local | --global] <key>`，再使用 `--plaintext` 设置新值。
新普通键仍支持明文；vault 内部／secret 键和 system 作用域加密值仍拒绝。
本修复不会自动恢复旧版本已损坏的值。

```bash
# 基本设置
libra config set user.name "Jane Doe"

# 设置全局配置
libra config set --global user.email "jane@example.com"

# 强制加密
libra config set --encrypt custom.api_token "sk-abc123"

# 从 stdin 设置（CI/CD）
echo "$SECRET" | libra config set --stdin vault.env.GEMINI_API_KEY

# 添加多值 key
libra config set --add remote.origin.fetch "+refs/heads/*:refs/remotes/origin/*"

# 省略敏感 key 的值时交互提示
libra config set vault.env.GEMINI_API_KEY
```

#### `get <key>`

获取配置值。按 worktree → local → global → system scope 级联，返回第一个匹配项（system 库不可读时跳过）。

| 标志 | 说明 |
|------|------|
| `--all` | 返回该 key 的所有值（多值 key） |
| `--reveal` | 对加密条目显示实际解密值（会阻止内部 vault 凭据，如 `vault.roottoken_enc`） |
| `--regexp` | 将 `<key>` 视为正则表达式，并返回所有匹配条目 |
| `-d`, `--default <value>` | key 未找到时返回此值（而不是报错）。未显式给出动作时，`config --default <value> <key>` 等价于隐式 `--get`（与 Git 一致）；与 `--list`、写动作、`edit`/`path` 或多出的值参数同用时，在执行任何读写之前以 `LBR-CLI-002` 拒绝。`--get-all`/`--get-regexp` 仍接受它（与 Git 的有意差异） |
| `--value <pattern>` | 只返回匹配该模式的值（默认正则；配合 `--fixed-value` 为逐字节比较） |
| `--fixed-value` | 将 value-pattern 视为字面字节串而非正则 |
| `--show-origin` | 为每条记录添加来源前缀（`file:<数据库路径>`） |
| `--show-scope` | 为每条记录添加作用域前缀（`local`、`global` 或 `system`） |

```bash
# 简单 get
libra config get user.name

# 带默认 fallback
libra config get -d "unknown" user.name

# 获取多值 key 的所有值
libra config get --all remote.origin.fetch

# 显示加密值
libra config get --reveal vault.env.GEMINI_API_KEY

# 正则搜索
libra config get --regexp "user\\..*"
```

#### `list`

列出活动 scope 中的所有配置条目。

| 标志 | 说明 |
|------|------|
| `--name-only` | 只显示 key 名，不显示值 |
| `--show-origin` | 为每个条目加上来源前缀 `file:<数据库路径>`（Libra 的配置存于 SQLite，而非 INI 文件） |
| `--show-scope` | 为每个条目加上 `local`/`global`/`system` 作用域前缀 |
| `--vault` | 只显示 `vault.env.*` 条目 |
| `--ssh-keys` | 显示 SSH key 条目 |
| `--gpg-keys` | 显示 GPG key 条目 |

```bash
# 列出所有本地条目
libra config list

# 列出并显示 scope 标签
libra config list --show-origin

# 只列出 vault 环境条目
libra config list --vault

# 只列出 key 名
libra config list --name-only

# 列出 SSH keys
libra config list --ssh-keys
```

#### `unset <key>`

移除配置条目。

| 标志 | 说明 |
|------|------|
| `--all` | 移除该 key 的所有值（用于多值 key） |
| `--value <pattern>` | 只移除匹配该模式的值（默认正则；配合 `--fixed-value` 为逐字节比较） |
| `--fixed-value` | 将 value-pattern 视为字面字节串而非正则 |

```bash
# 移除一个 key
libra config unset user.signingkey

# 移除多值 key 的所有值
libra config unset --all remote.origin.fetch
```

#### `import`

从用户的 Git config（`.gitconfig`）导入配置。将相关条目复制到 Libra 的配置数据库。

```bash
# 从 Git 全局配置导入到 Libra 全局配置
libra config import --global

# 导入到本地配置
libra config import
```

若导入条目会把已有的加密普通值替换为明文（例如曾用 `--encrypt` 存储、但不被自动识别为敏感的键），导入会在该键处停止并返回 `LBR-REPO-003`（exit 128）及与 `config set` 相同的恢复提示（含该键名）；本次已写入的条目保留，其余条目不再导入。先用 `config unset --all` 清除该键的每个已存拼写，再重新导入。

#### `path`

打印活动 scope 的配置数据库文件系统路径。

```bash
# 显示本地配置路径
libra config path
# Output: /path/to/repo/.libra/libra.db

# 显示全局配置路径
libra config path --global
# Output: /home/user/.config/libra/config.db
```

#### `edit` / `-e` / `--edit`

在编辑器中打开所选作用域。Libra 将作用域导出为 `0600` 的 Git 配置格式临时文件，校验编辑后的文本，并在解析成功后只写回发生变化的条目。加密条目以注释形式的只读占位符导出（`# key = <REDACTED> (read-only)`）；修改或删除占位符不会改动加密值。语法错误不会写入任何内容，并在错误信息中保留临时文件路径。

#### `generate-ssh-key --remote <name>`

为命名远程生成 SSH 密钥对。私钥加密存储在 vault（`vault.ssh.<remote>.privkey`）中；公钥存储在 `vault.ssh.<remote>.pubkey`。

```bash
libra config generate-ssh-key --remote origin
libra config get vault.ssh.origin.pubkey
```

#### `generate-gpg-key`

生成用于提交签名或加密的 GPG 密钥对。

| 标志 | 说明 |
|------|------|
| `--name <name>` | key 使用的用户名（默认使用 `user.name` 配置） |
| `--email <email>` | key 使用的用户邮箱（默认使用 `user.email` 配置） |
| `--usage <usage>` | Key 用途：`signing`（默认）或 `encrypt` |

```bash
# 生成签名 key
libra config generate-gpg-key

# 使用显式身份生成加密 key
libra config generate-gpg-key --name "Jane Doe" --email "jane@example.com" --usage encrypt

# 获取公钥
libra config get vault.gpg.pubkey
```

#### `import-gpg-key`

从本机 GnuPG home 或 armored 文件导入现有 OpenPGP 签名密钥，并使用该身份进行 commit/tag/merge 签名。

| 标志 | 说明 |
|------|------|
| `--list` | 列出 GnuPG home 中可发现的私钥后退出（零写入） |
| `--key <fpr>` | 通过指纹/key id 选择要导入的 key（存在多个候选时必填） |
| `--file <path>` | 从 armored 文件导入私钥，而不是 GnuPG home |
| `--passphrase-file <path>` | 从文件读取 key 口令（非交互下受保护 key 必填） |
| `--replace` | 替换活动 key，先将当前公钥归档到历史 |

**`libra init` 已经生成了一把活动 vault GPG 密钥**（`source: generated`，`vault.signing` 保持未设置，默认不自动签名提交），因此在默认仓库里导入自己的 key **必须带 `--replace`**；否则导入会 fail-closed 报 `LBR-CONFLICT-002`（`an active GPG key already exists; pass --replace`）。被替换的 key 的公钥会先归档，使它此前签出的签名仍可验证。

GnuPG home 发现路径（`import-gpg-key --list` 与 `--key`）及提交 OpenPGP 签名/验签按严格 `-c` → local → global → system 级联读取 `gpg.program`：未配置或空值在 `import-gpg-key` 中默认使用 `"gpg"`（按 `$PATH` 查找），在提交签名/验签中回退内置 vault 密钥；前导 `~/` 按 `$HOME` 展开；local 或 global 配置库不可读时以 `LBR-IO-001` fail-closed，绝不静默回退。

相关签名与验签配置键（均按严格 `-c` → local → global → system 级联读取，路径/程序值展开前导 `~/`）：

- `gpg.format`：严格区分大小写，仅接受精确小写 `openpgp`（默认）、`ssh`、`x509`（`x509` 报 `LBR-UNSUPPORTED-001`，非法大小写或未知值在触发签名时以 `LBR-CLI-002` fail-closed）。
- `user.signingkey`：省略 `-S<keyid>` 时的默认签名键——外部 `gpg.program` 下为密钥 ID/指纹；`gpg.format=ssh` 下支持字面公钥（`key::<pubkey>` / `ssh-...`，经 `ssh-agent`）、`.pub` 公钥路径（经 `ssh-agent`）或私钥文件路径（无需 agent）。
- `gpg.ssh.program`：SSH 签名/验签外部程序（默认 `ssh-keygen`）。
- `gpg.ssh.allowedSignersFile`：OpenSSH allowed-signers 文件，用于 `-----BEGIN SSH SIGNATURE-----` 验签（支持 `namespaces="git"`、`valid-before`/`valid-after` 与多 principal）。
- `gpg.ssh.revocationFile`：可选 OpenSSH 吊销列表，存在时向 `ssh-keygen -Y verify` 传递 `-r <file>` 拒绝被吊销签名者；配置但文件不存在时在 stderr 输出 `warning: ssh signing revocation file configured but not found: <path>` 并按未配置继续验签。
- `gpg.minTrustLevel`：大小写不敏感的最低信任级别（`undefined`、`never`、`marginal`、`fully`、`ultimate`），非法值报 `LBR-CLI-002`（`invalid value for 'gpg.mintrustlevel'`）；对 OpenPGP 与 SSH 签名统一生效，并与 `merge --verify-signatures` 默认的 `marginal` 门取更严者。

```bash
libra config import-gpg-key --list
libra config import-gpg-key --key ABCDEF...
libra config import-gpg-key --file my-key.asc --passphrase-file pass.txt
```

#### `export-gpg-key`

导出活动 GPG 公钥。永远不会导出私钥。

| 标志 | 说明 |
|------|------|
| `--fingerprint` | 仅打印主指纹 |
| `--out <path>` | 原子写入 armored 公钥到文件，而不是 stdout |

**拒绝机器输出旗标：** `--json`/`--machine`/`--quiet` 一律以 `LBR-CLI-002` 失败，故 `export-gpg-key` 始终输出纯 armored 文本（stdout 或 `--out`）。

```bash
libra config export-gpg-key            # armored 公钥到 stdout
libra config export-gpg-key --fingerprint
libra config export-gpg-key --out pubkey.asc
```

#### `remove-gpg-key`

移除活动导入的 GPG key 并回退到生成的 key（绝不删除历史或生成 key 元数据）。被移除的 key 自身的公钥会**先归档**为 `vault.gpg.history.<FPR>.pubkey`，使它此前签出的签名仍可验证；因此归档面只会**新增一行**，其余不变。移除是**单个事务**：四步中任一步失败，导入的 key 会原样保持活动。

归档公钥存放于 `vault.gpg.history.<FPR>.pubkey`。显式丢弃单行就是普通的 config unset —— `libra config unset vault.gpg.history.<FPR>.pubkey` 只删除该指纹的快照，其它指纹不受影响。**后果：** 被丢弃密钥签出的签名将不再被 `libra tag -v` / `libra merge --verify-signatures` 接受——这正是归档要避免的情形，故仅在这些签名已无意义时才删除该行。

**移除活动 key 必须带 `--force`**：不带时命令会拒绝并点明该旗标（防误删保护）。

```bash
libra config remove-gpg-key --force
```

### Scope 标志

这些标志是全局的（适用于任意子命令）：

| 标志 | 说明 |
|------|------|
| `--local` | 使用仓库配置（`.libra/libra.db`）。这是写入的默认值。 |
| `--global` | 使用全局用户配置（`<XDG_CONFIG_HOME 或 ~/.config>/libra/config.db`；legacy `~/.libra/config.db` 在首次访问迁移之前仍是活动回退）。 |
| `--system` | 使用系统级配置（`/etc/libra/config.db`，可经 `LIBRA_CONFIG_SYSTEM_DB` 覆盖）。级联优先级最低；写入通常需要提升权限。该作用域**不**支持 vault 加密密钥（见设计动机）。 |

### 隐藏的 Git 兼容标志

这些标志为 `git config` 调用模式提供向后兼容。它们从 `--help` 中隐藏。多数会翻译为等价子命令；`--remove-section` / `--rename-section` 是仅 flag 的 section 操作，没有 subcommand 形式。

| 标志 | 等价子命令 / 行为 |
|------|-------------------|
| `--get` | `get <key>` |
| `--get-all` | `get --all <key>` |
| `--unset` | `unset <key>` |
| `--unset-all` | `unset --all <key>` |
| `-l`, `--list` | `list`——列出配置条目。未指定作用域时按 system → global → local 顺序（作用域内按插入顺序）列出全部作用域；指定作用域时（`--local`、`--global`、`--system`）仅列出该作用域。 |
| `--add` | `set --add <key> <value>` |
| `--import` | `import` |
| `--get-regexp <pattern>` | `get --regexp <pattern>`——操作数是**正则**，匹配的键值对以空格分隔输出（`key value`），保持插入与作用域顺序；完全不匹配时退出码 1 |
| `--get <key> [<value-pattern>]` | 给出 value-pattern 时按值（正则）筛选 |
| `--unset <key> [<value-pattern>]` | 只删除匹配的值；无匹配时退出码 5 |
| `--show-origin` | 读取/列表输出 `file:<数据库路径>` 前缀（Git 打印 `file:<配置文件路径>`；Libra 配置在 SQLite） |
| `--show-scope` | 读取/列表输出 `local`/`global`/`system` 前缀（对齐 Git） |
| `--replace-all <key> <value>` | 用单个值替换该 key 的所有既有值 |
| `--file <path>` | 读取或写入 Git 风格 INI 文件而非存储。读取：`--get`、`--get-all`、`--get-regexp`、`--list`。写入：`set`、`--add`、value-pattern set、`--replace-all`、`--unset`、`--unset-all`、`--remove-section`、`--rename-section`（Git 放置/引号规则，`<path>.lock` + rename 原子替换并保留权限）。写入 stdin（`--file -`）与 vault 参数（`--encrypt`/`--plaintext`/`--stdin`）会被拒绝。 |
| `--type=<bool\|int\|path\|bool-or-str\|bool-or-int\|color>`、`--bool`、`--int`、`--path` | 读取（`--get`/`--get-all`/`--get-regexp`/`--list`）**与设置**时规范化值：bool 变体 → `true`/`false`；int 支持可选 k/m/g（1024 倍率）；path 展开开头的 `~`/`~/`；`color` 读取时输出 Git 的 ANSI 转义序列，写入时校验并存储原始拼写（存 `red` 而非 `\x1b[31m`），`--list --type=color` 仅保留可解析的值；`expiry-date` 读取时输出 Unix 时间戳（相对 `<n>.<unit>.ago`、`never`/`false` → 0、`now`/`all` → 远期哨兵值、`today`/`yesterday`/`tomorrow`/`noon`/`midnight`，以及 ISO 8601/`YYYY-MM-DD`/RFC 2822 绝对日期），写入时校验并存储原始拼写，`--list --type=expiry-date` 仅保留可解析的值。设置时在存储前校验+规范化（与 git `config --type` 一致：`yes` → `true`、`1k` → `1024`），非法值报错且不写入。非 get/set/list 模式会被拒绝（exit 129）。 |
| `--remove-section <name>` | 在一个事务内删除 section `<name>` 的 key，采用 Git 的 section/subsection 身份（`--remove-section branch` 删 `branch.<key>` 但不动 `branch.feature.*` 子节）。section 不存在 → exit 128。 |
| `--rename-section <old> <new>` | 把 section `<old>` 的 key 搬到 `<new>`，保留每个值及其加密标志。源不存在 → exit 128；新旧同名 → exit 2；目标 section 已存在则拒绝 → exit 128。 |

### 其他标志

| 标志 | 说明 |
|------|------|
| `-d`, `--default <value>` | key 未找到时使用的默认值（Git 兼容位置模式） |
| `--name-only` | 仅输出变量名，适用于 `--list` 与 `--get-regexp`（配合 `-z` 时输出 `name\0`） |
| `-z`, `--null` | NUL 分隔输出记录（`git config -z`）：`--get`/`--get-all` 输出 `value\0`；`--get-regexp`/`--list` 输出 `key\nvalue\0`；`--name-only` 输出 `key\0`；`--show-origin` 前缀 `origin\0`。`--json` 优先。仅作用于标准 config 输出；与 `--ssh-keys`/`--gpg-keys`/`--vault` 组合会被拒绝（exit 129）。 |
| `--json` | 输出结构化 JSON |
| `--quiet` | 抑制人类可读输出 |

## 常用命令

```bash
libra config set user.name "Jane Doe"
libra config get user.name
libra config list
libra config list --show-origin
libra config unset user.signingkey
libra config import
libra config path
```

## 人工输出

**`get`** 在单行打印值：

```
Jane Doe
```

**`list`** 打印 key-value 对（未指定作用域时默认按 system → global → local 顺序，作用域内按插入顺序）：

```
user.name=Jane Doe
user.email=jane@example.com
core.editor=vim
```

带 `--show-origin`：

```
local   user.name=Jane Doe
global  user.email=jane@example.com
```

带 `--name-only`：

```
user.name
user.email
core.editor
```

**`get-regexp`** 打印匹配的键值对，以空格分隔（`key value`），保持插入与作用域顺序：

```
user.name Jane Doe
user.email jane@example.com
```

**`set`** 成功时不打印任何内容（退出码 0）。

**`path`** 打印数据库路径：

```
/home/user/repo/.libra/libra.db
```

## 结构化输出（JSON 示例）

**`get`：**

```json
{
  "command": "config",
  "data": {
    "key": "user.name",
    "value": "Jane Doe",
    "origin": "local"
  }
}
```

**`list`：**

```json
{
  "command": "config",
  "data": {
    "entries": [
      { "key": "user.name", "value": "Jane Doe", "origin": "local" },
      { "key": "user.email", "value": "jane@example.com", "origin": "global", "encrypted": false }
    ]
  }
}
```

## Secrets 与 Vault 条目

当 key 匹配 Libra 的敏感 key 规则时，敏感 key 会加密存储，包括：

- `vault.env.*`
- `*.privkey`
- API keys、tokens、passwords 以及类似 secret 的 key

示例：

```bash
libra config set vault.env.GEMINI_API_KEY
echo "$SECRET" | libra config set --stdin vault.env.GEMINI_API_KEY
libra config set --encrypt custom.api_token "secret"
libra config get vault.env.GEMINI_API_KEY
libra config get --reveal vault.env.GEMINI_API_KEY
libra config list --vault
```

`--reveal` 对内部 vault 凭据（如 `vault.roottoken_enc` 和 `vault.ssh.<remote>.privkey`）会被阻止。

## 密钥管理

SSH keys 按远程生成并存储在 config 中：

```bash
libra config generate-ssh-key --remote origin
libra config get vault.ssh.origin.pubkey
libra config list --ssh-keys
```

GPG 公钥通过 config 暴露，而私有签名材料保留在 `vault.db` 内：

```bash
libra config generate-gpg-key
libra config generate-gpg-key --usage encrypt
libra config get vault.gpg.pubkey
libra config list --gpg-keys
```

支持的 `--usage` 值为 `signing` 与 `encrypt`。

现有 OpenPGP 密钥可以从 GnuPG home 或 armored 文件导入：

```bash
libra config import-gpg-key --list
libra config import-gpg-key --key ABCDEF...
libra config import-gpg-key --file my-key.asc --passphrase-file pass.txt
libra config export-gpg-key --fingerprint
libra config remove-gpg-key --force
```

导入的私钥加密存储（`vault.gpg.seckey_enc`）并在所有读取路径上脱敏；`config get --reveal` 会拒绝它。签名使用 `vault.gpg.signing_key_id` 记录的 key，验证使用「活动、生成、历史」公钥的固定允许列表。

支持的 `--usage` 值是 `signing` 和 `encrypt`。

## Scope

- 默认 scope 是 local（`.libra/libra.db`）
- `--global` 使用 `<XDG_CONFIG_HOME 或 ~/.config>/libra/config.db`（legacy `~/.libra/config.db` 在首次访问迁移之前仍作为回退）
- `--system` 使用 `/etc/libra/config.db`（可经 `LIBRA_CONFIG_SYSTEM_DB` 覆盖）；级联优先级最低，写入通常需要提升权限，且该作用域拒绝 vault 加密密钥（见设计动机）

显式指定作用域（`--system`、`--global`）时的读取错误行为：
- 配置存储不存在时：`--get*` 以退出码 1 静默失败（无 stderr；带 `--default` 时输出默认值并退出 0），`--list` 以退出码 128 失败（`fatal: unable to read config file '<path>': No such file or directory`，`LBR-IO-001`）。
- 配置存储不可读（如权限被拒）时：`--get*` 向 stderr 输出 `warning: unable to access '<path>': Permission denied` 并以退出码 1 结束（或输出默认值），`--list` 以退出码 128 失败（`fatal: unable to access '<path>': Permission denied`，`LBR-IO-001`）。
- 级联读取（未传作用域 flag）时，缺失的 global/system 存储与不可读/不支持的 system 存储会被跳过。

## 历史 `code.defaultProvider` 键

`code.defaultProvider` 曾为已移除的 `libra code` 命令保存 provider 选择。
该命令的 `--provider` 解析阶梯和凭据探测已随 Code UI 一起移除。
既有值仍作为不生效的历史配置数据保留；Libra 不再读取此键来选择
provider。通用的 `libra config get` 和 `unset` 命令仍可查看或删除已存储的值。
设置此键不会配置外部 agent 捕获；现行命令见 [agent.md](agent.md)。

## `core.filemode` 键

`core.filemode`（按大小写不敏感读取）决定 `add`、`update-index <path>` 与 `commit -a` 从工作树暂存时如何记录文件 mode。未设置时 Unix 默认为 `true`、其它平台为 `false`。为 `false` 时：重新暂存已有条目沿用索引中已记录的 mode，新路径记为 `100644`（工作树中的可执行文件不会被记为 `100755`）；`add --chmod=+x` 与 `update-index --cacheinfo` 携带显式 mode，不受影响。为 `true`（Unix 默认）时，仅 mode 变化（已跟踪普通文件的 owner-execute 位与索引不同、内容未变）会被 `status` 报告、被 `diff` 渲染、被 `add`/`commit -a`/`update-index <path>` 暂存，并被 `stash push` 视为本地修改；为 `false` 时这些命令忽略仅 mode 的差异，但条目类型变化（如普通文件被替换为符号链接）仍会显示。非法布尔值在任何索引写入前以 `bad boolean config value '<value>' for 'core.filemode'` 使 `add`/`status` fail-closed（与 `commit.verbose` 同一映射）。

```bash
libra config set core.filemode false
libra config get core.filemode
```

## 保留命名空间 `upgrade.*`

自动升级配置是保留命名空间，存储在
`{LIBRA_HOME}/upgrade/settings.json`（默认 `~/.libra/upgrade/settings.json`；
可用 `LIBRA_HOME` 环境变量覆盖基目录；当 `LIBRA_CONFIG_GLOBAL_DB` 隔离全局
配置数据库时，settings 也随之落到该数据库所在目录），绝不落入 `config_kv` 存储。
仅支持针对 `upgrade.mode` 与 `upgrade.channel` 的以下单值、`--global` 操作：

| 操作 | 行为 |
| --- | --- |
| `set --global upgrade.mode <v>` | 仅接受 `auto`/`manual`/`off`（大小写不敏感）；其它值为用法错误。原子写入并保留已有的 `upgrade.channel`。 |
| `get --global upgrade.mode` | 读取存储的模式；文件缺失读作 `off`；文件损坏为硬错误（`LBR-UPGRADE-001`）。 |
| `unset --global upgrade.mode` | 将 `mode` 重置为 `off` 并**保留**文件（同时保留已有的 `upgrade.channel`）。 |
| `set --global upgrade.channel <v>` | 仅接受 `stable`/`beta`（大小写不敏感）；其它值为用法错误。原子写入 `settings.json` 并保留既有 `upgrade.mode`（绝不写入 `config_kv`）。 |
| `get --global upgrade.channel` | 读取存储的发布通道；文件缺失或旧版文件不含 `channel` 字段时读作 `stable`；文件损坏为硬错误（`LBR-UPGRADE-001`）。 |
| `unset --global upgrade.channel` | 清除显式 `channel` 覆盖（生效通道回退为 `stable`）并保留既有 `upgrade.mode`。 |
| `list --global [--show-origin]` | 渲染文件承载的 `upgrade.mode`（以及显式设置时的 `upgrade.channel`），origin 为 `file:{path}`。 |

所有其它可到达该命名空间的拼写均以用法错误 fail-closed（`LBR-CLI-002`，
exit 129）：local/system/worktree/省略作用域、`--add`、`--get-all`、`--unset-all`、
`--type` 类型转换、`--encrypt`/`--plaintext`/`--stdin`、
`--remove-section`/`--rename-section`、`--default`、多个 action 拼写组合、
带空白的 key/value 拼写（不做空白归一化）、未知 `upgrade.*` 键，以及能匹配
`upgrade.mode` 的 `--get-regexp` 模式。`config import` 会跳过 `upgrade.*`
条目并给出警告；`list` 与不匹配 `upgrade.mode` 的 `--get-regexp` 模式会抑制
配置数据库中任何陈旧的 `upgrade.*` 行（并在匹配 `upgrade.channel` 且存在显式覆盖时
投影文件承载的 `upgrade.channel` 条目），确保 settings 文件是唯一事实来源。
settings 文件损坏为 `LBR-UPGRADE-001`。

运行时由配置支撑的环境变量解析顺序是：

1. CLI 参数
2. 本地配置（`vault.env.<NAME>`）
3. 全局配置（`vault.env.<NAME>`）
4. 进程环境变量

如果必需 API key 没有由 Vault 条目或进程环境变量提供，Libra 会报告缺失 key，并要求你设置 `vault.env.<NAME>` 或导出 `<NAME>`。

## 设计动机（为何不同于 Git/jj）

### 为什么使用 SQLite 而不是文本文件？

Git 使用 INI 格式文本文件；jj 使用 TOML。Libra 使用 SQLite，因为：

1. **事务写入。** SQLite 提供 ACID 保证。不同于写到一半的文本文件，写入中崩溃不会损坏配置。当多个 AI agent 可能并发写配置时，这很关键。
2. **结构化查询。** 多值 key、前缀搜索和正则匹配都是 SQL 查询，而不是文本解析。这消除了一整类转义和解析 bug。
3. **集成加密。** Vault 加密值以加密 blob 形式与明文值一起存储在同一张表中。文本文件格式需要独立加密层或内联编码方案。

### 为什么使用 vault 加密？

Git 将配置存储在明文 INI 文件中，用来保存 API keys、access tokens 和 SSH/GPG 私钥本质上不安全。Libra 原生集成 Vault-backed 加密存储。敏感 key（如 `vault.env.*`、`*.privkey`，或包含 `secret`/`token` 等子串的 key）会在 local 和 global scope 中使用 AES-256-GCM 自动静态加密。这消除了“CLI 中已脱敏但磁盘上是明文”的虚假安全感，让开发者可以安全地把环境覆盖值直接存储在配置中。

### 为什么 `--system` 拒绝 vault 加密密钥？

`--system` 读写系统级纯配置 `/etc/libra/config.db`（可经 `LIBRA_CONFIG_SYSTEM_DB` 覆盖），级联优先级最低——类似 Git 的 `/etc/gitconfig`。写入通常需要提升权限；存在但不可读的系统 DB 在级联读取时被跳过，而非使其他用户的命令崩溃。

它有意**不**支持的是 vault：在系统作用域存储加密密钥（`vault.*` 键或 `--encrypt` 值）会以用法错误被拒绝。在多用户 OS 环境中，root 拥有的 `/etc/libra` 下的系统级 unseal key 要么对普通用户不可读（破坏解密），要么全局可读（破坏加密）。系统范围的*密钥*应在 OS/环境层处理；Libra 把 vault 限定在 `--global`（用户级）与 `--local`（仓库）作用域。

### `config edit` 如何在 SQLite 上保持安全？

Libra 将作用域导出为私有 `0600` 的 Git 配置格式临时文件，并在触碰数据库前解析编辑后的文本。只有值列表确实变化的 key 会被重写，未变化的 key 保持不动，加密条目显示为注释形式的只读 `<REDACTED>` 占位符，删除或修改不会生效。解析失败不会写入任何内容，并报告保留的临时文件路径。脚本化修改仍应使用精确的 `set`、`--add`、`unset` 和 `list` 接口。

### 为什么内置 SSH/GPG 密钥管理？

Libra 不把 SSH 私钥作为明文文件分散到文件系统，而是将它们加密存储在 config vault 中（`vault.ssh.<remote>.privkey`）。调用 SSH 传输时，key 会动态解密到临时文件（`chmod 600`），传给 SSH client，然后立即删除。GPG 私钥完全由 vault 内部 PKI engine 管理，绝不会导出到文件系统。

### 为什么将子命令风格作为主接口？

Git 使用 `git config key value`（隐式 set）和 `git config key`（隐式 get），这存在歧义：`git config foo` 可能是 get，也可能是不完整的 set。Libra 参考 jj，要求显式子命令（`set`、`get`、`list`、`unset`）。Git 兼容标志风格（`--get`、`-l` 等）作为迁移用隐藏别名保留，但文档化接口是子命令风格，因为它无歧义、可通过 `--help` 发现，也更容易让 AI agent 正确生成。

### 为什么使用 `--default` 而不是区分退出码？

Git 在 key 未找到时以代码 1 退出，这在脚本中与其他错误难以区分。Libra 的 `--default` 标志提供显式 fallback 值，让脚本和 agent 无需解析退出码就能处理缺失 key。

## 参数对比：Libra vs Git vs jj

| 功能 | Git | jj | Libra |
|------|-----|----|-------|
| 隐式 set | `git config key val` | 无（要求 `set`） | `libra config set key val` 加兼容的 `libra config key val` |
| 子命令风格 | 无 | 有（`set/get/list/edit/path`） | 有（`set/get/list/unset/import/path`） |
| 获取值 | `git config key` | `jj config get key` | `libra config get key` |
| 列表 | `git config -l` | `jj config list` | `libra config list` |
| 在编辑器中编辑 | `git config -e` | `jj config edit` | `libra config edit` / `-e` / `--edit` |
| 正则搜索 | `git config --get-regexp` | 无 | `libra config get --regexp` |
| 显示来源 | `git config --show-origin` | 无 | `libra config list --show-origin` |
| 类型转换 | `--type=bool\|int\|path` | 无（TOML 类型） | `--type=bool\|int\|path` + `--bool`/`--int`/`--path`（读取与设置时均规范化） |
| 默认 fallback | `--default value` | 无 | `--default value` |
| Null 分隔 | `-z` | 无 | `-z` / `--null`（get/get-all 输出 `value\0`；`--get-regexp`/`--list` 输出 `key\nvalue\0`；`--name-only` 输出 `key\0`） |
| 重命名/移除 section | 有 | 无 | `--remove-section` / `--rename-section`（Git section/subsection 语义；rename 拒绝已存在的目标 section） |
| JSON 输出 | 无 | 无 | **`--json`** |
| Secret 脱敏 | 无 | 无 | **自动检测** |
| 从 Git 导入 | N/A | N/A | **`libra config import`** |
| Vault 加密 | 无 | 无 | **AES-256-GCM（仅 local/global；system 作用域拒绝）** |
| Env var vault | 无 | 无 | **`vault.env.*`** |
| 每个远程 SSH key | 无 | 无 | **`generate-ssh-key --remote`** |
| GPG key 生成 | 无 | 无 | **`generate-gpg-key`** |
| Env var 解析 | 无 fallback | 无 fallback | **CLI -> env -> repo -> global** |
| Config 文件路径 | N/A | `jj config path` | **`libra config path`** |
| 条件配置 | `includeIf` | `[[when]]` blocks | 不支持 |
| Worktree scope | `--worktree` | `--workspace` | **`--worktree`** |
| 任意文件 | `--file <path>` | 无 | **`--file <path>` / `-f <path>`**（读写 Git 格式文件；`--file -` 读 stdin） |
| 存储格式 | INI 文本文件 | TOML 文本文件 | **SQLite + vault** |
| Scopes | system/global/local/worktree | user/repo/workspace | **system/global/local/worktree**（system：仅纯配置，无 vault） |
| 只列 key 名 | `--name-only` | 无 | **`--name-only`** |
| 多值 add | `--add` | 无 | **`set --add`** |
| Stdin 输入 | 无 | 无 | **`set --stdin`** |
| 强制加密 | 无 | 无 | **`set --encrypt`** |
| 强制明文 | 无 | 无 | **`set --plaintext`** |

## 错误处理

| 代码 | 条件 | 提示 |
|------|------|------|
| `LBR-REPO-001` | 不在 libra 仓库内（local scope） | 使用 `libra init` 初始化，或使用 `--global` |
| `LBR-CLI-002` | 在 `--system` 作用域使用 vault 加密密钥（`vault.*`/`--encrypt`） | vault 密钥改用 `--global` 或 `--local` |
| `LBR-CLI-003` | key 未找到且未提供 `--default` | 用 `libra config list` 检查 key 名称 |
| `LBR-IO-001` | 读取配置数据库失败 | 检查 `.libra/libra.db` 的文件权限 |
| `LBR-IO-001` | 显式作用域的配置存储缺失或不可读（`--system --list`、`--global --list`） | 检查配置数据库是否存在及其文件权限 |
| `LBR-IO-002` | 写入配置数据库失败 | 检查文件权限和磁盘空间 |

## 兼容性说明

- `libra vault` 已移除。请改用 `libra config generate-ssh-key`、`libra config generate-gpg-key` 和 `libra config get vault.*`。
- `libra config edit` / `-e` / `--edit` 将作用域导出为 Git 配置格式临时文件，校验后只写回变化条目。
- 旧仓库可能仍包含遗留的 `vault.gpg_pubkey` 条目；新写入使用 `vault.gpg.pubkey`。

## HTTP 代理与 TLS 配置

HTTPS 与 LFS 请求遵循普通配置级联（`-c` 覆盖 > worktree > local > global > system）中的三个 Git 兼容传输键：`http.proxy`（HTTP 代理 URL；空值禁用代理；回环主机始终绕过代理）、`http.sslVerify=false`（关闭 TLS 证书校验）以及 `http.sslCAInfo`（额外受信任根证书的 PEM 包，其中 `~`/`~/`/`~\` 依次通过 `HOME`、`USERPROFILE` 与平台主目录展开）。无效或不可读的值会发出警告并回退到默认传输行为。

## SSH 认证与捕获诊断

SSH 传输在设置了 `GIT_SSH_COMMAND`（命令及参数）时优先使用它，其次为 `GIT_SSH`（仅可执行文件路径），最后使用 `PATH` 中的 `ssh`；Libra 特有的 `LIBRA_SSH_COMMAND` 覆盖优先于以上全部。命令按宿主平台命令行规则拆分并直接执行，不经过中间 shell。波浪号路径（`~`、`~/`、`~\`）依次通过 `HOME`、`USERPROFILE` 与 Windows 平台主目录展开。

Libra 以 `BatchMode=yes` 启动 SSH（用于非交互、非 TTY、JSON 与 machine 调用方）。
在人类终端且有效政策为 `ask`（`ssh.strictHostKeyChecking` 未设或为 `ask`）时，
首次连接未知 SSH 主机会显示与 Git 相容的指纹确认提示；接受后把主机密钥写入你
OpenSSH 配置的目的 known-hosts，并继续原命令；拒绝、EOF 或主机密钥变更则失败
关闭。Libra 不询问私钥口令——重试前请先在 `ssh-agent` 中加载或解锁加密私钥。
主机信任应先通过可信服务商控制台或其它可信渠道核对指纹，再手动更新
`~/.ssh/known_hosts`；也可以单独建立交互 SSH 连接，核对显示的指纹后才接受。
`ssh -T git@github.com` 是 GitHub 示例，请使用实际仓库 SSH 用户、主机和端口，
不要接受未经核验的指纹。

`ssh.strictHostKeyChecking` 保留既有 `ask`、`yes`、`accept-new`、`no` 设置。
有效政策按优先级解析：非空的 `LIBRA_SSH_STRICT_HOST_KEY_CHECKING` 环境变量、
local `ssh.strictHostKeyChecking`、global、system、默认 `ask`。该 cascade
使任何仓库之外的首次 `clone` 也能采用显式 global/system 政策，而不会被迫
退回默认 `ask`。`ask` 不向 SSH 传递该选项，由用户 SSH 配置决定；
`BatchMode=yes` 仍禁止交互决定。显式设置会转交 SSH，请按仓库需求选择主机信任策略。

SSH stderr 在终端会话中也始终捕获，从子程序启动时便持续读取，最多保留64 KiB，
其余字节继续计数并计算摘要。用户错误只含固定文字与可用的本地退出状态，不
打印或记录远端 stderr 原文。debug 诊断只含退出状态、总字节数、保留字节数及
已收集字节流的 SHA-256；收集失败或取消时可能没有这些元数据，不声称已有完整
摘要。摘要计算的工作量与实际读取字节数成正比。

SSH 引用广告与 receive-pack 响应各有16 MiB累计上限。广告超限以 `LBR-NET-001`
失败并提示在服务可用时使用仓库的 HTTPS URL，否则请维护者减少引用；push 响应超限以 `LBR-NET-001` 失败并提示减少推送
引用，绝不把截断响应视为成功。极大的引用集或更新可能受到影响；流式 fetch
pack 不受该上限约束。push 响应失败不代表服务端回滚了引用，重试前应检查远端
实际状态。既有 IO 超时仍然生效。

完整 discovery 广告之后，Libra 最多给 SSH 100毫秒退出，再请求终止；共用两秒
清理截止时间。捕获任务在所属操作退出或截止时间到期时取消，也覆盖后代程序
继续持有管道的情况。

### SSH 主机身份变更与诊断收集

SSH 报告主机身份已经变更时，Libra 保留独立的固定警告：可能发生拦截，也可能是合法密钥轮换。必须先通过可信渠道核对新指纹，才可替换 `~/.ssh/known_hosts` 中的旧条目；不要绕过主机密钥检查。此情况与首次未信任主机均使用 `LBR-NET-001`，但消息与操作提示不同。

如果 stderr 管道在有界收集期限后仍未关闭，已取得的完整协议输出及本地退出状态仍可使用；不会仅因诊断收集失败而拒绝完整传输。已观察到的非零退出状态及主要读取错误仍会导致失败。缺失的诊断仅记录固定的 debug 提示，不伪造空流字节数或摘要；stdout 收集或进程等待失败仍按原错误处理。

### SSH 上限与主机分类边界

上述16 MiB广告与receive-pack响应累计上限仅适用于Libra的SSH传输。
HTTPS和Git传输没有这一特定上限。若服务器提供HTTPS端点，SSH广告超限时可改用
该仓库的HTTPS远端URL；只读用户无需修改服务器引用。否则请仓库维护者减少广告中的
引用集合。流式fetch pack仍不受此累计上限约束。

主机信任分类必须同时满足：首个必需标头未完成、未观察到任何stdout字节、本地退出码255，
以及保留stderr前缀中的已知模式。一旦读到任何stdout字节（包括部分标头），
类似主机密钥错误的stderr不能触发特定信任指引；完整广告之后的失败保留固定通用诊断。
广告之前的模式仍只是诊断启发式，不等于指纹核验。

成功discovery的子程序若等待请求，通常会耗尽100 ms原生退出观察窗口，每次discovery
分别承担该成本。这与两秒直接子程序清理预算分开，不构成性能基准或任意后代清理保证。

pattern unset with no match exits 5.

value pattern replaces one matching value.

invalid set pattern exits 6.

replace-all refuses upgrade.mode.

bool-or-str shortcut matches the type value.

conflicting type switches exit 129.

config --file - reads stdin.

section subcommands match the legacy flags.

path and default stay compatible.

config list matches unscoped list.

config --file reads a git-style file.

regexp no-match exits 1 with empty stdout.

single unset of multiple matches exits 5.

invalid get pattern exits 6.

get value pattern miss exits 1.

nul list records use key newline value nul.

multiline values stay literal and secrets stay redacted.

cascade get skips an unreadable system store.

missing global store follows the recorded git result.

corrupt config stores keep the migration classification.

replace-all rewrites every matching value.

color list and json emit ansi.

expiry-date shortcut matches the type value.

an existing config lock fails with no write.

file writes reject vault options.

edit temp files are mode 0600.

a syntax error in an edit keeps the temp path.

edit placeholders do not change encrypted entries.

edit uses core.editor and fails closed without one.

config unset subcommand matches legacy unset.

config list subcommand matches the legacy flags.

config get without a section exits 1.

missing key get exits 1.

fixed-value unset without a pattern exits 129.

json envelope mirrors the no-section exit.

name-only prints keys.

fixed-value get matches the whole value.

encrypted get stays redacted.

explicit scope list prints one scope.

missing system list exits 128.

unreadable system get exits 1.

fixed-value set replaces the literal value.

upstream replace cases pass.

upstream color get and set pass.

invalid colors fail and do not store.

absolute expiry dates match git timestamps.

upstream expiry get and list pass.

config file read exit-code exception.

edit refuses stdin and blobs.

edit does not export upgrade.mode.

upstream file-write cases match git bytes.

list json keeps order and adds scope.

upstream list and regexp cases pass.

invalid unset pattern exits 6.

invalid key without a section writes nothing.

encrypted unset matches plaintext.

removed_count equals deleted values.

config unrecognized type exit-code exception.

bool-or-int canonicalizes ints and booleans.

replace-all with the wrong arity exits 129.

file reads keep file order.

file and another source together exit 129.

writing stdin or a blob fails.

config blob read resolves a revision.

file origin labels distinguish file blob and stdin.

get prints the last value matching the pattern.

edit imports a changed temp file in one transaction.

config set subcommand matches the legacy write.

fatal: unrecognized --type argument.

bool-or-str and bool-or-int preserve and canonicalize.

type=expiry-date prints a unix timestamp.

config --file writes through a lock and rename.

invalid key pattern exits 6.

key without a section exits 1.

missing key get-all exits 1.

key without a section exits 1 or 2.

regexp success lists matches.

show-origin list honors the selected scope.

show-origin quotes paths and marks command-line defaults.

upstream show-origin cases pass.

upstream show-scope cases pass.

expiry special words match the recorded git result.

cannot overwrite multiple values with a single value.

multi-value overwrite is a conflict.

extended upstream replace cases pass.

get-regexp prints key space value in insertion order.

validation JSON envelope keeps the overridden exit code.

get --default prints the default when the pattern misses.

show-origin prefixes file colon and a TAB.

show-scope prints the scope name and a TAB.

missing key unset exits 5.

upgrade.mode origin is file colon and the settings path.

config --file does not follow include or includeIf.

git config syntax parses like git.

file mutations match git bytes.

unset-all deletes only matching values.

config unset missing key exits 5.

scoped regexp keeps upgrade.mode fail-closed only for global.

already compatible config surface still passes.

type=color prints an ANSI sequence.

config get --value matches the legacy value pattern.

legacy and subcommand config entries match.

explicit system list on a missing store exits 128.

仓库格式校验适用于打开仓库的命令，但 `config` 自身豁免，便于修复 `core.repositoryformatversion` 与 `extensions.*`。


## Wave AC 新增配置键

- `advice.checkoutAmbiguousRemoteBranchName`（`CFP-05`）：控制 `checkout`/`switch` 多远端 DWIM 歧义时的 `hint:` 建议输出。
- `blame.showEmail`（`CSN-01`）：控制 `libra blame` 默认是否显示作者邮箱（可由 `-e`/`--show-email` 与 `--no-show-email` 覆盖）。
- `core.hooksPath`（`CSN-06`）：沙箱化钩子目录覆写（优先级 `core.hooksPath` → `.libra/hooks` → `.git/hooks`；支持相对/绝对/`~/` 路径；空值禁用钩子且不回退）。
- `log.showSignature`（`CSN-10`）：控制 `libra log` 与 `libra show` 默认是否输出签名校验（可由 `--show-signature`/`--no-show-signature` 覆盖）。
- `diff.renames=copies|copy`（`DFP-09`）、`core.whitespace`（`tab-in-indent` 与 `indent-with-non-tab` 冲突退出 128，以及 `incomplete-line`/`-incomplete-line`；`DFP-14`/`16`）、`color.branch.{upstream,plain}` 与 `color.branch` > `color.ui` 级联（`RBT-06`）、`core.pager` 分页器优先级（`LSD-11`）。
## Wave AE 补充说明（`GIC-16`）

- 在写入配置时校验 `extensions.objectformat`（合法哈希格式及与 `core.objectformat` 一致性）与 `extensions.refstorage`（接受 `files`，拒绝 `reftable` 与非法值），同时保留 `config` 修复损坏仓库扩展键的能力（`TC-1706`）。

## Wave AG 补充说明（`LSD-07`、`LSD-08`）

- **无值配置键支持（`LSD-07` / `#950`、`LSD-08` / `#951`）**：跨根级 `-c <key>`、`--file`、SQLite 与 Redb 双后端支持无值配置键；布尔配置读取（如 `log.decorate` → `short`）按隐式 `true` 解析，要求字符串值的配置键（如 `log.excludeDecoration`）按 Git 同文 `missing value` 诊断处理。

## Wave AH 补充说明（`GIC-02`、`GIC-15`）

- **有界 `-c include.path` 与 `includeIf`（`GIC-02` / `#557`）**：支持 `-c include.path` 与 `includeIf.{onbranch,gitdir,gitdir/i}`（最大深度 10、防环与 1 MiB 文件上限，`TC-1703`）。
- **`DEFER-CFG-02` 与 `-c` 读取器收口（`GIC-02` / `#557`）**：`-c` 覆盖完整贯通 `config --get-all`/`--get-regexp`/`--list`/`value-pattern`，并接入 `trailer.*`、`diff.indentHeuristic`、`core.quotePath`、`repack.writeBitmaps`、`status.displayCommentPrefix`、`core.logAllRefUpdates`、`advice.amWorkDir`/`advice.mergeConflict` 与 `transfer.hideRefs`。
- **Shell 别名与只读 Git 布局 `[alias]` 回退（`GIC-15` / `#945`）**：支持 `!` 前缀 shell 别名（仓库根目录执行、`GIT_PREFIX`、参数透传、退出码传播与 `trace: run_command:`），并在 Libra DB 缺失别名时只读回退解析 Git 布局配置（`.git/config`、裸 `config`、`GIT_DIR/config`、`GIT_CONFIG_GLOBAL`、`~/.gitconfig`、XDG 配置）。
