# `sparse-checkout` 开发策略（Issue #551 / D10）

## 结论

依据 [`_compatibility.md`](_compatibility.md) 中的 **D10** 与 [`issues/551.md`](../plan/issues/551.md) ADR-SC-01，Libra 维持 `sparse-checkout` 为有意不支持，不新增 `Commands::SparseCheckout` variant，也不新增 `src/command/sparse_checkout.rs`。

顶层解析失败路径 `src/cli.rs::classify_parse_error` 中的 `DECLINED_TOP_LEVEL_COMMANDS` 表精确匹配顶层未知子命令 `"sparse-checkout"`，直接构造：

- `CliError::failure(...).with_stable_code(StableErrorCode::Unsupported)`（不调用 `with_exit_code`，由默认退出码模型映射为默认 `128`、`LIBRA_FINE_EXIT_CODES=1` 时 `8`）；
- 跳过 `top_level_unknown_command_hints(err)`，避免生成误导性的 `a similar subcommand exists: 'sparse-view'`；
- `expand_git_aliases` 对命中 `DECLINED_TOP_LEVEL_COMMANDS` 的顶层 token 提前退出，保证仓库内调用不打开 SQLite、不触发 WAL/SHM 或配置读写（零写入）。

## 范围与边界

- **SC-01 交付：** enum 外精确识别、稳定错误码 `LBR-UNSUPPORTED-001`、D10 / 不物化主消息、默认 128 / fine 8 退出码、JSON/machine 最终退出码一致、仓库内外零写入、未知/已移除/非顶层命令回归（`tests/compat/matrix_alignment.rs` 中 `sc01_a01`..`sc01_a28` 共 28 门）。
- **SC-05 交付：** 在 `DECLINED_TOP_LEVEL_COMMANDS` 的 `sparse-checkout` 条目上添加最多两条有限替代提示：第一条给出 `libra sparse-view set 'src/**' 'docs/**'`（明确保存视图配置、仅过滤展示、不物化工作树并指向 `docs/commands/sparse-checkout.md`），第二条给出 `libra update-index --skip-worktree <tracked-path>` 与 `libra add --sparse <tracked-path>`（明确仅限已跟踪 index 条目，未跟踪路径报错）；覆盖 `tests/compat/matrix_alignment.rs` 中 `sc05_a01`..`sc05_a06` 共 6 门。
- **延后项：** 工作树物化与 `core.sparseCheckout`（DEFER-SC-01）、`clone --sparse`（DEFER-SC-02）、`mv`/`rm --sparse` 稀疏诊断（DEFER-SC-03）、未来若注册可见 variant 时的 EXAMPLES 三守卫（DEFER-SC-04）。

## 验收命令

```bash
source .env.test && cargo nextest run --test compat_matrix_alignment --no-tests=fail -E 'test(/^sc01_a/) or test(/^sc05_a/)'
```
