# `libra config` 开发设计

## 命令实现目标

`libra config` 的目标是读取和修改 Libra 配置，覆盖 worktree/local/global/system 作用域、多值项、section、类型化输出和机器可读格式。实现需要尊重 SQLite/Vault 存储边界，避免把配置安全性降级为可任意文本编辑，并把 Git 文本配置中的编辑、includeIf 等差异列为兼容缺口（`-z`/`--null` 输出已实现）。


## 配置错误的只读处理

必需的 Global/System 配置库含未来版本的 schema 或不支持的迁移 receipt 时，返回 `LBR-CONFIG-001`。保留 `install_command` 字段，仅输出只读指引。请原样保留当前二进制文件、安装目录、所有配置库、状态文件和仓库。核实最初的安装来源后，联系可信的 Libra 支持渠道，单独申请批准版本变更或恢复操作。此状态下不提供安装命令。禁止手工修改 SQLite receipt。

若 `{LIBRA_HOME}/upgrade/settings.json` 不可读或已损坏（`LBR-UPGRADE-001`），请保留原文件和当前安装，核实原始安装来源和设置来源，并联系可信的 Libra 支持渠道，单独申请批准恢复操作。此错误不提供安装命令。切勿为清除错误而改写、重新生成或删除该文件。

## `core.objectformat` 本地写禁门（B3-11）

本地 scope 的 `config` 变更动词不得再改写 `core.objectformat`（ADR-B3-01）：`set`、裸 positional、`--add`、`--unset`、`--unset-all`、`--remove-section core`、涉及 `core` 的 `--rename-section`，以及导入内容含该键（变量名大小写不敏感）的 `import`，一律 `LBR-CLI-002` 拒绝；`import` 为原子拒绝。算法仅能在 `init`/`reinit` 时选定。global/system 上的同名键不被仓库命令消费，本门不改其行为。拦截层在 `src/command/config.rs`（`ScopedConfig` + section/import 路径），**不**在 `ConfigKv`（避免阻断 init）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。vault-backed local/global config 已支持；section 操作 `--remove-section <name>` / `--rename-section <old> <new>`（事务化，采用 Git 的 section/subsection 身份而非裸前缀——`--remove-section branch` 删除 `branch.<key>` 但不动 `branch.feature.*` 子节）已支持；`-z`/`--null` NUL 分隔输出（get/get-all 输出 `value\0`，`--get-regexp`/`--list` 输出 `key\nvalue\0`，`--name-only` 输出 `key\0`，`--show-origin` 前缀 `origin\0`）已支持；读取与设置时的类型规范化 `--type=<bool|int|path>` 及 `--bool`/`--int`/`--path` 快捷方式（bool 变体→true/false、int 的 k/m/g 1024 倍率、path 的 `~`/`~/` 展开；set 时在存储前校验+规范化，非法值报错不写入）已支持；`--system` 作用域（`/etc/libra/config.db`，可经 `LIBRA_CONFIG_SYSTEM_DB` 覆盖，级联优先级最低；vault 加密密钥与 `import` 在该作用域被拒绝）已支持；editor round-trip 和 includeIf 尚未完整支持。global 作用域路径为 `<XDG_CONFIG_HOME 或 ~/.config>/libra/config.db`（各平台一致，含 macOS；本仓库 2026-09-19 GCX-01），legacy `<home>/.libra/config.db` 在被迁移前仍是活动回退（`migration_pending`），第一条真正读写 global 配置的命令会以「目录锁 + 只读 `VACUUM INTO` 快照 + `integrity_check`/receipt/行数校验 + 同目录 `rename`」把它一次性复制到新路径（GCX-02），legacy 文件原样保留为降级备份、失败时读回退并告警、写 fail-closed（`LBR-IO-002`）；`LIBRA_CONFIG_GLOBAL_DB` 仍是逐字覆写并禁用迁移；全域 vault unseal key 同域迁移到 `<config dir>/libra/vault-unseal-key`（0600/0700，复制不轮换，两份内容不同时 fail-closed），per-repo `~/.libra/vault-keys/<repo-id>` 与 `~/.libra/tmp` 位置不变（GCX-03）；`config path --json` / `doctor --global-schema` 的 `path_source` 取 `LIBRA_CONFIG_GLOBAL_DB`/`xdg`/`home`/`legacy`，并新增 `legacy_path`/`legacy_exists`/`migration_pending` 字段。

- 裸读 `libra config <key>`（单个位置参数、无值）是**读取**，与 `git config <key>` 一致：不带 `--default` 时 `resolve_command_typed` 走 `ResolvedCommand::Set { value: None, explicit_set: false }` 并由 `handle_set` 转 `handle_get`（`reveal=false`）；带 `--default`/`-d`（且无值/写旗标）时直接解析为 `ResolvedCommand::Get { default: Some(...), .. }`，复用完整的 scope 级联（仓外自动跳过 local scope）、`--type`、`-z`、`--json`/`--machine` 与 `--file` 路径，缺失回退通过共享 `format_scope_origin_prefix` / `emit_default_fallback_value` 输出 `command line:`（`--show-origin`）与 `command`（`--show-scope`），且在 `src/cli.rs` 中由 `config_command_is_read_only` / `operation_class_for_command` / `command_preflight` 归类为 `MutationClass::ReadOnly`。**有意差异**：受保护 key（`is_sensitive_key`）保留交互式安全赋值路径而非读取，组合 `--default` 时直接拒绝而不提示或写入，非交互环境报 protected-key 错误 + exit 2，已登记进 `COMPATIBILITY.md` 的 config 行。`has_encrypted`（该 key 已存有密文）**只在显式赋值**（`config set <key>` / `--add`，即 `explicit_set=true`）时才推断为赋值意图——否则一个普通 key 一旦存了密文就再也读不出来，只会报「missing value for protected key」。回归：`tests/command/config_test.rs` 的 13 个 `config_bare_read_*` 与 `issues/549.md` 的 `cg01_*` / `cg02_*` 矩阵。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- Schema 角色与恢复：global/system 配置连接使用 `DatabaseRole::GlobalConfig/SystemConfig` 及独立 configuration ledger，不运行 Repository migration；local 配置仍属于 Repository。`doctor --global-schema` 在 `src/command/config/doctor.rs` 只读诊断，默认 `repair_eligible=false`。配对的 `--repair --confirm <canonical-path>` 由独立 `repair.rs` 处理，仅在已注册 producer-format 指纹、私有 Unix 路径与锁检查通过后执行一致性备份；备份验证后，在同一物理连接的 SQLite 写事务内重验并初始化 configuration ledger，调用唯一 `db::write_configuration_barrier`。不读配置值、不打开 Vault/System/Repository DB；不运行自动升级或 Repository recovery。CLI 的 Repository scope census 保持只读以绕过仓库资源，但明确 repair 的 operation class 是 `LibraStateMutation`，不可把它当作无副作用诊断。
- 恢复契约与验证：完整边界见 [database-migration-scope.md](../internal/database-migration-scope.md) 和[用户 config 文档](../../commands/config.md)。格式 attestation 不证明历史 writer，未知/超长/内嵌 NUL 元数据拒绝；backup、原子事务、WAL、并发拒绝与 secret-free 门归 `compat_global_config_schema_future` / `db_migration_test`；hash-pinned 旧 reader 拒写由 `old_reader_oracle_test` 的显式 opt-in gate 证明。故障门仅在 `test-upgrade` + `LIBRA_TEST=1` 下编译/启用，release 不含 hook；测试仅使用临时 fixture。
- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/config.rs`。参数/子命令类型包括：`ConfigArgs`、`ConfigCommand`；输出、错误或状态类型包括：`ConfigListEntry`、`ConfigImportSummary`、`ConfigSshKeyEntry`、`ConfigGpgKeyEntry`（`--json` 序列化），错误通过 `CliError` / `CliResult` 统一传播；主要执行函数包括：`execute`、`execute_safe`、`execute_inner`、`resolve_command`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/config.rs"]
    B --> C["参数模型<br/>ConfigArgs / ConfigCommand"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>ConfigKv / DatabaseConnection / .libra/libra.db"]
    D --> F["输出与错误<br/>CliResult"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`ConfigKv`（配置键值持久化行）；配置层（local/global/system、remote、identity 和运行时设置）；`DatabaseConnection`（SeaORM 数据库连接）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；Vault/libvault（身份、密钥或 vault-backed 签名边界）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史
- 2026-12-04（plan-20261117-commit-signing `CS-03` / `CS-03f` / #781, #783 前置）：`src/command/config.rs::resolve_gpg_program` 改为 `pub(crate) async fn resolve_gpg_program() -> anyhow::Result<Option<String>>`，经 `read_cascaded_config_value_strict` 按 `-c` → local → global → system 严格级联读取 `gpg.program`：未配置/空白返回 `Ok(None)`，前导 `~/` 按 `$HOME` 展开，裸程序名保持原样交由 `$PATH` 查找，local/global 配置库读取失败直接返回 `Err`（`import-gpg-key` 调用方仅在 `Ok(None)` 时回退 `"gpg"`，读错误映射 `LBR-IO-001`）。同步登记 `gpg.format` 在签名路径的严格大小写校验契约（仅精确小写 `openpgp`/`ssh`/`x509`，`x509` 报 `LBR-UNSUPPORTED-001`，非法值报 `LBR-CLI-002`）。回归：`command::config::tests::resolve_gpg_program_contract`、`command::config_test::gpg_import_uses_default_program_when_unset`。
- 2026-12-03（plan `issues/557.md` Phase 2/Final `CO-30`/`CO-10`/`CO-32`/`CO-33`/`CO-35`/`CO-11`/`CO-03`/`CO-12`/`CO-01`/`CO-15`/`CO-08`/`CO-09` / #557，全部 32/32 编码卡收口）：在 `src/command/switch.rs` 接入 `checkout.defaultRemote` 与 `checkout.guess` 覆盖（最后覆盖优先、present-empty 遮蔽持久远端并退出 128、`--no-guess`/`--guess` 优先、零持久化）；在 `crates/libra-core/src/internal/config.rs` 固定 `core_file_mode()` 单恢复点覆盖接线并按 9-site / 6-command census 完成 `add`、`status`（前台/扫描/`--check-dirty` 缓存）、`diff`、`commit`（`-a`/pathspec）、`stash`（整树/pathspec）和 `update-index` 验收，以及非严格 scalar、decrypted scalar、fileMode 拼写循环/默认值、fresh reader、prefix aggregate（`mergetool`）和 subsection aggregate（`merge` driver）全量具名门；在 `crates/libra-core/src/utils/util.rs` 实现活跃覆盖下的 `CONFIG_PATH_CACHE` 读写旁路与 `read_cascaded_config_value_sync` 线程显式重绑可撤销租约和 `RequestScope`；在 `src/command/config.rs` 通过 `ResolvedGetOrigin` 于统一 `handle_get` 路径接入 exact cascade 读取与 `--default` / 裸读联合数据流（`command` / `command line:` 覆盖 human/`-z`/`--json`/`--machine`，显式 scope 不混入 command 覆盖，合法 `config set` 不持久化覆盖），并在 `execute_inner` 分派前新增 `reject_unsupported_cli_config_overrides` 拒绝 `-c` 与 `get-all`/`regexp`/`list`/exact `value-pattern`/`--file` 组合（含显式 scope），同时保留裸受保护键 + `--default` 零提示（真实 PTY 负向验证）零写入合同与 Wave R `CG-01`/`CG-02` 无 `-c` 回归；在 `src/cli.rs` 完成 `CO-15` 受保护覆盖值脱敏加固（规范 key 诊断、`-c=<key>=<val>` 覆盖、前置清理 warning 追踪器与 `classify_parse_error` 纵深脱敏，同时保留普通 history/`config --type`/非严格读取器既有明文非法值回显）。
- 2026-12-03（plan `issues/557.md` Phase 2 `CO-16`/`CO-29`/`CO-31`/`CO-13`/`CO-20`/`CO-34`/`CO-14`/`CO-27`/`CO-28`/`CO-02` / #557）：补齐其余 argv 预扫描入口（`src/command/status/input.rs::normalize_status_argv` 修复短簇附着尾与非 UTF-8 根选项并分离 `global_shorts`、`src/cli.rs` 的 `top_level_merge_subcommand_index`/`canonical_command_name`/`reject_unsupported_single_dash_control`/`find_config_subcommand_start`/`is_joined_non_utf8_root_option`）；将 `crates/libra-core/src/utils/output.rs::OutputConfig::resolve_from_argv`、`src/cli.rs::sanitize_git_dir_and_work_tree_argv`/`ERROR_RENDER_ARGV` 及 `src/main.rs` 全部输出/错误/tracing 入口升级为原始 `OsString` 边界，保留非 UTF-8 操作数位置并区分根 `-c` 与子命令局部 `-c`；在 `src/main.rs` 与 `src/cli.rs` 新增 `ui_config_override_rejection` / `ui_window_launch` 过滤，使带根 `-c` 的 `libra ui` 在进入主线程 GUI 分支前及库 dispatcher 均以无值 `LBR-CLI-002`（exit 129）拒绝；在 `crates/libra-core/src/internal/config.rs` 实现可撤销的 `CliConfigOverrideLease`（`capture_cli_config_override_lease`、`with_cli_config_override_lease*`、`spawn*_with_cli_config_override_lease`、`revoke`/`revoked`/`run_if_active`），隔离所有锁前 worker（`capture`/`upgrade`/`mcp`）与未绑定直接读取器，并保证取消后已复制字符串的受控退出、无输出、无持久化；在 `parse_async_scoped` 入口最前端新增 `reject_protected_root_config_overrides`，基于单一分类器 `classify_protected_cli_override_key`（复用 `is_vault_internal_key` 与 `is_sensitive_key`）在任何别名展开、clap 解析或持久配置库打开之前拒绝全部保留 namespace、vault 类键与通用敏感名，零值泄露；完成 `CO-02` 严格标量级联全 8 项单元与端到端门（`init.defaultBranch`、`init -b`、`merge.log`、`status.branch`）。`CO-30`（`switch`）、`CO-10`/`32`/`33`/`35`/`11`/`03`/`12` 及 `CO-01`/`15`/`08`/`09`（`config` 命令表面）继续归 `REL-CFG-01` 后续波次。
- 2026-12-03（plan `issues/557.md` Phase 1 `CO-05`/`CO-18`/`CO-06`/`CO-19`/`CO-22..CO-26`/`CO-07` + `CO-13`/`CO-14`/`CO-27`/`CO-28`/`CO-02` / #557，紧接 #549 `CG-01`/`CG-02`）：在 `src/cli.rs::Cli` 注册非 global 短选项 `-c <key>=<value>`（`allow_hyphen_values = true`、`ArgAction::Append`，无 `--c`/`--config` 长别名；强制要求 `=`，明确拒绝无值 `-c <key>` 报 `LBR-CLI-002`/exit 129，不实现 Git 隐式布尔 `-c key`），同步扩展 `root_option_takes_separate_value`（支持短旗标簇）、`is_joined_non_utf8_root_option`、`find_subcommand_index`、`extract_git_dir_and_work_tree_overrides` 及 `fsck`/`clone` 前缀扫描，保持六个子命令局部 `-c`、`log` 二次解析顺序/冲突、legacy `config` 连字符位置值及七类 argv 重写不变；在 `crates/libra-core/src/internal/config.rs` 实现 `ConfigOverrideParseError`（含不回显 value 的 `ProtectedKey { key }`）、`split_cli_config_override`、`protected_cli_override_reason`/`is_protected_cli_override_key`（在通用 key 语法校验之前复用 `is_vault_internal_key`/`is_sensitive_key` 与固定保留规则拒绝 `vault.env.*`/`*.privkey`/`vault.unsealkey`/`vault.roottoken*`/`vault.gpg.seckey_enc`/`auth.token.*`/`core.askpass`/`core.objectformat`/`upgrade.*`/`include.*`/`includeIf.*` 及敏感末段名，保留 `pubkey`/`publickey` 豁免）、`ConfigKeyIdentity`、`ConfigOverrideEntry`、`CliConfigOverrides`，以及无进程全局 fallback 的 `tokio::task_local!` 作用域（`with_cli_config_overrides`、`current_cli_config_overrides`、`current_cli_config_override_last`、`current_cli_config_override_all`），并在 `src/cli.rs::parse_async_scoped` 包裹解析后分发体，接入 `read_cascaded_config_value_strict`、`read_protocol_policy_config_value_strict*`、`read_cascaded_config_values_strict`、`read_cascaded_config_entries_strict*`、`read_cascaded_config_keys_by_prefix_strict`、`read_cascaded_subsection_values_strict`、`read_cascaded_config_value`、`read_cascaded_config_value_decrypted`、`read_cascaded_config_value_fresh_conn` 与 `ConfigKv::{get,get_best_effort,get_all,get_var_case_insensitive,get_var_all_case_insensitive}`（严格标量保留 present-empty 且不解密被遮蔽的持久密文；多值级联在 local 后按 argv 顺序追加）。`src/command/config.rs` 的 `config get`/`list` 命令表面接入及桌面 `ui` 前置拒绝归 `REL-CFG-01` 后续卡片。
- 2026-12-02（plan `issues/549.md` `CG-01`/`CG-02` / #549）：在 `src/cli.rs::parse_async_scoped` 于 `Cli::try_parse_from` 之前按顺序运行 `command::config::check_upgrade_raw_argv`（仅把跳过根/config 选项与值后的首个位置操作数判定为候选 key，保留 `upgrade.*` 写拒绝，放行作为值/pattern/`--default` 值的 `upgrade.mode`）、`normalize_legacy_config_argv`（基于真实 clap 元数据保守切分 legacy `config`/`cfg` argv，在 `<key>` 之后插入 `--` 保护 `-trailing-space`/`--get`/`--json=compact` 等负值与类旗标字面值，同时保留裸 key 后的 `-d`/`--default`/`--default=<v>`/`-d<v>`）以及 `prepare_config_argv_for_clap`；并在 `src/command/config.rs` 将裸 key `--default` 路由到 `ResolvedCommand::Get`（受保护键先拒绝不提示不写入）、统一 `format_scope_origin_prefix`/`emit_default_fallback_value` 在 `handle_get`/`serve_config_file`/`handle_list` 的 `command line:`/`command` 与 `-z` 输出，仓外级联跳过 local scope 并在 `src/cli.rs` 标记为 `MutationClass::ReadOnly`。
- 2026-11-30（plan `issues/817.md` `I817-01` / #817）：`ConfigArgs` 以 `#[clap(trailing_var_arg = true, num_args = 0..)] operands: Vec<String>` 取代旧的两/三段式位置参数，并在 `ConfigCommand::Set.value` 上启用 `#[clap(allow_hyphen_values = true)]`，复现 Git 的 `PARSE_OPT_STOP_AT_NON_OPTION` 语义（ADR-I817-01/02/03）：`<key>` 之前仍按 clap 严格识别选项并拒绝未知 flag（`LBR-CLI-002`），`<key>` 之后所有 token（含 `--no-ff`、`-n`、`--get` 等）一律按字面值收集；`strip_first_dashdash` 仅移除首个字面 `--` 以保留既有 `--` 逃逸写法，`parse_operands` 强制操作数上限（`--replace-all` ≤ 3，其余模式 ≤ 2，超限报 `LBR-CLI-002`）。
- 2026-09-20（plan issues/470 FM-03）：新增共享读取 `internal::config::core_file_mode()`（大小写不敏感读 `core.fileMode`/`core.filemode`，Unix 默认 true、非法值 fail-closed 并沿用 `commit.verbose` 的 `CliError::command_usage` 映射）；`index_ext::update_preserving_file_mode` 在 `false` 时保留旧条目 mode、新路径 100644；接入 `add`/`commit -a`/`update-index <path>`，`status` 仅做非法值校验。纯解析函数 `resolve_core_file_mode` 带单测。

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-07-15（plan-20260708 P0-12 回归修复）：`internal::config` 的两条级联读取（`read_cascaded_config_value_strict` 与 `global_config_value`）在 global scope 读取失败时，改为先经 `utils::client_storage::inspect_global_config_schema_future_at_path` 做类型化 future-schema 探测：命中则复用 P0-12 的去重警告（`emit_global_config_schema_future_warning`）并把 global scope 视为未设置继续级联；其它失败保持 fail-closed 原样传播（`LBR-IO-001` 契约不变）。此前 P1-05 家族给 `status`/`branch`/`tag`/`merge`/`commit`/`fetch`/`init`/`diff`/`log` 等命令加的配置默认读取会把 schema-newer 的全局库当普通 I/O 失败，破坏 P0-12「本地命令警告一次并继续」的既定行为（回归由 `compat_global_config_schema_future::local_command_warns_once_and_continues` 钉住）。
- 2026-01-07 `a1366d77`（`feat(config): add --global/--local/--system scope support (#108)`）：基础实现节点：add --global/--local/--system scope support (#108)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-03 `05250fe2`（`feat(config): implement git config parity — multi-value, sections, typed values, output flags (v0.17.1277)`）：功能演进：implement git config parity — multi-value, sections, typed values, output flags (v0.17.1277)；该节点扩展了当前命令可用的参数或行为。
- 2026-05-18 `d1f61a92`（`feat(config): expose resolve_env_sync + wire into libra code provider bootstrap`）：功能演进：expose resolve_env_sync + wire into libra code provider bootstrap；该节点扩展了当前命令可用的参数或行为。
- 2026-05-29 `0d7ae4d9`（`fix(config): reject global key generation`）：实现修正：reject global key generation；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-06-02 `ac845f79`（`docs(config): document git config compatibility matrix and decision ledger (v0.17.1276)`）：文档与兼容口径：document git config compatibility matrix and decision ledger (v0.17.1276)；当前文档按该节点之后的实现状态校准。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`GIC-02`/`GIC-15`）：支持有界 `-c include.path`/`includeIf.{onbranch,gitdir,gitdir/i}`、闭环 `DEFER-CFG-02` 与剩余 `-c` 读取器，以及 `!` shell 别名与 Git 布局 `[alias]` 只读回退。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/config.md`。
- Synopsis：`libra config [OPTIONS] [key] [value] [COMMAND]`。
- 公开参数/子命令包括：`set`、`get`、`list`、`unset`、`import`、`path`、`edit`、`generate-ssh-key`、`generate-gpg-key`、`--local`、`--global`、`--worktree`、`-d, --default <DEFAULT>` 等（另含隐藏 Git 兼容标志 `--get`、`--get-all`、`--unset`、`--unset-all`、`-l, --list`、`--add`、`--import`、`--get-regexp`、`--show-origin`、`--remove-section`、`--rename-section`、`-z`/`--null`、`--type`/`--bool`/`--int`/`--path`）。`--type`/`--bool`/`--int`/`--path`（互斥；`resolve_value_type`）对 get/get-all/get-regexp（读时规范化）与 set（写时校验+规范化，与 git `config --type` 一致：`yes`→`true`、`1k`→`1024`、`~/x`→展开路径；非法值报错且不写入）有效，其它模式报 129。`--remove-section <name>` / `--rename-section <old> <new>` 经 `ScopedConfig::get_connection` + sea-orm 事务执行：先 `begin()`，再在事务内 `get_by_prefix_with_conn` 取候选并用 `key_in_section` 过滤为精确 section 成员（Git section/subsection 身份，非裸前缀），rename 先 `add_with_conn` 到 `new.<name>` 再 `unset_all_with_conn` 旧 key，全部一个事务内提交；空 section 报 “No such section”（exit 128），rename 同名（exit 2）或目标 section 已存在（exit 128，避免合并与加密标志继承）均拒绝。`--system` 已支持：作用域 DB 为 `/etc/libra/config.db`（可经 `LIBRA_CONFIG_SYSTEM_DB` 覆盖），级联优先级最低（`CASCADE_ORDER = [Worktree, Local, Global, System]`）；`get_config_path`/`ensure_config_exists`/`get_connection`（经 `SYSTEM_CONFIG_CONN` 缓存）镜像 Global 实现，写入通常需提升权限。级联读取在 `path.exists()` 处跳过不存在的系统 DB，且 `should_skip_config_scope_read_error` 对 System 一律跳过（避免不可读的 `/etc/libra/config.db` 破坏所有读取）。vault 加密密钥（`vault.*`/`--encrypt`）在 System 作用域被拒绝（root 拥有的 unseal key 的权限隔离问题）；SSH/GPG key 生成沿用 `reject_global_key_generation`（仅 local）。
- plan-20260921 新增三张 Libra 专属子命令（仅 local）：**`vault.signing` 语义**——首度导入且该键**未设置**时置 `true`（ADR-VG-12 §1）；**显式值一律尊重**（`false` 时保留并给可操作提示）；`generate-gpg-key` 亦会置 `true`；**同指纹重复导入幂等**（`config_import_gpg_key_...` 系列门）；**移除活动 key 必须 `--force`**，否则拒绝并点名该旗标；`export-gpg-key` **拒绝** `--json`/`--machine`/`--quiet`（`LBR-CLI-002`，门 `config_export_gpg_key_rejects_json_machine_and_quiet`）；**签名在无公钥时 fail-closed**（`vault.gpg.pubkey` 与 `generated_pubkey` 双双缺失 → 报错并给恢复提示，不出未签名提交/标签）；**注意首用路径**——`init` 已生成活动签名 key，故文档示例一律带 `--replace`（实测：省略即 `LBR-CONFLICT-002`，沙箱取证）；移除路径会把被移除 key 的公钥归档为 `vault.gpg.history.<FPR>.pubkey`（既有历史行只增不删，门 `removal_preserves_existing_history_rows`）；`import-gpg-key [--list|--key <fpr>|--file <path>|--passphrase-file <path>|--replace]`（GnuPG home 发现或 armored 文件导入；`--list` 零写入；多候选必填 `--key`）、`export-gpg-key [--fingerprint|--out <path>]`（仅公钥；`--out` 临时文件+rename 原子替换）、`remove-gpg-key [--force]`（写历史行→删 allowlist 键→恢复/清空活动公钥→`source=generated`；**四步在单个 SQLite 事务内**，任何一步失败即整体回滚、导入密钥原样保留——四步各有一条故障注入门 `config_remove_gpg_key_inject_failure_{history,delete_imported,restore_pubkey,source}`）。导入私钥以 `vault.gpg.seckey_enc`（`encrypted=true`，unseal key 派生 AES-GCM）持久化，并在 get/bare-read/list/JSON/`--show-origin` 全路径 predicate-first 脱敏为 `<REDACTED>`，`--reveal` 拒绝；`is_vault_internal_key` 已显式包含该键。签名按 `vault.gpg.source` 分派（`imported` 走进程内 `pgp` 解保护证书 + `signing_key_id` 选 (sub)key；**生成路径在 `vault.gpg.pubkey` 与 `vault.gpg.generated_pubkey` 双双缺失时 fail-closed 并给恢复提示，绝不出产事后不可验证的签名**），验证与 source 无关，按固定允许列表（活动 → `generated_pubkey` → 历史，指纹字典序）进程内验签。`generate-gpg-key` 改用版本化键名 `libra-signing-<unix-ns>`（碰撞 probe 重试 ≤8）并先把当前活动公钥归档到 `vault.gpg.history.<FPR>.pubkey`，随后依序写 `generated_pubkey`/`generated_key_name`/`pubkey`/`source=generated`，各步 config 写错误一律传播（不再吞掉）；`source=imported` 时 generate 不再 fail-closed，而是执行该迁移。详见下方缺口表。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | `--system` 作用域 | 原始对照：git config --system；当前说明：已实现纯配置的系统级作用域 `/etc/libra/config.db`（可经 `LIBRA_CONFIG_SYSTEM_DB` 覆盖），级联优先级为 `[Worktree, Local, Global, System]`，System 最低，镜像 Global 的 path/ensure/connection（`SYSTEM_CONFIG_CONN` 缓存）；纯配置 `get`/`set`/`list`/`unset`/`path` 支持。vault 加密密钥（`vault.*`/`--encrypt`）在该作用域被拒绝（`LBR-CLI-002`，root 拥有的 unseal key 权限隔离问题），且 `import --system` 整体被拒绝（import 会对敏感键自动加密）；`handle_set` 在任何 DB 访问前对 system vault 写入做预检，使被拒写入不会创建 `/etc/libra/config.db`。带集成测试 `test_cli_config_system_read_write`、`test_config_system_scope_roundtrip_and_vault_rejection`、`test_config_cascade_system_is_lowest_precedence`、`test_config_scope_system_errors`（vault + import 拒绝）、`test_config_system_rejected_vault_write_does_not_create_db`。 |
| ✅ 已实现 | 编辑器编辑 | `config edit` / `-e` / `--edit` 导出 `0600` Git 格式临时文件，校验后按差异写回；加密条目为只读 `<REDACTED>`；语法错误零写入并保留临时文件路径。 |
| ✅ 已实现 | 类型转换（读取与设置时） | `--type=<bool\|int\|path>` 与 `--bool`/`--int`/`--path` 快捷方式（`resolve_value_type` + `canonicalize_typed_value`）：bool（yes/true/on/1→`true`，no/false/off/0 与显式空值→`false`，否则报错；不裁剪空白，故 ` true ` 报错）、int（可选 k/m/g 1024 倍率，非整数/含空白报错）、path（`~`/`~/` 展开 home，`~user` 不支持原样返回）。作用于 get/get-all/get-regexp（含 `--default`，读时规范化）**与 set（写时）**：set 路径在 `handle_set` 中于加密前用同一 `canonicalize_typed_value` 校验+规范化 `resolved_value`（非法值报错且不存储），与 git `config --type` 在 set 上的行为一致。applicability 检查移至 `resolve_command` 包装器（resolve 后判定 cmd 是否 Get/Set）；非 get/set 模式仍报 129；未知 `--type` 报 129。与 `-z`/`--json` 组合正常。带集成测试 `test_config_typed_get`（读）与 `test_config_typed_set`（写：bool yes→true、int 1k→1024、path ~/ 展开、非法不存、`--type --unset`→129）。 |
| ✅ 已实现 | NUL 分隔输出 `-z`/`--null` | `ConfigArgs.null`（`global=true`）线程到 `ResolvedCommand::{Get,List}` 与 `handle_get`/`handle_list`：get/get-all → `value\0`；`--get-regexp`/`--list` → `key\nvalue\0`；`--name-only` → `key\0`；`--show-origin` 前缀 `origin\0`。`--json` 优先于 `-z`。`-z` 与 Libra 专有的 `--ssh-keys`/`--gpg-keys`/`--vault` 汇总视图组合时报 `command_usage`（exit 129，无 `key\nvalue\0` 映射），仅作用于标准 key/value 输出。带集成测试 `test_config_null_terminated_output`（精确字节断言）。 |
| ✅ 已实现 | 重命名/删除 section | 采用 Git section/subsection 身份（`key_in_section`：section=首个 `.` 前、name=末个 `.` 后、subsection=两者之间）。`--remove-section <name>` 删除该 section 的 key（`--remove-section branch` 只删 `branch.<key>`，不动 `branch.feature.*`）；`--rename-section <old> <new>` 把 old section 的 key 搬到 new（保留 value 与加密标志，多值顺序由 `get_by_prefix_with_conn` 的 `(Key,Id)` 排序稳定保留，目标 section 已存在则拒绝以避免合并/标志继承）。均在单个 sea-orm 事务内（含存在性检查），空 section→exit 128，rename 同名/目标已存在→exit 2/128。带集成测试 `test_config_remove_and_rename_section`/`test_config_section_ops_exact_git_semantics`/`test_config_rename_section_preserves_multivalue_order`。 |
| 兼容差异项 | 条件配置 | 原始对照：includeIf；相关参数/替代：[[when]] blocks；当前说明：不支持。 后续实现时需要补对应回归测试并同步兼容矩阵。 |
| ✅ 已实现（Libra-only，intentionally-different） | 保留命名空间 `upgrade.*`（plan-20260714 §A.3） | 自动升级配置存储在 `{LIBRA_HOME}/upgrade/settings.json`（`internal::upgrade::settings`，原子写 + Unix 0700/0600 权限；`resolve_libra_home()` 与 install.sh 的 `LIBRA_HOME`/`HOME` 规则一致），绝不落入 SQLite。`execute_inner` 在 `resolve_command` 之后经 `route_upgrade_namespace` 拦截所有可到达该命名空间的拼写：仅允许 `--global` 单值 `set`/`get`/`unset`（`set` 仅接受 `auto`/`manual`/`off` 大小写不敏感；`get` 文件缺失读 `off`、损坏报 `LBR-UPGRADE-001`；`unset` 写 `mode=off` 保留文件）；local/system、`--add`、`--get-all`、`--unset-all`、`--type`、`--encrypt`/`--plaintext`/`--stdin`、`--default`、`--remove-section`/`--rename-section`、多 action 拼写组合（`upgrade_conflicting_action_spelling`）、带空白 key/value、能匹配 `upgrade.mode` 的 `--get-regexp` 模式（`regexp_reaches_upgrade_mode`，与 `get_regexp_with_conn` 同一 `regex::is_match` 语义）一律 fail-closed（用法错误 `LBR-CLI-002`/exit 129；`LBR-UPGRADE-001` 专用于 settings 文件损坏/不可读）。`resolve_libra_home()` 顺序：`LIBRA_HOME` > `LIBRA_CONFIG_GLOBAL_DB` 父目录（仅用于显式隔离场景的测试隔离契约，不再描述默认布局）> `$HOME/.libra`（HOME 缺失时不退回 /tmp，报可操作错误——与 install.sh 有意偏差，见 home.rs 模块文档）。`list`（含 `--show-origin`，origin 为 `file:{path}`）渲染文件条目并抑制 SQLite 中陈旧 `upgrade.*` 行；`--get-regexp` 同样抑制；`import` 跳过保留键并 warning（`ignored_reserved` 计数进 JSON）。升级流程自身经 `effective_mode_for_upgrade()` 宽松读取（损坏视为 `off` + 一次性 warning）。带集成测试 `test_config_upgrade_mode_*`（roundtrip、拒绝矩阵、unset 保留文件、损坏严格报错、list/get-regexp 抑制、import 跳过）与 `internal/upgrade` 单元测试。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

## SSH authentication and captured diagnostics

Libra invokes SSH with `BatchMode=yes` for non-interactive, non-TTY, JSON and
machine callers. In a human terminal with an effective `ask` policy
(`ssh.strictHostKeyChecking` unset or `ask`), a first connection to an unknown
SSH host shows a Git-compatible fingerprint confirmation prompt; accepting it
writes the host key to your OpenSSH known-hosts destination and the original
command continues, while rejecting, EOF or a changed host key fails closed.
Libra never prompts for a private-key passphrase - load or unlock an encrypted
key in `ssh-agent` before retrying. For host trust, verify the fingerprint
through a trusted provider console or another trusted channel before manually
updating `~/.ssh/known_hosts`, or make a separate interactive SSH connection and
compare the displayed fingerprint. For example, `ssh -T git@github.com` uses
GitHub; use the actual repository SSH user, host and port. Do not accept a
fingerprint that has not been verified.

`ssh.strictHostKeyChecking` retains its existing `ask`, `yes`, `accept-new` and
`no` values. The effective policy is resolved in precedence order (ADR-HKT-02):
a non-empty `LIBRA_SSH_STRICT_HOST_KEY_CHECKING` environment variable, then
local `ssh.strictHostKeyChecking`, then global, then system, then the default
`ask`. `src/command/fetch.rs::load_ssh_host_key_checking_mode` uses the strict
local -> global -> system cascade (`read_cascaded_config_value_strict`), so a first
`clone` outside any repository can adopt an explicit global or system policy.
`ask` leaves that SSH option to the user's SSH configuration;
`BatchMode=yes` still prevents interactive decisions. Explicit values are
forwarded to SSH. Choose a host-trust policy appropriate to your repository.

SSH stderr is always captured, including in terminal sessions. It is drained
from process startup, retaining at most 64 KiB while counting and hashing the
remaining bytes. User-facing errors contain fixed text and a local exit status
when available. Raw remote stderr is neither printed nor logged. Debug diagnostics
contain only the status, total and retained byte counts, and a SHA-256 digest of
the collected stream. Failed or cancelled collection may prevent these metadata
from being reported; no completed digest is claimed in that case. Hashing work
is proportional to the number of bytes drained.

SSH reference advertisements and receive-pack responses each have a 16 MiB
aggregate limit. An oversized advertisement fails with `LBR-NET-001` and guidance
to use the repository’s HTTPS URL if available, or ask its maintainer to reduce refs. An oversized push response fails with `LBR-NET-001`
and guidance to push fewer refs; it is not accepted as a truncated success.
These limits can affect repositories with very large ref sets or updates. The
streamed fetch pack is not subject to this cap. A failed push response does not
prove that the server rolled back its refs: inspect the remote state before
retrying. Existing IO timeouts still apply.

After a complete discovery advertisement, Libra allows up to 100 milliseconds
for SSH to exit before requesting termination, within a two-second total
cleanup deadline. Captured-output tasks are cancelled when their owner exits or
their deadline expires, including when a descendant keeps a pipe open.

## GitHub SSH over port 443 repair

`SshClient::discovery_reference` offers to route `github.com` through
`ssh.github.com:443` when discovery fails with a typed `SshConnectionFailed`
whose kind is `ConnectionClosed`, `TimedOut` or `ConnectionRefused`. Discovery
is the first connection of every fetch, push and ls-remote and nothing has been
negotiated yet, so the single retry is safe. Later connections of the same
command are not covered.

The offer reuses the interactive channel of `HostKeyConfirmation` (so it is
never made for JSON, machine or non-TTY callers) and requires the URL host to
be `github.com` on the default port and `ssh -G` to still report
`github.com:22`. `src/internal/protocol/ssh_github_port443.rs` owns the prompt
text, answer parsing and the `ssh_config` edit: the block is appended in place
(a symlinked config keeps its target), `ssh -G` must then report
`ssh.github.com:443`, and an edit that another entry overrides is truncated
away again. The retry result still flows through the host-key confirmation,
because OpenSSH verifies the new endpoint as `[ssh.github.com]:443`.

## SSH capture validation scope

The twelve named PKT-11 library gates retain the original plan names. They cover
fixed diagnostics and metadata-only tracing, both service argument lists, three
non-zero-exit paths, malformed-advertisement cleanup and all six capture paths
under stderr floods. The flood gate also covers retained-prefix/full-stream
digest accounting, collector cancellation, and oversized advertisement and push
response rejection. The host-trust gate covers native exit 255, typed primary
error preservation through a secondary cleanup warning, the internal discovery
carrier and an actual local fake-SSH clone command. Existing fetch/push CLI cases
retain their names and test human, JSON and machine output plus remote-ref safety.
The terminal gate uses a real local PTY. The passphrase gate creates an encrypted
local key without an agent and exercises a simulated SSH failure; it does not
claim live OpenSSH network authentication. Actual run IDs and results belong in
plan-20260901.md after execution; the existence of these tests is not acceptance.

### SSH host identity and diagnostic collection

SSH host identity changes retain a distinct fixed warning: the change may
indicate interception or legitimate key rotation. Verify the new fingerprint
through a trusted channel before replacing an existing known_hosts entry; do not
bypass host-key checking. Unknown and changed host keys both use LBR-NET-001,
but their fixed messages and guidance differ.

A stderr collection timeout does not by itself discard complete protocol output
and an observed local exit status. Non-zero exit status and primary read errors
still fail the operation. Unavailable diagnostics produce only a fixed debug
notice, without fabricated empty-stream counts or digests. Stdout collection or
process-wait failures retain their normal error handling.

### SSH transport configuration awaits the shared database

Transport construction awaits host-key policy, vault key/unseal-key, legacy key and fetch timeout configuration on the caller's Tokio runtime. It must not create a nested runtime and synchronously join it: that can strand the task returning the cached SQLite pool's only connection. Environment/config precedence, best-effort optional values, required vault-entry errors and public CLI options remain unchanged. The existing current-thread host-trust and timeout-precedence tests exercise configuration immediately after database writes, without a test-only yield or extra runtime workers.

### SSH limits and host-classification boundaries

These fixed 16 MiB advertisement and receive-pack response limits apply only to
Libra's SSH transport. The HTTPS and Git transports do not impose this particular
cap. If the server provides an HTTPS endpoint, use its HTTPS remote URL when an
SSH advertisement exceeds the cap; this does not require a read-only user to
change the server's refs. Otherwise, ask the repository maintainer to reduce the
advertised ref set. The streamed fetch pack remains outside this aggregate cap.

Host-trust classification requires an incomplete first header with no stdout
bytes observed, local exit 255 and a recognized retained stderr pattern. Once
any stdout byte arrives, including a partial header, host-like stderr cannot
select host-specific guidance. Failures after a complete advertisement retain
fixed generic diagnostics. The pre-advertisement pattern remains a diagnostic
heuristic, not fingerprint verification.

A successful discovery whose child waits for a request normally incurs the full
100 ms native-exit observation window, once per discovery operation. This is
separate from the two-second direct-child cleanup budget; no benchmark or
arbitrary-descendant cleanup guarantee is implied.

- 2026-11-23（PM-02 / #717）：`--default` 在无显式动作且只有单个 `<key>` 时按 Git 的隐式 GET 处理（`resolve_command_typed` 前置校验，先于 `--list`/`--remove-section`/写动作派发），与 `--list`、写动作、`edit`/`path`、多余值参数同用一律 `LBR-CLI-002`（修复 `--list` 忽略 `--default`、`--remove-section` 仍会删除的行为）；`--get-all`/`--get-regexp` 继续接受（有意差异）。回归：`config_default_implies_get`（AC1–AC7）。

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

- 2026-11-29（issues/475 CF-04）：新增 `--worktree` 作用域，存储在 `<local gitdir>/config-worktree/`（独立配置库，非共享 local DB）；级联顺序 `worktree → local → global → system`，无作用域 `--list` 按 `system → global → local → worktree` 输出并保留重复 key。`list without a scope prints every scope in insertion order`。回归 `config_test::output_format::test_cf_04_predicates`（SQLite 配置后端）。
- 2026-12-04（`CS-03l`/`CS-03b`/`CS-03i`，#783 / #787）：`config::expand_home_tilde` 提升为 `pub(crate)` 供 `gpg.program`、`gpg.ssh.program`、`user.signingkey`、`gpg.ssh.allowedSignersFile`、`gpg.ssh.revocationFile` 共享前导 `~/` 展开；`history_config::gpg_min_trust_level` 返回 `Result<Option<SignatureTrustLevel>, HistoryConfigError>`（大小写不敏感解析，与 merge 默认 `marginal` 门取更严者，非法值由 `merge` 报 `invalid value for 'gpg.mintrustlevel'` / `LBR-CLI-002`）；新增 `history_config::{gpg_ssh_allowed_signers_file,gpg_ssh_revocation_file}` 严格级联读取。
- 2026-12-06（Wave AC `CFP-05`、`CSN-01`、`CSN-06`、`CSN-10`、`DFP-09`/`14`/`16`、`RBT-06`、`LSD-11`）：接入并验证 `advice.checkoutAmbiguousRemoteBranchName`、`blame.showEmail`、`core.hooksPath`（沙箱化解析，空值禁用）、`log.showSignature`、`diff.renames=copies|copy`、`core.whitespace`（`tab-in-indent`+`indent-with-non-tab` 冲突退出 128 与 `incomplete-line`）、`color.branch` > `color.ui` 及 `core.pager` 级联。
- 2026-12-06（Wave AE `GIC-16` / `#948`）：写入配置时校验 `extensions.objectformat` 与 `extensions.refstorage` 合法性及一致性，同时保持 `config` 对损坏扩展的修复豁免（`TC-1706`）。
- 2026-12-08（Wave AG `LSD-07` / `#950`、`LSD-08` / `#951`）：在 SQLite 与 Redb 双后端、根 `-c <key>` 与 `--file` 上支持无值配置键（`Option<String>` / `None`），支撑 `log.decorate` 无值解析为 `DecorateOptions::Short` 及 `log.excludeDecoration` 无值向 stderr 输出 `error: missing value for 'log.excludeDecoration'` 且退出 0。
