# `submodule` 开发策略（Issue #552 / D1）

## 结论

依据 [`_compatibility.md`](_compatibility.md) 中的 **D1** 与 [`issues/552.md`](../plan/issues/552.md) ADR-SM-01，Libra 维持 `submodule` 为有意不支持，不新增 `Commands::Submodule` variant，也不新增 `src/command/submodule.rs`。

顶层解析失败路径 `src/cli.rs::classify_parse_error` 中的 `DECLINED_TOP_LEVEL_COMMANDS` 表精确匹配顶层未知子命令 `"submodule"`（同时经 `find_subcommand_index` 从 live clap 元数据推导全局选项值形态，并支持 `--` 之后的顶层 `submodule`），直接构造：

- `CliError::failure(...).with_stable_code(StableErrorCode::Unsupported)`（不调用 `with_exit_code`，由默认退出码模型映射为默认 `128`、`LIBRA_FINE_EXIT_CODES=1` 时 `8`）；
- 跳过 `top_level_unknown_command_hints(err)`，避免生成未知命令文案或误导性的相似命令提示；
- `expand_git_aliases` 对命中 `DECLINED_TOP_LEVEL_COMMANDS` 的顶层 token 提前退出，保证仓库内调用不打开 SQLite、不触发 WAL/SHM、配置或 `.gitmodules` 读写（零写入）。

## 范围与边界

- **SM-01 交付：** enum 外精确识别、基于 clap 元数据的全局参数定位（必需值 `--progress`/`--max-connections`、可选 `require_equals=true` 的 `--color`/`--json`/`-J`、布尔参数与 `--`）、稳定错误码 `LBR-UNSUPPORTED-001`、D1 / 不执行任何子模块操作主消息、默认 128 / fine 8 退出码、JSON/machine 最终退出码一致、仓库内外零写入、未知/已移除/非顶层/参数值回归（`tests/compat/matrix_alignment.rs` 中 `sm01_a01`..`sm01_a44` 共 44 门）。
- **SM-05 交付：** 在 `DECLINED_TOP_LEVEL_COMMANDS` 的 `submodule` 条目上添加最多两条有限替代提示：第一条给出目标目录不存在的独立 `libra clone <submodule-url> <independent-dir>`（明确不替父仓库执行 `submodule init`/`update` 且不固定父仓库 gitlink，并指向 `docs/commands/submodule.md`），第二条给出 package manager / vendoring 选择（明确已有 `160000` gitlink 会保留但不会检出）；覆盖 `tests/compat/matrix_alignment.rs` 中 `sm05_a01`..`sm05_a08` 共 8 门。
- **延后项：** `submodule` 命令族与 `.gitmodules`/gitlink 检出（DEFER-SM-01）、`clone --recurse-submodules`（DEFER-SM-02）、`grep --recurse-submodules` 递归内容搜索（DEFER-SM-03）、未来若注册可见 variant 时的 EXAMPLES 三守卫（DEFER-SM-04）。

## 验收命令

```bash
source .env.test && cargo nextest run --test compat_matrix_alignment --no-tests=fail -E 'test(/^sm01_a/) or test(/^sm05_a/)'
```
