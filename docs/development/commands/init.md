# `libra init` 开发设计

## 命令实现目标

`libra init` 的目标是在目录中初始化 Libra 仓库，创建数据库、对象目录、默认 refs、索引和必要配置。在已存在仓库上再次 `init` 执行 Git 式安全重初始化（`is_reinit()` 检测后走 `reinitialize_existing()`：补齐标准布局、重应用 `--shared`、更新 `core.sharedRepository`、保留数据库 config/HEAD/refs/objects/vault/repoid 的其余状态，打印 `Reinitialized existing ...`），并支持 shared 模式、`init.defaultBranch` 默认分支配置、从 Git 布局迁移的边界、JSON 输出和错误码，且明确子模块递归初始化不在当前范围。

## 对比 Git 与兼容性

- 兼容级别：`partial`。新仓库初始化已支持；对已有 Libra 仓库执行安全 re-init/top-up 已实现（保留 DB，补齐布局，`InitOutput.reinitialized=true`，banner 改为 `Reinitialized existing ...`）。`--shared[=<MODE>]` 支持无值（默认 group），支持 `false`/`umask`/`0`、`group`/`true`/`1`（持久化为 `1`）、`all`/`world`/`everybody`/`2`（持久化为 `2`）以及八进制模式（校验 owner 读写位，掩码 `0666` 后保存为 `0%o`，如 `0660`；`--shared=0666` 下目录为 `2777`、`storage-format.json`（SQLite 构建为 `libra.db`）为 `0666`）；numeric mode 在副作用前校验 owner 读写权限，不满足时以 `LBR-CLI-002` fail-closed 且不创建 `.libra`；兼容读取旧版值并在 reinit 时改写；未给参数时按 local → global → system 级联读取 `core.sharedRepository`。省略 `-b/--initial-branch` 时按 local → global → system 读取 `init.defaultBranch`（变量名大小写不敏感；本地/全局加密值先解密），未配置时回退到 `main`；本地/全局空值、非法分支名和读取失败分别在布局写入前返回 `LBR-CLI-002` 或 `LBR-IO-001`（例外：schema 比二进制新的全局配置库在一次性警告后被跳过，见 `LBR-CONFIG-001`，2026-07-15 P0-12 回归修复），system scope 读取失败/不支持时跳过。`--from-git-repository` 使用并报告源 `HEAD` 分支，不使用配置默认值。存储根目录解析为 Libra home（`$LIBRA_HOME`，默认 `~/.libra`）时以 `LBR-CLI-002` 拒绝初始化（#472：home 是全局配置/用户状态目录，仓库数据只允许落在项目自身的 `.libra/libra.db`；仓库发现同样不会把 home 误认作仓库）。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 后续 stash 写入同样遵循共享策略：`utils::object::write_git_object` 在临时对象发布前设置只读对象权限，并通过目录句柄设置 fanout 权限；`stash::ensure_stash_directories` 逐级处理 `logs`、`logs/refs`、`refs`，拒绝共享目录的符号链接，不遍历或放宽 vault 路径。非共享对象仍保留 `0666 & umask` 契约。

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/init.rs`。参数/子命令类型包括：`InitArgs`；输出、错误或状态类型包括：`InitError`、`InitOutput`；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；引用路径会读取或更新 SQLite refs、HEAD 与 reflog；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据；AI 路径会读写 session、checkpoint、thread graph 或 agent profile 状态。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/init.rs"]
    B --> C["参数模型<br/>InitArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>reference::ActiveModel (ConfigKind::Head/Branch) / .libra/libra.db / ConfigKv"]
    D --> F["输出与错误<br/>InitError / InitOutput"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`reference::ActiveModel`（直接写入 `ConfigKind::Head` 与 `ConfigKind::Branch` 的 refs 行，无 `Branch` / `Head` 类型实例化）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；Vault/libvault（身份、密钥或 vault-backed 签名边界）；agent checkpoint（Agent 运行快照、回放和 transcript 截断输入）；`ConfigKv`（配置键值持久化行）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-01-19 `ae8c949a`（`add tests(init): handle unwritable parent dir, fix pre-commit hook generation, and clarify HEAD default behavior (#151)`）：基础实现节点：add tests(init): handle unwritable parent dir, fix Libra-owned `.libra/hooks/pre-commit.*` template generation, and clarify HEAD default behavior (#151)；当前实现的主要轮廓可追溯到该提交。该历史节点不表示支持 Git hooks bridge；`.git/hooks` / `core.hooksPath` 仍按 D3 拒绝。
- 2026-06-05 `d29da9bf`（`feat(init): support safe re-initialization of existing repositories`）：该提交曾尝试支持安全重新初始化，但在后续 reconcile 中丢失（[[goal_loop_work_vanished]] 模式）。
- 2026-06-25 (#156)：重新落地安全重初始化。`run_init_internal` 中 `is_reinit()` 命中后改走 `reinitialize_existing()`：`prepare_repository_layout` 补齐缺失模板、重应用 `--shared`、用 `get_db_conn_instance_for_path` 连接现有 DB（而非 `create_database_connection`，后者会拒绝已存在文件），从 config/HEAD 读回 objectformat/initrefformat/repoid/bare/vault.signing/分支填充 `InitOutput`（新增 `reinitialized: bool`），banner 改为 `Reinitialized existing{bare} Libra repository in ...`。`--from-git-repository` 在已存在仓库上拒绝（`InvalidArgument`）；`--object-format` 与现有不符则以 `LBR-REPO-003`（退出码 128）fail-closed 拒绝（匹配前在 SQLite 上使用 `open_database_readonly_without_migrations` 的 `mode=ro` 只读无迁移连接，Redb 使用只读 config store，位于一切布局与迁移副作用之前）；`--initial-branch` 不符仍忽略并 warn。删除了不再可达的 `InitError::AlreadyInitialized` 变体。回归测试 `init_bare_reinit_tops_up_and_preserves_state` / `init_worktree_reinit_tops_up_and_preserves_state`。
- 2026-06-05 `901b433b`（`feat(init): persist core.sharedRepository and isolate vault.db from --shared chmod`）：功能演进：persist core.sharedRepository and isolate vault.db from --shared chmod；该节点扩展了当前命令可用的参数或行为。
- 2026-07-09（plan-20260708 P0-10）：当前 main 重新核对后修复 `--shared` 语义漂移：`parse_shared_mode()` 在任何仓库写入前解析并拒绝不可遍历 numeric mode（如 `0660`）；fresh init 的 `init_config()` 与 reinit 的 `persist_shared_repository()` 都持久化规范化后的 `core.sharedRepository`；Unix `apply_shared()` 复用解析结果，继续跳过 vault 数据库及 sidecar。回归测试 `compat_init_shared_mode`。
- 2026-07-10（plan-20260708 P1-05a）：省略 `-b/--initial-branch` 时，`run_init_internal` 通过严格级联读取 local → global → system 的 `init.defaultBranch`（变量名大小写不敏感并保留空值），本地/全局加密值先解密，未设置时才使用 `main`；system scope 读取失败/不支持时跳过。`--from-git-repository` 在转换前不读取默认分支，转换后从实际 `HEAD` 读取并填充 `initial_branch`。空值/非法分支在仓库布局写入前返回 `LBR-CLI-002`，本地/全局配置数据库读取失败返回 `LBR-IO-001`（例外：schema 比二进制新的全局配置库在一次性警告后被跳过，见 `LBR-CONFIG-001`，2026-07-15 P0-12 回归修复）。回归测试 `compat_config_defaults_semantics`、`compat_config_defaults_edge_cases`。
- 2026-06-07 `99c39206`（`fix(init): close compatibility plan gaps`）：实现修正：close compatibility plan gaps；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`GIC-02`/`GIC-14`）：重初始化支持有界 `-c includeIf.onbranch` 预检，并确保全局 `--bare` 继承与现有仓库 `core.bare` 不可变性。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/init.md`。
- Synopsis：`libra init [OPTIONS] [DIRECTORY]`。
- 公开参数/子命令包括：`[DIRECTORY]`、`--bare`、`-b, --initial-branch <INITIAL_BRANCH>`、`--object-format <format>`（`sha1`/`sha256`/`blake3`；Convert 仅 SHA-1→SHA-1；reinit 禁换算法）、`--from-git-repository <path>`、`--vault <VAULT>`（`CS-02` / `ADR-CS-01`：默认初始化 vault 密钥但不写入 `vault.signing=true`，新仓 `InitOutput.vault_signing=false`、人类输出 `signing: disabled`；提交签名按「最后出现的 CLI 签名标志 > `commit.gpgSign` > 显式 `vault.signing=true` > 默认不签名」决策；既有仓的 `vault.signing=true` 保持不变）、`--template <template-directory>`、`--shared[=<MODE>]`、`--ref-format <REF_FORMAT>`（`files`/`reftable`/`strict`/`filesystem`，配合 `GIT_DEFAULT_REF_FORMAT` 与空值 `--ref-format=` 重置，`R261209-01`）、`--ref-storage-format <format>`（`files`/`reftable`/`sqlite`/`redb`）、`--separate-git-dir <PATH>`（非裸指针布局 + `core.worktree`）、`-q, --quiet`。新仓库省略 `-b/--initial-branch` 时使用 local → global → system 的 `init.defaultBranch`，否则回退到 `main`；Git 转换使用并报告源仓库 `HEAD` 分支。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | Recurse submodules | 原始对照：git init + git submodule init；相关参数/替代：不适用；当前说明：不适用 (submodules not 支持)。 后续实现时需要补对应回归测试并同步兼容矩阵。 |
| ✅ 已实现 | 安全重新初始化（在已存在仓库上再次 `init`） | `git init` 风格：打印 `Reinitialized existing{bare} Libra repository in ...`、补齐缺失标准布局（模板/目录）、重应用 `--shared`，并完整保留现有数据库（config/HEAD/refs/objects/vault/repoid）。`reinitialize_existing()` 用 `get_db_conn_instance_for_path` 连接现有 DB，从 config/HEAD 读回身份/格式填充 `InitOutput`（`reinitialized=true`）。`--from-git-repository` 在已初始化仓库上拒绝；`--object-format` 不符则在一切布局与迁移副作用前以 `LBR-REPO-003`（退出码 128）fail-closed 拒绝（SQLite 经 `open_database_readonly_without_migrations` 的 `mode=ro` 只读无迁移连接读取已存格式）；`--initial-branch` 不符仍忽略并 warn。删除了不再可达的 `InitError::AlreadyInitialized` 变体。回归测试 `init_bare_reinit_tops_up_and_preserves_state` / `init_worktree_reinit_tops_up_and_preserves_state`。 |
| ✅ 已实现 | 存储路径非目录前置检测（#473 IN-03） | `ensure_storage_paths_are_directories()` 在 `is_reinit()` 与任何文件系统/数据库写入之前对目录型存储路径做 `symlink_metadata` 校验（非 bare 检查 `.libra`；bare 仅检查 `objects`/`info`/`hooks`，`libra.db` 按设计为普通文件不触发该错误）；遇到普通文件或符号链接时返回 `InitError::StoragePathNotDirectory`（`LBR-REPO-002`，退出码 128），不打印 `Reinitializing` 且零写入；目标路径本身为普通文件返回 129（`LBR-CLI-002`）。回归：`command::init::tests::ensure_storage_paths_allows_bare_libra_db_and_rejects_dir_collisions`、`test_init_storage_path_not_directory_matrix`、`test_init_template_rejects_symlinked_storage_before_copy`。 |
| ✅ 已实现 | 未知已存对象格式 fail-closed（#473 IN-13） | 当已有仓库的 `core.objectformat` 不能被 `object_format` 解析时，reinit 通过与 IN-02 相同的只读无迁移连接（SQLite `mode=ro`，Redb 只读 config store）返回 `InitError::UnknownObjectFormat`（`LBR-REPO-002`，退出码 128），绝不将其回落为 `sha1`，不执行任何模板/布局 top-up 或 schema 迁移，目标目录与数据库字节保持不变。回归：`test_init_reinit_unknown_stored_format`。 |
| ✅ 已实现 | `--shared` 权限计算、配置持久化与后建模式/错误传播（#473 IN-04/IN-05/IN-06/IN-20） | 支持 `--shared[=<MODE>]`（无值默认为 group）；通过 `crates/libra-core/src/utils/shared_perm.rs` 按 Git `calc_shared_perm` 语义分别计算文件与目录权限（文件叠加共享位、可执行文件复制读位到执行位、目录加 setgid 并确保可遍历）；共享模式对后续写入生效（group 下新松散对象 `0444` 与 fanout 目录 `2775`、`0640` 下对象 `0440` 与 fanout 目录 `2750`、repack 的 `.pack`/`.idx` `0444` 与 `objects/pack` `2775`、数据库 `libra.db` 与 sidecar `0664`/`0640`、`index` `0664`/`0640`），非共享仓库保持默认 umask 模式且不设置 setgid；IN-06 将 `pack_writer.rs`、`db.rs`（`create_database` 与 `write_transaction`）、`add.rs` 及 `shared_perm.rs` 中原有的错误丢弃全部改为带路径上下文的 `?` 传播（配置读取失败返回 `LBR-IO-001`，pack/数据库/写事务/索引 `chmod` 失败返回 `LBR-IO-002`）；`true`/`group`/`1` 保存为 `1`，`all`/`world`/`everybody`/`2` 保存为 `2`，numeric mode 校验 owner 读写权限后按 `0666` 掩码保存为 `0%o`（如 `0660`）；`umask`/`false`/`0` 不持久化并在 reinit 时移除；兼容读取旧版值并在 reinit 时改写；未传入参数时按 local → global → system 级联读取 `core.sharedRepository`。带回归测试（`test_shared_repo_later_writes_matrix`、`test_shared_repo_config_read_failure_is_reported`、`test_shared_repo_pack_chmod_failure_is_io_error`、`test_shared_repo_create_database_chmod_failure_is_io_error`、`test_shared_repo_write_txn_chmod_failure_is_io_error`、`test_shared_repo_index_chmod_failure_is_io_error`、`test_shared_repo_fanout_dir_mode`、`test_shared_repo_0640_object_mode`、`test_shared_repo_unshared_object_mode`、`test_shared_repo_repack_pack_mode`）。 |
| ✅ 已实现 | 元数据写入点权限遵循与守卫（#473 IN-07） | 穷举 `.libra` 写入点并按 ER-IN-03 归类：遵循共享模式写入点包括 `COMMIT_EDITMSG`、`index`、`libra.db` 与 sidecar、`info/operation-pointer.json`、`info/*.lock`（租约目录）、`maintenance.lock`、`object-index-repair*` 与 stash 目录；必须 owner-only 的 allowlist 包括 `vault.db*`、私有凭据缓存，永不放宽。`commit.rs`（`COMMIT_EDITMSG`）、`lease.rs`、`maintenance_lock.rs`、`client_storage.rs` 均改为带路径上下文的错误传播（配置读取 `LBR-IO-001`，`chmod` 失败 `LBR-IO-002`），同时保持 `working_copy.rs:105` 的 `?` 与 `stash.rs:2161` 的 `map_err`。由 `compat_shared_repo_permissions` 守卫与 `test_shared_repo_metadata_matrix`、`test_shared_meta_*`（6 项失败注入用例）覆盖。 |
| ✅ 已实现 | 模板来源级联、默认对象格式来源与 `gitdir:` 指针源（#473 IN-08/IN-09/IN-18/IN-10） | 模板来源按 `--template` > `GIT_TEMPLATE_DIR` > `init.templateDir`（严格级联 + `~/` 展开到 `HOME`）> 内置默认解析，缺失 `GIT_TEMPLATE_DIR` 返回 `TemplateNotFound`（`LBR-IO-001`），配置读取失败沿用 `LBR-IO-001`，模板内 `config` 文件仅作为普通文件复制不作为 Libra 配置生效（回归：`test_init_template_sources_matrix`、`test_init_template_home_expansion`、`test_init_template_missing_env_is_not_found`、`test_init_template_config_read_failure`、`test_init_template_config_file_is_not_applied`）。新仓库默认对象格式按 `--object-format` > `GIT_DEFAULT_HASH` > `init.defaultObjectFormat` > `sha1`（含 `blake3`），非法配置告警回落 `sha1`，非法环境返回 `LBR-CLI-002`（129，零写入），reinit 与 `--from-git-repository` 绕过默认来源（回归：`test_init_default_object_format_sources_matrix`、`test_init_default_hash_blake3`、`test_init_reinit_ignores_default_hash`、`test_init_from_git_ignores_default_hash`）。`--from-git-repository` 经 `convert::resolve_git_source_dir` 支持绝对与相对 `gitdir:` 指针文件并拒绝非法指针及 linked worktree 私有目录（`LBR-CLI-003`/129，零写入；回归：`test_init_from_git_gitdir_file_matrix`、`test_init_from_git_relative_gitdir`、`test_init_from_git_linked_worktree_private_gitdir`）。 |
| ✅ 已实现 | 上游测试覆盖映射与账本（#473 IN-12） | 更新 `tests/compat-ledger/t0/t0001-init.toml`（96 行，1:1 对应可读上游 `750f5de7` 的 96 行 `test_expect_success`）与 `tests/compat-ledger/t1/t1301-shared-repo.toml`（15 行，1:1 对应可读上游的 15 行 `test_expect_success`，循环不展开），并通过 `compat_ledger_schema`、`test_t0001_plain_bare_reinit_ports`、`test_t0001_directory_creation_ports`、`test_t0001_initial_branch_ports`、`test_init_issue473_verified_ok_guards`、`test_t1301_ports` 完成移植与回归验证。 |
| ✅ 已实现 | `init.defaultBranch` | CLI 未传 `-b/--initial-branch` 时，新仓库按 local → global → system 级联读取 `init.defaultBranch`（变量名大小写不敏感并保留空值，本地/全局加密值先解密）；CLI 显式分支优先；配置缺失回退到 `main`；本地/全局空值/非法分支返回 `LBR-CLI-002`，读取失败返回 `LBR-IO-001`（例外：schema 比二进制新的全局配置库在一次性警告后被跳过，见 `LBR-CONFIG-001`），system scope 失败/不支持时跳过。Git 转换从实际 `HEAD` 报告分支，不使用默认值。带回归测试 `compat_config_defaults_semantics`、`compat_config_defaults_edge_cases`。 |
| ✅ 已实现 | Libra home 与仓库存储严格分离（#472；2026-09-19 GCX-01 扩展） | 全局配置存 `<XDG_CONFIG_HOME 或 ~/.config>/libra/config.db`（legacy `~/.libra/config.db` 在自动迁移前仍是回退）；仓库数据只存 `<repo>/.libra/libra.db`。`run_init_internal` 同样拒绝全局配置目录及其子目录。`run_init_internal` 在 reinit 检测前拒绝存储根目录解析为 Libra home（`$LIBRA_HOME`，默认 `~/.libra`）的初始化（`LBR-CLI-002`）；仓库发现（`is_valid_storage_dir` / `try_get_paths_full`）跳过 Libra home，即使其中残留 `libra.db` 也不会被当作仓库读取（修复 home 下 `libra init` 报 `no such table: config`）。legacy `config` 表缺失时级联回退读取按"无值"处理（迁移 `2026090601_legacy_config_table` 在打开时自愈补表）。带回归测试 `test_global_libra_home_is_never_repository_storage`、`legacy_config_fallback_tolerates_missing_table`、`init_from_home_ignores_libra_home_artifact_and_honors_global_config`、`init_refuses_to_initialize_inside_the_libra_home`。 |
| ✅ 已实现 | Git 转换事务标记、错误/信号回滚与强杀安全重试（#487 IG-02 / IG-03，ADR-IG-02 / ADR-IG-03 / ADR-IG-05） | `ConversionGuard::begin` 前移至 `prepare_repository_layout` 之前（`begin` 或 `fsync_dir` 失败立即清理新建 `root_dir`/`target_dir`，绝不留无标记残留）；`write_marker`/`clear_marker` 传播 `fsync_dir` 错误；`convert.rs` 在 `convert_gitignore_files_to_libraignore` 写入前把全部根/嵌套新建 `.libraignore` 登记到 `created`（预置用户 `.libraignore` 不入清单）；激活全部 5 个 `LIBRA_TEST=1` failpoint stage（`after-layout`/`after-database`/`after-fetch`/`after-setup`/`after-vault`）；Unix `SIGINT`(130)/`SIGTERM`(143) 与普通错误（含 `--vault true` 失败调 `rollback_failed_vault_init`）逆序回滚且不跟随 symlink；回滚失败时保留原始错误码与 `CONVERSION_IN_PROGRESS` 标记并附 warning 与手工恢复命令；`decide_retry` 拒绝损坏/未知版本标记、symlink 存储根、存活 owner（`LBR-CONFLICT-002`）、不可验证 owner 与源不一致（`LBR-REPO-003`）；`move_aside` 碰撞时递增 `-1`/`-2`…，并由 `preflight_conversion_retry` 交接实际旁路路径到 `InitOutput.warnings`（人类与 JSON 均可见）。回归：`command::init::tests::begin_conversion_guard_*`、`command::init_conversion::tests::*`、`init_conversion_test`（M-FAIL F1–F9、M-CRASH C1–C13）。 |
| ✅ 已实现 | 静态末级符号链接环扫描不触发 ELOOP（#550 IN-01，ADR-IN-01） | `WorkspaceSnapshotter::hash_file` 在 worker 散列前后改用 `symlink_metadata`（不跟随末级符号链接并保持 worker `beneath` 散列与超时预算），使 Unix 含静态互指环（`loop1 -> loop2` / `loop2 -> loop1`）、自环或悬空链接的工作区在 `init` 重初始化及 `add` 等共享快照扫描中按链接目标文本散列而不报 `ELOOP`，同时保持 `init` 布局守卫不变。回归：`in01_reinit_loop`、`in01_add_loop`、`in01_index_mode`、`in01_index_blob`、`in01_dangling_hash`、`in01_self_hash`、`in01_changed_link_partial`、`in01_changed_link_excluded`、`in01_add_plain_with_loop`、`in01_add_dangle_with_loop`、`in01_loop2_index_mode`、`in01_loop2_index_blob`。父目录固定与并发竞态/ABA 仍记为 DEFER-IN-01。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。


**`clone --separate-git-dir` 指针布局（2026-11-20，CL-28）：** `.libra` 为 `gitdir:` 指针文件时，`src/cli.rs::command_preflight` 在分发前以 `LBR-UNSUPPORTED-001` 默认拒绝本命令，因此不会写错目录；放行名单与逐变体判定见 `docs/development/commands/_compatibility.md` 的「指针布局：命令放行清单」。

reinit warns with git's ignored initial-branch line.

Missing or unreadable `--template` paths warn (`warning: templates not found in <path>`) and continue with the empty-template layout.

版本 1 校验 `extensions.objectformat` 取值与 `core.objectformat` 一致，并校验 `extensions.refstorage`：`files` 接受、`reftable` 不支持、其它值非法；`config` 仍豁免以修复。
- 2026-12-06（Wave AE `GIC-16` / `#948`）：非 sha1（`sha256`/`blake3`）仓库写入 `repositoryformatversion=1` + `extensions.objectformat`；仓库打开预检识别 `extensions.noop`（`TC-1706`）。
## Wave AF & R261209-01（`GIC-01` / `CFP-07` / `CFP-13` / `#550`）

- `GIC-01` + `R261209-01`（`#550`）：`--ref-format=files|reftable` 与 `GIT_DEFAULT_REF_FORMAT=files|reftable`（含空值 `--ref-format=` 重置）已贯通至对应 `RefStorageFormat`（`extensions.refstorage` + `core.repositoryformatversion=1` + 重初始化不匹配检查），同时保留 `--ref-format=strict|filesystem` 向后兼容（`TC-1708`/`TC-1709`）；`crates/libra-core/src/internal/operation/snapshot.rs` 完成 `DEFER-IN-01` `beneath` 加固与 `DEFER-IN-03` Windows 重解析点（`FILE_FLAG_OPEN_REPARSE_POINT` / `GetFinalPathNameByHandleW` / `beneath` / stat 短路跳过）防逃逸加固。
- `CFP-07`（`#740`）：交付非裸 `init --separate-git-dir`、`core.worktree` 持久化并移除 `pointer_layout_permits` 写限制。
- `CFP-13`（`#750`）：新增 `src/internal/ref_storage_format.rs` 支持 `--ref-storage-format=files|reftable|sqlite|redb`、`extensions.refstorage` 与 `core.repositoryformatversion=1` 校验。
- `D25`（`_compatibility.md`）：仅保留 `init --separate-libra-dir` 与 `init --recurse-submodules` 拒绝；`--separate-git-dir` 与 `--ref-format=files|reftable` 已分别交付。
