# `sparse-checkout` 策略

## 状态

依据兼容决策 **D10**，`libra sparse-checkout` 为有意不支持。Libra 不注册
`Commands::SparseCheckout` variant，不物化稀疏工作树，不求值
`core.sparseCheckout` / cone / non-cone 模式，也不读写稀疏模式文件。

任意顶层 `libra sparse-checkout ...` 调用（包括 `libra sparse-checkout --help`，
仓库内外均适用）都会在 `Commands` enum 之外被精确识别并立即失败：

- 稳定错误码：`LBR-UNSUPPORTED-001`
- 默认退出码：`128`（相比此前通用未知命令退出码 `129` / `LBR-CLI-001`）
- 精细退出码（`LIBRA_FINE_EXIT_CODES=1`）：`8`（相比此前 `2`）
- 机器输出（`--json` 与 `--machine`）：stderr 输出结构化 JSON 错误信封，其中
  `error_code` 为 `"LBR-UNSUPPORTED-001"`，`exit_code` 等于当前模式的最终进程退出码（`128` 或 `8`）
- 零写入：在接触工作树、index、对象库、SQLite 主库/WAL/SHM 或仓库/全局配置前即拒绝
- 不生成误导性的相似命令提示（不输出 clap 的 `a similar subcommand exists` 拼写相近提示）
- 最多输出两条有限替代提示（`Hint:`）：
  1. 仅展示过滤视图：`libra sparse-view set 'src/**' 'docs/**'`（保存视图配置、仅过滤展示、不物化工作树，并指向 `docs/commands/sparse-checkout.md`）
  2. 仅索引 `skip-worktree` 位：`libra update-index --skip-worktree <tracked-path>` 与 `libra add --sparse <tracked-path>`（仅限已在 index 中的已跟踪路径，未跟踪路径会报错）

未列入表的未知命令（如 `libra name-rev`）保持 `LBR-CLI-001`（默认退出 `129`，精细退出
`2`）；已移除命令（`code`、`usage`、`publish`）保持既有移除提示。把 `sparse-checkout`
作为非顶层 token 或参数值传入不会触发此拒绝分支。

## 有限的非物化工具

Libra 提供两项窄边界工具，它们**不是** Git 稀疏检出工作树物化的等价能力：

- `libra sparse-view set <pattern>...` 会通过 `SparseViewStore::replace` 保存并启用视图配置，但仅过滤 `libra ls-files` 和工作树 `libra diff` 的展示，不会修改工作树文件或 `skip-worktree` 索引位。
- `libra update-index --skip-worktree <path>` 仅对**已在 index 中跟踪**的条目设置 `skip-worktree` 位，不读取也不物化工作树（未跟踪路径会报错）。如需显式暂存带 `skip-worktree` 且已修改的现有文件，使用 `libra add --sparse <path>`。

## Examples

在已有 Libra 仓库中保存并启用仅过滤展示的视图配置（不物化或裁剪工作树）：

```sh
libra sparse-view set 'src/**' 'docs/**'
libra ls-files
libra diff
```

对已跟踪索引条目设置 `skip-worktree` 位，并在需要时显式暂存修改：

```sh
libra update-index --skip-worktree tracked-file.txt
libra add --sparse tracked-file.txt
```

## 兼容性

| 表面 | Libra | Stock Git |
|------|-------|-----------|
| `sparse-checkout` 顶层命令 | 不支持（D10，`LBR-UNSUPPORTED-001`，退出 128 / fine 8） | `git sparse-checkout` |
| 工作树稀疏物化与 `core.sparseCheckout` | 不支持（DEFER-SC-01） | 支持 |
| 仅展示路径过滤 | `libra sparse-view`（Libra 专用） | — |
| 索引 `skip-worktree` 位 | `libra update-index --skip-worktree` / `libra add --sparse` | `git update-index --skip-worktree` / `git add --sparse` |

相关有限工具见 [`sparse-view.md`](sparse-view.md)、[`update-index.md`](update-index.md)，命令级矩阵见 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md)。
